use super::*;
use std::sync::{Arc, Mutex};
use vibeshine_sdk::stream::ProviderResult;

#[test]
fn observer_stack_lifecycle_preserves_capture_result_and_retires_failed_notifications() {
    use vibeshine::stream_layers::{CaptureLayer, VideoLayer};
    use vibeshine_sdk::{
        lifecycle::{
            CleanupResult,
            contract::{self, Fixture},
        },
        stream::{CaptureProvider, VideoProvider},
    };
    struct Capture(Fixture);
    impl CaptureProvider for Capture {
        type Frame = super::Frame;
        fn capture(
            &mut self,
            decision: &mut vibeshine_sdk::outcome::Decision,
        ) -> ProviderResult<Option<Frame>> {
            self.0.operate()?;
            *decision = vibeshine_sdk::outcome::Decision::fulfilled();
            Ok(None)
        }
        fn cleanup(&mut self) -> CleanupResult {
            self.0.cleanup()
        }
    }
    struct Sink;
    impl VideoProvider<Frame> for Sink {
        type Output = ();
        fn encode(
            &mut self,
            _: Frame,
            decision: &mut vibeshine_sdk::outcome::Decision,
        ) -> ProviderResult<Option<()>> {
            *decision = vibeshine_sdk::outcome::Decision::fulfilled();
            Ok(Some(()))
        }
    }
    let video = VideoLayer::start(|| Ok(Sink)).unwrap();
    contract::verify(Duration::from_millis(500), |fixture| {
        let events = Arc::new(Mutex::new(Vec::new()));
        let observed = events.clone();
        let layer = CaptureLayer::start_with_context(
            fixture.logger(),
            move |ctx| {
                fixture.prepare_with_cleanup_hook(&ctx)?;
                fixture.start()?;
                let mut hooks = CaptureHooks::default();
                let plugins = CaptureObservers {
                    hooks: (0..3)
                        .map(|id| {
                            let events = observed.clone();
                            Some(Hook {
                                module: format!("observer-{id}"),
                                observe: Box::new(move |event, _| {
                                    events.lock().unwrap().push((id, event.event));
                                    // One observer fails locally. Native capture and the
                                    // independent observers still complete both phases.
                                    if id == 1 {
                                        Err(io::ErrorKind::BrokenPipe.into())
                                    } else {
                                        Ok(())
                                    }
                                }),
                            })
                        })
                        .collect(),
                };
                plugins.append(
                    &mut hooks,
                    Source {
                        card: None,
                        connector: 1,
                    },
                    |frame| *frame,
                );
                Ok(hooks.wrap(Capture(fixture)))
            },
            &video,
        )
        .map_err(|error| error.to_string())?;
        let result = layer.request_frame().and_then(|pending| pending.wait());
        let after = if result.is_ok() {
            Outcome::NoFrame
        } else {
            Outcome::Failed
        };
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                (0, Event::Before),
                (1, Event::Before),
                (2, Event::Before),
                (2, Event::After(after)),
                (0, Event::After(after)),
            ]
        );
        result.map(|_| ()).map_err(|error| error.to_string())
    });
}

const SOURCE: Source = Source {
    card: Some(2),
    connector: 5,
};

#[test]
fn direct_dispatch_preserves_host_ids_and_retires_only_the_failed_observer() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut observers = CaptureObservers {
        hooks: (0..2)
            .map(|id| {
                let events = events.clone();
                Some(Hook {
                    module: format!("observer-{id}"),
                    observe: Box::new(move |observation, _| {
                        events.lock().unwrap().push((id, *observation));
                        if id == 1 && matches!(observation.event, Event::After(_)) {
                            Err(io::ErrorKind::BrokenPipe.into())
                        } else {
                            Ok(())
                        }
                    }),
                })
            })
            .collect(),
    };
    let before = Observation {
        attempt: 246,
        source: SOURCE,
        event: Event::Before,
    };
    let after = Observation {
        event: Event::After(Outcome::NoFrame),
        ..before
    };
    observers.observe(&before);
    observers.observe(&after);
    assert_eq!(observers.len(), 1);
    let resumed = Observation {
        attempt: 510,
        ..before
    };
    let failed = Observation {
        event: Event::After(Outcome::Failed),
        ..resumed
    };
    observers.observe(&resumed);
    observers.observe(&failed);
    assert_eq!(
        *events.lock().unwrap(),
        [
            (0, before),
            (1, before),
            (1, after),
            (0, after),
            (0, resumed),
            (0, failed),
        ]
    );
}

