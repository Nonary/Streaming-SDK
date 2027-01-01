//! Managed workers for the two SDK-granted Moonlight listeners.
use crate::{Error, PairingService, http::PairingHandler};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use streaming_host_sdk::logging::{FailureAction, Logger, Warning};
use streaming_host_sdk::network::{NetworkError, PollingTcpServer, TcpConnection};
use streaming_host_sdk::outcome::{Decision, report_violation};
use streaming_host_sdk::trace::Trace;
use streaming_host_services::plugin_cleanup::{CLEANUP_GRACE, warn_within};

/// Resolve the local endpoint of an accepted socket to its current LAN mask.
/// A missing, ambiguous or inactive interface cannot authorize a connection.
pub fn lan_netmask(local: Ipv4Addr) -> Option<Ipv4Addr> {
    let mut masks = if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .filter(|interface| interface.is_oper_up() && !interface.is_p2p())
        .filter_map(|interface| match interface.addr {
            if_addrs::IfAddr::V4(v4) if v4.ip == local => Some(v4.netmask),
            _ => None,
        });
    let mask = masks.next()?;
    masks.all(|other| other == mask).then_some(mask)
}

const IDLE_WAIT: Duration = Duration::from_millis(20);

/// A protocol refusal is only appropriate for bytes received over a usable
/// transport. In particular, rustls also reports record errors as InvalidData.
#[derive(Debug)]
pub(crate) enum RequestReadError {
    InvalidFraming,
    Transport(io::Error),
}

impl From<io::Error> for RequestReadError {
    fn from(error: io::Error) -> Self {
        Self::Transport(error)
    }
}

pub(crate) struct Workers {
    stopping: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    logger: Logger,
}

/// Owns the HTTP and HTTPS listeners. Dropping the layer stops intake, wakes
/// outstanding PIN waits, and bounds the wait for in-flight I/O.
pub struct WebServerLayer {
    handler: Arc<PairingHandler>,
    workers: Workers,
    http: SocketAddr,
    https: SocketAddr,
}

impl PairingService {
    /// Start the managed service on its already authorized listeners.
    pub fn start(self) -> Result<WebServerLayer, Error> {
        self.start_with_logger(streaming_host_module_state::diagnostic_logger(
            crate::log_owner::core(),
        ))
    }

    pub(crate) fn start_with_logger(self, logger: Logger) -> Result<WebServerLayer, Error> {
        let mut layer = WebServerLayer {
            http: self.http_addr(),
            https: self.https_addr(),
            workers: Workers::new(self.handler.stopping.clone(), logger.clone()),
            handler: self.handler,
        };
        let warn_start = |error: &io::Error| {
            let _ = logger.log_warning(
                "Could not start the web listeners",
                &format!("The listener or worker could not start ({})", error.kind()),
                "This web service releases its listeners and can be retried.",
            );
        };
        let http = match self.http.into_polling() {
            Ok(http) => http,
            Err(error) => {
                warn_start(&error);
                layer.workers.retire_listener(self.https);
                return Err(error.into());
            }
        };
        let https = match self.https.into_polling() {
            Ok(https) => https,
            Err(error) => {
                warn_start(&error);
                // Preserve the second listener's startup result even if the
                // first listener blocks or panics while rolling back.
                layer.workers.retire_listener(http);
                return Err(error.into());
            }
        };
        let handler = layer.handler.clone();
        if let Err(error) = layer.workers.start(
            "http",
            layer.http.port(),
            http,
            move |ip, stream, logger| handler.serve_http(ip, stream, logger),
        ) {
            warn_start(&error);
            layer.workers.retire_listener(https);
            return Err(error.into());
        }
        let handler = layer.handler.clone();
        layer
            .workers
            .start(
                "https",
                layer.https.port(),
                https,
                move |ip, stream, logger| handler.serve_https(ip, stream, logger),
            )
            .inspect_err(warn_start)?;
        Ok(layer)
    }
}

impl WebServerLayer {
    pub fn http_addr(&self) -> SocketAddr {
        self.http
    }

    pub fn https_addr(&self) -> SocketAddr {
        self.https
    }
}

impl Workers {
    pub fn new(stopping: Arc<AtomicBool>, logger: Logger) -> Self {
        Self {
            stopping,
            threads: Vec::new(),
            logger,
        }
    }

    pub(crate) fn retire_listener(&mut self, listener: impl Send + 'static) {
        match thread::Builder::new()
            .name("web-rollback".into())
            .spawn(move || drop(listener))
        {
            Ok(worker) => self.threads.push(worker),
            Err(_) => web_cleanup_warning(
                &self.logger,
                "The host could not start the listener rollback worker",
            ),
        }
    }

