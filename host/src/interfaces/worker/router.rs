//! Typed dispatch for a versioned worker interface.
use super::{
    Decision, Descriptor, FailureAction, InterfaceError, Invocation, Logger, Warning, encode,
};
use crate::interfaces::Method;
use crate::lifecycle::ProviderContext;
use serde::{Serialize, de::DeserializeOwned};
use std::io;

type Handler<'a> = Box<
    dyn FnMut(Invocation, &mut Decision, &ProviderContext) -> Result<String, InterfaceError> + 'a,
>;

/// Register typed methods and derive the advertised operations from the
/// handlers. Handlers receive the host-authenticated caller and must settle
/// their decision, including on domain failures and ordinary idle results.
pub struct Router<'a> {
    descriptor: Descriptor,
    handlers: Vec<Handler<'a>>,
}

impl<'a> Router<'a> {
    pub fn new(id: &str, major: u16, minor: u16) -> Self {
        Self {
            descriptor: Descriptor {
                id: id.into(),
                major,
                minor,
                operations: Vec::new(),
                client_crate: None,
            },
            handlers: Vec::new(),
        }
    }

    pub fn with_client_crate(mut self, name: &str) -> Self {
        self.descriptor.client_crate = Some(name.into());
        self
    }

    pub fn descriptor(&self) -> &Descriptor {
        &self.descriptor
    }

    /// A failed addition leaves the previous routing table intact.
    pub fn add<I: DeserializeOwned, O: Serialize>(
        &mut self,
        method: Method<I, O>,
        mut handler: impl FnMut(&str, I, &mut Decision) -> Result<O, InterfaceError> + 'a,
    ) -> Result<(), InterfaceError> {
        self.add_with_context(method, move |caller, input, _, decision| {
            handler(caller, input, decision)
        })
    }

    /// Register a handler that also needs scoped logging, cancellation,
    /// cleanup or optional helpers on the provider thread.
    pub fn add_with_context<I: DeserializeOwned, O: Serialize>(
        &mut self,
        method: Method<I, O>,
        mut handler: impl FnMut(&str, I, &ProviderContext, &mut Decision) -> Result<O, InterfaceError>
        + 'a,
    ) -> Result<(), InterfaceError> {
        if method.interface != self.descriptor.id
            || method.major != self.descriptor.major
            || method.min_minor > self.descriptor.minor
        {
            return Err(InterfaceError::IncompatibleVersion);
        }
        let mut descriptor = self.descriptor.clone();
        descriptor.operations.push(method.operation.into());
        descriptor.validate()?;
        self.descriptor = descriptor;
        self.handlers.push(Box::new(move |invocation, decision, context| {
            let logger = context.logger();
            let input = invocation.decode().inspect_err(|error| {
                fail(logger, decision, "interface.decode", *error,
                    "The provider did not run the requested operation.", None);
            })?;
            let output = handler(&invocation.caller, input, context, decision)?;
            encode(&output).inspect_err(|error| {
                let audit_id = decision.explanation().and_then(|warning| warning.audit_id);
                fail(logger, decision, "interface.encode", *error,
                    "The caller cannot confirm the result. The operation may already have taken effect.", audit_id);
            })
        }));
        Ok(())
    }

    /// Use from a scoped worker factory or an in-process contract test.
    pub fn dispatch(
        &mut self,
        request: Invocation,
        decision: &mut Decision,
        context: &ProviderContext,
    ) -> Result<String, InterfaceError> {
        let index = self
            .descriptor
            .operations
            .iter()
            .position(|op| *op == request.operation);
        let error = match index {
            Some(_) if request.payload.len() > super::MAX_PAYLOAD => InterfaceError::LimitExceeded,
            Some(index) => return self.handlers[index](request, decision, context),
            None => InterfaceError::UnknownOperation,
        };
        fail(
            context.logger(),
            decision,
            "interface.dispatch",
            error,
            "The provider did not run the requested operation.",
            None,
        );
        Err(error)
    }

