//! Operator-pinned Linux encoder worker adapter.
use super::{
    DiagnosticForwarder, INTERFACE_LOG, SessionInterfaces, TimedStream, WorkerAccount, WorkerMedia,
    diagnostic_forwarder,
};
use crate::{
    Error, PluginSettings, VerifiedModule,
    module::linux::{self, WorkerProcess},
};
use std::{
    io,
    os::{fd::OwnedFd, unix::net::UnixStream},
    sync::LazyLock,
    time::{Duration, Instant},
};
use vibeshine::NetworkHost;
use vibeshine_sdk::trace::Outcome;
use vibeshine_sdk::{
    encoder::{
        AccessUnit, ControlResult, DrainResult, EncoderCandidate, EncoderConfig, EncoderControl,
        EncoderError, EncoderErrorKind, EncoderFrame, EncoderProvider, EncoderResult,
        EncoderSession, SubmitResult,
        worker::{
            Client, GAMMA_LUT_MINOR, OUTPUT_DUE_MINOR, RTX_HDR_CONTROL_MINOR, validate_descriptor,
        },
    },
    interfaces::worker::read_descriptor,
    lifecycle::{CleanupResult, ProviderContext},
    logging::{FailureAction, Logger, Warning},
    outcome::{Decision, Disposition, Violation, report_violation},
};

const START_TIMEOUT: Duration = Duration::from_secs(2);
// Leave time for a 250 ms retirement before the enclosing layer deadline.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);
const FRAME_TIMEOUT: Duration = Duration::from_millis(1_500);
static DIAGNOSTICS: LazyLock<Option<DiagnosticForwarder>> = LazyLock::new(diagnostic_forwarder);

/// A signed, operator-selected implementation of the normal encoder SDK.
/// Each probe and open runs in its own process with only its assigned resources.
pub struct SignedEncoderProvider {
    module: VerifiedModule,
    interfaces: SessionInterfaces,
    media: WorkerMedia,
    logger: Logger,
}

impl SignedEncoderProvider {
    pub fn new(
        module: VerifiedModule,
        account: Option<WorkerAccount>,
        media: WorkerMedia,
    ) -> Result<Self, Error> {
        Ok(Self::with_interfaces(
            module,
            SessionInterfaces::new(account)?,
            media,
        ))
    }

    /// Reuse the embedding host's network grants, audit recorder and authority.
    pub fn with_network(
        module: VerifiedModule,
        account: Option<WorkerAccount>,
        media: WorkerMedia,
        network: NetworkHost,
    ) -> Result<Self, Error> {
        Ok(Self::with_interfaces(
            module,
            SessionInterfaces::with_network(account, network)?,
            media,
        ))
    }

    pub fn with_settings(mut self, settings: PluginSettings) -> Self {
        self.interfaces = self.interfaces.with_settings(settings);
        self
    }

    /// Diagnostics bound to the verified package's publisher and module ID.
    pub fn logger(&self) -> Logger {
        self.logger.clone()
    }

    fn with_interfaces(
        module: VerifiedModule,
        interfaces: SessionInterfaces,
        media: WorkerMedia,
    ) -> Self {
        let logger = INTERFACE_LOG.logger(
            module.owner().into(),
            crate::diagnostic_logger(module.owner()),
            DIAGNOSTICS.clone(),
        );
        Self {
            module,
            interfaces,
            media,
            logger,
        }
    }

    fn launch(&self) -> EncoderResult<Connection> {
        let db = self
            .interfaces
            .settings
            .as_ref()
            .map(PluginSettings::database);
        let result = (|| -> Result<Connection, Error> {
            let module = self
                .module
                .prepare_launch(db, &self.logger)?
                .ok_or("The worker's required driver is unavailable")?;
            let deadline = Instant::now() + START_TIMEOUT;
            let (control, endpoint) = UnixStream::pair()?;
            let (media, media_endpoint) = UnixStream::pair()?;
            let input = OwnedFd::from(endpoint.try_clone()?);
            let output = OwnedFd::from(endpoint);
            let resources = linux::Resources {
                encoder_channel: Some(&media_endpoint),
                ..self.interfaces.resources(module.module(), &self.media)
            };
            let mut connection = Connection {
                control: TimedStream::new(control, deadline)?,
                client: Client::with_logger(media, self.logger.clone())?,
                worker: linux::spawn(
                    module.module(),
                    self.interfaces.account,
                    resources,
                    input.into(),
                    output.into(),
                )?,
                logger: self.logger.clone(),
                minor: 0,
                output_due: None,
            };
            drop(media_endpoint);
            let initializing = connection
                .worker
                .trace
                .action("worker.encoder.initialize", START_TIMEOUT);
            let _scope = initializing.enter();
            let descriptor = read_descriptor(&mut connection.control)?;
            validate_descriptor(&descriptor)?;
            connection.minor = descriptor.minor;
            connection.control.remaining()?;
            initializing.finish(Outcome::Completed);
            Ok(connection)
        })();
        result.map_err(|error| {
            let io_error = error.downcast_ref::<io::Error>();
            let kind = if io_error.is_some_and(|error| {
                matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                )
            }) {
                EncoderErrorKind::Interrupted
            } else {
                EncoderErrorKind::Unavailable
            };
            let reason = io_error.map_or_else(
                || "The signed provider could not launch with its approved resources".into(),
                |error| {
                    if error.kind() == io::ErrorKind::Unsupported {
                        return "Incompatible encoder protocol. Rebuild the plugin with the current SDK.".into();
                    }
                    format!(
                        "The isolated encoder startup or handshake failed ({})",
                        error.kind()
                    )
                },
            );
            warn(&self.logger, "encoder.launch", &reason);
            EncoderError::new(kind, reason)
        })
    }
}

