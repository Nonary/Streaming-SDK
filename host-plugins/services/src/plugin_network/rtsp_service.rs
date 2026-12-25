use std::collections::BTreeSet;
use std::io::{self, BufReader, Cursor, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::plugin_cleanup::{CLEANUP_GRACE, worker_logger};
use vibeshine_sdk::logging::{FailureAction, Logger, Warning};
use vibeshine_sdk::network::{NetworkError, NetworkResult};
use vibeshine_sdk::rtsp::{RtspConnection, RtspRequest, RtspResponse, RtspServer};
use vibeshine_sdk::trace::{Outcome, Trace};

use crate::{
    Enforcement, ExchangeAdmission, FallbackAssessment, FallbackCandidate, FallbackStatus,
    HostEvidence, ManagedTarget, NetworkHost, PendingPreparation,
};
use vibeshine_network_reporting::{Condition, ReasonCode};

use super::rtsp_framing::{FrameError, encode_response, read_request, write_response};
use super::{
    AuditScope, IO_TIMEOUT, PluginNetworkFinding, PluginNetworkOperation, enforced_error,
    enforcement_callback,
};

pub struct GovernedRtspServer {
    listener: TcpListener,
    local: SocketAddr,
    peers: BTreeSet<IpAddr>,
    host: NetworkHost,
    scope: AuditScope,
    logger: Logger,
}

impl GovernedRtspServer {
    pub(super) fn bind(
        bind: SocketAddr,
        peers: BTreeSet<IpAddr>,
        host: NetworkHost,
        scope: AuditScope,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(bind)?;
        listener.set_nonblocking(true)?;
        let local = listener.local_addr()?;
        Ok(Self {
            listener,
            local,
            peers,
            host,
            logger: worker_logger(&Logger::stderr("rtsp")),
            scope,
        })
    }

    pub fn with_logger(mut self, logger: &Logger) -> Self {
        self.logger = worker_logger(logger);
        self
    }
}

impl RtspServer for GovernedRtspServer {
    fn local_addr(&self) -> SocketAddr {
        self.local
    }

    fn try_accept(&self) -> NetworkResult<Option<Box<dyn RtspConnection>>> {
        Ok(self
            .accept()?
            .map(|connection| Box::new(connection) as Box<dyn RtspConnection>))
    }
}

/// Codec for a single authenticated transaction. Session-owned sequence state
/// can be retained across connections. InvalidData identifies a verified
/// envelope error. Clean EOF and other I/O errors preserve transport semantics.
pub trait RtspExchangeCodec {
    fn open(&mut self, wire: &mut dyn Read) -> io::Result<Option<Vec<u8>>>;
    fn seal(&mut self, response: &[u8]) -> io::Result<Vec<u8>>;
}

#[derive(Debug)]
pub enum RtspRefusal {
    Unauthorized(&'static str),
    Invalid(&'static str),
    EncryptionRequired(&'static str),
    /// The authenticated peer selected an unsupported wire format after the
    /// supported profile was advertised. Changing it now would break decoding.
    IncompatibleProfile(&'static str),
    /// The launch was cancelled or the server stopped accepting this generation.
    LaunchEnded,
    /// The selected application or its required preparation could not be
    /// confirmed. A second invocation could duplicate external side effects.
    ApplicationUnavailable,
    /// A required exclusive resource has no confirmed release in this host.
    ApplicationResourceFenced,
    PreparationDeadline(ElapsedPreparation),
}

/// Only the trusted adapter can report a deadline that has actually passed.
#[derive(Debug)]
pub struct ElapsedPreparation(Instant);

impl RtspRefusal {
    pub fn preparation_deadline(deadline: Instant) -> Option<Self> {
        (Instant::now() >= deadline)
            .then_some(Self::PreparationDeadline(ElapsedPreparation(deadline)))
    }
}

/// A successful operation commits only after delivery. A refusal can retire
/// the matching reservation only after the request's one-shot authorization.
pub enum RtspExchangeReply {
    Success(RtspResponse),
    AfterWrite(RtspResponse, Box<dyn FnOnce()>),
    Refusal {
        failure: RtspRefusal,
        on_authorized: Box<dyn FnOnce(Enforcement) + Send>,
    },
}

impl GovernedRtspServer {
    pub fn serve_exchange(
        &self,
        codec: impl FnOnce(SocketAddr) -> Result<Box<dyn RtspExchangeCodec>, RtspRefusal>,
        handler: impl FnOnce(
            SocketAddr,
            &RtspRequest,
            ManagedTarget,
        ) -> Result<RtspExchangeReply, RtspRefusal>,
    ) -> NetworkResult<bool> {
        let Some(mut connection) = self.accept()? else {
            return Ok(false);
        };
        let peer = connection.peer;
        let mut codec = codec(peer).map_err(|failure| connection.refuse(failure))?;
        connection.exchange(codec.as_mut(), |request, admission| {
            handler(peer, request, admission)
        })?;
        Ok(true)
    }

    fn accept(&self) -> NetworkResult<Option<Connection>> {
        let mut scope = AuditScope {
            operation: PluginNetworkOperation::AcceptRtsp {
                local: self.local,
                peer: None,
            },
            ..self.scope.clone()
        };
        let (stream, peer) = match self.listener.accept() {
            Ok(connection) => connection,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => {
                return Err(scope.transport_error(&mut self.host.manage_request(|_| {}), error));
            }
        };
        let stream = Arc::new(stream);
        scope.operation = PluginNetworkOperation::AcceptRtsp {
            local: self.local,
            peer: Some(peer),
        };
        let mut request = scope.authorize(
            &self.host,
            self.peers.contains(&peer.ip().to_canonical()),
            Some(stream.clone()),
        )?;
        stream
            .set_nonblocking(false)
            .map_err(|error| scope.transport_error(&mut request, error))?;
        let (enforced, on_terminate) = enforcement_callback(Some(stream.clone()));
        let active = ActiveConnection {
            wire: BufReader::new(TimedSocket {
                stream,
                deadline: Instant::now(),
            }),
            session: self.host.manage_session(on_terminate),
            enforced,
        };
        Ok(Some(Connection {
            peer,
            scope,
            host: self.host.clone(),
            logger: self.logger.clone(),
            active: Some(active),
        }))
    }
}

struct Connection {
    peer: SocketAddr,
    scope: AuditScope,
    host: NetworkHost,
    logger: Logger,
    active: Option<ActiveConnection>,
}

struct ActiveConnection {
    wire: BufReader<TimedSocket>,
    session: ManagedTarget,
    enforced: Receiver<Enforcement>,
}

impl RtspConnection for Connection {
    fn peer_addr(&self) -> SocketAddr {
        self.peer
    }

    fn serve_next(
        &mut self,
        reply: &mut dyn FnMut(&RtspRequest) -> RtspResponse,
    ) -> NetworkResult<bool> {
        let Some(active) = self.active.as_mut() else {
            return Ok(false);
        };
        active.wire.get_mut().begin_io();
        let request = match read_request(&mut active.wire) {
            Ok(Some(request)) => request,
            Ok(None) => {
                self.scope
                    .assess(&mut active.session, PluginNetworkFinding::PeerClosed, None);
                self.active = None;
                return Ok(false);
            }
            Err(error) => return Err(self.finish_with_error(error)),
        };
        let response = reply(&request);
        let writer = active.wire.get_mut();
        writer.begin_io();
        if let Err(error) = write_response(writer, request.cseq, &response) {
            return Err(self.finish_with_error(error.into()));
        }
        Ok(true)
    }
}

impl Connection {
    fn exchange(
        &mut self,
        codec: &mut dyn RtspExchangeCodec,
        handler: impl FnOnce(&RtspRequest, ManagedTarget) -> Result<RtspExchangeReply, RtspRefusal>,
    ) -> NetworkResult<()> {
        let active = self.active.as_mut().expect("newly accepted connection");
        active.wire.get_mut().begin_io();
        let payload = match codec.open(&mut active.wire) {
            Ok(Some(payload)) => payload,
            Ok(None) => {
                self.scope
                    .assess(&mut active.session, PluginNetworkFinding::PeerClosed, None);
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return Err(self.finish_with_error(FrameError::Invalid(
                    "invalid authenticated RTSP envelope",
                )));
            }
            Err(error) => return Err(self.finish_with_error(error.into())),
        };
        let mut cursor = Cursor::new(payload.as_slice());
        let request = match read_request(&mut cursor) {
            Ok(Some(request)) if cursor.position() as usize == payload.len() => request,
            Ok(_) => {
                return Err(self.finish_with_error(FrameError::Invalid(
                    "expected one authenticated RTSP request",
                )));
            }
            Err(error) => return Err(self.finish_with_error(error)),
        };
        let (dispatched, approval) = std::sync::mpsc::channel();
        let mut admission = self.host.manage_request(move |action| {
            let _ = dispatched.send(action);
        });
        let exchange = Arc::new(Mutex::new(ExchangeAdmission::default()));
        // Only the writer retains the final decision capability. All copies
        // handed to the handler and its workers share the attempt gate.
        let mut preparation = admission.duplicate();
        preparation.exchange = Some(exchange.clone());
        let trace = Trace::bind(self.scope.origin.plugin.as_deref().unwrap_or("rtsp"));
        let handling = trace.action("rtsp.handle", Duration::from_secs(1));
        let context = handling.enter();
        let response = handler(&request, preparation);
        // Freeze pending evidence and retire all outstanding attempts in one
        // step. An assessment already inside the gate publishes its action
        // before this lock is released, including across a PLAY timeout.
        let pending = {
            let mut state = exchange.lock().unwrap_or_else(|error| error.into_inner());
            state.closed = true;
            std::mem::take(&mut state.pending)
        };
        let authorized = approval.try_recv().ok();
        handling.finish(match (authorized, &response) {
            (None, Ok(RtspExchangeReply::Success(_) | RtspExchangeReply::AfterWrite(..))) => {
                Outcome::Completed
            }
            _ => Outcome::Failed,
        });
        drop(context);
        let (failure, on_authorized) = match (authorized, response) {
            (
                _,
                Ok(RtspExchangeReply::Refusal {
                    failure,
                    on_authorized,
                }),
            ) => (failure, Some(on_authorized)),
            (_, Err(failure)) => (failure, None),
            (Some(action), Ok(reply)) => {
                drop(reply);
                return Err(self.enforce_refusal(action, Some((codec, request.cseq)), false));
            }
            (None, Ok(RtspExchangeReply::Success(response))) => {
                return self.write_exchange(codec, &encode_response(request.cseq, &response));
            }
            (None, Ok(RtspExchangeReply::AfterWrite(response, on_written))) => {
                self.write_exchange(codec, &encode_response(request.cseq, &response))?;
                on_written();
                return Ok(());
            }
        };
        let retry_safe = !pending.single_use;
        let action = authorized.unwrap_or_else(|| {
            self.assess_refusal(&mut admission, failure, pending);
            approval
                .try_recv()
                .expect("verified RTSP refusal must have an authorization")
        });
        if let Some(on_authorized) = on_authorized {
            self.retire_reservation(action, on_authorized);
        }
        Err(self.enforce_refusal(action, Some((codec, request.cseq)), retry_safe))
    }

    fn retire_reservation(&self, action: Enforcement, retire: Box<dyn FnOnce(Enforcement) + Send>) {
        // Normally the matching reservation is gone before the reply. A
        // stalled or panicking owner cannot withhold an authorized response.
        let (done, wait) = std::sync::mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("rtsp-retire".into())
            .spawn(move || {
                retire(action);
                let _ = done.send(());
            });
        let cause = if worker.is_err() {
            "The host could not start the reservation cleanup worker"
        } else {
            match wait.recv_timeout(CLEANUP_GRACE) {
                Ok(()) => return,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    "Reservation cleanup exceeded its deadline"
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    "Reservation cleanup stopped before confirming release"
                }
            }
        };
        self.warn_refusal(
            action,
            cause,
            "The host sends the authorized reply and leaves outstanding resources with their owner",
        );
    }

    fn warn_refusal(&self, action: Enforcement, cause: &str, outcome: &str) {
        let _ = self.logger.record_warning(
            Warning::new("Moonlight refusal handling was incomplete", cause, outcome)
                .for_operation("rtsp.refusal", FailureAction::Degrade)
                .with_audit_id(action.audit_id().get()),
        );
    }

    fn write_exchange(
        &mut self,
        codec: &mut dyn RtspExchangeCodec,
        response: &[u8],
    ) -> NetworkResult<()> {
        let sealed = codec
            .seal(response)
            .map_err(|error| self.finish_with_error(error.into()))?;
        let writer = self
            .active
            .as_mut()
            .expect("active connection")
            .wire
            .get_mut();
        writer.begin_io();
        writer
            .write_all(&sealed)
            .map_err(|error| self.finish_with_error(error.into()))
    }

    fn refuse(&mut self, failure: RtspRefusal) -> NetworkError {
        let (dispatched, approval) = std::sync::mpsc::channel();
        let mut request = self.host.manage_request(move |action| {
            let _ = dispatched.send(action);
        });
        self.assess_refusal(&mut request, failure, PendingPreparation::default());
        let action = approval
            .try_recv()
            .expect("verified RTSP refusal must have an authorization");
        self.enforce_refusal(action, None, false)
    }

    fn assess_refusal(
        &self,
        request: &mut ManagedTarget,
        failure: RtspRefusal,
        preparation: PendingPreparation,
    ) {
        let failed = |name: &str, detail: &str| FallbackCandidate {
            name: name.into(),
            status: FallbackStatus::Failed(detail.into()),
        };
        let (reason, detail, evidence) = match failure {
            RtspRefusal::Unauthorized(detail) => (
                ReasonCode::AuthorizationDenied,
                detail,
                HostEvidence::VerifiedSecurityViolation,
            ),
            RtspRefusal::Invalid(detail) => (
                ReasonCode::RtspInvalidFrame,
                detail,
                HostEvidence::VerifiedSecurityViolation,
            ),
            RtspRefusal::EncryptionRequired(detail) => (
                ReasonCode::EncryptionRequired,
                detail,
                HostEvidence::VerifiedSecurityViolation,
            ),
            RtspRefusal::IncompatibleProfile(detail) => (
                ReasonCode::StreamProfileIncompatible,
                detail,
                HostEvidence::Fallbacks(FallbackAssessment::Complete(vec![FallbackCandidate {
                    name: "Advertised RTSP wire profile".into(),
                    status: FallbackStatus::Incompatible(
                        "Changing the unsupported client-selected wire profile would break decoding".into(),
                    ),
                }])),
            ),
            RtspRefusal::LaunchEnded => {
                let detail = "The matching launch was cancelled or the service stopped";
                (
                    ReasonCode::StreamTargetUnavailable,
                    detail,
                    HostEvidence::Fallbacks(FallbackAssessment::Complete(vec![
                        failed("Authorized launch generation", detail),
                    ])),
                )
            }
            RtspRefusal::ApplicationUnavailable | RtspRefusal::ApplicationResourceFenced => {
                let (detail, retry) = if matches!(failure, RtspRefusal::ApplicationResourceFenced) {
                    ("The selected application requires an exclusive resource with no confirmed release",
                     "The resource cannot be safely reused by this host")
                } else {
                    ("The configured application or its required preparation could not be confirmed",
                     "The request authorizes one launch. Its commands may already have run")
                };
                request.reporter(self.scope.origin.clone()).report(
                    Condition::new(ReasonCode::ApplicationLaunchFailed).with_error(detail),
                );
                (
                    ReasonCode::StreamPrerequisiteUnavailable,
                    detail,
                    HostEvidence::Fallbacks(FallbackAssessment::Complete(vec![
                        failed("Selected application and required preparation", detail),
                        FallbackCandidate {
                            name: "Repeat application launch".into(),
                            status: FallbackStatus::Incompatible(retry.into()),
                        },
                    ])),
                )
            }
            RtspRefusal::PreparationDeadline(ElapsedPreparation(deadline)) => {
                (
                    ReasonCode::StreamPreparationDeadlineExceeded,
                    preparation.cause.unwrap_or("The host could not finish PLAY preparation before the deadline"),
                    HostEvidence::PreparationDeadline { deadline, pending: preparation.unresolved },
                )
            }
        };
        request.assess(
            self.scope.origin.clone(),
            Condition::new(reason).with_error(detail),
            evidence,
        );
    }

    fn enforce_refusal(
        &mut self,
        action: Enforcement,
        exchange: Option<(&mut dyn RtspExchangeCodec, u32)>,
        retry_safe: bool,
    ) -> NetworkError {
        let active = self
            .active
            .take()
            .expect("refusal came from active connection");
        let stream = active.wire.get_ref().stream.clone();
        let (enforced, on_reject) = enforcement_callback(Some(stream.clone()));
        if let Some((codec, cseq)) = exchange {
            let (status, extra) = match action.reason() {
                ReasonCode::AuthorizationDenied | ReasonCode::EncryptionRequired => {
                    ("403 Forbidden", "")
                }
                ReasonCode::RtspInvalidFrame => ("400 Bad Request", ""),
                ReasonCode::StreamProfileIncompatible => ("406 Not Acceptable", ""),
                ReasonCode::StreamPreparationDeadlineExceeded if retry_safe => {
                    ("503 Service Unavailable", "Retry-After: 1\r\n")
                }
                _ => ("503 Service Unavailable", ""),
            };
            let wire = denial_response(status, cseq, action, extra);
            let delivery = codec.seal(wire.as_bytes()).and_then(|packet| {
                let mut writer = TimedSocket {
                    stream,
                    deadline: Instant::now() + IO_TIMEOUT,
                };
                writer.write_all(&packet)
            });
            if let Err(error) = delivery {
                self.warn_refusal(
                    action,
                    &format!("Could not deliver the RTSP denial ({})", error.kind()),
                    "The host closes this socket and preserves the original refusal and audit ID",
                );
            }
        }
        on_reject(action);
        enforced_error(&enforced)
    }

    fn finish_with_error(&mut self, error: FrameError) -> NetworkError {
        let mut active = self
            .active
            .take()
            .expect("RTSP error came from an active connection");
        let (finding, detail) = match error {
            FrameError::Invalid(message) => (PluginNetworkFinding::InvalidRtspFrame, message),
            FrameError::Io(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                (
                    PluginNetworkFinding::DeadlineExceeded,
                    "RTSP frame I/O exceeded the host deadline",
                )
            }
            FrameError::Io(error) => return self.scope.transport_error(&mut active.session, error),
        };
        self.scope
            .assess(&mut active.session, finding, Some(detail.to_owned()));
        enforced_error(&active.enforced)
    }
}

fn denial_response(status: &str, cseq: u32, action: Enforcement, extra: &str) -> String {
    format!(
        "RTSP/1.0 {status}\r\nCSeq: {cseq}\r\nContent-Length: 0\r\nX-Vibeshine-Reason: {}\r\nX-Vibeshine-Audit-ID: {}\r\n{extra}\r\n",
        action.reason().as_str(),
        action.audit_id().get()
    )
}

struct TimedSocket {
    stream: Arc<TcpStream>,
    deadline: Instant,
}

impl TimedSocket {
    fn begin_io(&mut self) {
        self.deadline = Instant::now() + IO_TIMEOUT;
    }

    fn remaining(&self) -> io::Result<Duration> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(remaining)
    }
}

impl Read for TimedSocket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        (&*self.stream).read(buffer)
    }
}

impl Write for TimedSocket {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        (&*self.stream).write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.stream).flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Decision, FallbackAssessment, MemoryAuditRecorder, Origin, StderrEmergencyLog};
    use std::sync::mpsc;

    #[test]
    fn encoder_refusal_is_published_before_the_exchange_writer_can_close() {
        let audit = Arc::new(MemoryAuditRecorder::new(16.try_into().unwrap()));
        let host = NetworkHost::new(audit, Arc::new(StderrEmergencyLog));
        let exchange = Arc::new(Mutex::new(ExchangeAdmission::default()));
        let (at_callback, entered) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let (publish, approval) = mpsc::channel();
        let mut request = host.manage_request(move |action| {
            at_callback.send(()).unwrap();
            paused.recv_timeout(Duration::from_secs(3)).unwrap();
            publish.send(action).unwrap();
        });
        request.exchange = Some(exchange.clone());
        let encoder = std::thread::spawn(move || {
            request.assess(
                Origin::component("encoder"),
                Condition::new(ReasonCode::EncoderNoViableBackend),
                HostEvidence::Fallbacks(FallbackAssessment::Complete(vec![])),
            )
        });
        entered.recv_timeout(Duration::from_secs(3)).unwrap();
        let could_close_before_publication = exchange.try_lock().is_ok();
        resume.send(()).unwrap();
        exchange.lock().unwrap().closed = true;
        let action = approval.try_recv().unwrap();
        let receipt = encoder.join().unwrap();
        assert!(!could_close_before_publication);
        assert_eq!(receipt.decision, Decision::Reject);
        assert_eq!(action.reason(), ReasonCode::EncoderNoViableBackend);
        assert_eq!(action.audit_id(), receipt.audit_id);
    }
}