    pub fn start(
        &mut self,
        protocol: &'static str,
        port: u16,
        listener: Box<dyn PollingTcpServer>,
        serve: impl Fn(IpAddr, Box<dyn TcpConnection>, &Logger) -> Result<Decision, Error>
        + Send
        + Sync
        + 'static,
    ) -> io::Result<()> {
        let serve = Arc::new(serve);
        let trace = Trace::bind(self.logger.owner().unwrap_or(protocol));
        let listener = Arc::new(Mutex::new(listener));
        // Keep discovery and certificate confirmation available even at the
        // maximum live PIN capacity. The admin listener never waits for a PIN.
        let count = if matches!(protocol, "http" | "https") {
            crate::pairing_policy::current().listener_threads()
        } else {
            4
        };
        for n in 0..count {
            let stopping = self.stopping.clone();
            let serve = serve.clone();
            let listener = listener.clone();
            let logger = self.logger.clone();
            let trace = trace.clone();
            let worker = thread::Builder::new()
                .name(format!("vibe-{protocol}-{n}"))
                .spawn(move || {
                    loop {
                        // Only one idle worker polls each listener. Release the
                        // listener before serving a peer or waiting for a PIN.
                        let next = {
                            let mut listener = listener.lock().unwrap();
                            loop {
                                if stopping.load(Ordering::Acquire) {
                                    return;
                                }
                                match listener.try_accept() {
                                    Ok(None) => thread::park_timeout(IDLE_WAIT),
                                    Ok(Some(peer)) => break Ok(peer),
                                    Err(error) => break Err(error),
                                }
                            }
                        };
                        let activity = trace.action(protocol, Duration::from_secs(1));
                        let _scope = activity.enter();
                        let peer = next.as_ref().ok().map(|(peer, _)| *peer);
                        let result = match next {
                            Ok((peer, stream)) => serve(peer.ip(), stream, &logger),
                            Err(e) => Err(e.into()),
                        };
                        let result =
                            finish(&logger, result, peer.map(|peer| (protocol, port, peer)));
                        activity.result(&result);
                        if result.is_err() {
                            thread::park_timeout(IDLE_WAIT);
                        }
                    }
                })?;
            self.threads.push(worker);
        }
        Ok(())
    }
}

pub(crate) fn complete_connection(
    logger: &Logger,
    result: Result<Decision, Error>,
) -> Result<(), Error> {
    finish(logger, result, None)
}

fn finish(
    logger: &Logger,
    result: Result<Decision, Error>,
    context: Option<(&str, u16, SocketAddr)>,
) -> Result<(), Error> {
    match result {
        Ok(decision) => {
            if let Err(reason) = decision.validate() {
                report_violation(
                    logger,
                    "web.connection",
                    reason,
                    "The connection handler returned. The listener continues serving other requests.",
                );
            }
            Ok(())
        }
        Err(error) => {
            log_connection_error(logger, &error, context);
            Err(error)
        }
    }
}

fn tls_reason(error: &rustls::Error) -> String {
    use rustls::Error::*;
    // Never print arbitrary peer-controlled payloads or certificate contents.
    match error {
        AlertReceived(alert) => format!("Peer sent TLS alert {alert:?}"),
        InvalidMessage(rustls::InvalidMessage::InvalidContentType) => {
            "Invalid TLS record type. Check for plain HTTP or an incorrect forwarded port".into()
        }
        InvalidMessage(_) => {
            "Malformed TLS message. Verify the client protocol and destination port".into()
        }
        InvalidCertificate(_) => "TLS client certificate validation failed".into(),
        PeerIncompatible(_) => "No compatible TLS parameters. Check client TLS support".into(),
        DecryptError => "TLS record authentication failed".into(),
        _ => "TLS handshake or record processing failed".into(),
    }
}

