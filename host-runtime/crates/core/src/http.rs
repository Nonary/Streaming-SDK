mod routes;
#[cfg(moonlight_host)]
mod usbip;
use crate::client::routes::metadata;

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, mpsc};
#[cfg(moonlight_host)]
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use rustls::{ServerConfig, ServerConnection, StreamOwned};
use streaming_host_network_reporting::{Condition, ReasonCode};
use streaming_host_sdk::network::{
    NetworkError, Purpose, TcpConnection, TcpServer, TcpServiceNetwork,
};
use streaming_host_sdk::{
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
};
use streaming_host_services::{HostEvidence, NetworkHost, Origin};

use crate::{
    Error, Pairing,
    pairing::{Client, Failure},
    tls,
    web::{RequestReadError, Workers, complete_connection},
};

/// HTTP discovery and PIN exchange, and HTTPS certificate confirmation.
pub struct PairingService {
    pub(crate) handler: Arc<PairingHandler>,
    pub(crate) http: Box<dyn TcpServer>,
    pub(crate) https: Box<dyn TcpServer>,
}

pub(crate) struct PairingHandler {
    pub(crate) pairing: Arc<Pairing>,
    pub(crate) stopping: Arc<AtomicBool>,
    authority: NetworkHost,
    tls: Arc<ServerConfig>,
    http_port: u16,
    https_port: u16,
    qr_port: Option<u16>,
    #[cfg(moonlight_host)]
    pub(crate) sessions: Option<Arc<crate::moonlight::Sessions>>,
    #[cfg(moonlight_host)]
    pub(crate) parallel: Option<Arc<crate::moonlight::Sessions>>,
    #[cfg(moonlight_host)]
    bandwidth_quotas: Mutex<HashMap<[u8; 32], (Instant, u8)>>,
}

/// A TLS connection may complete without a certificate. Only an authenticated
/// peer whose exact leaf matches a pin may obtain a paired response.
enum Transport {
    Http(Box<dyn TcpConnection>),
    Https(Box<StreamOwned<ServerConnection, Box<dyn TcpConnection>>>),
}

#[derive(Clone, Copy)]
struct Incoming<'a> {
    context: &'a crate::client::hooks::RequestContext,
    ip: IpAddr,
    transport: &'a Transport,
    target: &'a str,
}

enum RefusalSubject {
    Framing,
    Extension,
    Pairing,
    #[cfg(moonlight_host)]
    Launch(Option<Error>),
    #[cfg(moonlight_host)]
    DesktopWorker,
}

/// Keep the authorized denial and the original service or delivery error.
/// Neither the raw request nor the underlying error belongs in diagnostics.
pub(crate) struct RefusedRequest {
    pub(crate) denial: NetworkError,
    source: Error,
}

impl std::fmt::Display for RefusedRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.denial, f)
    }
}

impl std::fmt::Debug for RefusedRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.denial, f)
    }
}

impl std::error::Error for RefusedRequest {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

#[cfg(moonlight_host)]
enum AssetReply {
    Found(crate::artwork::Cover),
    Missing,
}

#[cfg(moonlight_host)]
enum ProbeReply {
    Bandwidth,
    RateLimited,
    Invalid,
    Udp(crate::moonlight::calibration::ProbeRequest),
}

impl Transport {
    fn io(&mut self) -> &mut dyn TcpConnection {
        match self {
            Self::Http(wire) => wire.as_mut(),
            Self::Https(wire) => wire.as_mut(),
        }
    }

    fn leaf(&self) -> Result<&[u8], Failure> {
        match self {
            Self::Http(_) => Err(Failure::Deny(
                ReasonCode::EncryptionRequired,
                "The requested Moonlight operation requires TLS",
            )),
            Self::Https(wire) => wire
                .conn
                .peer_certificates()
                .and_then(|c| c.first())
                .map(|c| c.as_ref())
                .ok_or(Failure::Deny(
                    ReasonCode::AuthInvalid,
                    "TLS client certificate missing",
                )),
        }
    }

    fn text(self, status: u16, body: &str, audit: Option<u64>) -> io::Result<()> {
        self.representation(
            status,
            "text/plain; charset=utf-8",
            body.as_bytes(),
            None,
            audit,
            None,
        )
    }

    fn representation(
        mut self,
        status: u16,
        mime: &str,
        body: &[u8],
        tag: Option<&str>,
        audit: Option<u64>,
        metadata: Option<&metadata::Extra>,
    ) -> io::Result<()> {
        let message = match status {
            200 => "OK",
            201 => "Created",
            202 => "Accepted",
            204 => "No Content",
            206 => "Partial Content",
            304 => "Not Modified",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            409 => "Conflict",
            412 => "Precondition Failed",
            416 => "Range Not Satisfiable",
            422 => "Unprocessable Content",
            429 => "Too Many Requests",
            503 => "Service Unavailable",
            _ => "Internal Server Error",
        };
        let audit = audit.map_or_else(String::new, |id| format!("X-Vibeshine-Audit: {id}\r\n"));
        let etag = tag.map_or_else(String::new, |v| format!("ETag: \"{v}\"\r\n"));
        let extra = metadata.map_or("", metadata::Extra::text);
        let cache = if tag.is_some() {
            "private, no-cache"
        } else {
            "no-store"
        };
        let length = if matches!(status, 204 | 304) {
            String::new()
        } else {
            format!("Content-Length: {}\r\n", body.len())
        };
        let w = self.io();
        write!(
            w,
            "HTTP/1.1 {status} {message}\r\nContent-Type: {mime}\r\n{length}{audit}{etag}{extra}Cache-Control: {cache}\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n"
        )?;
        w.write_all(body)?;
        w.flush()?;
        if let Self::Https(mut wire) = self {
            wire.conn.send_close_notify();
            wire.flush()?;
        }
        Ok(())
    }

    fn reply(mut self, status: u16, message: &str, fields: &str) -> io::Result<()> {
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"{status}\" status_message=\"{message}\">{fields}</root>"
        );
        let w = self.io();
        write!(
            w,
            "HTTP/1.1 200 OK\r\nContent-Type: application/xml; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{xml}",
            xml.len()
        )?;
        w.flush()?;
        if let Self::Https(mut wire) = self {
            wire.conn.send_close_notify();
            wire.flush()?;
        }
        Ok(())
    }

    #[cfg(moonlight_host)]
    fn reply_cover(mut self, cover: crate::artwork::Cover) -> io::Result<()> {
        let w = self.io();
        write!(
            w,
            "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
            cover.mime,
            cover.bytes.len()
        )?;
        w.write_all(&cover.bytes)?;
        w.flush()?;
        if let Self::Https(mut wire) = self {
            wire.conn.send_close_notify();
            wire.flush()?;
        }
        Ok(())
    }

    #[cfg(moonlight_host)]
    fn missing_cover(mut self) -> io::Result<()> {
        self.io().write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")?;
        self.io().flush()?;
        if let Self::Https(mut wire) = self {
            wire.conn.send_close_notify();
            wire.flush()?;
        }
        Ok(())
    }