impl EncoderProvider for SignedEncoderProvider {
    fn enumerate(&self) -> EncoderResult<Vec<EncoderCandidate>> {
        self.launch()?
            .exchange("encoder.enumerate", CONTROL_TIMEOUT, |client, stream, _| {
                client.enumerate(stream)
            })
    }

    fn probe(
        &self,
        candidate: &str,
        config: &EncoderConfig,
        _: &ProviderContext,
    ) -> EncoderResult<()> {
        self.launch()?
            .exchange("encoder.probe", CONTROL_TIMEOUT, |client, stream, _| {
                client.probe(stream, candidate, config)
            })
    }

    fn open(
        &self,
        candidate: &str,
        config: &EncoderConfig,
        _: &ProviderContext,
    ) -> EncoderResult<Box<dyn EncoderSession>> {
        let mut connection = self.launch()?;
        connection.exchange("encoder.open", CONTROL_TIMEOUT, |client, stream, _| {
            client.open(stream, candidate, config)
        })?;
        Ok(Box::new(Session {
            connection: Some(connection),
            logger: self.logger.clone(),
        }))
    }
}

struct Connection {
    // Close both channels before waiting for process retirement. Control EOF
    // gives the provider its normal cleanup path.
    control: TimedStream,
    client: Client,
    worker: WorkerProcess,
    logger: Logger,
    minor: u16,
    output_due: Option<bool>,
}
impl Connection {
    fn exchange<T>(
        &mut self,
        operation: &'static str,
        timeout: Duration,
        invoke: impl FnOnce(&Client, &mut TimedStream, Instant) -> io::Result<EncoderResult<T>>,
    ) -> EncoderResult<T> {
        self.try_exchange(operation, timeout, invoke)
            .inspect_err(|error| warn(&self.logger, operation, error.reason()))?
    }

    fn try_exchange<T>(
        &mut self,
        operation: &'static str,
        timeout: Duration,
        invoke: impl FnOnce(&Client, &mut TimedStream, Instant) -> io::Result<EncoderResult<T>>,
    ) -> EncoderResult<EncoderResult<T>> {
        let activity = self.worker.trace.action(operation, timeout);
        let _scope = activity.enter();
        let deadline = Instant::now() + timeout;
        self.control.deadline = deadline;
        match invoke(&self.client, &mut self.control, deadline)
            .and_then(|reply| self.control.remaining().map(|_| reply))
        {
            Ok(reply) => {
                activity.result(&reply);
                Ok(reply)
            }
            Err(error) => {
                let _ = self.control.socket.shutdown(std::net::Shutdown::Both);
                self.client.shutdown();
                let reason = if let Some(violation) =
                    error.get_ref().and_then(|e| e.downcast_ref::<Violation>())
                {
                    report_violation(
                        &self.logger,
                        operation,
                        violation.0,
                        "The encoder attempt cannot be confirmed. The host assesses available routes.",
                    );
                    violation.0.to_owned()
                } else {
                    format!("The isolated encoder channel failed ({})", error.kind())
                };
                activity.finish(if error.kind() == io::ErrorKind::TimedOut {
                    Outcome::TimedOut
                } else {
                    Outcome::Failed
                });
                Err(EncoderError::new(EncoderErrorKind::Interrupted, reason))
            }
        }
    }
}

fn warn(logger: &Logger, operation: &'static str, reason: &str) {
    let _ = logger.record_warning(Warning::new(
        "Could not use the isolated encoder", reason,
        "This worker cannot finish the operation. The host can assess another compatible backend.",
    ).for_operation(operation, FailureAction::FailOperation));
}

struct Session {
    connection: Option<Connection>,
    logger: Logger,
}
impl Session {
    fn exchange<T>(
        &mut self,
        operation: &'static str,
        invoke: impl FnOnce(&Client, &mut TimedStream, Instant) -> io::Result<EncoderResult<T>>,
    ) -> EncoderResult<T> {
        self.with_connection(|connection| connection.exchange(operation, FRAME_TIMEOUT, invoke))
    }

