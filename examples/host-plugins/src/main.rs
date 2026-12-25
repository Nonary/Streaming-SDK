//! An existing host with a grayscale capture loop and two output backends.
//! Only setup and the pre-encode hook depend on the plugin manager.
mod loopback;

use std::{
    env,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};
use streaming_host_plugins::{
    Error, Manager,
    sdk::{
        outcome::Decision,
        settings::{Field, Values},
    },
    stage::Stage,
};

const WIDTH: usize = 160;
const HEIGHT: usize = 90;
const FRAMES: u8 = 24;
const ID: &str = "example.brightness";

fn plugins(path: &Path) -> Result<(Manager, Stage<[u8]>), Error> {
    let manager = Manager::open(path)?;
    let mut stage = manager.stage();
    stage.register(
        ID,
        "Brightness",
        [Field::integer("gain", "Gain", 8, 1..=32)],
        |settings, _| {
            let gain = settings.get::<u8>("gain")?;
            Ok(move |pixels: &mut [u8], outcome: &mut Decision| {
                for byte in pixels {
                    *byte = byte.saturating_add(gain);
                }
                outcome.fulfill(Ok(()))
            })
        },
    )?;
    Ok((manager, stage))
}

fn configure(path: &Path, gain: Option<u8>) -> Result<(), Error> {
    let (manager, _) = plugins(path)?;
    let revision = manager.entry(ID)?.snapshot.revision;
    if let Some(gain) = gain {
        manager.save(
            ID,
            revision,
            Values::from([
                ("enabled".into(), true.into()),
                ("gain".into(), gain.into()),
            ]),
        )?;
    } else {
        manager.set_enabled(ID, revision, false)?;
    }
    Ok(())
}

// This source, its frame layout and timestamps belong to the application.
fn capture(index: u8, pixels: &mut [u8]) {
    for (y, row) in pixels.as_chunks_mut::<WIDTH>().0.iter_mut().enumerate() {
        for (x, byte) in row.iter_mut().enumerate() {
            *byte = (x / 8 * 13 + y * 7 + index as usize * 3) as u8;
        }
    }
}

fn stream(
    path: &Path,
    mut encode_and_send: impl FnMut(u8, &[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    let (_, stage) = plugins(path)?;
    let mut hooks = stage.open();
    for failure in hooks.skipped() {
        eprintln!("{failure}");
    }
    let mut pixels = vec![0; WIDTH * HEIGHT];
    for index in 0..FRAMES {
        capture(index, &mut pixels);
        if let Err(failure) = hooks.process(&mut pixels) {
            // Discard partial changes. This source can regenerate the same frame.
            eprintln!("{failure}, using original frame");
            capture(index, &mut pixels);
        }
        encode_and_send(index, &pixels)?;
    }
    Ok(())
}

// Optional real codec path. The host controls FFmpeg, the clock and the socket.
fn h264(path: &Path, port: u16) -> Result<(), Error> {
    let mut encoder = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            &format!("{WIDTH}x{HEIGHT}"),
            "-framerate",
            "30",
            "-i",
            "pipe:0",
            "-c:v",
            "libx264rgb",
            "-preset",
            "ultrafast",
            "-crf",
            "0",
            "-tune",
            "zerolatency",
            "-f",
            "h264",
            &format!("tcp://127.0.0.1:{port}"),
        ])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut input = encoder.stdin.take().unwrap();
    let mut rgb = vec![0; WIDTH * HEIGHT * 3];
    let result = stream(path, |_, frame| {
        for (&gray, pixel) in frame.iter().zip(rgb.as_chunks_mut::<3>().0) {
            pixel.fill(gray);
        }
        input.write_all(&rgb)?;
        Ok(())
    });
    drop(input);
    let status = encoder.wait()?;
    result?;
    if !status.success() {
        return Err("FFmpeg could not send the stream".into());
    }
    Ok(())
}

fn main() -> Result<(), Error> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    match args.as_slice() {
        [] => loopback::verify(),
        [command, path, gain] if command == "enable" => {
            configure(Path::new(path), Some(gain.parse()?))
        }
        [command, path] if command == "disable" => configure(Path::new(path), None),
        [command, path, port] if command == "h264" => h264(Path::new(path), port.parse()?),
        _ => {
            Err("usage: standalone-plugin-host [enable DB GAIN | disable DB | h264 DB PORT]".into())
        }
    }
}