#[test]
fn observers_preserve_host_frames_and_outcomes_even_when_logging_fails() {
    use std::{
        cell::Cell,
        sync::atomic::{AtomicBool, Ordering},
    };
    use vibeshine_sdk::{
        logging::Diagnostic,
        outcome::{
            Decision,
            contract::{self, Effect, InvalidEffects, Scenario},
        },
        stream::CaptureProvider,
    };

    struct Script<'a>(&'a Cell<Scenario>);
    impl CaptureProvider for Script<'_> {
        type Frame = u64;
        fn capture(&mut self, decision: &mut Decision) -> ProviderResult<Option<u64>> {
            use Scenario::*;
            *decision = match self.0.get() {
                Fulfilled | Idle | Recovery => Decision::fulfilled(),
                ExplainedFallback => Decision::with_explanation(
                    Warning::new(
                        "Alternate capture",
                        "Primary unavailable",
                        "Using the backup source.",
                    )
                    .for_operation("capture.frame", FailureAction::UseFallback),
                ),
                Failed | ContradictoryDisposition => Decision::with_explanation(
                    Warning::new(
                        "Capture failed",
                        "Source unavailable",
                        "No frame was acquired.",
                    )
                    .for_operation("capture.frame", FailureAction::FailOperation),
                ),
                Unanswered => Decision::default(),
                UnexplainedFallback => Decision::with_explanation(
                    Warning::new("Alternate capture", "", "")
                        .for_operation("capture.frame", FailureAction::UseFallback),
                ),
            };
            match self.0.get() {
                Idle => Ok(None),
                Failed => Err(io::Error::other("original capture failure").into()),
                ExplainedFallback => Ok(Some(43)),
                _ => Ok(Some(42)),
            }
        }
    }
    let events = Arc::new(Mutex::new(Vec::new()));
    let received = events.clone();
    let observers = CaptureObservers {
        hooks: vec![Some(Hook {
            module: "observer".into(),
            observe: Box::new(move |event, _| {
                received.lock().unwrap().push(*event);
                Ok(())
            }),
        })],
    };
    let describe = |sequence: &u64| Frame {
        sequence: *sequence,
        width: 640,
        height: 480,
        fourcc: u32::from_le_bytes(*b"XR24"),
        modifier: 0,
        timestamp_ns: 1000,
        color: Color::Srgb,
    };
    let mut hooks = CaptureHooks::default();
    observers.append(&mut hooks, SOURCE, describe);
    let script = Cell::new(Scenario::Fulfilled);
    let mut capture = hooks.wrap(Script(&script));
    let violation = Arc::new(AtomicBool::new(false));
    let seen = violation.clone();
    let logger = Logger::with_diagnostics(move |diagnostic| {
        if matches!(diagnostic, Diagnostic::Warning(w) if w.operation == "capture.frame") {
            seen.store(true, Ordering::SeqCst);
        }
        Err(io::Error::other("sink unavailable"))
    });
    let mut attempt = 0;
    contract::verify_with_invalid_effects(
        InvalidEffects {
            unanswered: Effect::Delivered,
            unexplained_fallback: Effect::Delivered,
            contradictory_disposition: Effect::Delivered,
        },
        |scenario| {
            attempt += 1;
            script.set(scenario);
            let (effect, outcome) =
                match vibeshine::stream_layers::capture_frame(&logger, &mut capture) {
                    Ok(None) => (Effect::Idle, Outcome::NoFrame),
                    Ok(Some(frame)) => {
                        let effect = match frame {
                            42 => Effect::Delivered,
                            43 => Effect::Fallback,
                            _ => panic!("unexpected frame {frame}"),
                        };
                        (effect, Outcome::Frame(describe(&frame)))
                    }
                    Err(error) => {
                        assert_eq!(error.to_string(), "original capture failure");
                        (Effect::Failed, Outcome::Failed)
                    }
                };
            let mut received = events.lock().unwrap();
            assert_eq!(
                *received,
                [
                    Observation {
                        attempt,
                        source: SOURCE,
                        event: Event::Before
                    },
                    Observation {
                        attempt,
                        source: SOURCE,
                        event: Event::After(outcome)
                    },
                ]
            );
            received.clear();
            (effect, violation.swap(false, Ordering::SeqCst))
        },
    );
}
