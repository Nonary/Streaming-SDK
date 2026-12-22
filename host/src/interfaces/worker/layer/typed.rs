//! Typed access to a layer's single-use continuation. Keep the original wire
//! representation on pass-through, even when the peer knows additional fields.
use super::{Decision, Descriptor, Disposition, InterfaceError, Invocation, Next, Reply};
use crate::{interfaces::Method, lifecycle::ProviderContext};
use serde::{Serialize, de::DeserializeOwned};
use std::io;

type ResultOf<T> = Result<Response<T>, InterfaceError>;

/// The current operation on the original authenticated caller's route.
pub struct Forward<'a, I, O>(Next<'a, Option<I>, ResultOf<O>>);

impl<I, O> Forward<'_, I, O> {
    /// Forward the original bytes, including fields added in later minors.
    pub fn original(self) -> ResultOf<O> {
        self.0.call(None)
    }

    /// Forward a replacement input, retaining the caller and operation.
    pub fn call(self, input: I) -> ResultOf<O> {
        self.0.call(Some(input))
    }
}

/// Inspect a typed reply and return it untouched to relay the original
/// decision, including its audit ID. Use [`Response::new`] and settle a new
/// decision when replacing a result.
pub struct Response<T> {
    value: T,
    original: Option<String>,
}

impl<T> Response<T> {
    pub fn new(value: T) -> Self {
        Self {
            value,
            original: None,
        }
    }

    pub fn value(&self) -> &T {
        &self.value
    }

    pub fn into_value(self) -> T {
        self.value
    }
}

/// Serve a single approved operation with the caller's typed method definition.
pub fn wrap_method<I: Serialize + DeserializeOwned, O: Serialize + DeserializeOwned>(
    method: Method<I, O>,
    minor: u16,
    mut handle: impl FnMut(&str, I, Forward<'_, I, O>, &ProviderContext, &mut Decision) -> ResultOf<O>,
) -> io::Result<()> {
    if minor < method.min_minor {
        return Err(io::Error::other(InterfaceError::IncompatibleVersion));
    }
    let descriptor = Descriptor {
        id: method.interface.into(),
        major: method.major,
        minor,
        client_crate: None,
        operations: vec![method.operation.into()],
    };
    super::wrap_with_context(descriptor, move |context| {
        Ok(
            move |request: Invocation, next: Next<'_, String, Reply>, decision: &mut Decision| {
                handle_method(method, request, next, &context, decision, &mut handle)
            },
        )
    })
}

/// Adapt a selected operation inside [`super::wrap_with_context`] when a
/// layer implements more than one method of its advertised interface.
pub fn handle_method<I: Serialize + DeserializeOwned, O: Serialize + DeserializeOwned>(
    method: Method<I, O>,
    request: Invocation,
    next: Next<'_, String, Reply>,
    context: &ProviderContext,
    decision: &mut Decision,
    handle: impl FnOnce(&str, I, Forward<'_, I, O>, &ProviderContext, &mut Decision) -> ResultOf<O>,
) -> Reply {
    let fail = |decision: &mut Decision, error: InterfaceError, outcome| {
        let audit = decision.explanation().and_then(|warning| warning.audit_id);
        super::super::router::fail(
            context.logger(),
            decision,
            "interface.layer",
            error,
            outcome,
            audit,
        );
    };
    if request.operation != method.operation {
        fail(
            decision,
            InterfaceError::UnknownOperation,
            "The layer did not forward this operation.",
        );
        return Err(InterfaceError::UnknownOperation);
    }
    let input = request.decode().inspect_err(|error| {
        fail(
            decision,
            *error,
            "The layer did not forward the incompatible input.",
        );
    })?;
    let mut downstream = Some((next, request.payload));
    let mut local = None;
    let mut forward = |input: Option<I>| {
        let (next, original) = downstream.take().expect("Forward consumes itself");
        let payload = match input {
            Some(value) => super::super::encode(&value).inspect_err(|error| {
                local = Some((*error, "The layer could not forward the replacement input."));
            })?,
            None => original,
        };
        let raw = next.call(payload)?;
        let value = serde_json::from_str(&raw).map_err(|_| {
            local = Some((
                InterfaceError::InvalidPayload,
                "The next handler ran but its reply could not be decoded.",
            ));
            InterfaceError::InvalidPayload
        })?;
        Ok(Response {
            value,
            original: Some(raw),
        })
    };
    let result = handle(
        &request.caller,
        input,
        Forward(Next::new(&mut forward)),
        context,
        decision,
    );
    if decision.disposition() == Disposition::Pending
        && let Some((error, outcome)) = local
    {
        fail(decision, error, outcome);
    }
    let response = result?;
    if let Some(raw) = response.original {
        return Ok(raw);
    }
    super::super::encode(&response.value).inspect_err(|error| {
        fail(
            decision,
            *error,
            "The caller cannot confirm the layer's replacement reply.",
        );
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        interfaces::Method, lifecycle::ProviderScope, logging::Logger, outcome::Completion,
    };
    use serde::Deserialize;

    #[derive(Debug, Serialize, Deserialize)]
    struct Number {
        n: u32,
    }

    const OP: Method<Number, Number> = Method::new("test.inc", 1, 0, "inc");

    fn request() -> Invocation {
        Invocation {
            caller: "publisher:test".into(),
            operation: OP.operation.into(),
            payload: r#"{ "extra":true, "n":1 }"#.into(),
        }
    }

    #[test]
    fn inspection_preserves_newer_minor_fields_and_rewrites_are_explicit() {
        let scope = ProviderScope::new(Logger::new(|_| Err(io::ErrorKind::BrokenPipe.into())));
        let raw = r#"{ "n":2, "later":3 }"#;
        let mut forward = |input: String| {
            assert_eq!(input, request().payload);
            Ok(raw.into())
        };
        let reply = Completion::run(|decision| {
            handle_method(
                OP,
                request(),
                Next::new(&mut forward),
                &scope.context(),
                decision,
                |caller, input, next, _, _| {
                    assert_eq!((caller, input.n), ("publisher:test", 1));
                    let response = next.original()?;
                    assert_eq!(response.value().n, 2);
                    Ok(response)
                },
            )
        });
        assert_eq!(reply.result.unwrap(), raw);
        // The outer protocol uses this exact match to relay the decision.
        assert_eq!(reply.decision.disposition(), Disposition::Pending);
        let mut forward = |input: String| {
            assert_eq!(input, r#"{"n":5}"#);
            Ok(raw.into())
        };
        let reply = Completion::run(|decision| {
            handle_method(
                OP,
                request(),
                Next::new(&mut forward),
                &scope.context(),
                decision,
                |_, mut input, next, _, decision| {
                    input.n += 4;
                    let mut result = next.call(input)?.into_value();
                    result.n *= 2;
                    decision.fulfill(Ok(Response::new(result)))
                },
            )
        });
        assert_eq!(reply.result.unwrap(), r#"{"n":4}"#);
        reply.decision.check_result(true).unwrap();
    }

    #[test]
    fn incompatible_result_is_explained_even_if_the_sink_drops_the_warning() {
        let scope = ProviderScope::new(Logger::new(|_| Err(io::ErrorKind::BrokenPipe.into())));
        let mut forward = |_: String| Ok("null".to_owned());
        let reply = Completion::run(|decision| {
            handle_method(
                OP,
                request(),
                Next::new(&mut forward),
                &scope.context(),
                decision,
                |_, _, next, _, _| next.original(),
            )
        });
        assert_eq!(reply.result, Err(InterfaceError::InvalidPayload));
        reply.decision.check_result(false).unwrap();
    }
}
