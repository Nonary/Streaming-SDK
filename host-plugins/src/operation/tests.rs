use super::*;
use crate::settings::tests::TempDb;
use std::{
    cell::Cell,
    io,
    sync::{Arc, Mutex, mpsc},
};
use vibeshine_sdk::{
    logging::Diagnostic,
    outcome::contract::{self, Effect, Scenario},
};

fn enable(manager: &Manager, id: &str) -> u64 {
    let revision = manager.entry(id).unwrap().snapshot.revision;
    manager
        .set_enabled(id, revision, true)
        .unwrap()
        .snapshot
        .revision
}

fn capture(manager: &Manager) -> Operation<[u8], usize> {
    let mut b = manager.operation::<[u8], usize>("capture", "Capture");
    for id in ["outer", "inner"] {
        b.decorate(id, id, [], move |_, _| {
            let digit = if id == "outer" { 1 } else { 2 };
            Ok(
                move |p: &mut [u8], next: Next<'_, [u8], usize>, _: &mut Decision| {
                    p[0] = p[0] * 10 + digit;
                    let len = next.call(p)?;
                    p[1] = p[1] * 10 + digit;
                    Ok(len)
                },
            )
        })
        .unwrap();
    }
    b.replace(
        "alternate",
        "Alternate",
        [Field::integer("value", "Value", 7, 1..=8)],
        |s, _| {
            let value = s.get::<u8>("value")?;
            Ok(move |p: &mut [u8], d: &mut Decision| {
                p[2] = value;
                d.fulfill(Ok(p.len()))
            })
        },
    )
    .unwrap();
    b.replace::<fn(&mut [u8], &mut Decision) -> ProviderResult<usize>>(
        "unused",
        "Unused",
        [],
        |_, _| panic!("unselected implementation opened"),
    )
    .unwrap();
    b.register().unwrap()
}

#[test]
fn owner_and_replacement_share_borrowed_buffers_and_frozen_decorators() {
    let db = TempDb::new();
    let m = Manager::new(db.open());
    let operation = capture(&m);
    let mut owner_calls = 0;
    let mut live = operation
        .bind(|p| {
            owner_calls += 1;
            p[2] = 4;
            Ok(p.len())
        })
        .unwrap();
    let (id, revision) = live.selected();
    assert_eq!(id, "capture");
    let a = enable(&m, "outer");
    let b = enable(&m, "inner");
    let mut wrapped = operation
        .bind(|p| {
            assert_eq!(p[0], 12);
            p[2] = 5;
            Ok(p.len())
        })
        .unwrap();
    assert_eq!(
        wrapped.decorators().collect::<Vec<_>>(),
        [("outer", a), ("inner", b)]
    );
    let next = operation
        .select(revision, "alternate")
        .unwrap()
        .snapshot
        .revision;
    assert_eq!(
        operation.select(revision, "capture"),
        Err(SettingsError::Conflict)
    );
    assert_eq!(
        operation.select(next, "unknown"),
        Err(SettingsError::InvalidValue)
    );
    let opened = Cell::new(false);
    let mut alternate = operation
        .open(|_| {
            opened.set(true);
            Ok(|_: &mut [u8], _: &mut Decision| panic!("wrong terminal"))
        })
        .unwrap();
    assert_eq!(alternate.selected(), ("alternate", next));
    let r = m.snapshot("alternate").unwrap().revision;
    m.save("alternate", r, [("value".into(), 8.into())].into())
        .unwrap();
    let mut p = [0; 3];
    assert_eq!(live.call(&mut p).unwrap().result, 3);
    assert_eq!(p, [0, 0, 4]);
    assert_eq!(wrapped.call(&mut p).unwrap().result, 3);
    assert_eq!(p, [12, 21, 5]);
    p.fill(0);
    assert_eq!(alternate.call(&mut p).unwrap().result, 3);
    assert_eq!(p, [12, 21, 7]);
    drop((live, wrapped, alternate, operation, m));
    assert_eq!(owner_calls, 1);
    assert!(!opened.get());

    let again = Manager::new(db.open());
    let operation = capture(&again);
    let mut restored = operation.bind(|_| panic!("unexpected owner call")).unwrap();
    p.fill(0);
    restored.call(&mut p).unwrap();
    assert_eq!(p, [12, 21, 8]);
    operation.select(next, "capture").unwrap();
    let mut original = operation
        .bind(|p| {
            p[2] = 6;
            Ok(p.len())
        })
        .unwrap();
    p.fill(0);
    original.call(&mut p).unwrap();
    assert_eq!(p, [12, 21, 6]);
}

