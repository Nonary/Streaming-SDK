//! In-memory example provider. One sandbox serves exactly one host session.
use example_display_client::{DisplayHandle, DisplayMode, ID, MAJOR};
use std::collections::BTreeMap;
use vibeshine_sdk::interfaces::{
    Descriptor, InterfaceError,
    worker::{Invocation, encode, publish},
};
use vibeshine_sdk::logging::{FailureAction, Logger, Warning, worker};
use vibeshine_sdk::outcome::{Decision, Disposition};

fn main() -> std::io::Result<()> {
    let interface = Descriptor {
        id: ID.into(),
        major: MAJOR,
        minor: 1,
        client_crate: Some("example-display-client".into()),
        operations: ["create", "resize", "release"].map(String::from).into(),
    };
    let logger = worker::logger();
    publish(interface, display_handler(&logger)).inspect_err(|e| {
        let reason = format!("The provider channel failed ({})", e.kind());
        let _ = logger.record_warning(
            Warning::new(
                "Could not serve the virtual display interface",
                &reason,
                "This provider will no longer handle display requests.",
            )
            .for_operation("display.serve", FailureAction::FailOperation),
        );
    })
}

fn display_handler(
    logger: &Logger,
) -> impl FnMut(Invocation, &mut Decision) -> Result<String, InterfaceError> + '_ {
    let mut displays = BTreeMap::<u64, (String, DisplayMode)>::new();
    let mut next_id = 0u64;
    move |request, decision| {
        let (operation, warning, outcome) = match request.operation.as_str() {
            "create" => (
                "display.create",
                "Could not start a virtual display",
                "This request will not provide a virtual screen.",
            ),
            "resize" => (
                "display.resize",
                "Could not resize the virtual display",
                "The requested display mode will not be applied.",
            ),
            "release" => (
                "display.release",
                "Could not release the virtual display",
                "This request will not release a display.",
            ),
            _ => (
                "display.dispatch",
                "Could not run the requested display operation",
                "The display configuration will stay the same.",
            ),
        };
        let mut failure = |reason: &str| {
            *decision = Decision::explained(
                logger,
                Warning::new(warning, reason, outcome)
                    .for_operation(operation, FailureAction::FailOperation),
            );
        };
        let invalid_payload =
            |_: &InterfaceError| failure("request payload does not match the operation's contract");
        let payload = match request.operation.as_str() {
            "create" => {
                let mode: DisplayMode = request.decode().inspect_err(invalid_payload)?;
                if mode.width == 0 || mode.height == 0 {
                    failure("display width and height must both be positive");
                    return Err(InterfaceError::ProviderFailed);
                }
                if displays.len() >= 64 {
                    failure("session already has 64 active displays");
                    return Err(InterfaceError::ProviderFailed);
                }
                next_id = next_id.checked_add(1).ok_or_else(|| {
                    failure("session has exhausted its display handle IDs");
                    InterfaceError::ProviderFailed
                })?;
                displays.insert(next_id, (request.caller, mode));
                encode(&DisplayHandle(next_id))
            }
            "release" => {
                let handle: DisplayHandle = request.decode().inspect_err(invalid_payload)?;
                let owned = displays
                    .get(&handle.0)
                    .is_some_and(|(owner, _)| owner == &request.caller);
                if owned {
                    displays.remove(&handle.0);
                } else {
                    failure("caller has no active display with that handle");
                }
                encode(&owned)
            }
            "resize" => {
                let (handle, mode): (DisplayHandle, DisplayMode) =
                    request.decode().inspect_err(invalid_payload)?;
                let owned = displays
                    .get_mut(&handle.0)
                    .filter(|(owner, _)| owner == &request.caller);
                if mode.width == 0 || mode.height == 0 {
                    failure("display width and height must both be positive");
                    encode(&false)
                } else if let Some((_, current)) = owned {
                    *current = mode;
                    encode(&true)
                } else {
                    failure("caller has no active display with that handle");
                    encode(&false)
                }
            }
            _ => {
                failure("display provider does not implement the requested operation");
                return Err(InterfaceError::UnknownOperation);
            }
        };
        if payload.is_err() {
            failure("The provider could not encode its reply");
        } else if decision.disposition() == Disposition::Pending {
            *decision = Decision::fulfilled();
        }
        payload
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handle_stays_with_its_caller_and_session() {
        let request = |caller: &str, operation: &str, payload: &str| Invocation {
            caller: caller.into(),
            operation: operation.into(),
            payload: payload.into(),
        };
        let records = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let logger = Logger::with_diagnostics({
            let records = records.clone();
            move |event| {
                records.lock().unwrap().push(event.clone());
                Ok(())
            }
        });
        let mut handler = display_handler(&logger);
        let mut session = |request| handler(request, &mut Decision::default());
        let handle = session(request("alice", "create", r#"{"width":1280,"height":720}"#)).unwrap();
        assert_eq!(
            session(request("bob", "release", &handle)).unwrap(),
            "false"
        );
        assert_eq!(
            display_handler(&logger)(
                request("alice", "release", &handle),
                &mut Decision::default()
            )
            .unwrap(),
            "false"
        );
        assert_eq!(
            session(request("alice", "release", &handle)).unwrap(),
            "true"
        );
        assert_eq!(
            session(request("alice", "release", &handle)).unwrap(),
            "false"
        );
        assert_eq!(
            *records.lock().unwrap(),
            vec![
                vibeshine_sdk::logging::Diagnostic::Warning(
                    Warning::new(
                        "Could not release the virtual display",
                        "caller has no active display with that handle",
                        "This request will not release a display."
                    )
                    .for_operation("display.release", FailureAction::FailOperation)
                );
                3
            ]
        );
    }
}
