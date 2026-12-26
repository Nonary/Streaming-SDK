//! Native worker transport. The host assigns one store to one private pipe pair.
use super::*;
use crate::interfaces::{Descriptor, InterfaceError, ReportedCall, Requirement, Services};
use crate::logging::Logger;
use crate::logging::{FailureAction, Warning};
use crate::outcome::{Completion, Decision, Violation};
use crate::settings::{self, Reader, Schema, Snapshot};
use crate::worker_frame::{receive, send};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::sync::Mutex;

// JSON byte arrays take up to four wire bytes per byte of state.
const MAX_FRAME: usize = 4 * MAX_BATCH_BYTES + 256 * 1024;

/// Advertised on the private capability channel for serving workers.
pub const PRIVATE_RPC_ENV: &str = "VIBESHINE_PRIVATE_RPC";
/// Windows launcher handoff. Decimal inherited handle for reading broker replies.
#[cfg(windows)]
pub const PRIVATE_READ_ENV: &str = "VIBESHINE_WORKER_READ";
/// Windows launcher handoff. Decimal inherited handle for writing broker requests.
#[cfg(windows)]
pub const PRIVATE_WRITE_ENV: &str = "VIBESHINE_WORKER_WRITE";

/// Transport shared by the private service, settings and state connection.
#[cfg(target_os = "linux")]
pub type PrivateChannel = std::os::unix::net::UnixStream;
#[cfg(windows)]
pub use crate::worker_channels::PrivateChannel;

/// Private, host-granted RPC for a provider or layer. Stdio stays reserved
/// for serving. Shares the connection and exchange lock with worker settings.
/// Ordinary state and each interface operation are granted independently.
/// A host without this capability fails locally, before touching any channel.
#[cfg(any(target_os = "linux", windows))]
pub fn private() -> StateResult<&'static StateConnection<PrivateChannel>> {
    if std::env::var_os(PRIVATE_RPC_ENV).as_deref() != Some("1".as_ref()) {
        return Err(StateError::Unavailable);
    }
    crate::settings::worker::channel().map_err(|_| StateError::Unavailable)
}

/// A host using `serve_run` advertises completion before finalization.
pub const COMPLETION_ENV: &str = "VIBESHINE_WORKER_COMPLETION";
/// A host supporting provider decisions on invoked replies sets this to `1`.
pub const INTERFACE_OUTCOMES_ENV: &str = "VIBESHINE_WORKER_INTERFACE_OUTCOMES";
/// A host supporting settings on stdio sets this to `1` for its worker.
pub const STDIO_SETTINGS_ENV: &str = "VIBESHINE_STDIO_SETTINGS";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Request {
    Completed(Completion<bool>),
    SettingsPublish {
        schema: String,
    },
    SettingsSnapshot,
    Resolve {
        interface: Requirement,
    },
    Invoke {
        interface: Requirement,
        operation: String,
        payload: String,
    },
    InvokeReported {
        interface: Requirement,
        operation: String,
        payload: String,
    },
    Get {
        key: String,
    },
    SecretGet {
        key: String,
    },
    SecretExchange {
        key: String,
        expected: Option<Vec<u8>>,
        value: Option<Vec<u8>>,
    },
    List {
        prefix: String,
    },
    Apply {
        checks: Vec<Check>,
        changes: Vec<Change>,
    },
}
#[derive(Serialize, Deserialize)]
enum RunRequest {
    V2(Request),
}

#[derive(Serialize, Deserialize)]
enum Reply {
    SettingsPublished(Result<(), settings::Error>),
    SettingsSnapshot(Result<Snapshot, settings::Error>),
    Resolved(Result<Descriptor, InterfaceError>),
    Invoked(Result<String, InterfaceError>),
    InvokedReported(ReportedCall<String>),
    Value(Option<Vec<u8>>),
    Keys(Vec<String>),
    Done,
}

