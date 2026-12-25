use super::*;
use crate::settings::tests::TempDb;
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
};
use vibeshine_sdk::{
    logging::Diagnostic,
    outcome::contract::{self, Effect, Scenario},
    settings::Values,
};

fn enable(manager: &Manager, id: &str) -> u64 {
    let old = manager.entry(id).unwrap().snapshot.revision;
    manager
        .set_enabled(id, old, true)
        .unwrap()
        .snapshot
        .revision
}

#[test]
fn snapshots_are_frozen_per_open_and_only_their_host_can_see_the_records() {
    fn linked(m: &Manager) -> Stage<[u8]> {
        let mut stage = m.stage();
        stage
            .register(
                "gain",
                "Gain",
                [Field::integer("step", "Step", 1, 1..=3)],
                |snapshot, _| {
                    let step = snapshot.get::<u8>("step")?;
                    Ok(move |pixels: &mut [u8], d: &mut Decision| {
                        for p in pixels {
                            *p = p.saturating_add(step);
                        }
                        d.fulfill(Ok(()))
                    })
                },
            )
            .unwrap();
        stage
    }
    let a = TempDb::new();
    let b = TempDb::new();
    let manager = Manager::new(a.open());
    let stage = linked(&manager);
    let mut off = stage.open();
    assert_eq!(off.active().len(), 0);
    let first = enable(&manager, "gain");
    let mut running = stage.open();
    assert_eq!(running.active().next(), Some(("gain", first)));
    let edit = |step: u8| Values::from([("step".into(), step.into())]);
    assert_eq!(
        manager.save("gain", first, edit(4)),
        Err(Error::InvalidValue)
    );
    manager.save("gain", first, edit(3)).unwrap();
    assert_eq!(
        manager.set_enabled("gain", first, false),
        Err(Error::Conflict)
    );
    let mut updated = linked(&Manager::new(a.open())).open();
    assert_eq!(linked(&Manager::new(b.open())).open().active().len(), 0);
    let mut pixels = [20, 254];
    off.process(&mut pixels).unwrap();
    assert_eq!(pixels, [20, 254]);
    running.process(&mut pixels).unwrap();
    assert_eq!(pixels, [21, 255]);
    updated.process(&mut pixels).unwrap();
    assert_eq!(pixels, [24, 255]);
}

#[test]
fn failed_factories_and_panics_release_only_their_own_resources() {
    let file = TempDb::new();
    let manager = Manager::new(file.open());
    let mut stage = manager.stage::<u8>();
    let freed = Arc::new(AtomicUsize::new(0));
    for id in ["factory", "processor", "ok"] {
        let freed = freed.clone();
        stage
            .register(id, id, [], move |_, context| {
                let freed = freed.clone();
                context.defer_cleanup(move || {
                    freed.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                });
                if id == "factory" {
                    return Err("start failed".into());
                }
                Ok(move |item: &mut u8, d: &mut Decision| {
                    *item += 1;
                    assert_ne!(id, "processor");
                    d.fulfill(Ok(()))
                })
            })
            .unwrap();
        enable(&manager, id);
    }
    let mut live = stage.open();
    assert_eq!(live.skipped().len(), 1);
    assert_eq!(live.skipped()[0].id, "factory");
    assert_eq!(freed.load(Ordering::SeqCst), 1);
    let failed = live.process(&mut 0).unwrap_err();
    assert_eq!(failed.id, "processor");
    assert_eq!(freed.load(Ordering::SeqCst), 2);
    let mut next = 0;
    live.process(&mut next).unwrap();
    assert_eq!(next, 1);
    drop(live);
    assert_eq!(freed.load(Ordering::SeqCst), 3);
}

#[test]
fn invalid_outcomes_retire_the_hook_even_if_logging_fails() {
    let file = TempDb::new();
    let manager = Manager::new(file.open());
    let mut stage = manager.stage::<(Scenario, u8)>();
    stage
        .register("tone", "Tone", [], |_, context| {
            let logger = context.logger().clone();
            Ok(
                move |(scenario, byte): &mut (Scenario, u8), decision: &mut Decision| {
                    let explain = |reason, action| {
                        Decision::explained(
                            &logger,
                            Warning::new(
                                "Filter unavailable",
                                reason,
                                "The application has a clean copy",
                            )
                            .for_operation("tone.filter", action)
                            .with_audit_id(8),
                        )
                    };
                    use Scenario::*;
                    *decision = match *scenario {
                        Failed => {
                            *decision = explain("Rejected this item", FailureAction::FailOperation);
                            return Err("private failure detail".into());
                        }
                        ContradictoryDisposition => {
                            explain("Unexpected format", FailureAction::FailOperation)
                        }
                        Unanswered => Decision::default(),
                        UnexplainedFallback => explain("", FailureAction::UseFallback),
                        ExplainedFallback => {
                            *byte = 2;
                            explain("Using CPU", FailureAction::UseFallback)
                        }
                        Idle => Decision::fulfilled(),
                        Fulfilled | Recovery => {
                            *byte = 1;
                            Decision::fulfilled()
                        }
                    };
                    Ok(())
                },
            )
        })
        .unwrap();
    enable(&manager, "tone");
    contract::verify(|scenario| {
        let (send, receive) = mpsc::channel();
        let mut live = stage.open_with(|_| {
            let send = send.clone();
            Logger::with_diagnostics(move |event| {
                send.send(event.clone()).unwrap();
                Err(io::ErrorKind::BrokenPipe.into())
            })
        });
        let mut item = (scenario, 0);
        let result = live.process(&mut item);
        let violation = receive.try_iter().any(|e| {
            matches!(e, Diagnostic::Warning(w) if w.operation == "stage.process" && w.warning.contains("violated"))
        });
        let effect = match result {
            Err(failure) => {
                assert_eq!(failure.violation.is_some(), violation);
                failure.decision.check_result(false).unwrap();
                if scenario == Scenario::Failed {
                    assert_eq!(failure.decision.explanation().unwrap().audit_id, Some(8));
                }
                assert_eq!(live.active().len(), 0);
                Effect::Failed
            }
            Ok(decision) => {
                decision.check_result(true).unwrap();
                match item.1 {
                    0 => Effect::Idle,
                    1 => Effect::Delivered,
                    2 => {
                        assert_eq!(decision.explanation().unwrap().audit_id, Some(8));
                        Effect::Fallback
                    }
                    _ => unreachable!(),
                }
            }
        };
        (effect, violation)
    });
}
