//! An existing host with a grayscale capture loop and two output backends.
//! The SDK wraps one existing operation. The app owns both encoders and transport.
mod loopback;

use std::{
    env,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};
use streaming_host_plugins::{
    Error, Manager,
    operation::{Next, Operation},
    sdk::{
        outcome::Decision,
        settings::{Field, Values},
    },
};

const WIDTH: usize = 160;
const HEIGHT: usize = 90;
const FRAMES: u8 = 24;
const ID: &str = "example.brightness";

const OWNER: &str = "example.capture";
const PATTERN: &str = "example.pattern";

struct Frame {
    index: u8,
    pixels: Vec<u8>,
}

fn plugins(path: &Path) -> Result<(Manager, Operation<Frame, ()>), Error> {
    let manager = Manager::open(path)?;
    let mut capture = manager.operation(OWNER, "Capture source");
    capture.replace(PATTERN, "Test pattern", [], |_, _| {
        Ok(|frame: &mut Frame, outcome: &mut Decision| {
            frame.pixels.fill(80 + frame.index * 2);
            outcome.fulfill(Ok(()))
        })
    })?;
    capture.decorate(
        ID,
        "Brightness",
        [Field::integer("gain", "Gain", 8, 1..=32)],
        |settings, _| {
            let gain = settings.get::<u8>("gain")?;
            Ok(
                move |frame: &mut Frame, next: Next<'_, Frame, ()>, _: &mut Decision| {
                    next.call(frame)?;
                    for byte in &mut frame.pixels {
                        *byte = byte.saturating_add(gain);
                    }
                    Ok(())
                },
            )
        },
    )?;
    Ok((manager, capture.register()?))
}

fn select(path: &Path, id: &str) -> Result<(), Error> {
    let (manager, operation) = plugins(path)?;
    operation.select(manager.snapshot(OWNER)?.revision, id)?;
    Ok(())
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
    let (_, operation) = plugins(path)?;
    let mut calls = 0;
    let mut source = operation.bind(|frame| {
        calls += 1;
        capture(frame.index, &mut frame.pixels);
        Ok(())
    })?;
    for failure in source.skipped() {
        eprintln!("{failure}");
    }
    let mut frame = Frame {
        index: 0,
        pixels: vec![0; WIDTH * HEIGHT],
    };
    for index in 0..FRAMES {
        frame.index = index;
        source.call(&mut frame)?; // Don't replay capture on a failed frame.
        encode_and_send(index, &frame.pixels)?;
    }
    let expected = if source.selected().0 == OWNER {
        FRAMES
    } else {
        0
    };
    drop(source);
    assert_eq!(calls, expected);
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
        [command, path, id] if command == "provider" => select(Path::new(path), id),
        [command, path, port] if command == "h264" => h264(Path::new(path), port.parse()?),
        _ => {
            Err("usage: standalone-plugin-host [provider DB ID | enable DB GAIN | disable DB | h264 DB PORT]".into())
        }
    }
}