/// The module owns stdin/stdout for host RPC. The host scopes state and interface access.
pub struct WorkerState;
impl WorkerState {
    pub fn stdio() -> Self {
        Self
    }

    /// Whether this host can return a provider decision along with its reply.
    pub fn supports_reported_invocation(&self) -> bool {
        std::env::var_os(INTERFACE_OUTCOMES_ENV).as_deref() == Some("1".as_ref())
    }

    /// Report the one-shot operation result before releasing registered resources.
    /// A cooperating host closes intake and supervises the remaining process lifetime.
    pub fn run_with_context<E>(
        run: impl FnOnce(&Self, crate::lifecycle::ProviderContext, &mut Decision) -> Result<(), E>,
    ) -> Result<(), E> {
        use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
        let logger = crate::logging::worker::logger();
        let scope = crate::lifecycle::ProviderScope::new(logger.clone());
        let worker = Self::stdio();
        scope.started();
        let mut decision = Decision::default();
        let result = catch_unwind(AssertUnwindSafe(|| {
            run(&worker, scope.context(), &mut decision)
        }));
        if std::env::var_os(COMPLETION_ENV).as_deref() == Some("2".as_ref()) {
            let success = matches!(result, Ok(Ok(())));
            if result.is_err() {
                let warning = Warning::new(
                    "The one-shot worker stopped",
                    "The worker panicked while handling its operation",
                    "The caller receives a local operation failure and worker cleanup continues.",
                )
                .for_operation("worker.run", FailureAction::FailOperation);
                decision = Decision::explained(&logger, warning);
            }
            if !matches!(
                worker.call(Request::Completed(Completion {
                    result: success,
                    decision
                })),
                Ok(Reply::Done)
            ) {
                let _ = logger.log_warning(
                    "Could not confirm worker completion",
                    "The host did not acknowledge the operation result",
                    "The worker continues local cleanup.",
                );
            }
        }
        drop(scope);
        result.unwrap_or_else(|panic| resume_unwind(panic))
    }

    /// Publish this signed worker's declarative console settings. The broker
    /// assigns the publisher namespace from the verified executable.
    /// Use the private settings channel when the host only advertises that
    /// capability. If the host offers neither route, return `Error::Unavailable`.
    pub fn register_settings(&self, schema: Schema) -> Result<(), settings::Error> {
        if stdio_settings_available() {
            return self.publish_settings(schema);
        }
        #[cfg(any(target_os = "linux", windows))]
        {
            crate::settings::worker::register(schema)
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            Err(settings::Error::Unavailable)
        }
    }

    /// Read operator-committed settings through the advertised capability.
    pub fn settings_reader(&self) -> Reader {
        if stdio_settings_available() {
            return Reader::new(|| Self::stdio().read_settings());
        }
        #[cfg(any(target_os = "linux", windows))]
        {
            crate::settings::worker::reader()
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            Reader::new(|| Err(settings::Error::Unavailable))
        }
    }
}

fn stdio_settings_available() -> bool {
    std::env::var_os(STDIO_SETTINGS_ENV).as_deref() == Some("1".as_ref())
}

/// The trusted broker supplies one settings endpoint for the verified worker.
pub trait SettingsRegistration: Send + Sync {
    fn publish(&self, schema: Schema) -> Result<(), settings::Error>;
    fn snapshot(&self) -> Result<Snapshot, settings::Error>;
}

/// An already authenticated host connection carrying scoped state operations.
pub struct StateConnection<S> {
    stream: Mutex<Option<S>>,
    logger: Logger,
}
impl<S: Read + Write + Send> StateConnection<S> {
    pub fn new(stream: S) -> Self {
        Self::with_logger(stream, Logger::stderr("state connection"))
    }

