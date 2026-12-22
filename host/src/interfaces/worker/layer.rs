//! Worker protocol for an operator-approved layer. The private channel only
//! lets the plugin forward the payload of its current operation.
use super::{Descriptor, Hello, InterfaceError, Invocation, MAX_FRAME, MAX_PAYLOAD, receive, send};
use crate::hooks::Next;
use crate::logging::{FailureAction, Logger, Warning};
use crate::outcome::{Completion, Decision, Disposition};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

mod typed;
pub use typed::{Forward, Response, handle_method, wrap_method};

pub(super) const PROTOCOL: &str = "vibeshine.interface-layer.v3";
type Reply = Result<String, InterfaceError>;

#[derive(Serialize, Deserialize)]
enum Action {
    Forward(String),
    Return(super::Reply),
    Relay,
}

fn read<T: serde::de::DeserializeOwned>(input: &mut impl Read) -> io::Result<T> {
    receive(input, MAX_FRAME)?.ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
}

fn check_reply(reply: Reply) -> io::Result<Reply> {
    if reply.as_ref().is_ok_and(|value| value.len() > MAX_PAYLOAD) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(reply)
}

/// Serve synchronous calls to the approved operations in this descriptor.
/// Return a reply directly to override the operation, or call `next.call(payload)`
/// once and optionally change its reply. The host retains caller identity.
/// Log user-visible failures through the worker logger before returning them.
pub fn wrap(
    descriptor: Descriptor,
    handle: impl FnMut(Invocation, Next<'_, String, Reply>, &mut Decision) -> Reply,
) -> io::Result<()> {
    wrap_with_context(descriptor, |_| Ok(handle))
}

/// Prepare the wrapper on its owner thread, including rollback of partial
/// initialization. A wrapper can reserve resources independently of its target.
pub fn wrap_with_context<H>(
    descriptor: Descriptor,
    init: impl FnOnce(crate::lifecycle::ProviderContext) -> io::Result<H>,
) -> io::Result<()>
where
    H: FnMut(Invocation, Next<'_, String, Reply>, &mut Decision) -> Reply,
{
    let logger = crate::logging::worker::logger();
    super::scoped_handler(
        PROTOCOL,
        descriptor,
        logger.clone(),
        init,
        |descriptor, handle| {
            serve(
                io::stdin().lock(),
                io::stdout().lock(),
                descriptor,
                &logger,
                handle,
            )
        },
    )
    .inspect_err(|error| {
        let _ = logger.log_warning(
            "Could not serve the interface layer",
            &format!(
                "The layer channel or registration failed ({})",
                error.kind()
            ),
            "This layer will stop receiving calls for this session.",
        );
    })
}

fn serve(
    mut input: impl Read,
    mut output: impl Write,
    descriptor: Descriptor,
    logger: &Logger,
    mut handle: impl FnMut(Invocation, Next<'_, String, Reply>, &mut Decision) -> Reply,
) -> io::Result<()> {
    descriptor.validate().map_err(io::Error::other)?;
    send(
        &mut output,
        &Hello {
            protocol: PROTOCOL.into(),
            descriptor: Some(descriptor),
        },
        MAX_FRAME,
    )?;
    while let Some(request) = receive(&mut input, MAX_FRAME)? {
        let mut transport_error = None;
        let mut forwarded = None;
        let mut rejected_forward = None;
        let next = &mut |payload: String| {
            if payload.len() > MAX_PAYLOAD {
                rejected_forward = Some(Decision::explained(
                    logger,
                    Warning::new(
                        "Could not forward the interface call",
                        "The modified payload exceeded the interface limit",
                        "The next handler will not receive this call.",
                    )
                    .for_operation("interface.forward", FailureAction::FailOperation),
                ));
                return Err(InterfaceError::LimitExceeded);
            }
            let reply = send(&mut output, &Action::Forward(payload), MAX_FRAME)
                .and_then(|()| read(&mut input))
                .and_then(check_reply)
                .unwrap_or_else(|error| {
                    transport_error = Some(error);
                    Err(InterfaceError::Unavailable)
                });
            forwarded = Some(reply.clone());
            reply
        };
        let mut reply = Completion::run(|decision| handle(request, Next::new(next), decision));
        if let Some(error) = transport_error {
            return Err(error);
        }
        if reply.decision.disposition() == Disposition::Pending {
            if forwarded.as_ref() == Some(&reply.result) {
                send(&mut output, &Action::Relay, MAX_FRAME)?;
                continue;
            }
            if reply.result == Err(InterfaceError::LimitExceeded)
                && let Some(decision) = rejected_forward
            {
                reply.decision = decision;
            }
        }
        if reply
            .result
            .as_ref()
            .is_ok_and(|payload| payload.len() > MAX_PAYLOAD)
        {
            reply.result = Err(InterfaceError::LimitExceeded);
            reply.decision = Decision::explained(
                logger,
                Warning::new(
                    "Could not deliver the interface layer's reply",
                    "The serialized result exceeded the interface limit",
                    "The caller cannot confirm the result of this operation.",
                )
                .for_operation("interface.reply", FailureAction::FailOperation),
            );
        }
        send(&mut output, &Action::Return(reply), MAX_FRAME)?;
    }
    Ok(())
}

/// Trusted host end. An exchange is one invocation, with at most one forward.
/// Discard this channel after any framing or I/O failure.
pub fn exchange(
    stream: &mut (impl Read + Write),
    request: Invocation,
    forward: impl FnOnce(String) -> Result<super::Reply, InterfaceError>,
) -> io::Result<Result<super::Reply, InterfaceError>> {
    send(stream, &request, MAX_FRAME)?;
    let mut action = read(stream)?;
    let mut forwarded = None;
    if let Action::Forward(payload) = action {
        if payload.len() > MAX_PAYLOAD {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let reply = forward(payload);
        match &reply {
            Ok(reply) => send(stream, &reply.result, MAX_FRAME)?,
            Err(error) => send(stream, &Reply::Err(*error), MAX_FRAME)?,
        }
        forwarded = Some(reply);
        action = read(stream)?;
    }
    match action {
        Action::Relay => forwarded.ok_or_else(|| io::ErrorKind::InvalidData.into()),
        Action::Return(mut reply) => {
            super::validate_reply(&reply)?;
            if reply.decision.disposition() == Disposition::Fulfilled
                && forwarded.as_ref().is_some_and(|previous| {
                    !previous.as_ref().is_ok_and(|inner| {
                        inner.result.is_ok()
                            && inner.decision.disposition() == Disposition::Fulfilled
                    })
                })
            {
                return Err(crate::outcome::Violation(
                    "The layer reported fulfillment after a downstream change or failure without explaining recovery",
                ).into());
            }
            reply.result = reply.result.map_err(|_| InterfaceError::ProviderFailed);
            Ok(Ok(reply))
        }
        Action::Forward(_) => Err(io::ErrorKind::InvalidData.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    // Independent input/output halves like the worker's private stdio channel.
    struct Wire {
        incoming: Cursor<Vec<u8>>,
    }
    impl Read for Wire {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.incoming.read(buf)
        }
    }
    impl Write for Wire {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn run(actions: &[Action], forward: impl FnOnce(String) -> Reply) -> io::Result<Reply> {
        let mut bytes = Vec::new();
        for action in actions {
            send(&mut bytes, action, MAX_FRAME)?;
        }
        exchange(
            &mut Wire {
                incoming: Cursor::new(bytes),
            },
            Invocation {
                caller: "client".into(),
                operation: "create".into(),
                payload: "1".into(),
            },
            |payload| Ok(completed(forward(payload))),
        )
        .map(|reply| reply.and_then(|reply| reply.result))
    }

    fn completed(result: Reply) -> super::super::Reply {
        let decision = match &result {
            Ok(_) => Decision::fulfilled(),
            Err(error) => Decision::with_explanation(
                Warning::new("Call failed", error.reason(), "No result was returned.")
                    .for_operation("create", FailureAction::FailOperation),
            ),
        };
        Completion { result, decision }
    }

    #[test]
    fn only_a_downstream_error_can_relay_a_host_denial() {
        let denial = Err(InterfaceError::Denied);
        assert_eq!(
            run(&[Action::Return(completed(denial.clone()))], |_| panic!(
                "override reached provider"
            ))
            .unwrap(),
            Err(InterfaceError::ProviderFailed)
        );
        assert_eq!(
            run(&[Action::Forward("2".into()), Action::Relay], |payload| {
                assert_eq!(payload, "2");
                denial.clone()
            })
            .unwrap(),
            denial
        );
    }

    #[test]
    fn a_layer_that_recovers_a_downstream_failure_must_explain_its_result() {
        let actions = |decision| {
            [
                Action::Forward("1".into()),
                Action::Return(Completion {
                    result: Ok("secondary".into()),
                    decision,
                }),
            ]
        };
        let failed = |_| Err(InterfaceError::Unavailable);
        let error = run(&actions(Decision::fulfilled()), failed).unwrap_err();
        assert!(error.get_ref().unwrap().is::<crate::outcome::Violation>());
        let recovered = Decision::with_explanation(
            Warning::new(
                "Primary resource unavailable",
                "Provider returned unavailable",
                "Secondary resource supplies the reply.",
            )
            .for_operation("create", FailureAction::UseFallback),
        );
        assert_eq!(
            run(&actions(recovered), failed).unwrap(),
            Ok("secondary".into())
        );
    }

    #[test]
    fn a_layer_may_forward_only_once_within_the_payload_bound() {
        let mut calls = 0;
        let result = run(
            &[Action::Forward("1".into()), Action::Forward("2".into())],
            |_| {
                calls += 1;
                Ok("1".into())
            },
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(calls, 1);
        let oversized = "a".repeat(MAX_PAYLOAD + 1);
        for action in [
            Action::Forward(oversized.clone()),
            Action::Return(completed(Ok(oversized))),
        ] {
            assert_eq!(
                run(&[action], |_| panic!("oversized input reached provider"))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn rejected_forward_carries_its_explanation_after_diagnostic_loss() {
        let invocation = |payload: &str| Invocation {
            caller: "client".into(),
            operation: "create".into(),
            payload: payload.into(),
        };
        let mut input = Vec::new();
        send(&mut input, &invocation("oversized"), MAX_FRAME).unwrap();
        send(&mut input, &invocation("healthy"), MAX_FRAME).unwrap();
        let mut output = Vec::new();
        let descriptor = Descriptor {
            id: "example.api".into(),
            major: 1,
            minor: 0,
            client_crate: None,
            operations: vec!["create".into()],
        };
        let logger = Logger::with_diagnostics(|_| Err(io::ErrorKind::BrokenPipe.into()));
        serve(
            input.as_slice(),
            &mut output,
            descriptor.clone(),
            &logger,
            |request, next, decision| match request.payload.as_str() {
                "oversized" => next.call("x".repeat(MAX_PAYLOAD + 1)),
                _ => decision.fulfill(Ok("42".into())),
            },
        )
        .unwrap();

        let mut wire = Wire {
            incoming: Cursor::new(output),
        };
        assert_eq!(
            super::super::read_layer_descriptor(&mut wire).unwrap(),
            descriptor
        );
        let refused = exchange(&mut wire, invocation("oversized"), |_| {
            panic!("oversized payload reached provider")
        })
        .unwrap()
        .unwrap();
        assert_eq!(refused.result, Err(InterfaceError::ProviderFailed));
        let explanation = refused.decision.explanation().unwrap();
        assert_eq!(explanation.action, FailureAction::FailOperation);
        assert_eq!(
            explanation.reason,
            "The modified payload exceeded the interface limit"
        );
        assert_eq!(
            explanation.outcome,
            "The next handler will not receive this call."
        );

        let healthy = exchange(&mut wire, invocation("healthy"), |_| {
            panic!("replacement reached provider")
        })
        .unwrap()
        .unwrap();
        assert_eq!(healthy.result, Ok("42".into()));
        assert_eq!(healthy.decision, Decision::fulfilled());
    }
}
