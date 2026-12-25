use super::*;
use crate::interfaces::{HookConfig, Participant, WorkerAccount};
use std::{
    io,
    sync::mpsc,
    time::{Duration, Instant},
};
use vibeshine_sdk::{
    interfaces::{
        Method,
        extensions::Hook,
        worker::{Invocation, Router},
    },
    lifecycle::contract,
    logging::{FailureAction, Logger, Warning},
    outcome::{
        Decision,
        contract::{Effect, Scenario},
    },
};

const APPLY: Method<u32, u32> = Method::new("test.math", 1, 1, "apply");

fn registry() -> SessionInterfaces {
    SessionInterfaces::new(Some(WorkerAccount {
        uid: 65534,
        gid: 65534,
    }))
    .unwrap()
}

#[test]
fn builtin_lifecycle_and_deadline_bound_cleanup() {
    contract::verify(Duration::from_millis(500), |fixture| {
        let layer = InterfaceLayer::start_with_context(&fixture.logger(), move |ctx| {
            fixture.prepare(ctx)?;
            fixture.start()?;
            let mut service = Router::new(APPLY.interface, 1, 1);
            service.add_with_context(APPLY, move |_, n, ctx, decision| {
                if let Err(error) = fixture.operate() {
                    *decision = Decision::explained(
                        ctx.logger(),
                        Warning::new(
                            "Could not add",
                            &error.to_string(),
                            "The caller receives a local error.",
                        )
                        .for_operation("apply", FailureAction::FailOperation),
                    );
                    return Err(InterfaceError::ProviderFailed);
                }
                Ok(decision.fulfill(n + 1))
            })?;
            Ok(service)
        })
        .map_err(|error| error.to_string())?;
        let reply = layer
            .invoke(
                Invocation {
                    caller: "builtin:fixture".into(),
                    operation: APPLY.operation.into(),
                    payload: "2".into(),
                },
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap();
        match reply.result {
            Ok(value) => {
                assert_eq!(value, "3");
                Ok(())
            }
            Err(_) => Err(reply.decision.explanation().unwrap().reason.clone()),
        }
    });
}

#[test]
fn builtin_op_checks_decisions_and_recovers_on_the_same_thread() {
    let mut session = registry();
    const RUN: Method<String, Option<String>> = Method::new("test.scenario", 2, 1, "run");
    let grants = [Grant::method(RUN)];
    session
        .register_builtin("fixture", RUN.interface, 2, &[], |_, _| {
            let mut router = Router::new(RUN.interface, 2, 1);
            let logger = Logger::new(|_| Err(io::ErrorKind::BrokenPipe.into()));
            let thread = std::thread::current().id();
            router.add(RUN, move |caller, scenario, decision| {
                assert_eq!(thread, std::thread::current().id());
                assert_eq!(caller, "builtin:test");
                let explain = |action, cause| {
                    Decision::explained(
                        &logger,
                        Warning::new(
                            "Device unavailable",
                            cause,
                            "The primary route did not deliver.",
                        )
                        .for_operation("run", action)
                        .with_audit_id(97),
                    )
                };
                match scenario.as_str() {
                    "Unanswered" => return Ok(Some(scenario)),
                    "UnexplainedFallback" => *decision = explain(FailureAction::UseFallback, ""),
                    "ContradictoryDisposition" => {
                        return decision.fulfill(Err(InterfaceError::Busy));
                    }
                    "Idle" => return Ok(decision.fulfill(None)),
                    "ExplainedFallback" => {
                        *decision = explain(FailureAction::UseFallback, "Disconnected")
                    }
                    "Failed" => {
                        *decision = explain(FailureAction::FailOperation, "Disconnected");
                        return Err(InterfaceError::Busy);
                    }
                    _ => *decision = Decision::fulfilled(),
                }
                Ok(Some(scenario))
            })?;
            Ok(router)
        })
        .unwrap();
    let caller = session.builtin("test", &grants).unwrap();
    vibeshine_sdk::outcome::contract::verify(|scenario| {
        let name = format!("{scenario:?}");
        let reply = RUN.call_reported(&caller, &name);
        let reply = match reply {
            Err(InterfaceError::ProviderFailed) => return (Effect::Failed, true),
            other => other.unwrap(),
        };
        if matches!(scenario, Scenario::Failed | Scenario::ExplainedFallback) {
            assert_eq!(reply.decision.explanation().unwrap().audit_id, Some(97));
        } else {
            assert_eq!(reply.decision, Decision::fulfilled());
        }
        let effect = match reply.result {
            Ok(None) => Effect::Idle,
            Ok(Some(value)) if value == "ExplainedFallback" => Effect::Fallback,
            Ok(Some(value)) if value == name => Effect::Delivered,
            Err(InterfaceError::ProviderFailed) => Effect::Failed,
            other => panic!("unexpected reply: {other:?}"),
        };
        (effect, false)
    });
}

#[test]
fn shared_hook_deadline_does_not_queue_calls_behind_a_late_reply_or_retire_other_providers() {
    const ORDERED: Hook<u32, u32> = Hook::new("test.pipeline");
    const END: Method<u32, u32> = ORDERED.method("test.end", 1, 0, "check");
    let mut session = registry();
    let (release, gate) = mpsc::channel();
    let (entered, calls) = mpsc::channel();
    let (tail, seen) = mpsc::channel();
    session
        .register_builtin("first", APPLY.interface, 1, &[], move |_, _| {
            let mut router = Router::new(APPLY.interface, 1, 1);
            router.add(APPLY, move |_, n, decision| {
                entered.send(n).unwrap();
                if n == 4 {
                    gate.recv_timeout(Duration::from_secs(3)).unwrap();
                }
                Ok(decision.fulfill(n + 1))
            })?;
            Ok(router)
        })
        .unwrap();
    session
        .register_builtin("second", END.interface, 1, &[], move |_, _| {
            let mut router = Router::new(END.interface, 1, 0);
            router.add(END, move |_, n, decision| {
                tail.send(n).unwrap();
                Ok(decision.fulfill(n * 2))
            })?;
            Ok(router)
        })
        .unwrap();
    session
        .register_hook(HookConfig {
            name: ORDERED.name().into(),
            timeout_ms: 100,
            participants: vec![Participant::method(APPLY), Participant::method(END)],
        })
        .unwrap();
    let grants = session.hook_grants(ORDERED.name()).unwrap();
    let caller = session.builtin("test", &grants).unwrap();
    let start = Instant::now();
    let replies = ORDERED.chain(&caller, &4).unwrap();
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(calls.try_recv().unwrap(), 4);
    assert_eq!(replies.len(), 2);
    assert!(
        replies
            .iter()
            .all(|r| r.reply == Err(InterfaceError::Unavailable))
    );
    assert!(seen.try_recv().is_err());
    assert_eq!(APPLY.call(&caller, &5), Err(InterfaceError::Busy));
    assert_eq!(END.call(&caller, &7), Ok(14));
    assert_eq!(seen.try_recv().unwrap(), 7);
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match APPLY.call(&caller, &9) {
            Err(InterfaceError::Busy) if Instant::now() < deadline => std::thread::yield_now(),
            result => {
                assert_eq!(result, Ok(10));
                break;
            }
        }
    }
    assert_eq!(calls.try_recv().unwrap(), 9);
    assert!(calls.try_recv().is_err());
}