    pub fn with_logger(stream: S, logger: Logger) -> Self {
        Self {
            stream: Mutex::new(Some(stream)),
            logger,
        }
    }

    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn publish_settings(&self, schema: Schema) -> Result<(), settings::Error> {
        Rpc::publish_settings(self, schema)
    }

    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn settings_snapshot(&self) -> Result<Snapshot, settings::Error> {
        self.read_settings()
    }
}

trait Rpc: Send + Sync {
    fn reported_invocation(&self) -> bool {
        true
    }

    fn call(&self, req: Request) -> StateResult<Reply>;

    fn publish_settings(&self, schema: Schema) -> Result<(), settings::Error> {
        schema.validate()?;
        let schema = serde_json::to_string(&schema).map_err(|_| settings::Error::InvalidSchema)?;
        match self.call(Request::SettingsPublish { schema }) {
            Ok(Reply::SettingsPublished(result)) => result,
            _ => Err(settings::Error::Unavailable),
        }
    }

    fn read_settings(&self) -> Result<Snapshot, settings::Error> {
        match self.call(Request::SettingsSnapshot) {
            Ok(Reply::SettingsSnapshot(result)) => result,
            _ => Err(settings::Error::Unavailable),
        }
    }
}

fn state_reply(
    result: io::Result<Option<StateResult<Reply>>>,
) -> Result<StateResult<Reply>, String> {
    match result {
        Ok(Some(reply)) => Ok(reply),
        Ok(None) => Err("The host closed the channel before replying".into()),
        Err(error) => Err(format!("The host RPC exchange failed ({})", error.kind())),
    }
}

impl<S: Read + Write + Send> Rpc for StateConnection<S> {
    fn call(&self, req: Request) -> StateResult<Reply> {
        let mut guard = self.stream.lock().map_err(|_| StateError::Unavailable)?;
        let stream = guard.as_mut().ok_or(StateError::Unavailable)?;
        let result = send(stream, &req, MAX_FRAME).and_then(|()| receive(stream, MAX_FRAME));
        match state_reply(result) {
            Ok(reply) => reply,
            Err(reason) => {
                *guard = None;
                drop(guard);
                let _ = self.logger.log_warning(
                    "Lost the host RPC channel",
                    &reason,
                    "Further state operations on this connection are unavailable.",
                );
                Err(StateError::Unavailable)
            }
        }
    }
}

impl Rpc for WorkerState {
    fn reported_invocation(&self) -> bool {
        self.supports_reported_invocation()
    }

    fn call(&self, req: Request) -> StateResult<Reply> {
        // All stdio handles share one exchange lock and terminal failure state.
        static LIVE: Mutex<bool> = Mutex::new(true);
        let mut live = LIVE.lock().map_err(|_| StateError::Unavailable)?;
        if !*live {
            return Err(StateError::Unavailable);
        }
        let result = if std::env::var_os(COMPLETION_ENV).as_deref() == Some("2".as_ref()) {
            send(&mut io::stdout().lock(), &RunRequest::V2(req), MAX_FRAME)
        } else {
            send(&mut io::stdout().lock(), &req, MAX_FRAME)
        }
        .and_then(|()| receive(&mut io::stdin().lock(), MAX_FRAME));
        match state_reply(result) {
            Ok(reply) => reply,
            Err(reason) => {
                *live = false;
                drop(live);
                let _ = crate::logging::worker::logger().log_warning(
                    "Lost the host RPC channel",
                    &reason,
                    "State and interface calls are unavailable for the rest of this worker's run.",
                );
                Err(StateError::Unavailable)
            }
        }
    }
}

// Use the same exchange lock as state and settings on either transport.
impl<T: Rpc> Services for T {
    fn resolve(&self, interface: &Requirement) -> Result<Descriptor, InterfaceError> {
        interface.validate()?;
        match self.call(Request::Resolve {
            interface: interface.clone(),
        }) {
            Ok(Reply::Resolved(result)) => result,
            _ => Err(InterfaceError::Unavailable),
        }
    }

