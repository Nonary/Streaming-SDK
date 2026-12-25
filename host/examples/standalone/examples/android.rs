//! A synthetic Android ImageReader callback with two padded RGBA rows.
use vibeshine_sdk::{
    encoder::{ColorInfo, ColorRange, ColorSpace, EncoderFrame},
    lifecycle::ProviderScope,
    logging::Logger,
    outcome::Completion,
    stream::{
        CaptureHooks, CaptureProvider, ProviderResult,
        android::{Rgba8888, Submission, capture_session},
    },
};

fn main() -> ProviderResult<()> {
    // An app would create this pair after the user approves this projection.
    let mut scope = ProviderScope::new(Logger::stderr("image-reader"));
    let (sender, provider) = capture_session(&scope.context());
    let mut hooks = CaptureHooks::<EncoderFrame>::default();
    hooks.after(|result| {
        if let Ok(Some(frame)) = result {
            assert_eq!(frame.dimensions(), (2, 2));
        }
    });
    let mut capture = hooks.wrap(provider);
    scope.started();
    let image = Rgba8888 {
        width: 2,
        height: 2,
        row_stride: 12,
        pixel_stride: 4,
        color: Some(ColorInfo {
            space: ColorSpace::Srgb,
            range: ColorRange::Full,
            hdr: None,
        }),
    };
    {
        // Pretend the Image owns this buffer. Its final row has no padding.
        let plane = [
            255, 0, 0, 255, 0, 255, 0, 255, 99, 99, 99, 99, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        assert_eq!(
            sender.submit(image, &plane[..], 7, 42_000)?,
            Submission::Queued
        );
    }

    // The Image is closed. The host receives the newest owned frame once.
    let call = Completion::run(|decision| capture.capture(decision));
    call.decision.check_result(call.result.is_ok())?;
    let frame = call.result?.ok_or("expected a submitted image")?;
    frame.validate()?;
    assert_eq!((frame.sequence(), frame.timestamp_ns()), (7, 42_000));
    let EncoderFrame::Cpu(cpu) = frame else {
        unreachable!()
    };
    assert_eq!(cpu.planes[0].stride, 8);
    assert_eq!(cpu.bytes.len(), 16);
    assert_eq!(&cpu.bytes[8..12], &[0, 0, 255, 255]);
    let idle = Completion::run(|decision| capture.capture(decision));
    idle.decision.check_result(idle.result.is_ok())?;
    assert!(idle.result?.is_none());

    // Call close on stop or revocation, even if an image is still pending.
    sender.close();
    scope.finish_with(|| capture.cleanup());
    scope.drop_owner(capture);
    println!("Imported a padded 2x2 RGBA image as a 16-byte capture frame.");
    Ok(())
}