    /// Stream the bounded legacy calibration sample without allocating it per request.
    #[cfg(moonlight_host)]
    fn reply_bandwidth(mut self, cancelled: &AtomicBool) -> io::Result<()> {
        const BYTES: usize = 32 * 1024 * 1024;
        static CHUNK: [u8; 16 * 1024] = [0x5a; 16 * 1024];
        let w = self.io();
        write!(
            w,
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {BYTES}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
        )?;
        for _ in 0..(BYTES / CHUNK.len()) {
            if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Calibration was cancelled",
                ));
            }
            w.write_all(&CHUNK)?;
        }
        w.flush()?;
        if let Self::Https(mut wire) = self {
            wire.conn.send_close_notify();
            wire.flush()?;
        }
        Ok(())
    }

    #[cfg(moonlight_host)]
    fn reply_probe_limit(mut self) -> io::Result<()> {
        self.io().write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")?;
        self.finish_probe_stream()
    }

    #[cfg(moonlight_host)]
    fn reply_probe_bad_request(mut self) -> io::Result<()> {
        self.io().write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")?;
        self.finish_probe_stream()
    }

    #[cfg(moonlight_host)]
    fn reply_probe_internal_error(mut self) -> io::Result<()> {
        self.io().write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")?;
        self.finish_probe_stream()
    }

    #[cfg(moonlight_host)]
    fn finish_probe_stream(mut self) -> io::Result<()> {
        self.io().flush()?;
        if let Self::Https(mut wire) = self {
            wire.conn.send_close_notify();
            wire.flush()?;
        }
        Ok(())
    }
}

impl PairingService {
    pub fn bind(
        pairing: Arc<Pairing>,
        authority: NetworkHost,
        network: &dyn TcpServiceNetwork,
        http: SocketAddr,
        https: SocketAddr,
    ) -> Result<Self, Error> {
        Self::bind_with_logger(
            pairing,
            authority,
            network,
            http,
            https,
            streaming_host_module_state::diagnostic_logger(crate::log_owner::core()),
        )
    }

    pub(crate) fn bind_with_logger(
        pairing: Arc<Pairing>,
        authority: NetworkHost,
        network: &dyn TcpServiceNetwork,
        http: SocketAddr,
        https: SocketAddr,
        logger: Logger,
    ) -> Result<Self, Error> {
        let warn = |cause: &str, audit_id| {
            let mut warning = Warning::new(
                "Could not prepare the pairing service",
                cause,
                "Pairing cannot start. The host retires any listener already acquired.",
            )
            .for_operation("web.bind", FailureAction::FailOperation);
            warning.audit_id = audit_id;
            let _ = logger.record_warning(warning);
        };
        let tls = tls::config(&pairing.host)
            .inspect_err(|_| warn("The host could not prepare its TLS configuration", None))?;
        let discovery = Purpose::new("Moonlight discovery and PIN exchange")?;
        let confirmation = Purpose::new("Moonlight certificate confirmation")?;
        let listen = |addr, purpose| {
            network
                .listen_tcp(addr, purpose)
                .inspect_err(|error| match error {
                    NetworkError::Denied { reason, audit_id } => {
                        warn(&crate::network_denial_message(reason), Some(*audit_id));
                    }
                    NetworkError::Io { source, audit_id } => {
                        warn(
                            &format!("Listener bind failed ({})", source.kind()),
                            Some(*audit_id),
                        );
                    }
                })
        };
        let http = listen(http, &discovery)?;
        let https = match listen(https, &confirmation) {
            Ok(listener) => listener,
            Err(error) => {
                Workers::new(Arc::new(AtomicBool::new(false)), logger).retire_listener(http);
                return Err(error.into());
            }
        };
        Ok(Self {
            handler: Arc::new(PairingHandler {
                pairing,
                stopping: Arc::new(AtomicBool::new(false)),
                authority,
                tls,
                http_port: http.local_addr().port(),
                https_port: https.local_addr().port(),
                qr_port: None,
                #[cfg(moonlight_host)]
                sessions: None,
                #[cfg(moonlight_host)]
                parallel: None,
                #[cfg(moonlight_host)]
                bandwidth_quotas: Mutex::new(HashMap::new()),
            }),
            http,
            https,
        })
    }

    #[cfg(target_os = "linux")]
    pub fn enable_virtual_screen_streaming(
        &mut self,
        network: &streaming_host_services::PluginNetwork,
        rtsp: SocketAddr,
    ) -> Result<(), Error> {
        self.enable_desktop_streaming(network, rtsp)
    }

    /// Enable the platform desktop streaming profile on the
    /// managed service. Pairing-only embedders keep their existing behavior.
    #[cfg(moonlight_host)]
    pub fn enable_desktop_streaming(
        &mut self,
        network: &streaming_host_services::PluginNetwork,
        rtsp: SocketAddr,
    ) -> Result<(), Error> {
        let bind = self.http_addr();
        let handler = Arc::get_mut(&mut self.handler).ok_or("Pairing service already shared")?;
        handler.sessions = Some(crate::moonlight::Sessions::start(
            (bind, handler.https_port),
            rtsp,
            handler.authority.clone(),
            network,
            &handler.pairing,
            handler.stopping.clone(),
            None,
        )?);
        Ok(())
    }

    #[cfg(moonlight_host)]
    pub fn enable_parallel_streaming(
        &mut self,
        network: &streaming_host_services::PluginNetwork,
        rtsp: SocketAddr,
    ) -> Result<(), Error> {
        let mut bind = self.http_addr();
        if rtsp.ip() != bind.ip() {
            return Err("Parallel media must use the console interface".into());
        }
        if rtsp.port() != 0 {
            bind.set_port(
                rtsp.port()
                    .checked_sub(21)
                    .ok_or("Invalid parallel media port")?,
            );
        }
        let handler = Arc::get_mut(&mut self.handler).ok_or("Pairing service already shared")?;
        if !handler.pairing.has_parallel_target()
            || handler.sessions.is_none()
            || handler.parallel.is_some()
        {
            return Err("Parallel target unavailable or already started".into());
        }
        handler.parallel = Some(crate::moonlight::Sessions::start(
            (bind, handler.https_port),
            rtsp,
            handler.authority.clone(),
            network,
            &handler.pairing,
            handler.stopping.clone(),
            handler.sessions.as_deref(),
        )?);
        Ok(())
    }

    pub fn http_addr(&self) -> SocketAddr {
        self.http.local_addr()
    }
    pub(crate) fn set_qr_port(&mut self, port: u16) -> Result<(), Error> {
        Arc::get_mut(&mut self.handler)
            .ok_or("pairing service already started")?
            .qr_port = Some(port);
        Ok(())
    }

    pub fn https_addr(&self) -> SocketAddr {
        self.https.local_addr()
    }

    /// Blocks for one HTTP connection, including any wait for operator approval.
    pub fn serve_http(&self) -> Result<(), Error> {
        let logger = streaming_host_module_state::diagnostic_logger(crate::log_owner::core());
        let result = self
            .http
            .accept()
            .map_err(Error::from)
            .and_then(|(peer, wire)| self.handler.serve_http(peer.ip(), wire, &logger));
        complete_connection(&logger, result)
    }

    pub fn serve_https(&self) -> Result<(), Error> {
        let logger = streaming_host_module_state::diagnostic_logger(crate::log_owner::core());
        let result = self
            .https
            .accept()
            .map_err(Error::from)
            .and_then(|(peer, wire)| self.handler.serve_https(peer.ip(), wire, &logger));
        complete_connection(&logger, result)
    }
}

