//! Exercise a host's capture loop without desktop permissions or hardware.
use std::{cell::Cell, rc::Rc};
use vibeshine_sdk::{
    encoder::{EncoderFrame, FrameKind, PixelFormat},
    lifecycle::{LifecycleState, ProviderScope},
    logging::Logger,
    outcome::Completion,
    stream::{BlackFrames, CaptureHooks, CaptureProvider, ProviderResult},
};

fn main() -> ProviderResult<()> {
    let mut scope = ProviderScope::new(Logger::stderr("standalone-host"));
    let stop = scope.stop_handle();
    let observed = Rc::new(Cell::new(0));
    let counter = Rc::clone(&observed);
    let mut hooks = CaptureHooks::<EncoderFrame>::default();
    hooks.after(move |reply| {
        if let Ok(Some(frame)) = reply {
            counter.set(frame.sequence());
        }
    });

    // Use a fixed clock to check timestamp propagation across the hook.
    let mut capture = hooks.wrap(BlackFrames::new(64, 32, || 42_000));
    scope.started();
    let result = (|| -> ProviderResult<()> {
        for sequence in 1..=3 {
            let call = Completion::run(|decision| capture.capture(decision));
            call.decision.check_result(call.result.is_ok())?;
            let frame = call.result?.ok_or("expected a frame")?;
            frame.validate()?;
            assert_eq!(frame.kind(), FrameKind::Cpu(PixelFormat::Rgba8));
            assert_eq!(frame.dimensions(), (64, 32));
            assert_eq!(frame.timestamp_ns(), 42_000);
            assert_eq!(frame.sequence(), sequence);
            assert_eq!(observed.get(), sequence);
        }
        Ok(())
    })();
    scope.finish_with(|| capture.cleanup());
    scope.drop_owner(capture);
    drop(scope);
    assert_eq!(stop.state(), LifecycleState::Finished);
    result?;
    println!("Captured and verified three frames through a host hook. Provider released.");
    Ok(())
}
