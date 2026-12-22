//! Dedicated provider process protocol. One connection belongs to one host
//! session. The host supplies the authenticated caller on each invocation.
pub mod layer;
mod router;
pub use router::Router;

use super::*;
use crate::logging::{FailureAction, Warning};
use crate::logging::{Logger, worker::logger};
use crate::outcome::{Completion, Decision, Disposition, Violation};
use crate::worker_frame::{receive, send};
use std::io::{self, Read, Write};

// A JSON string can expand up to sixfold when escaped inside the wire frame.
const MAX_FRAME: usize = 6 * MAX_PAYLOAD + 4096;
const PROTOCOL: &str = "vibeshine.interfaces.v3";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    protocol: String,
    descriptor: Option<Descriptor>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Invocation {
    pub caller: String,
    pub operation: String,
    pub payload: String,
}

impl Invocation {
    pub fn decode<T: DeserializeOwned>(&self) -> Result<T, InterfaceError> {
        serde_json::from_str(&self.payload).map_err(|_| InterfaceError::InvalidPayload)
    }
}

pub fn encode<T: Serialize>(value: &T) -> Result<String, InterfaceError> {
    let payload = serde_json::to_string(value).map_err(|_| InterfaceError::InvalidPayload)?;
    if payload.len() > MAX_PAYLOAD {
        return Err(InterfaceError::LimitExceeded);
    }
    Ok(payload)
}

/// Publish a plugin-owned interface on the worker's private stdio channel.
/// Return domain-specific outcomes in the typed reply. A handler error reports
/// failure of this operation to the caller.
pub fn publish(
    descriptor: Descriptor,
    handle: impl FnMut(Invocation, &mut Decision) -> Result<String, InterfaceError>,
) -> io::Result<()> {
    publish_with_context(descriptor, |_| Ok(handle))
}

fn publish_with_logger(
    descriptor: Descriptor,
    logger: &Logger,
    handle: impl FnMut(Invocation, &mut Decision) -> Result<String, InterfaceError>,
) -> io::Result<()> {
    publish_service(
        descriptor,
        logger,
        handle,
        |handle, request, decision| handle(request, decision),
        |_| {},
    )
}

/// A private service may release operation-scoped resources after handing the
/// original result back to the host.
pub(crate) fn publish_service<S>(
    descriptor: Descriptor,
    logger: &Logger,
    mut state: S,
    mut handle: impl FnMut(&mut S, Invocation, &mut Decision) -> Result<String, InterfaceError>,
    mut after_reply: impl FnMut(&mut S),
) -> io::Result<()> {
    descriptor.validate().map_err(io::Error::other)?;
    let mut output = io::stdout().lock();
    let mut input = io::stdin().lock();
    send(
        &mut output,
        &Hello {
            protocol: PROTOCOL.into(),
            descriptor: Some(descriptor),
        },
        MAX_FRAME,
    )?;
    while let Some(request) = receive(&mut input, MAX_FRAME)? {
        let reply = Completion::run(|decision| match handle(&mut state, request, decision) {
            Ok(value) if value.len() > MAX_PAYLOAD => {
                *decision = Decision::explained(logger, Warning::new(
                    "Could not deliver the provider's reply",
                    "The serialized result exceeded the interface payload limit",
                    "The caller cannot confirm the operation. It may already have taken effect.",
                ).for_operation("interface.reply", FailureAction::FailOperation));
                Err(InterfaceError::ProviderFailed)
            }
            result => result.map_err(|_| InterfaceError::ProviderFailed),
        });
        send(&mut output, &reply, MAX_FRAME)?;
        after_reply(&mut state);
    }
    Ok(())
}

/// Publish on the calling thread with provider-scoped optional helpers. EOF
/// stops intake and joins helpers before the handler's state is released.
pub fn publish_with_context<H>(
    descriptor: Descriptor,
    init: impl FnOnce(crate::lifecycle::ProviderContext) -> io::Result<H>,
) -> io::Result<()>
where
    H: FnMut(Invocation, &mut Decision) -> Result<String, InterfaceError>,
{
    publish_with_context_and_logger(descriptor, logger(), init)
}

pub(crate) fn publish_with_context_and_logger<H>(
    descriptor: Descriptor,
    logger: Logger,
    init: impl FnOnce(crate::lifecycle::ProviderContext) -> io::Result<H>,
) -> io::Result<()>
where
    H: FnMut(Invocation, &mut Decision) -> Result<String, InterfaceError>,
{
    scoped_handler(
        PROTOCOL,
        descriptor,
        logger.clone(),
        init,
        |descriptor, handle| publish_with_logger(descriptor, &logger, handle),
    )
}