#[test]
fn registration_is_atomic_and_removed_selections_require_an_operator_edit() {
    let db = TempDb::new();
    let manager = Manager::new(db.open());
    let operation = capture(&manager);
    let count = manager.catalog().unwrap().len();
    let mut other = manager.operation::<(), ()>("other", "Other");
    other
        .decorate("outer", "Already registered", [], |_, _| {
            Ok(|_: &mut (), n: Next<'_, (), ()>, _: &mut Decision| n.call(&mut ()))
        })
        .unwrap();
    assert!(matches!(
        other.register(),
        Err(SettingsError::AlreadyRegistered)
    ));
    assert_eq!(manager.catalog().unwrap().len(), count);
    assert_eq!(manager.entry("other"), Err(SettingsError::UnknownPlugin));
    operation
        .select(manager.snapshot("capture").unwrap().revision, "alternate")
        .unwrap();
    drop((operation, manager));
    let manager = Manager::new(db.open());
    let op = manager
        .operation::<(), ()>("capture", "Capture")
        .register()
        .unwrap();
    assert!(
        op.bind(|_| panic!("removed selection must not call owner"))
            .is_err()
    );
    let entry = manager.entry("capture").unwrap();
    assert_eq!(entry.invalid_fields, ["provider"]);
    op.select(entry.snapshot.revision, "capture").unwrap();
    op.bind(|_| Ok(())).unwrap().call(&mut ()).unwrap();
}

fn explained(logger: &Logger, action: FailureAction, reason: &str) -> Decision {
    Decision::explained(
        logger,
        Warning::new("No frame", reason, "The app decides when to try again")
            .for_operation("source.read", action)
            .with_audit_id(42),
    )
}

#[test]
fn explained_outcomes_survive_forwarding_and_dropped_logs() {
    let db = TempDb::new();
    let m = Manager::new(db.open());
    let mut b = m.operation::<Scenario, Option<u8>>("video", "Video");
    b.delivered_when(Option::is_some);
    b.decorate("observer", "Observer", [], |_, _| {
        Ok(
            |request: &mut Scenario, next: Next<'_, Scenario, Option<u8>>, _: &mut Decision| {
                next.call(request)
            },
        )
    })
    .unwrap();
    b.replace("source", "Source", [], |_, ctx| {
        let logger = ctx.logger().clone();
        Ok(move |scenario: &mut Scenario, d: &mut Decision| {
            use Scenario::*;
            match scenario {
                Fulfilled | Recovery => d.fulfill(Ok(Some(1))),
                Idle => d.fulfill(Ok(None)),
                Unanswered => Ok(Some(1)),
                Failed => {
                    *d = explained(&logger, FailureAction::FailOperation, "Device offline");
                    Err("local provider details".into())
                }
                ContradictoryDisposition => {
                    *d = explained(&logger, FailureAction::FailOperation, "Device offline");
                    Ok(Some(1))
                }
                UnexplainedFallback | ExplainedFallback => {
                    let reason = if *scenario == ExplainedFallback {
                        "CPU fallback"
                    } else {
                        ""
                    };
                    *d = explained(&logger, FailureAction::UseFallback, reason);
                    Ok(Some(2))
                }
            }
        })
    })
    .unwrap();
    let op = b.register().unwrap();
    op.select(m.snapshot("video").unwrap().revision, "source")
        .unwrap();
    enable(&m, "observer");
    contract::verify(|mut scenario| {
        let (send, receive) = mpsc::channel();
        let mut stream = op
            .open_logged(
                &(),
                |_| Ok(|_: &mut Scenario, _: &mut Decision| unreachable!()),
                |_| {
                    let send = send.clone();
                    Logger::with_diagnostics(move |event| {
                        send.send(event.clone()).unwrap();
                        Err(io::ErrorKind::BrokenPipe.into())
                    })
                },
            )
            .unwrap();
        let result = stream.call(&mut scenario);
        let violation=receive.try_iter().any(|e| matches!(e,Diagnostic::Warning(w) if w.operation=="operation.call" && w.warning.contains("violated")));
        let effect = match result {
            Ok(reply) => {
                reply.decision.check_result(true).unwrap();
                match reply.result {
                    None => Effect::Idle,
                    Some(1) => Effect::Delivered,
                    Some(2) => {
                        assert_eq!(reply.decision.explanation().unwrap().audit_id, Some(42));
                        Effect::Fallback
                    }
                    _ => unreachable!(),
                }
            }
            Err(failure) => {
                failure.decision.check_result(false).unwrap();
                assert_eq!(failure.id, "source");
                assert_eq!(failure.violation.is_some(), violation);
                assert_eq!(stream.is_closed(), violation);
                if scenario == Scenario::Failed {
                    assert_eq!(failure.decision.explanation().unwrap().audit_id, Some(42));
                    assert_eq!(
                        std::error::Error::source(&failure).unwrap().to_string(),
                        "local provider details"
                    );
                    assert!(!failure.to_string().contains("local provider details"));
                    assert_eq!(stream.decorators().len(), 1);
                    assert_eq!(
                        stream.call(&mut Scenario::Recovery).unwrap().result,
                        Some(1)
                    );
                }
                Effect::Failed
            }
        };
        (effect, violation)
    });
}