// Versioned aliases enter the same authentication, hook and audit path as
// stock operations. A stale client must never fall through to a normal launch.
fn launch_route(path: &str) -> (&str, Option<(&str, &str)>) {
    if let Some(parts) = path.strip_prefix('/')
        && let Some((namespace, rest)) = parts.split_once('/')
        && namespace
            .rsplit_once("-v")
            .is_some_and(|(id, v)| !id.is_empty() && v.parse::<u16>().is_ok())
        && let Some((value, op)) = rest.split_once('/')
        && matches!(op, "launch" | "resume" | "serverinfo" | "cancel")
    {
        return (
            match op {
                "launch" => "/launch",
                "resume" => "/resume",
                "cancel" => "/cancel",
                _ => "/serverinfo",
            },
            Some((namespace, value)),
        );
    }
    (path, None)
}

#[cfg(moonlight_host)]
fn connection_client(pairing: &Pairing, leaf: Option<&[u8]>) -> String {
    // Diagnostic only. Never authorize a request from this snapshot or trust
    // a caller-supplied device name, ID, alias or certificate subject.
    let Some(cert) = leaf else {
        return "no TLS client certificate".into();
    };
    match pairing.host.trusted(cert) {
        Ok(false) => return "unpaired or disabled client".into(),
        Err(_) => return "client verification unavailable".into(),
        Ok(true) => {}
    }
    let id = data_encoding::HEXLOWER.encode(&crate::moonlight::certificate_id(cert)[..6]);
    let record = pairing.device_record(cert);
    let name = match &record {
        Ok(value) => value["name"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("unnamed"),
        Err(_) => "name unavailable",
    };
    format!(
        "paired device={:?} id={id}",
        name.chars().take(80).collect::<String>()
    )
}

#[cfg(all(test, moonlight_host))]
#[test]
fn moonlight_connection_identifies_only_paired_devices() {
    let (_db, pairing) = crate::tests::moonlight_pairing_fixture();
    let cert = b"private fixture certificate";
    assert_eq!(
        connection_client(&pairing, None),
        "no TLS client certificate"
    );
    assert_eq!(
        connection_client(&pairing, Some(cert)),
        "unpaired or disabled client"
    );
    pairing
        .host
        .trust(cert, Some("Living room\nforged line"))
        .unwrap();
    let label = connection_client(&pairing, Some(cert));
    assert!(label.contains("Living room"), "{label}");
    assert!(label.contains("id="));
    assert_eq!(label.lines().count(), 1);
    assert!(!label.contains("private fixture"));
}

impl PairingHandler {
    pub(crate) fn serve_http(
        &self,
        peer: IpAddr,
        wire: Box<dyn TcpConnection>,
        logger: &Logger,
    ) -> Result<Decision, Error> {
        self.serve(peer, Transport::Http(wire), logger)
    }

    pub(crate) fn serve_https(
        &self,
        peer: IpAddr,
        mut wire: Box<dyn TcpConnection>,
        logger: &Logger,
    ) -> Result<Decision, Error> {
        let mut tls = ServerConnection::new(self.tls.clone())?;
        while tls.is_handshaking() {
            if tls.complete_io(&mut wire)? == (0, 0) {
                return Ok(Decision::fulfilled());
            }
        }
        self.serve(
            peer,
            Transport::Https(Box::new(StreamOwned::new(tls, wire))),
            logger,
        )
    }

    fn serve(&self, peer: IpAddr, mut wire: Transport, logger: &Logger) -> Result<Decision, Error> {
        let refused = |reason: &str, audit_id: Option<u64>| {
            let mut warning = Warning::new(
                "Moonlight request refused",
                reason,
                "The request is refused. The listener remains available.",
            )
            .for_operation("web.moonlight", FailureAction::FailOperation);
            warning.audit_id = audit_id;
            Decision::explained(logger, warning)
        };
        let RequestData {
            metadata,
            target,
            source,
            body,
            condition,
        } = match read_target(wire.io(), &self.pairing.protocol) {
            Ok(Some(target)) => target,
            Ok(None) => return Ok(Decision::fulfilled()),
            Err(RequestReadError::InvalidFraming) => {
                return self.refuse(
                    wire,
                    400,
                    Condition::new(ReasonCode::HttpInvalidRequest)
                        .with_error("The request framing was invalid"),
                    HostEvidence::VerifiedSecurityViolation,
                    RefusalSubject::Framing,
                    refused,
                );
            }
            Err(RequestReadError::Transport(error)) => return Err(error.into()),
        };
        if self.pairing.discovery_only
            && !matches!(&source,
            streaming_host_sdk::client::Source::Get(path) if path == "/serverinfo")
        {
            wire.reply(403, "Waiting for a desktop", "")?;
            return Ok(refused(
                "Only discovery is available before desktop handoff",
                None,
            ));
        }
        #[cfg(moonlight_host)]
        if let Some(pin) = self.pairing.greeter_client {
            let allowed = match &source {
                streaming_host_sdk::client::Source::Get(path) if path == "/serverinfo" => true,
                streaming_host_sdk::client::Source::Get(path)
                    if matches!(
                        path.as_str(),
                        "/launch" | "/resume" | "/applist" | "/cancel"
                    ) || (path == "/appasset" && self.pairing.deferred_library()) =>
                {
                    wire.leaf().is_ok_and(|leaf| {
                        pin.permits(leaf) && self.pairing.host.trusted(leaf).unwrap_or(false)
                    })
                }
                _ => false,
            };
            if !allowed {
                wire.reply(403, "Unavailable on the sign-in display", "")?;
                return Ok(refused("Request outside the sign-in display grant", None));
            }
        }
        #[cfg(moonlight_host)]
        let mut launch = None;
        let incoming = Incoming {
            context: &crate::client::hooks::RequestContext::new(),
            ip: peer.to_canonical(),
            transport: &wire,
            target: &target,
        };
        // A parameterized extension route must never receive a USB upgrade.
        #[cfg(moonlight_host)]
        if matches!(&source, streaming_host_sdk::client::Source::Get(path) if path == usbip::PATH) {
            let result = self.observed_dispatch(incoming, || self.authorize_usbip(incoming));
            return self.reply_usbip(wire, result, logger);
        }
        {
            // An extension template cannot shadow a bound launch alias.
            #[cfg(moonlight_host)]
            let bound = launch_route(target.split('?').next().unwrap_or_default())
                .1
                .is_some_and(|(namespace, _)| self.pairing.extensions.binding(namespace).is_some());
            #[cfg(not(moonlight_host))]
            let bound = false;
            if !bound && let Some((_, route)) = self.pairing.protocol.route(&source) {
                let result =
                    self.dispatch_extension(incoming, source, &route.operation, &body, metadata);
                return self.reply_extension(wire, result, condition.as_deref(), logger);
            }
        }
        #[cfg(moonlight_host)]
        let mut cover = None;
        #[cfg(moonlight_host)]
        let mut probe = None;
        #[cfg(moonlight_host)]
        let attempt = match launch_route(target.split('?').next().unwrap_or_default()).0 {
            route @ ("/launch" | "/resume") => {
                let id = incoming.context.log_id();
                let client = connection_client(&self.pairing, wire.leaf().ok());
                let app = target.split_once('?').and_then(|(_, query)| {
                    form_urlencoded::parse(query.as_bytes()).find_map(|(key, value)| {
                        matches!(key.as_ref(), "appid" | "pairedSessionApp")
                            .then(|| value.parse::<u32>().ok())
                            .flatten()
                    })
                });
                let app = app.map_or(String::new(), |id| format!(" requested_app_id={id}"));
                let label = format!(
                    "Moonlight connection #{id}: {route} from {} {client}{app}",
                    incoming.ip
                );
                let _ = logger.info(format!("{label}; request received"));
                Some((label, Instant::now()))
            }
            _ => None,
        };
        let result = self.observed_dispatch(incoming, || {
            self.dispatch(
                incoming,
                #[cfg(moonlight_host)]
                &mut launch,
                #[cfg(moonlight_host)]
                &mut cover,
                #[cfg(moonlight_host)]
                &mut probe,
            )
        });
        #[cfg(moonlight_host)]
        let refused = |reason: &str, audit_id| match &attempt {
            Some((label, start)) => refused(
                &format!("{label} after {} ms: {reason}", start.elapsed().as_millis()),
                audit_id,
            ),
            None => refused(reason, audit_id),
        };
        match result {
            Ok(xml) => {
                #[cfg(moonlight_host)]
                if let Some(probe) = probe {
                    match probe {
                        ProbeReply::Bandwidth => {
                            let sessions =
                                self.sessions.as_ref().expect("probe requires streaming");
                            let Some(permit) = sessions.try_calibration() else {
                                let decision = Decision::explained(
                                    logger,
                                    Warning::new(
                                        "PyroWave calibration is unavailable",
                                        "A stream or another calibration owns the session slot",
                                        "The client can retry when the host is idle",
                                    )
                                    .for_operation(
                                        "pyrowave.calibration",
                                        FailureAction::FailOperation,
                                    ),
                                );
                                wire.reply_probe_bad_request()?;
                                return Ok(decision);
                            };
                            if let Err(error) = wire.reply_bandwidth(permit.cancelled()) {
                                let _ = logger.log_warning(
                                    "PyroWave bandwidth calibration stopped",
                                    "The probe was cancelled or the client connection failed",
                                    "The client can retry calibration; streaming remains available",
                                );
                                return Err(error.into());
                            }
                        }
                        ProbeReply::RateLimited => {
                            let decision = Decision::explained(
                                logger,
                                Warning::new(
                                    "PyroWave bandwidth probe was rate limited",
                                    "The paired client exceeded its probe quota",
                                    "The calibration sample is unavailable until the quota resets",
                                )
                                .for_operation(
                                    "pyrowave.calibration",
                                    FailureAction::FailOperation,
                                ),
                            );
                            wire.reply_probe_limit()?;
                            return Ok(decision);
                        }
                        ProbeReply::Invalid => {
                            let decision = Decision::explained(logger, Warning::new(
                                "PyroWave UDP calibration request was invalid",
                                "The requested probe parameters were malformed or outside their limits",
                                "The client can retry calibration with valid parameters",
                            ).for_operation("pyrowave.calibration", FailureAction::FailOperation));
                            wire.reply_probe_bad_request()?;
                            return Ok(decision);
                        }
                        ProbeReply::Udp(request) => {
                            let sessions =
                                self.sessions.as_ref().expect("probe requires streaming");
                            let Some(permit) = sessions.try_calibration() else {
                                let decision = Decision::explained(
                                    logger,
                                    Warning::new(
                                        "PyroWave calibration is unavailable",
                                        "A stream or another calibration owns the session slot",
                                        "The client can retry when the host is idle",
                                    )
                                    .for_operation(
                                        "pyrowave.calibration",
                                        FailureAction::FailOperation,
                                    ),
                                );
                                wire.reply_probe_bad_request()?;
                                return Ok(decision);
                            };
                            let peer = peer.to_canonical();
                            let local = match sessions.calibration_local_ip(peer) {
                                Ok(local) => local,
                                Err(_) => {
                                    let decision = Decision::explained(logger, Warning::new(
                                        "PyroWave UDP calibration failed",
                                        "The host could not determine its route to the paired client",
                                        "The client can retry calibration; streaming remains available",
                                    ).for_operation("pyrowave.calibration", FailureAction::FailOperation));
                                    wire.reply_probe_internal_error()?;
                                    return Ok(decision);
                                }
                            };
                            let mut announced = false;
                            let result = crate::moonlight::calibration::run(
                                &request,
                                local,
                                peer,
                                permit.cancelled(),
                                logger,
                                |port| {
                                    write!(
                                        wire.io(),
                                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nCache-Control: no-store\r\nConnection: close\r\nX-PyroWave-Udp-Port: {port}\r\n\r\n"
                                    )?;
                                    wire.io().flush()?;
                                    announced = true;
                                    Ok(())
                                },
                            );
                            match result {
                                Ok(result) => {
                                    let fields = format!(
                                        "<expected>{}</expected><sent>{}</sent><elapsedMs>{}</elapsedMs><sendRetries>{}</sendRetries><lastSendError>{}</lastSendError>",
                                        result.expected,
                                        result.sent,
                                        result.elapsed_ms,
                                        result.send_retries,
                                        result.last_send_error
                                    );
                                    if announced {
                                        write!(
                                            wire.io(),
                                            "<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"200\">{fields}</root>"
                                        )?;
                                        wire.finish_probe_stream()?;
                                    } else {
                                        wire.reply(200, "OK", &fields)?;
                                    }
                                }
                                Err(_) => {
                                    let decision = Decision::explained(logger, Warning::new(
                                        "PyroWave UDP calibration failed",
                                        "The probe could not complete its handshake or transfer",
                                        "The client can retry calibration; streaming remains available",
                                    ).for_operation("pyrowave.calibration", FailureAction::FailOperation));
                                    if announced {
                                        wire.io().write_all(b"<?xml version=\"1.0\"?><root status_code=\"500\" status_message=\"UDP probe failed\"/>")?;
                                        wire.finish_probe_stream()?;
                                    } else {
                                        wire.reply_probe_internal_error()?;
                                    }
                                    return Ok(decision);
                                }
                            }
                        }
                    }
                    return Ok(Decision::fulfilled());
                }
                #[cfg(moonlight_host)]
                if let Some(cover) = cover {
                    match cover {
                        AssetReply::Found(cover) => wire.reply_cover(cover)?,
                        AssetReply::Missing => wire.missing_cover()?,
                    }
                    return Ok(Decision::fulfilled());
                }
                wire.reply(200, "OK", &xml)?;
                #[cfg(moonlight_host)]
                if let Some(reply) = launch {
                    reply.sent();
                    if let Some((label, start)) = attempt {
                        let _ = logger.info(format!(
                            "{label}; reply sent after {} ms",
                            start.elapsed().as_millis()
                        ));
                    }
                }
            }
            #[cfg(moonlight_host)]
            Err(Failure::Terminated(message)) => {
                wire.reply(
                    410,
                    message,
                    "<resume>0</resume><gamesession>0</gamesession>",
                )?;
                return Ok(Decision::fulfilled());
            }
            Err(Failure::Invalid) => {
                let decision = refused("The pairing request was invalid", None);
                wire.reply(400, "Invalid pairing request", "")?;
                return Ok(decision);
            }
            Err(Failure::Conflict) => {
                let decision = refused("The pairing attempt expired or arrived out of order", None);
                wire.reply(
                    409,
                    "Pairing attempt expired or out of order",
                    "<paired>0</paired>",
                )?;
                return Ok(decision);
            }
            Err(Failure::Internal(error)) => {
                wire.reply(500, "Pairing service unavailable", "<paired>0</paired>")?;
                return Err(error);
            }
            #[cfg(moonlight_host)]
            Err(Failure::DesktopWorker(detail)) => {
                let evidence = required_route("Independent desktop worker", &detail);
                return self.refuse(
                    wire,
                    404,
                    Condition::new(ReasonCode::StreamTargetUnavailable).with_error(detail),
                    evidence,
                    RefusalSubject::DesktopWorker,
                    refused,
                );
            }
            #[cfg(moonlight_host)]
            Err(Failure::StreamPrerequisite {
                route,
                cause,
                source,
            }) => {
                return self.refuse(
                    wire,
                    500,
                    Condition::new(ReasonCode::StreamPrerequisiteUnavailable).with_error(cause),
                    required_route(route, cause),
                    RefusalSubject::Launch(Some(source)),
                    refused,
                );
            }
            Err(failure) => {
                let (status, reason, detail, evidence, subject) = match failure {
                    Failure::PairingDisabled => (
                        403,
                        ReasonCode::AuthorizationDenied,
                        "The operator disabled new pairings on this host",
                        HostEvidence::VerifiedSecurityViolation,
                        RefusalSubject::Pairing,
                    ),
                    Failure::Deny(reason, detail) => (
                        401,
                        reason,
                        detail,
                        HostEvidence::VerifiedSecurityViolation,
                        RefusalSubject::Pairing,
                    ),
                    #[cfg(moonlight_host)]
                    Failure::Forbidden(detail) => (
                        403,
                        ReasonCode::AuthorizationDenied,
                        detail,
                        HostEvidence::VerifiedSecurityViolation,
                        RefusalSubject::Launch(None),
                    ),
                    #[cfg(moonlight_host)]
                    Failure::InvalidLaunch(detail) => (
                        400,
                        ReasonCode::HttpInvalidRequest,
                        detail,
                        HostEvidence::VerifiedSecurityViolation,
                        RefusalSubject::Launch(None),
                    ),
                    #[cfg(moonlight_host)]
                    Failure::StreamCapacity(detail) => (
                        409,
                        ReasonCode::StreamCapacityExhausted,
                        detail,
                        required_route("Desktop session slot", detail),
                        RefusalSubject::Launch(None),
                    ),
                    #[cfg(moonlight_host)]
                    Failure::StreamTargetUnavailable(detail) => (
                        404,
                        ReasonCode::StreamTargetUnavailable,
                        detail,
                        required_route("Requested Moonlight launch or resume target", detail),
                        RefusalSubject::Launch(None),
                    ),
                    _ => unreachable!("ordinary HTTP outcomes handled above"),
                };
                return self.refuse(
                    wire,
                    status,
                    Condition::new(reason).with_error(detail),
                    evidence,
                    subject,
                    refused,
                );
            }
        }
        Ok(Decision::fulfilled())
    }

    fn refuse(
        &self,
        wire: Transport,
        status: u16,
        condition: Condition,
        evidence: HostEvidence,
        subject: RefusalSubject,
        warn: impl FnOnce(&str, Option<u64>) -> Decision,
    ) -> Result<Decision, Error> {
        let extension = matches!(&subject, RefusalSubject::Extension);
        let (origin, fields, source): (_, String, Option<Error>) = match subject {
            RefusalSubject::Extension => ("Paired client action", String::new(), None),
            RefusalSubject::Framing => ("Moonlight HTTP", String::new(), None),
            RefusalSubject::Pairing => ("Moonlight pairing", "<paired>0</paired>".into(), None),
            #[cfg(moonlight_host)]
            RefusalSubject::DesktopWorker => {
                let detail =
                    crate::moonlight::escape(condition.error.as_deref().unwrap_or_default());
                let desktop_fields =
                    format!("<gamesession>0</gamesession><status_detail>{detail}</status_detail>");
                ("Moonlight launch", desktop_fields, None)
            }
            #[cfg(moonlight_host)]
            RefusalSubject::Launch(source) => (
                "Moonlight launch",
                "<gamesession>0</gamesession>".into(),
                source,
            ),
        };
        let cause = condition
            .error
            .clone()
            .unwrap_or_else(|| condition.reason.summary().into());
        // Only the host's single-use callback authorizes this wire reply.
        let (send, recv) = mpsc::channel();
        let mut request = self.authority.manage_request(move |action| {
            let fields = format!("{fields}<audit_id>{}</audit_id>", action.audit_id().get());
            if extension {
                let _ = send.send((action, wire.text(status, "", Some(action.audit_id().get()))));
                return;
            }
            let _ = send.send((
                action,
                wire.reply(status, action.reason().as_str(), &fields),
            ));
        });
        let receipt = request.assess(Origin::component(origin), condition, evidence);
        let decision = warn(&cause, Some(receipt.audit_id.get()));
        let (action, delivery) = recv.try_recv()?;
        if let Some(source) = source.or_else(|| delivery.err().map(Error::from)) {
            return Err(Box::new(RefusedRequest {
                denial: NetworkError::Denied {
                    reason: action.reason().as_str(),
                    audit_id: action.audit_id().get(),
                },
                source,
            }));
        }
        Ok(decision)
    }

    fn dispatch(
        &self,
        incoming: Incoming<'_>,
        #[cfg(moonlight_host)] launch: &mut Option<crate::moonlight::LaunchReply>,
        #[cfg(moonlight_host)] cover: &mut Option<AssetReply>,
        #[cfg(moonlight_host)] probe: &mut Option<ProbeReply>,
    ) -> Result<String, Failure> {
        let Incoming {
            ip,
            transport,
            target,
            ..
        } = incoming;
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        #[cfg(moonlight_host)]
        let delegated = self
            .sessions
            .as_ref()
            .and_then(|sessions| sessions.launcher_client(ip, transport.leaf().ok()?, path));
        #[cfg(not(moonlight_host))]
        let delegated: Option<Arc<[u8]>> = None;
        let client_certificate = || match delegated.as_deref() {
            Some(owner) => Ok(owner),
            None => transport.leaf(),
        };
        #[cfg(moonlight_host)]
        let (path, alias) = launch_route(path);
        #[cfg(moonlight_host)]
        let stream_request = matches!(path, "/launch" | "/resume");
        let mut fields = BTreeMap::new();
        let mut duplicate = false;
        #[cfg(moonlight_host)]
        if let Some((namespace, capability)) = alias {
            let Some(binding) = self.pairing.extensions.binding(namespace) else {
                self.pairing
                    .authorize_launch(transport.leaf()?, || Ok(()))?;
                return Err(Failure::StreamTargetUnavailable(
                    "The requested application provider is unavailable",
                ));
            };
            fields.insert(binding.selector.into(), capability.into());
        }
        for (k, v) in form_urlencoded::parse(query.as_bytes()) {
            #[cfg(moonlight_host)]
            if stream_request && let Some(previous) = fields.get_mut(&k) {
                match k.as_ref() {
                    "pairedSessionApp" if path != "/resume" => {}
                    name if self.pairing.extensions.reserved_selector(name) => {
                        return Err(Failure::InvalidLaunch(
                            "An exclusive application selector was repeated",
                        ));
                    }
                    name if self.pairing.protocol.viewer_identifier(name) => {
                        return Err(Failure::InvalidLaunch("The viewer role was repeated"));
                    }
                    name if self.pairing.protocol.required_identifier(name) => {
                        return Err(Failure::InvalidLaunch("A target identifier was repeated"));
                    }
                    name if matches!(
                        name,
                        "appid" | "pairedSessionApp" | "mode" | "rikey" | "rikeyid"
                    ) || cfg!(windows)
                        && self.pairing.protocol.display_identifier(name) =>
                    {
                        return Err(Failure::InvalidLaunch(
                            "A required launch parameter was repeated",
                        ));
                    }
                    // Conflicting preferences follow the same logged fallback
                    // as malformed values. Unused extensions cannot veto launch.
                    "hdrMode" | "gcpersist" | "localAudioPlayMode" if *previous != v => {
                        *previous = std::borrow::Cow::Borrowed("");
                    }
                    _ => {}
                }
                continue;
            }
            if fields.insert(k, v).is_some() {
                duplicate = true;
            }
        }
        #[cfg(moonlight_host)]
        let calibration_path = matches!(path, "/pyrowave-udp-probe" | "/pyrowave-bandwidth-probe")
            && self.sessions.is_some();
        #[cfg(not(moonlight_host))]
        let calibration_path = false;
        if duplicate && !calibration_path {
            return Err(Failure::Invalid);
        }
        #[cfg(moonlight_host)]
        let worker_entry: Option<Option<(streaming_host_sdk::client::Entry, String)>> = None;
        #[cfg(all(moonlight_host, any(windows, target_os = "linux", test)))]
        let mut worker_entry = worker_entry;
        #[cfg(all(moonlight_host, any(windows, target_os = "linux", test)))]
        if let Some(broker) = &self.pairing.extensions.broker
            && fields
                .get(broker.selector)
                .is_some_and(|s| s == broker.capability)
            && (stream_request || matches!(path, "/serverinfo" | "/cancel") && alias.is_some())
        {
            let leaf = client_certificate()?;
            self.pairing.authorize_launch(leaf, || Ok(()))?;
            if fields.keys().any(|k| {
                k != broker.selector && crate::moonlight::extensions::selector_version(k).is_some()
            }) {
                return Err(Failure::InvalidLaunch(
                    "Conflicting exclusive desktop selectors",
                ));
            }
            let sessions = self
                .sessions
                .as_ref()
                .ok_or(Failure::StreamTargetUnavailable("Streaming is offline"))?;
            if stream_request {
                let mut reply = broker.launch(
                    &self.pairing,
                    sessions,
                    ip,
                    leaf,
                    &fields,
                    crate::moonlight::worker::LaunchMode {
                        resume: path == "/resume",
                        hosted: delegated.is_some(),
                    },
                )?;
                let xml = std::mem::take(&mut reply.xml);
                *launch = Some(reply);
                return Ok(xml);
            }
            if path == "/cancel" {
                broker.cancel(&self.pairing, ip, leaf, &fields)?;
                return Ok("<cancel>1</cancel>".into());
            }
            worker_entry = Some(broker.current(leaf));
        }
        #[cfg(moonlight_host)]
        if path == "/cancel" && (alias.is_some() || fields.contains_key("workerGeneration")) {
            // Never downgrade a worker-specific request to a console cancellation.
            return Err(Failure::Invalid);
        }
        #[cfg(moonlight_host)]
        let (worker_entry, worker_generation) = match worker_entry {
            Some(Some((entry, generation))) => (Some(Some(entry)), Some(generation)),
            other => (other.map(|_| None), None),
        };
        #[cfg(moonlight_host)]
        let selected = {
            let ext = &self.pairing.extensions;
            let parallel = ext
                .parallel
                .is_some_and(|b| fields.contains_key(b.selector));
            if path == "/serverinfo" && alias.is_some() && worker_entry.is_none() {
                self.pairing
                    .authorize_launch(transport.leaf()?, || Ok(()))?;
                if !parallel && !alias.is_some_and(|(namespace, _)| ext.is_target(namespace)) {
                    return Err(Failure::Invalid);
                }
                ext.exclusive(&fields)?;
            }
            if parallel
                && (stream_request || matches!(path, "/serverinfo" | "/cancel") && alias.is_some())
            {
                self.pairing
                    .authorize_launch(transport.leaf()?, || Ok(()))?;
                Some(
                    self.parallel
                        .as_ref()
                        .ok_or(Failure::StreamTargetUnavailable(
                            "The independent streaming target is offline",
                        ))?,
                )
            } else {
                self.sessions.as_ref()
            }
        };
        let get = |name: &str| fields.get(name).map(|v| v.as_ref()).ok_or(Failure::Invalid);
        let host = &self.pairing.host;
        let client_for = |cert: Option<&[u8]>| {
            self.pairing
                .request_client(cert, path, |key| fields.get(key).map(|v| v.as_ref()))
        };
        match path {
            #[cfg(moonlight_host)]
            "/launch" | "/resume" if self.sessions.is_none() => {
                let leaf = transport.leaf()?;
                self.pairing.authorize_launch(leaf, || {
                    Err(Failure::StreamTargetUnavailable(
                        "The streaming service is not active",
                    ))
                })
            }
            #[cfg(moonlight_host)]
            "/pyrowave-udp-probe" if self.sessions.is_some() => {
                let leaf = transport.leaf()?;
                if !host.trusted(leaf)? {
                    return Err(Failure::Deny(
                        ReasonCode::AuthInvalid,
                        "Unpaired TLS certificate",
                    ));
                }
                if duplicate {
                    *probe = Some(ProbeReply::Invalid);
                    return Ok(String::new());
                }
                let parsed =
                    (|| -> Result<crate::moonlight::calibration::ProbeRequest, Failure> {
                        let parse = |name: &str| -> Result<u32, Failure> {
                            let text = get(name)?;
                            if text.is_empty()
                                || text.len() > 7
                                || !text.bytes().all(|b| b.is_ascii_digit())
                            {
                                return Err(Failure::Invalid);
                            }
                            text.parse().map_err(|_| Failure::Invalid)
                        };
                        let handshake = fields.get("handshake").map_or("0", |v| v.as_ref());
                        let handshake = match handshake {
                            "0" => false,
                            "1" => true,
                            _ => return Err(Failure::Invalid),
                        };
                        let burst = fields.contains_key("fps") || fields.contains_key("pacekbps");
                        let request = crate::moonlight::calibration::ProbeRequest {
                            kbps: parse("kbps")?,
                            port: u16::try_from(parse("port")?).map_err(|_| Failure::Invalid)?,
                            packet_size: u16::try_from(parse("packetsize")?)
                                .map_err(|_| Failure::Invalid)?,
                            token: get("token")?.to_string(),
                            handshake,
                            fps: if burst {
                                u16::try_from(parse("fps")?).map_err(|_| Failure::Invalid)?
                            } else {
                                0
                            },
                            pace_kbps: if burst { parse("pacekbps")? } else { 0 },
                        };
                        request.validate().map_err(|_| Failure::Invalid)?;
                        Ok(request)
                    })();
                *probe = Some(match parsed {
                    Ok(request) => ProbeReply::Udp(request),
                    Err(_) => ProbeReply::Invalid,
                });
                Ok(String::new())
            }
            #[cfg(moonlight_host)]
            "/pyrowave-bandwidth-probe" if self.sessions.is_some() => {
                let leaf = transport.leaf()?;
                if !host.trusted(leaf)? {
                    return Err(Failure::Deny(
                        ReasonCode::AuthInvalid,
                        "Unpaired TLS certificate",
                    ));
                }
                if duplicate {
                    *probe = Some(ProbeReply::Invalid);
                    return Ok(String::new());
                }
                let now = Instant::now();
                let key = crate::identity::hash(&[leaf]);
                let mut quotas = self
                    .bandwidth_quotas
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                quotas.retain(|_, (start, _)| now.duration_since(*start) < Duration::from_secs(60));
                let allowed = if quotas.len() >= 256 && !quotas.contains_key(&key) {
                    false
                } else {
                    let quota = quotas.entry(key).or_insert((now, 0));
                    if quota.1 >= 8 {
                        false
                    } else {
                        quota.1 += 1;
                        true
                    }
                };
                *probe = Some(if allowed {
                    ProbeReply::Bandwidth
                } else {
                    ProbeReply::RateLimited
                });
                Ok(String::new())
            }
            #[cfg(moonlight_host)]
            "/applist" | "/appasset" | "/launch" | "/cancel" | "/resume"
                if self.sessions.is_some() =>
            {
                let sessions = selected.expect("streaming enabled");
                let leaf = client_certificate()?;
                if matches!(path, "/launch" | "/resume") {
                    let mut reply = sessions.reserve(
                        &self.pairing,
                        ip,
                        leaf,
                        &fields,
                        path == "/resume",
                        incoming.context,
                    )?;
                    let xml = std::mem::take(&mut reply.xml);
                    *launch = Some(reply);
                    return Ok(xml);
                }
                if path == "/cancel" {
                    if !host.trusted(leaf)? {
                        return Err(Failure::Deny(
                            ReasonCode::AuthInvalid,
                            "Unpaired TLS certificate",
                        ));
                    }
                    let client = client_for(Some(leaf))?;
                    sessions.request_cancel(
                        &self.pairing,
                        leaf,
                        &client,
                        &fields,
                        incoming.context,
                    )?;
                    return Ok("<cancel>1</cancel>".into());
                }
                if !host.trusted(leaf)? {
                    return Err(Failure::Deny(
                        ReasonCode::AuthInvalid,
                        "Unpaired TLS certificate",
                    ));
                }
                let client = client_for(Some(leaf))?;
                let profile = &client.profile;
                let grants = profile.policy.grants();
                match path {
                    "/applist" => {
                        sessions.app_list(&self.pairing, profile, leaf, delegated.is_some())
                    }
                    "/appasset" => {
                        if !grants.catalog() {
                            return Err(Failure::Forbidden(
                                "The paired client lacks application library access",
                            ));
                        }
                        let target = sessions
                            .resolve_target(
                                &self.pairing,
                                profile,
                                &fields,
                                crate::moonlight::certificate_id(leaf),
                                None,
                                None,
                            )?
                            .ok_or(Failure::Invalid)?;
                        if target.id == 0 {
                            return Err(Failure::Invalid);
                        }
                        *cover =
                            Some(match sessions.app_cover(&self.pairing, &target, profile)? {
                                Some(cover) => AssetReply::Found(cover),
                                None => AssetReply::Missing,
                            });
                        Ok(String::new())
                    }
                    _ => unreachable!("session actions handled above"),
                }
            }
            "/serverinfo" => {
                let paired = if matches!(transport, Transport::Https(_)) {
                    if !host.trusted(client_certificate()?)? {
                        return Err(Failure::Deny(
                            ReasonCode::AuthInvalid,
                            "Unpaired TLS certificate",
                        ));
                    }
                    1
                } else {
                    0
                };
                let name = self
                    .pairing
                    .config
                    .snapshot()?
                    .value
                    .sunshine_name
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                #[cfg(moonlight_host)]
                let streaming = self.sessions.is_some();
                #[cfg(not(moonlight_host))]
                let streaming = false;
                #[cfg(not(moonlight_host))]
                let current_app: Option<u32> = None;
                #[cfg(moonlight_host)]
                let pyrowave_profiles = self
                    .sessions
                    .as_ref()
                    .map_or(0, |sessions| sessions.pyrowave_profiles(&self.pairing));
                #[cfg(not(moonlight_host))]
                let pyrowave_profiles = 0u32;
                #[cfg(moonlight_host)]
                let standard_profiles = self.sessions.as_ref().map_or(0, |sessions| {
                    sessions.standard_codec_profiles(&self.pairing)
                });
                #[cfg(not(moonlight_host))]
                let standard_profiles = 0;
                let pyrowave_policy = (pyrowave_profiles != 0)
                    .then(|| self.pairing.encoder().pyrowave_policy().ok())
                    .flatten();
                let pyrowave_profiles = if pyrowave_policy.is_some() {
                    pyrowave_profiles
                } else {
                    0
                };
                let (version, codecs) = if streaming {
                    let mut codecs = format!(
                        "<ServerCodecModeSupport>{}</ServerCodecModeSupport>",
                        1 | pyrowave_codec_bits(pyrowave_profiles) | standard_profiles
                    );
                    // Moonlight Qt also checks the legacy HEVC luma-limit field.
                    let max_hevc_luma = if standard_profiles & 0x0000_0100 != 0 {
                        1_869_449_984
                    } else {
                        0
                    };
                    codecs.push_str(&format!(
                        "<MaxLumaPixelsHEVC>{max_hevc_luma}</MaxLumaPixelsHEVC>"
                    ));
                    if paired == 1 && pyrowave_profiles != 0 {
                        let critical = pyrowave_policy
                            .expect("offered policy")
                            .critical_fec_percentage;
                        #[cfg(moonlight_host)]
                        let host_link_mbps = self
                            .sessions
                            .as_ref()
                            .and_then(|sessions| sessions.calibration_local_ip(ip).ok())
                            .map_or(0, |local| {
                                crate::moonlight::routed_link::routed_link_bps(local, ip)
                                    / 1_000_000
                            });
                        #[cfg(not(moonlight_host))]
                        let host_link_mbps = 0;
                        codecs.push_str(&format!("<PyroWaveHostLinkMbps>{host_link_mbps}</PyroWaveHostLinkMbps><PyroWaveBandwidthProbeBytes>33554432</PyroWaveBandwidthProbeBytes><PyroWaveWireBudgetVersion>1</PyroWaveWireBudgetVersion><PyroWaveUdpProbeVersion>1</PyroWaveUdpProbeVersion><PyroWaveUdpHandshakeVersion>1</PyroWaveUdpHandshakeVersion><PyroWaveUdpProbeBurstVersion>1</PyroWaveUdpProbeBurstVersion><PyroWaveCriticalFecPercentage>{critical}</PyroWaveCriticalFecPercentage><PyroWaveMinParityShards>2</PyroWaveMinParityShards>"));
                    }
                    ("7.1.431.-1", codecs)
                } else {
                    ("7.1.431.0", String::new())
                };
                let cert = if paired == 1 {
                    Some(client_certificate()?)
                } else {
                    None
                };
                let client = client_for(cert)?;
                let profile = &client.profile;
                #[cfg(moonlight_host)]
                let current_app = if let Some(entry) = &worker_entry {
                    entry.as_ref().map(|e| e.id)
                } else {
                    selected
                        .zip(cert)
                        .filter(|_| !profile.active)
                        .and_then(|(sessions, cert)| sessions.visible_game(cert))
                };
                let (game, state) = match current_app.filter(|_| profile.policy.grants().catalog())
                {
                    Some(game) => (game, "STREAMING_SERVER_BUSY"),
                    None => (0, "STREAMING_SERVER_FREE"),
                };
                #[cfg(moonlight_host)]
                let (game, state, extension) = if profile.active {
                    let discovery = crate::moonlight::discovery_on(
                        &self.pairing,
                        selected.map(Arc::as_ref),
                        &client,
                        cert,
                        worker_entry,
                    );
                    (discovery.game, discovery.state, discovery.fields)
                } else {
                    (
                        game,
                        state.to_owned(),
                        crate::moonlight::advertisements(&self.pairing),
                    )
                };
                #[cfg(not(moonlight_host))]
                let extension = String::new();
                #[cfg(moonlight_host)]
                let extension = {
                    let grants = profile.policy.grants();
                    if paired == 1
                        && streaming
                        && grants.catalog()
                        && grants.view()
                        && grants.allows(crate::client::access::LAUNCH)
                    {
                        let mut extension = extension;
                        if game != 0
                            && Some(game) == current_app
                            && let Some(generation) = worker_generation
                        {
                            extension.push_str(&format!(
                                "<WorkerGeneration>{generation}</WorkerGeneration>"
                            ));
                        }
                        extension
                            + &self
                                .pairing
                                .extensions
                                .suggestions(self.parallel.is_some(), &client.uuid())
                    } else {
                        extension
                    }
                };
                let session_control = if paired == 1 && streaming && profile.policy.grants().view()
                {
                    "<VibeshinePairedSessionControl>1</VibeshinePairedSessionControl>"
                } else {
                    ""
                };
                let phone = if let Some(port) = self.qr_port
                    && paired == 0
                    && self.pairing.qr_allowed()
                {
                    let fingerprint =
                        data_encoding::HEXLOWER.encode(&crate::identity::hash(&[&host.cert]));
                    format!(
                        "<PairingQRVersion>1</PairingQRVersion><PairingQRPort>{port}</PairingQRPort><PairingQRCert>{fingerprint}</PairingQRCert>"
                    )
                } else {
                    String::new()
                };
                Ok(format!(
                    "<hostname>{name}</hostname><uniqueid>{}</uniqueid><appversion>{version}</appversion><GfeVersion>3.23.0.74</GfeVersion><ExternalPort>{}</ExternalPort><HttpsPort>{}</HttpsPort><PairStatus>{paired}</PairStatus><currentgame>{game}</currentgame><state>{state}</state>{codecs}{session_control}{extension}{phone}<mac>00:00:00:00:00:00</mac>",
                    host.id, self.http_port, self.https_port
                ))
            }
            "/unpair" => {
                if matches!(transport, Transport::Https(_)) {
                    let certificate = transport.leaf()?;
                    self.pairing.forget(certificate)?;
                }
                Ok("<paired>0</paired>".into())
            }
            "/pair" => {
                let id = get("uniqueid")?;
                if id.is_empty()
                    || id.len() > 128
                    || !id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                {
                    return Err(Failure::Invalid);
                }
                let client = Client {
                    ip,
                    id: id.to_owned(),
                };
                let mut commands = [
                    "phrase",
                    "clientchallenge",
                    "serverchallengeresp",
                    "clientpairingsecret",
                ]
                .into_iter()
                .filter(|k| fields.contains_key(*k));
                let command = commands.next().ok_or(Failure::Invalid)?;
                if commands.next().is_some() {
                    return Err(Failure::Invalid);
                }
                let value = get(command)?;
                let fields = match (command, value) {
                    ("phrase", "pairchallenge") => {
                        self.pairing.confirm(&client, transport.leaf()?)?;
                        String::new()
                    }
                    ("phrase", "getservercert") => self.pairing.begin(
                        client,
                        get("salt")?,
                        get("clientcert")?,
                        self.pairing
                            .protocol
                            .proof_field()
                            .and_then(|k| fields.get(k))
                            .map(|v| v.as_ref()),
                        &self.stopping,
                    )?,
                    ("phrase", _) => return Err(Failure::Invalid),
                    _ => self.pairing.advance(&client, command, value)?,
                };
                Ok(format!("<paired>1</paired>{fields}"))
            }
            _ => Err(Failure::Invalid),
        }
    }
}

// The original record clients look at bits 23..26. Current clients start at
// bit 27 and use that base bit to disambiguate the transitional layout.
pub(crate) fn pyrowave_codec_bits(profiles: u32) -> u32 {
    let legacy = profiles & 0x0780_0000;
    if legacy & 0x0080_0000 == 0 {
        legacy
    } else {
        legacy | (legacy << 4)
    }
}

#[cfg(moonlight_host)]
fn required_route(name: &str, detail: &str) -> HostEvidence {
    HostEvidence::Fallbacks(streaming_host_services::FallbackAssessment::Complete(vec![
        streaming_host_services::FallbackCandidate {
            name: name.into(),
            status: streaming_host_services::FallbackStatus::Failed(detail.into()),
        },
    ]))
}

struct RequestData {
    metadata: metadata::Received,
    target: String,
    source: streaming_host_sdk::client::Source,
    body: Vec<u8>,
    condition: Option<String>,
}

fn read_target(
    reader: impl Read,
    protocol: &crate::client::Adapter,
) -> Result<Option<RequestData>, RequestReadError> {
    use RequestReadError::InvalidFraming;
    const MAX: usize = 16 * 1024;
    let mut reader = BufReader::new(reader);
    let mut input = (&mut reader).take(MAX as u64);
    let mut data = Vec::new();
    loop {
        if input.read_until(b'\n', &mut data)? == 0 {
            return if data.is_empty() {
                Ok(None)
            } else {
                Err(InvalidFraming)
            };
        }
        if data.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers);
    if !req.parse(&data).map_err(|_| InvalidFraming)?.is_complete() {
        return Err(InvalidFraming);
    }
    let target = req.path.ok_or(InvalidFraming)?.to_owned();
    let mut lengths = req
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("content-length"));
    let size = lengths
        .next()
        .map(|h| {
            if !h.value.iter().all(u8::is_ascii_digit) {
                return Err(InvalidFraming);
            }
            std::str::from_utf8(h.value)
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .ok_or(InvalidFraming)
        })
        .transpose()?;
    if lengths.next().is_some()
        || req
            .headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case("transfer-encoding"))
    {
        return Err(InvalidFraming);
    }
    use streaming_host_sdk::client::Source;
    let path = target.split('?').next().unwrap_or_default().to_owned();
    #[cfg(moonlight_host)]
    if path == usbip::PATH && !usbip::upgrade(&req) {
        return Err(InvalidFraming);
    }
    match req.method {
        Some("GET") if size.unwrap_or(0) == 0 => {
            let condition = req
                .headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case("if-none-match"))
                .and_then(|h| std::str::from_utf8(h.value).ok())
                .and_then(|s| s.strip_prefix('"')?.strip_suffix('"'))
                .map(str::to_owned);
            Ok(Some(RequestData {
                metadata: metadata::Received::parse(req.headers),
                target,
                source: Source::Get(path),
                body: Vec::new(),
                condition,
            }))
        }
        Some(method @ ("POST" | "PUT" | "PATCH" | "DELETE")) => {
            let source = match method {
                "POST" => Source::Post(path),
                "PUT" => Source::Put(path),
                "PATCH" => Source::Patch(path),
                _ => Source::Delete(path),
            };
            let size = if method == "DELETE" {
                Some(size.unwrap_or(0))
            } else {
                size
            };
            let limit = protocol.body_limit(&source).ok_or(InvalidFraming)?;
            let size = size.filter(|n| *n <= limit).ok_or(InvalidFraming)?;
            let mut body = vec![0; size];
            if let Err(e) = reader.read_exact(&mut body) {
                return Err(if e.kind() == io::ErrorKind::UnexpectedEof {
                    InvalidFraming
                } else {
                    e.into()
                });
            }
            Ok(Some(RequestData {
                metadata: metadata::Received::parse(req.headers),
                target,
                source,
                body,
                condition: None,
            }))
        }
        _ => Err(InvalidFraming),
    }
}
