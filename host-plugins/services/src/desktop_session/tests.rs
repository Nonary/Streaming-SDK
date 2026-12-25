use super::*;
use crate::stream_layers::capture_frame;
use std::{
    cell::Cell,
    io,
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use vibeshine_sdk::{
    encoder::{NativeFormat, NativeFrame, NativeResource, NativeSync, PixelFormat},
    logging::{Diagnostic, FailureAction, Warning},
    outcome::contract::{self, Effect, InvalidEffects, Scenario},
    stream::BlackFrames,
};

thread_local! {
    static NOW: Cell<u64> = const { Cell::new(0) };
}

fn clock() -> u64 {
    NOW.get()
}

fn image() -> EncoderFrame {
    BlackFrames::new(2, 2, clock)
        .capture(&mut Decision::default())
        .unwrap()
        .unwrap()
}

fn retain(frame: &EncoderFrame) -> Option<EncoderFrame> {
    let EncoderFrame::Cpu(cpu) = frame else {
        return None;
    };
    Some(EncoderFrame::Cpu(vibeshine_sdk::encoder::CpuFrame {
        bytes: cpu.bytes.clone(),
        planes: cpu.planes.clone(),
        ..*cpu
    }))
}

struct Source(Scenario);

impl CaptureProvider for Source {
    type Frame = EncoderFrame;

    fn capture(&mut self, decision: &mut Decision) -> ProviderResult<Option<EncoderFrame>> {
        use Scenario::*;
        *decision = match self.0 {
            Fulfilled | Idle | Recovery => Decision::fulfilled(),
            ExplainedFallback => Decision::with_explanation(
                Warning::new("Capture fallback", "Source busy", "Used another provider")
                    .for_operation("capture.frame", FailureAction::UseFallback),
            ),
            Failed | ContradictoryDisposition => Decision::with_explanation(
                Warning::new(
                    "Capture stopped",
                    "Source closed",
                    "No image can be delivered",
                )
                .for_operation("capture.frame", FailureAction::FailOperation),
            ),
            Unanswered => Decision::default(),
            UnexplainedFallback => Decision::with_explanation(
                Warning::new("Capture fallback", "", "")
                    .for_operation("capture.frame", FailureAction::UseFallback),
            ),
        };
        match self.0 {
            Idle => Ok(None),
            Failed => Err("original failure".into()),
            _ => Ok(Some(image())),
        }
    }
}

fn capture(source: Scenario) -> CadencedCapture<Source> {
    CadencedCapture::new(Source(source), Duration::from_nanos(10), clock, retain)
}

#[test]
fn preserves_observed_outputs_and_explanations_when_the_diagnostic_sink_is_down() {
    contract::verify_with_invalid_effects(
        InvalidEffects {
            unanswered: Effect::Delivered,
            unexplained_fallback: Effect::Delivered,
            contradictory_disposition: Effect::Delivered,
        },
        |scenario| {
            let seen = Arc::new(AtomicBool::new(false));
            let observed = seen.clone();
            let logger = Logger::with_diagnostics(move |diagnostic| {
                if let Diagnostic::Warning(record) = diagnostic {
                    assert_eq!(record.operation, "capture.frame");
                    observed.store(true, Ordering::SeqCst);
                }
                Err(io::Error::other("sink unavailable"))
            });
            let effect = match capture_frame(&logger, &mut capture(scenario)) {
                Ok(None) => Effect::Idle,
                Err(error) => {
                    assert_eq!(error.to_string(), "original failure");
                    Effect::Failed
                }
                Ok(Some(frame)) => {
                    assert_eq!(frame.dimensions(), (2, 2));
                    if scenario == Scenario::ExplainedFallback {
                        Effect::Fallback
                    } else {
                        Effect::Delivered
                    }
                }
            };
            (effect, seen.load(Ordering::SeqCst))
        },
    );
}

#[test]
fn idle_repeats_only_a_verified_image_and_failure_disarms_it() {
    use Scenario::*;
    let mut provider = capture(Idle);
    let mut decision = Decision::default();
    let mut next = |scenario, now| {
        NOW.set(now);
        provider.source.0 = scenario;
        provider
            .capture(&mut decision)
            .map(|frame| frame.map(|f| (f.sequence(), f.timestamp_ns())))
    };
    assert!(next(Idle, 90).unwrap().is_none());
    assert_eq!(next(Fulfilled, 100).unwrap(), Some((1, 100)));
    assert!(next(Idle, 109).unwrap().is_none());
    assert_eq!(next(Idle, 110).unwrap(), Some((2, 110)));
    assert!(next(Idle, 111).unwrap().is_none());
    assert_eq!(next(Fulfilled, 112).unwrap(), Some((3, 112)));
    assert!(next(Failed, 120).is_err());
    assert!(next(Idle, 130).unwrap().is_none());
    for scenario in [
        Unanswered,
        UnexplainedFallback,
        ContradictoryDisposition,
        ExplainedFallback,
    ] {
        assert!(next(Fulfilled, 140).unwrap().is_some());
        assert!(next(scenario, 150).unwrap().is_some());
        assert!(next(Idle, 160).unwrap().is_none());
    }
    assert!(next(Recovery, 170).unwrap().is_some());
    assert_eq!(next(Idle, 180).unwrap(), Some((2, 180)));
}

#[test]
fn blank_or_suspended_capture_clears_the_image_even_after_idle_recovers() {
    struct Suspended(u8);
    impl CaptureProvider for Suspended {
        type Frame = EncoderFrame;
        fn capture(&mut self, decision: &mut Decision) -> ProviderResult<Option<EncoderFrame>> {
            self.0 += 1;
            match self.0 {
                1 => Ok(decision.fulfill(Some(image()))),
                2 => {
                    *decision = Decision::with_explanation(
                        Warning::new(
                            "Capture paused",
                            "The screen is blank",
                            "Waiting for a new picture",
                        )
                        .for_operation("capture.frame", FailureAction::Degrade),
                    );
                    Ok(None)
                }
                _ => Ok(decision.fulfill(None)),
            }
        }
    }
    let mut source = CadencedCapture::new(Suspended(0), Duration::from_nanos(1), clock, retain);
    let mut decision = Decision::default();
    for tick in 1..=3 {
        NOW.set(tick);
        assert_eq!(source.capture(&mut decision).unwrap().is_some(), tick == 1);
        if tick == 2 {
            assert_eq!(
                decision.disposition(),
                Disposition::Changed(FailureAction::Degrade)
            );
        }
    }
}

#[test]
fn a_reopen_preserves_the_timeline_but_never_the_previous_picture() {
    let session = DesktopSession::start(Logger::stderr("test")).unwrap();
    let open =
        |scenario| CaptureLayer::start(move || Ok(capture(scenario)), session.input()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let get = |layer: &CaptureLayer<EncoderFrame>| {
        DesktopSession::first_frame(layer, deadline, || false, |_| true).unwrap()
    };
    let original = get(&open(Scenario::Fulfilled));
    let idle = open(Scenario::Idle);
    assert!(
        idle.request_frame()
            .unwrap()
            .wait_timeout(Duration::from_secs(1))
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        DesktopSession::first_frame(&idle, deadline, || true, |_| true),
        Err(LayerError::Interrupted)
    ));
    assert!(matches!(
        DesktopSession::first_frame(&idle, Instant::now(), || false, |_| true),
        Err(LayerError::TimedOut("capture"))
    ));
    drop(idle);
    let resumed = get(&open(Scenario::Recovery));
    assert!(resumed.sequence() > original.sequence());
    assert!(resumed.timestamp_ns() > original.timestamp_ns());
}

#[test]
fn ordinary_and_synchronized_handles_cannot_be_repeated_as_core_video() {
    for (format, sync) in [
        (
            NativeFormat::D3d11Texture(PixelFormat::Bgra8),
            NativeSync::WindowsKeyedMutex {
                acquire_key: 0,
                release_key: 1,
            },
        ),
        (
            NativeFormat::CvPixelBuffer(PixelFormat::Nv12),
            NativeSync::Ready,
        ),
    ] {
        let frame = EncoderFrame::Native(NativeFrame {
            width: 2,
            height: 2,
            format,
            color: None,
            sequence: 0,
            timestamp_ns: 1,
            subresource_index: 0,
            resource: NativeResource::new(NonZeroUsize::MIN, sync, ()),
        });
        assert!(frame.retain_cv_pixel_buffer().is_none());
    }
    assert!(image().retain_cv_pixel_buffer().is_none());
}

// An embedder's asynchronous encoder. Before drain, a subsequent capture
// poll is what signals that the initial packet is available. No second
// picture ever arrives from this source.
mod qualification {
    use super::*;
    use crate::{MemoryAuditRecorder, NetworkHost, StderrEmergencyLog, encoder::EncoderRegistry};
    use vibeshine_sdk::{
        encoder::{
            Codec, EncoderCandidate, EncoderConfig, EncoderProvider, EncoderResult, EncoderSession,
            FrameRate, SubmitResult,
        },
        lifecycle::ProviderContext,
    };

    #[derive(Default)]
    struct State {
        ready: AtomicBool,
        draining: AtomicBool,
    }

    struct Desktop(Arc<State>);

    impl CaptureProvider for Desktop {
        type Frame = EncoderFrame;
        fn capture(&mut self, decision: &mut Decision) -> ProviderResult<Option<EncoderFrame>> {
            self.0.ready.store(true, Ordering::SeqCst);
            Ok(decision.fulfill(None))
        }
    }

    impl EncoderProvider for Desktop {
        fn enumerate(&self) -> EncoderResult<Vec<EncoderCandidate>> {
            Ok(vec![EncoderCandidate {
                id: "buffered".into(),
                name: "Existing encoder".into(),
                hardware: false,
                codecs: vec![Codec::H264],
                inputs: vec![image().kind()],
            }])
        }

        fn probe(&self, _: &str, _: &EncoderConfig, _: &ProviderContext) -> EncoderResult<()> {
            Ok(())
        }

        fn open(
            &self,
            _: &str,
            _: &EncoderConfig,
            _: &ProviderContext,
        ) -> EncoderResult<Box<dyn EncoderSession>> {
            Ok(Box::new(Buffered(self.0.clone(), None)))
        }
    }

    struct Buffered(Arc<State>, Option<AccessUnit>);

    impl EncoderSession for Buffered {
        fn submit_reported(
            &mut self,
            frame: EncoderFrame,
            decision: &mut Decision,
        ) -> EncoderResult<SubmitResult> {
            assert!(self.1.is_none());
            self.1 = Some(AccessUnit {
                bytes: vec![42],
                sequence: frame.sequence(),
                timestamp_ns: frame.timestamp_ns(),
                keyframe: true,
                after_reference_invalidation: false,
                pyrowave: None,
            });
            Ok(decision.fulfill(SubmitResult::Accepted))
        }

        fn poll(&mut self) -> EncoderResult<Option<AccessUnit>> {
            Ok(if self.0.ready.swap(false, Ordering::SeqCst) {
                self.1.take()
            } else {
                None
            })
        }

        fn drain(&mut self) -> EncoderResult<DrainResult> {
            self.0.draining.store(true, Ordering::SeqCst);
            Ok(self
                .1
                .take()
                .map_or(DrainResult::Complete, DrainResult::Output))
        }
    }

    fn encoder(state: &Arc<State>) -> EncoderVideo {
        let host = NetworkHost::new(
            Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(32).unwrap())),
            Arc::new(StderrEmergencyLog),
        );
        let mut registry = EncoderRegistry::default();
        registry.add(
            "embedder",
            Arc::new(Desktop(state.clone())),
            Logger::stderr("session-test"),
        );
        let config = EncoderConfig::new(
            Codec::H264,
            2,
            2,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            2_000_000,
            image().kind(),
        );
        let mut request = host.manage_request(|_| panic!("unexpected refusal"));
        let encoder = registry
            .start_for_request(
                config,
                &mut request,
                crate::encoder::EncoderSelection::Auto,
                Logger::stderr("session-test"),
                |_| Default::default(),
            )
            .unwrap();
        encoder.bind_admission(request).unwrap();
        encoder
    }

    #[test]
    fn delayed_first_packet_is_polled_before_drain_and_encoding_continues() {
        let session = DesktopSession::start(Logger::stderr("static-desktop")).unwrap();
        let state = Arc::new(State::default());
        let encoder = encoder(&state);
        let owner = Desktop(state.clone());
        let source = CaptureLayer::start(move || Ok(owner), session.input()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        NOW.set(1000);
        let first = qualify(&source, &encoder, image(), deadline, || false).unwrap();
        assert_eq!(first.len(), 1);
        assert!(first[0].keyframe);
        assert_eq!(first[0].timestamp_ns, 1000);
        assert_eq!(first[0].bytes, [42]);
        assert!(!state.draining.load(Ordering::SeqCst));

        NOW.set(2000);
        let _ = submit(&encoder, image(), deadline)
            .unwrap()
            .wait_timeout(Duration::from_secs(1))
            .unwrap();
        drop(source);
        let mut last = vec![];
        drain(&encoder, deadline, |unit| last.push(unit.timestamp_ns)).unwrap();
        assert_eq!(last, [2000]);
        assert!(state.draining.load(Ordering::SeqCst));
    }

    #[test]
    fn controlled_stop_and_capture_failure_remain_distinct() {
        let session = DesktopSession::start(Logger::stderr("failure-fixture")).unwrap();
        let encoder = encoder(&Arc::new(State::default()));
        let source = CaptureLayer::start(|| Ok(Source(Scenario::Failed)), session.input()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        assert!(matches!(
            qualify(&source, &encoder, image(), deadline, || true),
            Err(QualificationError::Interrupted)
        ));
        assert!(matches!(
            qualify(&source, &encoder, image(), Instant::now(), || false),
            Err(QualificationError::TimedOut)
        ));
        let failure = qualify(&source, &encoder, image(), deadline, || false).unwrap_err();
        let QualificationError::Capture(LayerError::Provider("capture", cause)) = failure else {
            panic!("expected the original capture error")
        };
        assert_eq!(cause.to_string(), "original failure");
    }
}