#[test]
fn a_wrapper_may_replace_or_recover_but_cannot_hide_the_result() {
    let db = TempDb::new();
    let m = Manager::new(db.open());
    let mut b = m.operation::<u8, Option<u8>>("frame", "Frame");
    b.delivered_when(Option::is_some);
    b.decorate("router", "Router", [], |_, ctx| {
        let logger = ctx.logger().clone();
        Ok(
            move |which: &mut u8, next: Next<'_, u8, Option<u8>>, d: &mut Decision| match *which {
                0 => d.fulfill(Ok(Some(9))),
                1 => {
                    assert!(next.call(which).is_err());
                    *d = explained(&logger, FailureAction::UseFallback, "Used cached output");
                    Ok(Some(8))
                }
                2 => {
                    assert_eq!(next.call(which)?, None);
                    Ok(Some(7))
                }
                _ => next.call(which),
            },
        )
    })
    .unwrap();
    let op = b.register().unwrap();
    enable(&m, "router");
    let calls = Cell::new(0);
    let mut stream = op
        .bind(|which| {
            calls.set(calls.get() + 1);
            match *which {
                1 => Err("offline".into()),
                2 => Ok(None),
                _ => Ok(Some(6)),
            }
        })
        .unwrap();
    assert_eq!(stream.call(&mut 0).unwrap().result, Some(9));
    assert_eq!(calls.get(), 0);
    let recovered = stream.call(&mut 1).unwrap();
    assert_eq!(recovered.result, Some(8));
    assert_eq!(recovered.decision.explanation().unwrap().audit_id, Some(42));
    let failure = stream.call(&mut 2).unwrap_err();
    assert_eq!(failure.id, "router");
    assert!(failure.violation.is_some());
    assert_eq!(calls.get(), 2);
    assert_eq!(stream.decorators().len(), 0);
    assert_eq!(stream.call(&mut 0).unwrap().result, Some(6));
    assert_eq!(calls.get(), 3);
}