    fn invoke(
        &self,
        interface: &Requirement,
        operation: &str,
        payload: &str,
    ) -> Result<String, InterfaceError> {
        interface.validate_call(operation, payload)?;
        match self.call(Request::Invoke {
            interface: interface.clone(),
            operation: operation.into(),
            payload: payload.into(),
        }) {
            Ok(Reply::Invoked(result)) => result,
            _ => Err(InterfaceError::Unavailable),
        }
    }

    fn invoke_reported(
        &self,
        interface: &Requirement,
        operation: &str,
        payload: &str,
    ) -> ReportedCall<String> {
        interface.validate_call(operation, payload)?;
        if !self.reported_invocation() {
            return Err(InterfaceError::Unavailable);
        }
        match self.call(Request::InvokeReported {
            interface: interface.clone(),
            operation: operation.into(),
            payload: payload.into(),
        }) {
            Ok(Reply::InvokedReported(result)) => result,
            _ => Err(InterfaceError::Unavailable),
        }
    }
}

impl<T: Rpc> ProtectedStateStore for T {
    fn get_secret(&self, key: &str) -> StateResult<Option<Vec<u8>>> {
        validate_key(key, false)?;
        match self.call(Request::SecretGet { key: key.into() })? {
            Reply::Value(value) => Ok(value),
            _ => Err(StateError::Unavailable),
        }
    }
    fn compare_exchange_secret(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        value: Option<&[u8]>,
    ) -> StateResult<()> {
        validate_key(key, false)?;
        if [expected, value]
            .into_iter()
            .flatten()
            .any(|v| v.len() > MAX_VALUE_BYTES)
        {
            return Err(StateError::LimitExceeded);
        }
        match self.call(Request::SecretExchange {
            key: key.into(),
            expected: expected.map(Vec::from),
            value: value.map(Vec::from),
        })? {
            Reply::Done => Ok(()),
            _ => Err(StateError::Unavailable),
        }
    }
}
impl<T: Rpc> StateStore for T {
    fn get(&self, key: &str) -> StateResult<Option<Vec<u8>>> {
        validate_key(key, false)?;
        match self.call(Request::Get { key: key.into() })? {
            Reply::Value(v) => Ok(v),
            _ => Err(StateError::Unavailable),
        }
    }
    fn list(&self, prefix: &str) -> StateResult<Vec<String>> {
        validate_key(prefix, true)?;
        match self.call(Request::List {
            prefix: prefix.into(),
        })? {
            Reply::Keys(v) => Ok(v),
            _ => Err(StateError::Unavailable),
        }
    }
    fn apply(&self, checks: &[Check], changes: &[Change]) -> StateResult<()> {
        validate_batch(checks, changes)?;
        match self.call(Request::Apply {
            checks: checks.into(),
            changes: changes.into(),
        })? {
            Reply::Done => Ok(()),
            _ => Err(StateError::Unavailable),
        }
    }
}

/// Host end of an already isolated worker's private channel.
pub fn serve(store: &dyn StateStore, requests: impl Read, replies: impl Write) -> io::Result<()> {
    serve_granted(Some(store), None, requests, replies)
}

/// Dispatch only to capabilities granted by the trusted host.
pub fn serve_granted(
    ordinary: Option<&dyn StateStore>,
    protected: Option<&dyn ProtectedStateStore>,
    requests: impl Read,
    replies: impl Write,
) -> io::Result<()> {
    serve_with_interfaces(ordinary, protected, None, requests, replies)
}

/// The host binds the service capability to the verified worker and its session.
pub fn serve_with_interfaces(
    ordinary: Option<&dyn StateStore>,
    protected: Option<&dyn ProtectedStateStore>,
    services: Option<&dyn Services>,
    requests: impl Read,
    replies: impl Write,
) -> io::Result<()> {
    serve_with_settings(ordinary, protected, services, None, requests, replies)
}