    /// Dispatch on a trusted local provider thread. Apply the same contract
    /// checks and provider error mapping as the signed worker transport.
    /// Domain errors belong in the typed reply and keep their own decision.
    pub fn dispatch_reported(
        &mut self,
        request: Invocation,
        context: &ProviderContext,
    ) -> crate::interfaces::ReportedCall<String> {
        let reply = crate::outcome::Completion::run(|decision| {
            self.dispatch(request, decision, context)
                .map_err(|_| InterfaceError::ProviderFailed)
        });
        if let Err(error) = super::validate_reply(&reply) {
            crate::outcome::report_violation(
                context.logger(),
                "interface.dispatch",
                &error.to_string(),
                "The host cannot confirm this call. The provider remains available.",
            );
            return Err(InterfaceError::ProviderFailed);
        }
        Ok(reply)
    }

    /// Serve this router using the ordinary versioned provider protocol.
    pub fn publish(self) -> io::Result<()> {
        self.publish_with_context(|_| Ok(()))
    }

    /// Initialize shared resources before the descriptor is acknowledged.
    /// Partial initialization follows the normal worker rollback path.
    pub fn publish_with_context(
        mut self,
        init: impl FnOnce(&ProviderContext) -> io::Result<()>,
    ) -> io::Result<()> {
        super::publish_with_context(self.descriptor.clone(), move |context| {
            init(&context)?;
            Ok(move |request, decision: &mut Decision| self.dispatch(request, decision, &context))
        })
    }
}

pub(super) fn fail(
    logger: &Logger,
    decision: &mut Decision,
    operation: &str,
    error: InterfaceError,
    outcome: &str,
    audit_id: Option<u64>,
) {
    let mut warning = Warning::new(
        "Could not complete a typed interface call",
        error.reason(),
        outcome,
    )
    .for_operation(operation, FailureAction::FailOperation);
    warning.audit_id = audit_id;
    *decision = Decision::explained(logger, warning);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outcome::Completion;

    #[test]
    fn descriptor_tracks_only_registered_methods_and_malformed_input_never_reaches_the_handler() {
        const ADD: Method<u32, u32> = Method::new("example.count", 1, 1, "add");
        let mut count = 0;
        let mut router = Router::new("example.count", 1, 1);
        router
            .add(ADD, |caller, n, decision| {
                assert_eq!(caller, "test");
                count += n;
                Ok(decision.fulfill(count))
            })
            .unwrap();
        assert_eq!(
            router.add(ADD, |_, _, _| unreachable!()),
            Err(InterfaceError::InvalidContract)
        );
        for method in [
            Method::new("other", 1, 1, "foo"),
            Method::new("example.count", 2, 0, "foo"),
            Method::new("example.count", 1, 2, "foo"),
        ] {
            assert_eq!(
                router.add(method, |_, _: (), _| Ok(())),
                Err(InterfaceError::IncompatibleVersion)
            );
        }
        assert_eq!(router.descriptor().operations, ["add"]);
        let logger = Logger::new(|_| Err(io::ErrorKind::BrokenPipe.into()));
        let scope = crate::lifecycle::ProviderScope::new(logger);
        let mut run = |operation: &str, payload: &str| {
            Completion::run(|decision| {
                router.dispatch(
                    Invocation {
                        caller: "test".into(),
                        operation: operation.into(),
                        payload: payload.into(),
                    },
                    decision,
                    &scope.context(),
                )
            })
        };
        for (operation, input) in [("add", "malformed"), ("unknown", "1")] {
            let reply = run(operation, input);
            assert!(reply.result.is_err());
            reply.decision.check_result(false).unwrap();
        }
        let reply = run("add", "2");
        assert_eq!(reply.result.unwrap(), "2");
        assert_eq!(reply.decision, Decision::fulfilled());
    }
}