#[test]
fn a_failed_wrapper_retires_without_replaying_the_owners_side_effects() {
    let db = TempDb::new();
    let m = Manager::new(db.open());
    let mut b = m.operation::<u32, ()>("send", "Send");
    let log = Arc::new(Mutex::new(Vec::new()));
    for id in ["before", "failed", "during", "after"] {
        let log = log.clone();
        b.decorate(id, id, [], move |_, ctx| {
            let log = log.clone();
            ctx.defer_cleanup(move || {
                log.lock().unwrap().push(id);
                Ok(())
            });
            if id == "failed" {
                return Err("factory unavailable".into());
            }
            Ok(
                move |value: &mut u32, next: Next<'_, u32, ()>, _: &mut Decision| {
                    next.call(value)?;
                    assert_ne!(id, "during", "failure after forwarding");
                    Ok(())
                },
            )
        })
        .unwrap();
    }
    let op = b.register().unwrap();
    for id in ["before", "failed", "during", "after"] {
        enable(&m, id);
    }
    let mut active = op
        .open(|ctx| {
            let log = log.clone();
            ctx.defer_cleanup(move || {
                log.lock().unwrap().push("owner");
                Ok(())
            });
            Ok(|n: &mut u32, d: &mut Decision| {
                *n += 1;
                d.fulfill(Ok(()))
            })
        })
        .unwrap();
    assert_eq!(active.skipped().len(), 1);
    assert_eq!(active.skipped()[0].id, "failed");
    let mut n = 0;
    let problem = active.call(&mut n).unwrap_err();
    assert_eq!(n, 1);
    assert_eq!(problem.id, "during");
    assert_eq!(active.decorators().len(), 2);
    assert_eq!(*log.lock().unwrap(), ["failed", "during"]);
    active.call(&mut n).unwrap();
    assert_eq!(n, 2);
    active.close();
    active.close();
    assert!(active.call(&mut n).is_err());
    assert_eq!(n, 2);
    drop(active);
    assert_eq!(
        *log.lock().unwrap(),
        ["failed", "during", "before", "after", "owner"]
    );
}

#[test]
fn a_broken_terminal_never_implicitly_launches_the_owner() {
    let db = TempDb::new();
    let m = Manager::new(db.open());
    let mut b = m.operation::<(), ()>("input", "Input");
    let (tx, rx) = mpsc::channel();
    for id in ["bad-init", "bad-call"] {
        let tx = tx.clone();
        b.replace(id, id, [], move |_, ctx| {
            let tx = tx.clone();
            ctx.defer_cleanup(move || {
                tx.send(id).unwrap();
                Ok(())
            });
            if id == "bad-init" {
                return Err("device unavailable".into());
            }
            Ok(
                |_: &mut (), _: &mut Decision| -> ProviderResult<()> {
                    panic!("provider panicked")
                },
            )
        })
        .unwrap();
    }
    let op = b.register().unwrap();
    let calls = Cell::new(0);
    let owner = |_: &ProviderContext| {
        calls.set(calls.get() + 1);
        Ok(|_: &mut (), d: &mut Decision| d.fulfill(Ok(())))
    };
    op.select(m.snapshot("input").unwrap().revision, "bad-init")
        .unwrap();
    let err = op.open(owner).err().unwrap();
    assert_eq!(err.id, "bad-init");
    assert_eq!(rx.try_recv().unwrap(), "bad-init");
    op.select(m.snapshot("input").unwrap().revision, "bad-call")
        .unwrap();
    let mut live = op.open(owner).unwrap();
    assert_eq!(live.call(&mut ()).unwrap_err().id, "bad-call");
    assert_eq!(rx.try_recv().unwrap(), "bad-call");
    assert!(live.is_closed());
    assert!(live.call(&mut ()).is_err());
    assert_eq!(calls.get(), 0);
    drop(live);
    assert!(rx.try_recv().is_err());
}

#[test]
fn initialization_cannot_change_its_own_frozen_decorators() {
    let db = TempDb::new();
    let manager = Manager::new(db.open());
    let op = capture(&manager);
    enable(&manager, "inner");
    let mut active = op
        .open(|_| {
            manager.set_enabled("inner", manager.snapshot("inner")?.revision, false)?;
            enable(&manager, "outer");
            Ok(|p: &mut [u8], d: &mut Decision| d.fulfill(Ok(p.len())))
        })
        .unwrap();
    let mut newer = op.bind(|p| Ok(p.len())).unwrap();
    let mut frame = [0; 2];
    active.call(&mut frame).unwrap();
    assert_eq!(frame, [2, 2]);
    frame.fill(0);
    newer.call(&mut frame).unwrap();
    assert_eq!(frame, [1, 1]);
}