/// Dispatch settings only to the verified plugin's separate registration scope.
pub fn serve_with_settings(
    ordinary: Option<&dyn StateStore>,
    protected: Option<&dyn ProtectedStateStore>,
    services: Option<&dyn Services>,
    settings: Option<&dyn SettingsRegistration>,
    requests: impl Read,
    replies: impl Write,
) -> io::Result<()> {
    Broker {
        ordinary,
        protected,
        services,
        settings,
    }
    .serve_while(requests, replies, || true)
}

/// A completion message ends only this worker's exchange. Clean EOF without
/// a completion leaves the host's pending operation unconfirmed.
pub fn serve_run(
    ordinary: Option<&dyn StateStore>,
    protected: Option<&dyn ProtectedStateStore>,
    services: Option<&dyn Services>,
    settings: Option<&dyn SettingsRegistration>,
    requests: impl Read,
    replies: impl Write,
) -> io::Result<Option<bool>> {
    serve_run_reported(ordinary, protected, services, settings, requests, replies)?
        .map(|completion| {
            completion
                .decision
                .check_result(completion.result)
                .map_err(Violation)?;
            Ok(completion.result)
        })
        .transpose()
}

/// Return the one-shot completion with its decision. The acknowledgement
/// confirms receipt. The caller checks the decision before accepting success.
pub fn serve_run_reported(
    ordinary: Option<&dyn StateStore>,
    protected: Option<&dyn ProtectedStateStore>,
    services: Option<&dyn Services>,
    settings: Option<&dyn SettingsRegistration>,
    requests: impl Read,
    replies: impl Write,
) -> io::Result<Option<Completion<bool>>> {
    Broker {
        ordinary,
        protected,
        services,
        settings,
    }
    .serve_run_while(requests, replies, || true)
}

/// Host-selected capabilities for one authenticated worker connection.
/// The host can retire a connection by withdrawing its activation while a
/// request is in flight. Closing the underlying channel also wakes idle reads.
#[derive(Default)]
pub struct Broker<'a> {
    pub ordinary: Option<&'a dyn StateStore>,
    pub protected: Option<&'a dyn ProtectedStateStore>,
    pub services: Option<&'a dyn Services>,
    pub settings: Option<&'a dyn SettingsRegistration>,
}

impl Broker<'_> {
    /// Guard the provider's private channel after decoding each request.
    pub fn serve_while(
        &self,
        requests: impl Read,
        replies: impl Write,
        active: impl Fn() -> bool,
    ) -> io::Result<()> {
        serve_requests(self, requests, replies, false, active).map(|_| ())
    }

    /// Guard a one-shot worker's stdio channel, including its completion.
    pub fn serve_run_while(
        &self,
        requests: impl Read,
        replies: impl Write,
        active: impl Fn() -> bool,
    ) -> io::Result<Option<Completion<bool>>> {
        serve_requests(self, requests, replies, true, active)
    }
}