pub(super) fn scoped_handler<H>(
    protocol: &str,
    descriptor: Descriptor,
    logger: Logger,
    init: impl FnOnce(crate::lifecycle::ProviderContext) -> io::Result<H>,
    serve: impl FnOnce(Descriptor, &mut H) -> io::Result<()>,
) -> io::Result<()> {
    use crate::lifecycle::ProviderScope;
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
    let mut scope = ProviderScope::new(logger.clone());
    let mut handler = None;
    let result = catch_unwind(AssertUnwindSafe(|| {
        descriptor.validate().map_err(io::Error::other)?;
        let handle = handler.insert(init(scope.context())?);
        scope.started();
        serve(descriptor, handle)
    }));
    if handler.is_none() {
        // A failed factory can have slow finalizers. Give the host its local
        // startup result before rollback so it can bound retirement separately.
        let _ = send(
            &mut io::stdout().lock(),
            &Hello {
                protocol: protocol.into(),
                descriptor: None,
            },
            MAX_FRAME,
        );
        let _ = logger.log_warning(
            "Could not initialize the worker handler",
            &match &result {
                Ok(Err(error)) => format!("Provider initialization failed ({})", error.kind()),
                _ => "Provider initialization panicked".into(),
            },
            "This worker cannot serve its configured operations.",
        );
    }
    scope.finish();
    scope.drop_owner(handler);
    result.unwrap_or_else(|panic| resume_unwind(panic))
}

/// Trusted host end. The transport must enforce a deadline and be discarded
/// after any framing or I/O failure.
pub fn read_descriptor(input: &mut impl Read) -> io::Result<Descriptor> {
    read_hello(input, PROTOCOL)
}

/// Verify the layer handshake separately from a terminal provider's protocol.
pub fn read_layer_descriptor(input: &mut impl Read) -> io::Result<Descriptor> {
    read_hello(input, layer::PROTOCOL)
}

fn read_hello(input: &mut impl Read, protocol: &str) -> io::Result<Descriptor> {
    let hello: Hello = receive(input, 32 * 1024)?.ok_or(io::ErrorKind::UnexpectedEof)?;
    if hello.protocol != protocol {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Incompatible worker protocol. Rebuild the plugin with the current Vibeshine SDK.",
        ));
    }
    let descriptor = hello
        .descriptor
        .ok_or_else(|| io::Error::other("The worker reported a failed initialization"))?;
    descriptor.validate().map_err(io::Error::other)?;
    Ok(descriptor)
}

pub type Reply = Completion<Result<String, InterfaceError>>;

pub fn exchange(stream: &mut (impl Read + Write), request: Invocation) -> io::Result<Reply> {
    begin_exchange(stream, request)?;
    finish_exchange(stream)
}

pub(crate) fn begin_exchange(stream: &mut impl Write, request: Invocation) -> io::Result<()> {
    send(stream, &request, MAX_FRAME)
}

pub(crate) fn finish_exchange(stream: &mut impl Read) -> io::Result<Reply> {
    let reply = read_reply(stream)?;
    validate_reply(&reply)?;
    Ok(reply)
}

/// Read and bound one complete reply before a typed adapter compares its
/// disposition with independently received media or a domain error.
pub(crate) fn read_reply(stream: &mut impl Read) -> io::Result<Reply> {
    let mut reply: Reply = receive(stream, MAX_FRAME)?.ok_or(io::ErrorKind::UnexpectedEof)?;
    check_size(&reply)?;
    reply.result = reply.result.map_err(|_| InterfaceError::ProviderFailed);
    Ok(reply)
}

fn check_size(reply: &Reply) -> io::Result<()> {
    if reply
        .result
        .as_ref()
        .is_ok_and(|payload| payload.len() > MAX_PAYLOAD)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

pub(super) fn validate_reply(reply: &Reply) -> io::Result<()> {
    check_size(reply)?;
    let expected = reply
        .result
        .is_err()
        .then_some(Disposition::Changed(FailureAction::FailOperation));
    reply
        .decision
        .check(expected)
        .map_err(|reason| Violation(reason).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_handshake_rejects_bad_version_duplicates_and_oversize_frames() {
        let mut hello = Hello {
            protocol: PROTOCOL.into(),
            descriptor: Some(Descriptor {
                id: "example.api".into(),
                major: 1,
                minor: 2,
                client_crate: None,
                operations: vec!["create".into()],
            }),
        };
        let read = |hello: &Hello| {
            let mut frame = Vec::new();
            send(&mut frame, hello, MAX_FRAME).unwrap();
            read_descriptor(&mut frame.as_slice())
        };
        assert_eq!(read(&hello).unwrap(), *hello.descriptor.as_ref().unwrap());
        hello.protocol = "unknown".into();
        assert!(read(&hello).is_err());
        hello.protocol = PROTOCOL.into();
        hello
            .descriptor
            .as_mut()
            .unwrap()
            .operations
            .push("create".into());
        assert!(read(&hello).is_err());
        assert!(read_descriptor(&mut u32::MAX.to_be_bytes().as_slice()).is_err());
    }
}