fn log_connection_error(logger: &Logger, error: &Error, context: Option<(&str, u16, SocketAddr)>) {
    let network = error.downcast_ref::<NetworkError>().or_else(|| {
        error
            .downcast_ref::<crate::http::RefusedRequest>()
            .map(|refusal| &refusal.denial)
    });
    let (cause, audit_id) = match network {
        Some(NetworkError::Denied { reason, audit_id }) => {
            (crate::network_denial_message(reason), Some(*audit_id))
        }
        Some(NetworkError::Io { source, audit_id }) => (
            format!("Network I/O failed ({})", source.kind()),
            Some(*audit_id),
        ),
        None => (
            match error.downcast_ref::<io::Error>() {
                Some(e)
                    if let Some(tls) = e
                        .get_ref()
                        .and_then(|source| source.downcast_ref::<rustls::Error>()) =>
                {
                    tls_reason(tls)
                }
                Some(e) => format!("Connection I/O failed ({})", e.kind()),
                None if error.is::<rustls::Error>() => "TLS setup failed".into(),
                None => "The web service could not complete the request".into(),
            },
            None,
        ),
    };
    let cause = match context {
        Some((protocol, port, peer)) => {
            format!("{protocol} listener on TCP {port}, peer {peer}: {cause}")
        }
        None => cause,
    };
    let mut warning = Warning::new(
        "Could not serve a web connection",
        &cause,
        "This attempt failed. The listener remains available for other connections.",
    )
    .for_operation("web.connection", FailureAction::FailOperation);
    warning.audit_id = audit_id;
    let _ = logger.record_warning(warning);
}

impl Drop for WebServerLayer {
    fn drop(&mut self) {
        self.handler.pairing.close_server(&self.handler.stopping);
        #[cfg(moonlight_host)]
        for sessions in self
            .handler
            .sessions
            .iter()
            .chain(self.handler.parallel.iter())
        {
            sessions.shutdown();
        }
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        for worker in &self.threads {
            worker.thread().unpark();
        }
        // Join off the lifecycle caller. Even a finished Rust callback can
        // still be executing an OS thread-local destructor.
        let deadline = Instant::now() + CLEANUP_GRACE;
        let workers = std::mem::take(&mut self.threads);
        if workers.is_empty() {
            return;
        }
        let caller = thread::current().id();
        let (send, done) = std::sync::mpsc::channel();
        let logger = self.logger.clone();
        let join = thread::Builder::new()
            .name("web-retirement".into())
            .spawn(move || {
                for worker in workers {
                    if worker.thread().id() != caller && worker.join().is_err() {
                        web_cleanup_warning(&logger, "A web worker panicked during shutdown");
                    }
                }
                let _ = send.send(());
            });
        if join.is_err() {
            web_cleanup_warning(
                &self.logger,
                "The host could not start the web worker reaper",
            );
        } else if done
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_err()
        {
            web_cleanup_warning(
                &self.logger,
                "A web worker exceeded the provider shutdown deadline",
            );
        }
    }
}

fn web_cleanup_warning(logger: &Logger, reason: &'static str) {
    warn_within(
        logger,
        reason,
        "Web worker cleanup was incomplete",
        "The service is stopped. Unfinished connections retire independently.",
        Duration::ZERO,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use streaming_host_sdk::logging::Diagnostic;

    #[test]
    fn connection_warning_keeps_denial_receipt_and_omits_raw_io_detail() {
        let (send, records) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |record| {
            send.send(record.clone()).unwrap();
            Ok(())
        });
        for (error, reason, id) in [
            (
                NetworkError::Denied {
                    reason: "AUTHORIZATION_DENIED",
                    audit_id: 71,
                },
                "Network policy does not permit this operation (AUTHORIZATION_DENIED)",
                71,
            ),
            (
                NetworkError::Io {
                    source: io::Error::other("private detail"),
                    audit_id: 72,
                },
                "Network I/O failed",
                72,
            ),
        ] {
            log_connection_error(&logger, &error.into(), None);
            let Diagnostic::Warning(w) = records.try_recv().unwrap() else {
                panic!("expected warning")
            };
            assert_eq!(w.audit_id, Some(id));
            assert!(w.reason.contains(reason));
            assert!(!w.reason.contains("private detail"));
            assert!(w.outcome.contains("listener remains available"));
        }
    }
}

#[cfg(test)]
mod diagnostics {
    use super::*;
    #[test]
    fn tls_warning_locates_failed_connection_without_raw_error_text() {
        let (tx, rx) = std::sync::mpsc::channel();
        let logger = Logger::new(move |w| {
            tx.send(w.clone()).unwrap();
            Ok(())
        });
        let err = io::Error::new(
            io::ErrorKind::InvalidData,
            rustls::Error::InvalidMessage(rustls::InvalidMessage::InvalidContentType),
        );
        let _ = finish(
            &logger,
            Err(err.into()),
            Some(("https", 48984, ([192, 168, 1, 5], 41234).into())),
        );
        let warning = rx.try_recv().unwrap();
        assert!(
            warning
                .reason
                .contains("https listener on TCP 48984, peer 192.168.1.5:41234")
        );
        assert!(warning.reason.contains("plain HTTP"));
        assert!(
            tls_reason(&rustls::Error::AlertReceived(
                rustls::AlertDescription::UnknownCA
            ))
            .contains("UnknownCA")
        );
    }
}