fn serve_requests(
    broker: &Broker<'_>,
    mut requests: impl Read,
    mut replies: impl Write,
    governed: bool,
    active: impl Fn() -> bool,
) -> io::Result<Option<Completion<bool>>> {
    let store = broker.ordinary.ok_or(StateError::Unavailable);
    let secrets = broker.protected.ok_or(StateError::Unavailable);
    let settings = broker.settings;
    let services = broker.services;
    loop {
        let request = if governed {
            receive(&mut requests, MAX_FRAME)
                .map_err(|error| match error.kind() {
                    io::ErrorKind::InvalidData => crate::outcome::Violation(
                        "Expected a version 2 worker request. Check the frame and rebuild older plugins with the current SDK.",
                    ).into(),
                    _ => error,
                })?
                .map(|RunRequest::V2(request)| request)
        } else {
            receive(&mut requests, MAX_FRAME)?
        };
        let Some(request) = request else { break };
        // Check after the blocking read and decode. A queued request must
        // never reach a withdrawn state, settings or service capability.
        if !active() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let reply = match request {
            Request::Completed(completion) => {
                if !governed {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                // Once received, this result survives a lost acknowledgement.
                let _ = send(&mut replies, &StateResult::Ok(Reply::Done), MAX_FRAME);
                return Ok(Some(completion));
            }
            Request::SettingsPublish { schema } => Ok(Reply::SettingsPublished(
                settings
                    .ok_or(settings::Error::Unavailable)
                    .and_then(|registration| {
                        if schema.len() > settings::MAX_SCHEMA_BYTES {
                            return Err(settings::Error::InvalidSchema);
                        }
                        let schema = serde_json::from_str(&schema)
                            .map_err(|_| settings::Error::InvalidSchema)?;
                        registration.publish(schema)
                    }),
            )),
            Request::SettingsSnapshot => Ok(Reply::SettingsSnapshot(
                settings
                    .ok_or(settings::Error::Unavailable)
                    .and_then(|s| s.snapshot()),
            )),
            Request::Resolve { interface } => Ok(Reply::Resolved(
                services
                    .ok_or(InterfaceError::Denied)
                    .and_then(|s| s.resolve(&interface)),
            )),
            Request::Invoke {
                interface,
                operation,
                payload,
            } => Ok(Reply::Invoked(
                services
                    .ok_or(InterfaceError::Denied)
                    .and_then(|s| s.invoke(&interface, &operation, &payload)),
            )),
            Request::InvokeReported {
                interface,
                operation,
                payload,
            } => Ok(Reply::InvokedReported(
                services
                    .ok_or(InterfaceError::Denied)
                    .and_then(|s| s.invoke_reported(&interface, &operation, &payload)),
            )),
            Request::SecretGet { key } => {
                secrets.and_then(|s| s.get_secret(&key)).map(Reply::Value)
            }
            Request::SecretExchange {
                key,
                expected,
                value,
            } => secrets
                .and_then(|s| {
                    s.compare_exchange_secret(&key, expected.as_deref(), value.as_deref())
                })
                .map(|()| Reply::Done),
            Request::Get { key } => store.and_then(|s| s.get(&key)).map(Reply::Value),
            Request::List { prefix } => store.and_then(|s| s.list(&prefix)).map(Reply::Keys),
            Request::Apply { checks, changes } => store
                .and_then(|s| s.apply(&checks, &changes))
                .map(|()| Reply::Done),
        };
        send(&mut replies, &reply, MAX_FRAME)?;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn withdrawal_stops_both_channels_before_dispatching_a_queued_call() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        #[derive(Default)]
        struct Registration(AtomicUsize);
        impl SettingsRegistration for Registration {
            fn publish(&self, _: Schema) -> Result<(), settings::Error> {
                unreachable!()
            }
            fn snapshot(&self) -> Result<Snapshot, settings::Error> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(Snapshot {
                    revision: 1,
                    values: Default::default(),
                })
            }
        }
        for stdio in [false, true] {
            let registration = Registration::default();
            let mut requests = Vec::new();
            for _ in 0..2 {
                if stdio {
                    send(
                        &mut requests,
                        &RunRequest::V2(Request::SettingsSnapshot),
                        MAX_FRAME,
                    )
                } else {
                    send(&mut requests, &Request::SettingsSnapshot, MAX_FRAME)
                }
                .unwrap();
            }
            let broker = Broker {
                settings: Some(&registration),
                ..Default::default()
            };
            let active = || registration.0.load(Ordering::Relaxed) == 0;
            let mut replies = Vec::new();
            let error = if stdio {
                broker
                    .serve_run_while(&requests[..], &mut replies, active)
                    .unwrap_err()
            } else {
                broker
                    .serve_while(&requests[..], &mut replies, active)
                    .unwrap_err()
            };
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(registration.0.load(Ordering::Relaxed), 1);
            let mut wire = replies.as_slice();
            assert!(matches!(
                receive::<StateResult<Reply>>(&mut wire, MAX_FRAME).unwrap(),
                Some(Ok(Reply::SettingsSnapshot(Ok(_))))
            ));
            assert!(wire.is_empty());
        }
    }

    #[test]
    fn a_lost_state_channel_explains_its_retirement_once() {
        let (send, receive) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |d| {
            send.send(d.clone()).unwrap();
            Ok(())
        });
        let state = StateConnection::with_logger(io::Cursor::new(Vec::new()), logger);
        for _ in 0..2 {
            assert_eq!(state.get("test"), Err(StateError::Unavailable));
        }
        let crate::logging::Diagnostic::Warning(w) = receive.try_recv().unwrap() else {
            panic!("expected a warning")
        };
        assert_eq!(w.reason, "The host closed the channel before replying");
        assert_eq!(
            w.outcome,
            "Further state operations on this connection are unavailable."
        );
        assert!(receive.try_recv().is_err());
    }

    #[test]
    fn protocol_has_no_owner_selector_and_rejects_incomplete_frames() {
        let json = br#"{"Get":{"key":"devices","owner":"builtin:vibeshine-core"}}"#;
        let mut framed = (json.len() as u32).to_be_bytes().to_vec();
        framed.extend_from_slice(json);
        assert!(receive::<Request>(&mut framed.as_slice(), MAX_FRAME).is_err());
        for bad in [
            &[0, 0][..],
            &[0, 0, 0, 2, b'{'][..],
            &[255, 255, 255, 255][..],
        ] {
            assert!(receive::<Request>(&mut &*bad, MAX_FRAME).is_err());
        }
    }

    #[test]
    fn malformed_settings_return_an_error_without_closing_the_worker_channel() {
        struct TestRegistration;
        impl SettingsRegistration for TestRegistration {
            fn publish(&self, _schema: Schema) -> Result<(), settings::Error> {
                panic!("malformed settings reached the registration")
            }

            fn snapshot(&self) -> Result<Snapshot, settings::Error> {
                Ok(Snapshot {
                    revision: 5,
                    values: Default::default(),
                })
            }
        }

        let mut requests = Vec::new();
        send(
            &mut requests,
            &Request::SettingsPublish {
                schema: "{}".into(),
            },
            MAX_FRAME,
        )
        .unwrap();
        send(&mut requests, &Request::SettingsSnapshot, MAX_FRAME).unwrap();
        let mut replies = Vec::new();
        serve_with_settings(
            None,
            None,
            None,
            Some(&TestRegistration),
            requests.as_slice(),
            &mut replies,
        )
        .unwrap();
        let mut replies = replies.as_slice();
        assert!(matches!(
            receive::<StateResult<Reply>>(&mut replies, MAX_FRAME).unwrap(),
            Some(Ok(Reply::SettingsPublished(Err(
                settings::Error::InvalidSchema
            ))))
        ));
        assert!(matches!(
            receive::<StateResult<Reply>>(&mut replies, MAX_FRAME).unwrap(),
            Some(Ok(Reply::SettingsSnapshot(Ok(Snapshot {
                revision: 5,
                ..
            }))))
        ));
    }
}

#[cfg(test)]
mod outcome_tests {
    use super::*;

    #[test]
    fn successful_exit_cannot_claim_that_the_operation_failed() {
        let mut framed = Vec::new();
        let decision = Decision::with_explanation(
            Warning::new(
                "Call failed",
                "Worker device unavailable",
                "The worker could not run.",
            )
            .for_operation("worker.run", FailureAction::FailOperation),
        );
        send(
            &mut framed,
            &RunRequest::V2(Request::Completed(Completion {
                result: true,
                decision,
            })),
            MAX_FRAME,
        )
        .unwrap();
        let error = serve_run(None, None, None, None, framed.as_slice(), io::sink()).unwrap_err();
        assert!(error.get_ref().unwrap().is::<Violation>());
    }
}