#[test]
fn request_waits_are_provider_scoped_and_never_resubmit_or_block_nested_calls() {
    const OTHER: Method<u32, u32> = Method::new("test.other", 1, 0, "check");
    let mut session = registry();
    let (release, block) = mpsc::channel();
    let (entered, calls) = mpsc::channel();
    session
        .register_builtin("first", APPLY.interface, 1, &[], move |_, _| {
            let mut router = Router::new(APPLY.interface, 1, 1);
            router.add(APPLY, move |caller, n, decision| {
                assert_eq!(caller, "builtin:test");
                entered.send(n).unwrap();
                if n == 1 {
                    block.recv_timeout(Duration::from_secs(3)).unwrap();
                }
                Ok(decision.fulfill(n + 1))
            })?;
            Ok(router)
        })
        .unwrap();
    let grants = [Grant::method(APPLY), Grant::method(OTHER)];
    session
        .register_builtin("second", OTHER.interface, 1, &grants[..1], |_, outbound| {
            let mut router = Router::new(OTHER.interface, 1, 0);
            router.add(OTHER, move |_, n, decision| {
                // An outbound dependency never inherits the request wait.
                assert_eq!(APPLY.call(outbound.as_ref(), &n), Err(InterfaceError::Busy));
                Ok(decision.fulfill(n * 2))
            })?;
            Ok(router)
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    let caller = session.builtin_until("test", &grants, deadline).unwrap();
    std::thread::scope(|scope| {
        let in_flight = scope.spawn(|| APPLY.call(&caller, &1));
        assert_eq!(calls.recv_timeout(Duration::from_secs(1)).unwrap(), 1);
        let denied = session
            .builtin_until("test", &grants[1..], deadline)
            .unwrap();
        assert_eq!(APPLY.call(&denied, &2), Err(InterfaceError::Denied));
        let short = session
            .builtin_until("test", &grants, Instant::now() + Duration::from_millis(20))
            .unwrap();
        assert_eq!(APPLY.call(&short, &3), Err(InterfaceError::Busy));
        assert_eq!(OTHER.call(&caller, &4), Ok(8));
        assert!(calls.try_recv().is_err());
        release.send(()).unwrap();
        assert_eq!(in_flight.join().unwrap(), Ok(2));
        // A request whose allowance expired cannot enter a now free slot.
        assert_eq!(APPLY.call(&short, &5), Err(InterfaceError::Busy));
        assert_eq!(APPLY.call(&caller, &6), Ok(7));
        assert_eq!(calls.try_recv().unwrap(), 6);
        assert!(calls.try_recv().is_err());
    });
}

#[test]
fn builtin_registration_requires_matching_identity_version_and_a_complete_layer_stack() {
    let mut session = registry();
    let factory = || Router::new(APPLY.interface, 1, 1);
    let register = |router: &mut Router<'static>| {
        router.add(APPLY, |_, n, decision| Ok(decision.fulfill(n + 1)))
    };
    for (interface, major) in [(APPLY.interface, 2), ("different", 1)] {
        assert!(
            session
                .register_builtin("math", interface, major, &[], move |_, _| {
                    let mut router = factory();
                    register(&mut router)?;
                    Ok(router)
                })
                .is_err()
        );
    }
    for reserved in [
        "vibeshine.events",
        "vibeshine.session",
        "vibeshine.hooks",
        "vibeshine.catalog",
    ] {
        assert!(
            session
                .register_builtin("host", reserved, 1, &[], |_, _| unreachable!())
                .is_err()
        );
    }
    session
        .register_builtin("math", APPLY.interface, 1, &[], move |_, _| {
            let mut router = factory();
            register(&mut router)?;
            Ok(router)
        })
        .unwrap();
    assert!(
        session
            .register_builtin("another", APPLY.interface, 1, &[], |_, _| unreachable!())
            .is_err()
    );
    session
        .mark_layer_unavailable(APPLY.interface, 1, &[APPLY.operation.into()])
        .unwrap();
    let grants = [Grant::method(APPLY)];
    let caller = session.builtin("test", &grants).unwrap();
    assert_eq!(APPLY.available(&caller), Err(InterfaceError::Unavailable));
    assert_eq!(APPLY.call(&caller, &2), Err(InterfaceError::Unavailable));
}
