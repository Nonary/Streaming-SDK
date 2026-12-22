//! The signed and trusted paths dispatch the same typed operations.
use super::*;
use crate::{
    interfaces::{InterfaceError, worker::Router},
    logging::{FailureAction, Warning},
};
use std::sync::Arc;
mod objects;

pub fn router(provider: impl Protocol) -> Result<Router<'static>, InterfaceError> {
    let provider: Arc<dyn Protocol> = Arc::new(provider);
    let mut router = Router::new(INTERFACE, MAJOR, 0);
    register(&mut router, &provider, DESCRIBE)?;
    register(&mut router, &provider, VALIDATE)?;
    register(&mut router, &provider, INTERPRET)?;
    register(&mut router, &provider, EVENT)?;
    objects::register(&mut router, provider.clone())?;
    register(&mut router, &provider, DISCOVERY)?;
    register(&mut router, &provider, PAGE)?;
    register(&mut router, &provider, MENU)?;
    register(&mut router, &provider, PLAN)?;
    register(&mut router, &provider, STREAM)?;
    register(&mut router, &provider, ARTWORK)?;
    Ok(router)
}

fn register<I: serde::de::DeserializeOwned + 'static, O: Serialize + 'static>(
    router: &mut Router<'static>,
    provider: &Arc<dyn Protocol>,
    operation: Operation<I, O>,
) -> Result<(), InterfaceError> {
    let provider = provider.clone();
    router.add_with_context(operation.method, move |caller, input, context, decision| {
        authorize(
            caller,
            operation.method.operation,
            context.logger(),
            decision,
        )?;
        Ok((operation.apply)(
            provider.as_ref(),
            &input,
            context.logger(),
            decision,
        ))
    })
}

fn authorize(
    caller: &str,
    operation: &str,
    logger: &Logger,
    decision: &mut Decision,
) -> Result<(), InterfaceError> {
    if caller == CALLER {
        return Ok(());
    }
    *decision = Decision::explained(
        logger,
        Warning::new(
            "Client callback refused",
            "The caller is not the host's paired protocol adapter",
            "This caller receives no client response",
        )
        .for_operation(operation, FailureAction::FailOperation),
    );
    Err(InterfaceError::Denied)
}

/// Publish only the selected request hooks on a worker's own v1 interface.
/// Configure each participant with the same versioned operation as the hook.
/// A listener needs neither a protocol role nor access to client data.
pub fn listener(
    interface: &'static str,
    stages: &[hooks::Stage],
    listener: impl hooks::Listener,
) -> Result<Router<'static>, InterfaceError> {
    if stages.is_empty() {
        return Err(InterfaceError::InvalidContract);
    }
    let mut router = Router::new(interface, 1, 0);
    let listener = Arc::new(listener);
    for &stage in stages {
        let listener = listener.clone();
        let point = stage.hook();
        let name = point.name();
        router.add_with_context(
            point.method(interface, 1, 0, name),
            move |caller, event, ctx, d| {
                authorize(caller, name, ctx.logger(), d)?;
                if event.stage != stage {
                    *d = Decision::explained(
                        ctx.logger(),
                        Warning::new(
                            "Client hook ignored",
                            "The event does not match the configured callback",
                            "This listener supplies no checks for this request",
                        )
                        .for_operation(name, FailureAction::FailOperation),
                    );
                    return Err(InterfaceError::InvalidPayload);
                }
                Ok(listener.event(&event, ctx.logger(), d))
            },
        )?;
    }
    Ok(router)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{interfaces::worker::Invocation, lifecycle::ProviderScope};
    use hooks::{Advice, Event, Listener, Requirement, Stage};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Count(Arc<AtomicUsize>);
    impl Listener for Count {
        fn event(&self, _: &Event, _: &Logger, d: &mut Decision) -> Advice {
            self.0.fetch_add(1, Ordering::Relaxed);
            d.fulfill(Advice {
                require: vec![Requirement::Encrypted],
            })
        }
    }

    #[test]
    fn standalone_callbacks_check_caller_and_stage_before_invocation() {
        let count = Arc::new(AtomicUsize::new(0));
        let mut router = listener("example.listener", Stage::ALL, Count(count.clone())).unwrap();
        assert_eq!(router.descriptor().operations.len(), Stage::ALL.len());
        let scope = ProviderScope::new(Logger::new(|_| Err(std::io::Error::other("log offline"))));
        let mut invoke = |caller: &str, stage: Stage| {
            let event = Event {
                request_id: 73,
                stage,
                operation: operations::DISCOVER.into(),
                encrypted: false,
                device: None,
                connected: false,
                app_id: None,
                outcome: None,
            };
            router
                .dispatch_reported(
                    Invocation {
                        caller: caller.into(),
                        operation: hooks::BEFORE_AUTH.name().into(),
                        payload: serde_json::to_string(&event).unwrap(),
                    },
                    &scope.context(),
                )
                .unwrap()
        };
        for reply in [
            invoke("builtin:other", Stage::BeforeAuth),
            invoke(CALLER, Stage::BeforeLaunch),
        ] {
            assert!(reply.result.is_err());
            reply.decision.check_result(false).unwrap();
        }
        assert_eq!(count.load(Ordering::Relaxed), 0);
        let response = invoke(CALLER, Stage::BeforeAuth);
        response.decision.check_result(true).unwrap();
        let reply: Advice = serde_json::from_str(&response.result.unwrap()).unwrap();
        assert_eq!(reply.require, [Requirement::Encrypted]);
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert!(listener("example.listener", &[], Count(count.clone())).is_err());
        assert!(
            listener(
                "example.listener",
                &[Stage::BeforeAuth, Stage::BeforeAuth],
                Count(count)
            )
            .is_err()
        );
    }

    struct Unanswered(bool);
    impl Protocol for Unanswered {
        fn manifest(&self) -> Manifest {
            Manifest::default()
        }
        fn validate(&self, _: &Values, _: &Logger, d: &mut Decision) -> bool {
            if self.0 { d.fulfill(true) } else { true }
        }
    }

    #[test]
    fn the_protocol_router_refuses_unknown_callers_and_requires_real_outcomes() {
        let scope = ProviderScope::new(Logger::new(|_| Ok(())));
        let mut router = router(Unanswered(false)).unwrap();
        let mut invoke = |caller: &str, operation: &str, input: &str| {
            router.dispatch_reported(
                Invocation {
                    caller: caller.into(),
                    operation: operation.into(),
                    payload: input.into(),
                },
                &scope.context(),
            )
        };
        let failed = invoke("builtin:other", "describe", "null").unwrap();
        failed.decision.check_result(false).unwrap();
        assert!(failed.result.is_err());
        assert!(invoke(CALLER, "validate", "{}").is_err());
        assert!(invoke(CALLER, "validate", "null").unwrap().result.is_err());
        let recovered = invoke(CALLER, "describe", "null").unwrap();
        recovered.decision.check_result(true).unwrap();
        assert!(serde_json::from_str::<Manifest>(&recovered.result.unwrap()).is_ok());
    }
}
