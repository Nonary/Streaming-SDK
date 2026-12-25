//! Test an Android ImageReader layout using synthetic pixels. Android uses
//! MediaCodec. Other targets let developers check the handoff with libx264.
use std::time::{Duration, Instant};
use vibeshine_encode::FfmpegProvider;
use vibeshine_sdk::{
    encoder::{
        Codec, DrainResult, EncoderConfig, EncoderProvider, EncoderSession, FrameKind, FrameRate,
        PixelFormat, SubmitResult,
    },
    lifecycle::ProviderScope,
    logging::Logger,
    outcome::Completion,
    stream::{ProviderResult, android::Rgba8888},
};

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;

fn encode_pictures(session: &mut dyn EncoderSession) -> ProviderResult<usize> {
    let image = Rgba8888 {
        width: WIDTH,
        height: HEIGHT,
        row_stride: WIDTH as usize * 4 + 32,
        pixel_stride: 4,
        color: None,
    };
    let plane = vec![0xff; image.row_stride * HEIGHT as usize];
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut sequence = 1;
    let mut received = 0;
    let mut keyframe_size = 0;
    let mut pending = None;
    while Instant::now() < deadline {
        let next = if sequence <= 16 {
            let frame = match pending.take() {
                Some(previous) => previous,
                None => image.frame(&plane[..], sequence, sequence * 16_666_667)?,
            };
            let reply = Completion::run(|decision| session.submit_reported(frame, decision));
            reply.decision.check_result(reply.result.is_ok())?;
            match reply.result? {
                SubmitResult::Accepted => sequence += 1,
                SubmitResult::Busy(frame) => pending = Some(frame),
            }
            session
                .poll()?
                .map_or(DrainResult::Pending, DrainResult::Output)
        } else {
            session.drain()?
        };
        match next {
            DrainResult::Pending => std::thread::sleep(Duration::from_millis(2)),
            DrainResult::Output(unit) => {
                received += 1;
                if unit.bytes.is_empty()
                    || unit.sequence != received
                    || unit.timestamp_ns != received * 16_666_667
                {
                    return Err("Expected encoded bytes with the original timing".into());
                }
                if received == 1 && unit.keyframe {
                    keyframe_size = unit.bytes.len();
                }
            }
            DrainResult::Complete if received == 16 && keyframe_size > 0 => {
                return Ok(keyframe_size);
            }
            DrainResult::Complete => {
                return Err("Missing initial keyframe or output pictures".into());
            }
        }
    }
    Err("Timed out waiting for encoded pictures".into())
}

fn main() -> ProviderResult<()> {
    let route = if cfg!(target_os = "android") {
        "mediacodec"
    } else {
        "software"
    };
    let provider = FfmpegProvider::default();
    let config = EncoderConfig::new(
        Codec::H264,
        WIDTH,
        HEIGHT,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        6_000_000,
        FrameKind::Cpu(PixelFormat::Rgba8),
    );
    let logger = Logger::stderr("android-encoder");
    // Release the probe's codec before trying to open another instance.
    let mut probe = ProviderScope::new(logger.clone());
    let result = provider.probe(route, &config, &probe.context());
    probe.finish();
    result?;

    let mut owner = ProviderScope::new(logger);
    let mut session = provider.open(route, &config, &owner.context())?;
    owner.started();
    let output = encode_pictures(session.as_mut());
    owner.finish_with(|| session.cleanup());
    owner.drop_owner(session);
    println!(
        "{route} returned 16 pictures with the expected timing and a {}-byte H.264 keyframe",
        output?
    );
    Ok(())
}