    fn with_connection<T>(
        &mut self,
        invoke: impl FnOnce(&mut Connection) -> EncoderResult<T>,
    ) -> EncoderResult<T> {
        let connection = self.connection.as_mut().ok_or_else(|| {
            EncoderError::new(
                EncoderErrorKind::Interrupted,
                "The isolated encoder worker was retired",
            )
        })?;
        let result = invoke(connection);
        if result
            .as_ref()
            .is_err_and(|error| error.kind() == EncoderErrorKind::Interrupted)
        {
            self.connection.take();
        }
        result
    }
}
impl EncoderSession for Session {
    fn submit_reported(
        &mut self,
        frame: EncoderFrame,
        decision: &mut Decision,
    ) -> EncoderResult<SubmitResult> {
        const OPERATION: &str = "encoder.submit";
        // Local validation and retirement can fail before reaching the SDK
        // client. A previous call's explanation cannot settle this one.
        *decision = Decision::default();
        self.with_connection(|connection| {
            if connection.minor < GAMMA_LUT_MINOR
                && matches!(&frame, EncoderFrame::DmaBuf(frame) if frame.gamma_lut.is_some())
            {
                return Err(EncoderError::new(
                    EncoderErrorKind::Unsupported,
                    "The isolated encoder protocol cannot carry the calibrated CRTC gamma LUT",
                )
                .with_requirement("Preserve the captured display's color calibration"));
            }
            Client::validate_frame(&frame)?;
            connection.output_due = None;
            connection
                .try_exchange(OPERATION, FRAME_TIMEOUT, |client, stream, deadline| {
                    client.submit_reported(stream, frame, deadline, decision)
                })
                .inspect_err(|_| {
                    // A received decision does not settle a timed-out exchange.
                    *decision = Decision::default();
                })?
        })
        .inspect_err(|error| {
            if decision.disposition() == Disposition::Pending {
                *decision = Decision::explained(
                    &self.logger,
                    error.warning(
                        OPERATION,
                        FailureAction::FailOperation,
                        "Could not use the isolated encoder",
                        "This worker cannot finish the submission. The host can assess another compatible backend.",
                    ),
                );
            }
        })
    }

    fn poll(&mut self) -> EncoderResult<Option<AccessUnit>> {
        let supports_output_due = self
            .connection
            .as_ref()
            .is_some_and(|connection| connection.minor >= OUTPUT_DUE_MINOR);
        if supports_output_due {
            match self.exchange("encoder.poll", Client::poll_with_due) {
                Ok((output, due)) => {
                    if let Some(connection) = &mut self.connection {
                        connection.output_due = output.is_none().then_some(due);
                    }
                    Ok(output)
                }
                Err(error) => Err(error),
            }
        } else {
            match self.exchange("encoder.poll", Client::poll) {
                Ok(output) => {
                    if let Some(connection) = &mut self.connection {
                        // Older workers cannot distinguish a valid lookahead
                        // tail from a stall. Capacity and drain remain bounded.
                        connection.output_due = Some(false);
                    }
                    Ok(output)
                }
                Err(error) => Err(error),
            }
        }
    }

    fn output_due(&mut self) -> EncoderResult<bool> {
        Ok(self
            .connection
            .as_ref()
            .and_then(|connection| connection.output_due)
            .unwrap_or(false))
    }

    fn control(&mut self, control: EncoderControl) -> EncoderResult<ControlResult> {
        let logger = self.logger.clone();
        self.control_reported(control, &logger, &mut Decision::default())
    }

    fn control_reported(
        &mut self,
        control: EncoderControl,
        _logger: &Logger,
        decision: &mut Decision,
    ) -> EncoderResult<ControlResult> {
        const OPERATION: &str = "encoder.control";
        *decision = Decision::default();
        self.with_connection(|connection| {
            if let EncoderControl::SetRtxHdr(_) = control
                && connection.minor < RTX_HDR_CONTROL_MINOR
            {
                *decision = Decision::explained(
                    &connection.logger,
                    Warning::new(
                        "The worker cannot update RTX HDR",
                        "This worker speaks encoder protocol 1.0",
                        "The isolated encoder continues with its previous processing settings.",
                    )
                    .for_operation(OPERATION, FailureAction::Degrade),
                );
                return Ok(ControlResult::Unsupported);
            }
            connection.output_due = None;
            let minor = connection.minor;
            connection
                .try_exchange(OPERATION, FRAME_TIMEOUT, |client, stream, _| {
                    client.control_reported(stream, control, minor, decision)
                })
                .inspect_err(|_| *decision = Decision::default())?
        })
        .inspect_err(|error| {
            if decision.disposition() == Disposition::Pending {
                *decision = Decision::explained(
                    &self.logger,
                    error.warning(
                        OPERATION,
                        FailureAction::FailOperation,
                        "Could not use the isolated encoder",
                        "The selected worker could not apply the requested encoder control.",
                    ),
                );
            }
        })
    }

    fn drain(&mut self) -> EncoderResult<DrainResult> {
        if let Some(connection) = &mut self.connection {
            connection.output_due = None;
        }
        self.exchange("encoder.drain", Client::drain)
    }

    fn cleanup(&mut self) -> CleanupResult {
        self.connection.take();
        Ok(())
    }
}
