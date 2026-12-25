//! Exercise the public registry with an independent host's metadata and clocks.
use super::Extensions;
use std::{
    io,
    sync::mpsc,
    time::{Duration, Instant},
};
use vibeshine_sdk::{
    encoder::{BitDepth, Chroma, Codec},
    lifecycle::{ProviderContext, ProviderScope},
    logging::{Diagnostic, FailureAction, Logger, Warning},
    outcome::{
        Decision,
        contract::{self, Effect, Scenario},
    },
    session::{ApplicationPhase, Phase, SessionEvent, SessionHooks, StreamInfo, StreamPlan},
    stream::ProviderResult,
};

const WAIT: Duration = Duration::from_secs(2);

fn stream(generation: u64) -> StreamInfo {
    StreamInfo {
        session_id: 123,
        generation,
        resuming: generation > 1,
        app_id: 7,
        width: 1280,
        height: 720,
        fps: 60,
        bitrate_bps: 8_000_000,
        codec: Codec::H264,
        bit_depth: BitDepth::Eight,
        chroma: Chroma::Yuv420,
        hdr_requested: false,
        audio: true,
        audio_duration_ms: 5,
        controller: true,
        haptics_pcm: false,
    }
}

#[test]
fn optional_plans_follow_the_outcome_contract_even_with_a_broken_sink() {
    struct Script(mpsc::Receiver<Scenario>);

    impl SessionHooks for Script {
        fn prepare(
            &mut self,
            _: &StreamInfo,
            context: &ProviderContext,
            decision: &mut Decision,
        ) -> ProviderResult<StreamPlan> {
            let scenario = self.0.try_recv()?;
            let explain = |action, cause| {
                Decision::explained(
                    context.logger(),
                    Warning::new(
                        "Primary encoder unavailable",
                        cause,
                        "Using another encoder",
                    )
                    .for_operation("session.prepare", action)
                    .with_audit_id(97),
                )
            };
            *decision = match scenario {
                Scenario::Failed => {
                    *decision = explain(FailureAction::FailOperation, "Encoder offline");
                    return Err(io::Error::other("plan unavailable").into());
                }
                Scenario::Unanswered => Decision::default(),
                Scenario::ContradictoryDisposition => {
                    explain(FailureAction::FailOperation, "Encoder offline")
                }
                Scenario::UnexplainedFallback => explain(FailureAction::UseFallback, ""),
                Scenario::ExplainedFallback => {
                    explain(FailureAction::UseFallback, "Encoder offline")
                }
                _ => Decision::fulfilled(),
            };
            Ok(StreamPlan {
                prefer_encoder: match scenario {
                    Scenario::Idle => None,
                    Scenario::ExplainedFallback => Some("test/alternate".into()),
                    _ => Some("test/primary".into()),
                },
                ..Default::default()
            })
        }

        fn event(
            &mut self,
            event: &SessionEvent,
            context: &ProviderContext,
            decision: &mut Decision,
        ) -> ProviderResult<()> {
            // The same FIFO carries the listener and planner diagnostics.
            // A marker after drop avoids sleeps when checking asynchronous logs.
            if event.phase == Phase::Aborted {
                let _ = context.logger().info("generation finished");
            }
            decision.fulfill(Ok(()))
        }
    }

    let (logs, receive) = mpsc::channel();
    let logger = Logger::with_diagnostics(move |entry| {
        let _ = logs.send(entry.clone());
        Err(io::ErrorKind::BrokenPipe.into())
    });
    let (send, script) = mpsc::channel();
    let mut extensions = Extensions::default();
    assert!(extensions.add_session_hooks(Script(script), &logger));
    let mut generation = 0;
    contract::verify(|scenario| {
        send.send(scenario).unwrap();
        generation += 1;
        let (bindings, watch) = extensions.begin(stream(generation), Instant::now() + WAIT);
        drop(watch);
        let mut violation = false;
        let mut failed = false;
        loop {
            match receive.recv_timeout(WAIT).unwrap() {
                Diagnostic::Log(log) if log.message == "generation finished" => break,
                Diagnostic::Warning(w) if w.operation == "session.prepare" => {
                    if w.action == FailureAction::Degrade {
                        violation = true;
                    } else {
                        assert_eq!(w.audit_id, Some(97));
                    }
                }
                Diagnostic::Warning(w) if w.warning == "A session hook could not complete" => {
                    failed = true
                }
                _ => {}
            }
        }
        let effect = match bindings.prefer_encoder() {
            None if failed => Effect::Failed,
            None => Effect::Idle,
            Some("test/primary") => Effect::Delivered,
            Some("test/alternate") => Effect::Fallback,
            other => panic!("unexpected provider {other:?}"),
        };
        (effect, violation)
    });
}

#[test]
fn a_successful_resume_takes_over_the_single_final_notification() {
    struct Events(mpsc::Sender<SessionEvent>);

    impl SessionHooks for Events {
        fn event(
            &mut self,
            event: &SessionEvent,
            _: &ProviderContext,
            decision: &mut Decision,
        ) -> ProviderResult<()> {
            self.0.send(*event)?;
            decision.fulfill(Ok(()))
        }
    }
    let logger = Logger::new(|_| Ok(()));
    let mut registry = Extensions::default();
    let (send, receive) = mpsc::channel();
    assert!(registry.add_session_hooks(Events(send), &logger));
    let begin = |id| registry.begin(stream(id), Instant::now() + WAIT);
    let (bindings, mut original) = begin(1);
    assert_eq!(bindings.info(), Some(&stream(1)));
    let scope = ProviderScope::new(logger);
    let context = scope.context();
    let mut report = bindings.application(&context);
    report(ApplicationPhase::Running);
    report(ApplicationPhase::Running);
    original.activate();
    original.connected();
    original.pause();
    let (_, mut interrupted) = begin(2);
    interrupted.activate();
    drop(interrupted);
    let (_, mut resume) = begin(3);
    assert_eq!(resume.session_id(), original.session_id());
    resume.activate();
    resume.connected();
    original.reattach();
    drop(original);
    drop(resume);
    for (id, phase) in [
        (1, Phase::Preparing),
        (1, Phase::Application(ApplicationPhase::Running)),
        (1, Phase::Activated),
        (1, Phase::Connected),
        (1, Phase::Paused),
        (2, Phase::Preparing),
        (2, Phase::Activated),
        (2, Phase::Aborted),
        (3, Phase::Preparing),
        (3, Phase::Activated),
        (3, Phase::Connected),
        (3, Phase::Ended),
    ] {
        assert_eq!(
            receive.recv_timeout(WAIT).unwrap(),
            SessionEvent {
                stream: stream(id),
                phase
            }
        );
    }
}
