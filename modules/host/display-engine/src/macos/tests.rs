//! Drive ScreenCaptureKit's delegate using real Core Media sample buffers.
//! No test enumerates desktop windows, requests permission or starts a stream.
use super::{samples::NV12, *};
use std::{io, ptr};
use vibeshine_sdk::{
    lifecycle::ProviderScope,
    outcome::contract::{self, Effect, Scenario},
    stream::CaptureHooks,
};

unsafe extern "C" {
    fn CVPixelBufferGetPixelFormatType(pixel: *const c_void) -> u32;
}

const BGRA: u32 = u32::from_be_bytes(*b"BGRA");

#[test]
fn capture_clock_advances_without_opening_a_display() {
    let start = capture_clock_ns();
    assert!(start > 0);
    std::thread::sleep(std::time::Duration::from_millis(2));
    assert!(capture_clock_ns() > start);
}

// SCFrameStatus in SCStream.h.
enum Sample {
    Complete,
    Idle,
    Blank,
    Suspended,
    Started,
    Stopped,
}

fn logger() -> Logger {
    Logger::new(|_| Err(io::Error::other("dropped diagnostic")))
}

fn receiver() -> MacCapture {
    MacCapture::test_receiver(64, 64, logger()).unwrap()
}

fn emit(capture: &MacCapture, status: Sample, timestamp: i64, format: u32) {
    capture.test_emit(status as i32, timestamp, format).unwrap();
}

#[test]
fn invalid_capture_requests_do_not_start_a_stream() {
    assert!(CaptureOutput::select(Some(0)).is_err());
    let scope = ProviderScope::new(logger());
    let output = CaptureOutput {
        display_id: 1,
        ..Default::default()
    };
    for (width, height, fps) in [(65, 64, 60), (64, 0, 60), (64, 64, 0), (64, 64, u32::MAX)] {
        assert!(MacCapture::open_pinned(&output, width, height, fps, &scope.context()).is_err());
    }
}

#[test]
fn newest_image_survives_idle_cleanup_and_frame_drop() {
    let mut capture = receiver();
    let mut decision = Decision::default();
    emit(&capture, Sample::Started, 111, NV12);
    emit(&capture, Sample::Complete, 123, NV12);
    emit(&capture, Sample::Idle, 124, NV12);
    let frame = capture.capture(&mut decision).unwrap().unwrap();
    decision.check_result(true).unwrap();
    frame.validate().unwrap();
    assert_eq!(frame.kind(), MacCapture::input());
    assert_eq!(frame.color(), Some(ColorInfo::default()));
    assert_eq!((frame.sequence(), frame.timestamp_ns()), (0, 123));
    assert!(capture.capture(&mut decision).unwrap().is_none());
    let EncoderFrame::Native(native) = frame else {
        panic!("expected a native surface")
    };
    let lease = native.resource.retain();
    let handle = native.resource.handle();
    drop(native);
    capture.cleanup().unwrap();
    capture.cleanup().unwrap();
    drop(capture);
    // SAFETY: The encoder lease keeps the buffer alive after capture retires.
    let format = unsafe { CVPixelBufferGetPixelFormatType(handle.get() as *const c_void) };
    assert_eq!(format, NV12);
    drop(lease);
}

#[test]
fn blanking_discards_pending_frames_and_stop_is_terminal() {
    let mut capture = receiver();
    let mut decision = Decision::default();
    for (sample, status) in [(Sample::Blank, BLANK), (Sample::Suspended, SUSPENDED)] {
        emit(&capture, Sample::Complete, 123, NV12);
        emit(&capture, sample, 124, NV12);
        for _ in 0..2 {
            assert!(capture.capture(&mut decision).unwrap().is_none());
            decision.check_result(true).unwrap();
            assert_eq!(decision.explanation().unwrap().reason, reason(status));
        }
    }
    emit(&capture, Sample::Stopped, 125, NV12);
    emit(&capture, Sample::Complete, 126, NV12);
    assert!(capture.capture(&mut decision).is_err());
    decision.check_result(false).unwrap();
    assert_eq!(decision.explanation().unwrap().reason, reason(STOPPED));
}

#[test]
fn capture_hooks_preserve_explanations_and_recover_after_invalid_input() {
    let mut capture = receiver();
    contract::verify(|scenario| {
        match scenario {
            Scenario::Fulfilled | Scenario::Recovery => emit(&capture, Sample::Complete, 456, NV12),
            Scenario::Idle => emit(&capture, Sample::Idle, 457, NV12),
            Scenario::ExplainedFallback => emit(&capture, Sample::Suspended, 458, NV12),
            _ => emit(&capture, Sample::Complete, 459, BGRA),
        }
        let mut hooks = CaptureHooks::<EncoderFrame>::default();
        hooks.push(move |(), next, decision| match scenario {
            Scenario::Unanswered => Ok(None),
            Scenario::UnexplainedFallback => {
                assert!(next.call(()).is_err());
                Ok(None)
            }
            Scenario::ContradictoryDisposition => {
                *decision = Decision::fulfilled();
                next.call(())
            }
            _ => next.call(()),
        });
        let mut decision = Decision::default();
        let result = hooks.run(
            (),
            &mut decision,
            vibeshine_sdk::stream::frame_observation,
            |(), inner| capture.capture(inner),
        );
        if decision.check_result(result.is_ok()).is_err() {
            return (Effect::Failed, true);
        }
        let effect = match result {
            Ok(Some(frame)) => {
                frame.validate().unwrap();
                assert!(decision.explanation().is_none());
                Effect::Delivered
            }
            Ok(None) if decision.explanation().is_some() => Effect::Fallback,
            Ok(None) => Effect::Idle,
            Err(_) => {
                assert_eq!(
                    decision.explanation().unwrap().reason,
                    reason(INVALID_FRAME)
                );
                Effect::Failed
            }
        };
        (effect, false)
    });
}

#[test]
fn startup_checks_cancellation_and_a_single_deadline() {
    let scope = ProviderScope::new(logger());
    let mut startup = Startup {
        cancellation: scope.context().cancellation(),
        started: Instant::now(),
    };
    // SAFETY: Synchronous call using the same live state as the native wait.
    let check = |state: &Startup| unsafe { startup_status(ptr::from_ref(state).cast()) };
    assert_eq!(check(&startup), OK);
    startup.started -= Duration::from_secs(3);
    assert_eq!(check(&startup), TIMED_OUT);
    scope.stop_handle().cancel();
    assert_eq!(check(&startup), CANCELLED);
}
