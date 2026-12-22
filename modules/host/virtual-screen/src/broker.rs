//! One authenticated connection pins one active virtual-output lease. Only
//! framebuffer DMA-BUFs and their acquire fences cross the privilege boundary.
mod grants;
mod pool;
mod snapshots;
mod wire;

use crate::{LinuxDeviceCapture, VirtualFrame, VirtualScreenSource};
use grants::{SocketGrants, verify_socket_owner};
use pool::{Pool, denied, verified_denial};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_setfl};
use rustix::net::{
    AddressFamily, Shutdown, SocketAddrUnix, SocketFlags, SocketType, connect, shutdown,
    socket_with, socketpair,
    sockopt::{Timeout, set_socket_passcred, set_socket_timeout, socket_peercred, socket_type},
};
use rustix::process::geteuid;
use snapshots::Snapshots;
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::time::Duration;
use vibeshine_sdk::logging::{Diagnostic, FailureAction, Logger, Warning};
use vibeshine_sdk::outcome::{Decision, report_violation};
use wire::Version;

const OPEN_TIMEOUT: Duration = Duration::from_secs(2);
const FRAME_TIMEOUT: Duration = Duration::from_millis(100);
const DIAGNOSTIC_QUEUE_SIZE: usize = 32;
const GRANT_ERROR: &str =
    "the capture and display-control sockets must remain exclusive to this service UID";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureDenial {
    NoLease,
    LeaseEnded,
    GrantDenied,
}

impl std::fmt::Display for CaptureDenial {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::NoLease => "no active virtual display lease for this user and output",
            Self::LeaseEnded => "virtual display lease ended",
            Self::GrantDenied => GRANT_ERROR,
        })
    }
}

impl std::error::Error for CaptureDenial {}

impl From<CaptureDenial> for io::Error {
    fn from(denial: CaptureDenial) -> Self {
        Self::new(ErrorKind::PermissionDenied, denial)
    }
}

fn broker_logger(downstream: Logger, diagnostics: Option<OwnedFd>) -> Logger {
    let asynchronous = snapshots::asynchronous_logger(downstream);
    Logger::with_diagnostics(move |event| {
        if let (Some(channel), Diagnostic::Warning(warning)) = (&diagnostics, event) {
            let _ = wire::send_warning(channel.as_fd(), warning);
        }
        match event {
            Diagnostic::Warning(warning) => asynchronous.record_warning(warning.clone()),
            Diagnostic::Failure(failure) => asynchronous.record(failure.clone()),
            Diagnostic::Log(record) => asynchronous.record_log(record.clone()),
        }
    })
}

fn record_pending_warnings(logger: &Logger, channel: Option<&OwnedFd>) {
    let Some(channel) = channel else { return };
    // Warnings are queued before the broker publishes the operation result.
    // A bounded nonblocking read cannot extend the capture receive deadline.
    for _ in 0..DIAGNOSTIC_QUEUE_SIZE {
        match wire::recv_warning(channel.as_fd()) {
            Ok(warning) => record_warning(logger, warning),
            Err(error) if error.kind() == ErrorKind::InvalidData => continue,
            Err(_) => break,
        }
    }
}

pub(crate) struct BrokerCapture {
    socket: OwnedFd,
    version: Version,
    diagnostics: Option<OwnedFd>,
    logger: Logger,
    frame_decision: Decision,
}

impl BrokerCapture {
    pub(crate) fn open(source: VirtualScreenSource, logger: &Logger) -> io::Result<Self> {
        for version in Version::PREFERRED {
            if let Some(broker) = Self::open_wire(source, version, logger)? {
                return Ok(broker);
            }
        }
        Err(io::Error::new(
            ErrorKind::BrokenPipe,
            "the capture broker closed every protocol attempt",
        ))
    }

    fn from_negotiated(
        socket: OwnedFd,
        version: Version,
        diagnostics: Option<OwnedFd>,
        logger: &Logger,
    ) -> Self {
        let frame_decision = if version.transfers_gamma() {
            Decision::fulfilled()
        } else {
            Decision::explained(
                logger,
                Warning::new(
                    "Virtual Screen calibration transfer is unavailable",
                    "The installed capture broker uses the original frame protocol",
                    "Capture continues without CRTC gamma calibration until the capture broker is updated.",
                )
                .for_operation("virtual_screen.calibration", FailureAction::Degrade),
            )
        };
        Self {
            socket,
            version,
            diagnostics,
            logger: logger.clone(),
            frame_decision,
        }
    }

    fn open_wire(
        source: VirtualScreenSource,
        version: Version,
        logger: &Logger,
    ) -> io::Result<Option<Self>> {
        let path = Path::new(grants::CAPTURE);
        verify_socket_owner(path, geteuid().as_raw()).map_err(|error| {
            if verified_denial(&error) {
                CaptureDenial::GrantDenied.into()
            } else {
                error
            }
        })?;
        let socket = socket_with(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )?;
        connect(&socket, &SocketAddrUnix::new(path)?)?;
        fcntl_setfl(&socket, OFlags::empty())?;
        if !socket_peercred(&socket)?.uid.is_root() {
            return Err(CaptureDenial::GrantDenied.into());
        }
        set_socket_timeout(&socket, Timeout::Recv, Some(OPEN_TIMEOUT))?;
        set_socket_timeout(&socket, Timeout::Send, Some(FRAME_TIMEOUT))?;
        if receive(
            socket.as_fd(),
            "waiting for the virtual capture broker",
            Version::Legacy,
        )?
        .command(None)?
            != [wire::READY]
        {
            return Err(wire::invalid());
        }
        wire::open(socket.as_fd(), source, version)?;
        let mut opened = match receive(
            socket.as_fd(),
            "opening the authorized virtual output",
            Version::Legacy,
        ) {
            Err(error)
                if version != Version::Legacy
                    && matches!(
                        error.kind(),
                        ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset
                    ) =>
            {
                // The original broker closes on an unknown OPEN variant.
                // The retry repeats the same source and all authorization checks.
                return Ok(None);
            }
            result => result?,
        };
        let diagnostics = if version.transfers_diagnostics() {
            opened.take_diagnostics()?
        } else {
            None
        };
        record_pending_warnings(logger, diagnostics.as_ref());
        match opened.command(None)? {
            [wire::OPENED] => (),
            [wire::DENIED] => return Err(CaptureDenial::NoLease.into()),
            [wire::GRANT_DENIED] => return Err(grant_denial(version)),
            [wire::FAILED, cause] => return Err(wire::failure(*cause)),
            _ => return Err(wire::invalid()),
        }
        set_socket_timeout(&socket, Timeout::Recv, Some(FRAME_TIMEOUT))?;
        Ok(Some(Self::from_negotiated(
            socket,
            version,
            diagnostics,
            logger,
        )))
    }

    pub(crate) fn capture(&mut self, decision: &mut Decision) -> io::Result<Option<VirtualFrame>> {
        *decision = Decision::default();
        wire::command(self.socket.as_fd(), wire::CAPTURE)?;
        let packet = receive(
            self.socket.as_fd(),
            "waiting for the virtual DRM frame export",
            self.version,
        )?;
        record_pending_warnings(&self.logger, self.diagnostics.as_ref());
        if packet.is_frame() {
            let (frame, reported) = packet.frame(self.version)?;
            *decision = reported.unwrap_or_else(|| self.frame_decision.clone());
            return Ok(Some(frame));
        }
        match packet.command(None)? {
            [wire::EMPTY] => Ok(decision.fulfill(None)),
            [wire::DENIED] => Err(CaptureDenial::LeaseEnded.into()),
            [wire::GRANT_DENIED] => Err(grant_denial(self.version)),
            [wire::FAILED, cause] => Err(wire::failure(*cause)),
            [wire::FAILED, 0, reported @ ..] if self.version.transfers_outcomes() => {
                let original = wire::failure(0);
                let reported = wire::decode_decision(reported);
                if let Err(cause) = reported.check_result(false) {
                    report_violation(
                        &self.logger,
                        "virtual_screen.capture",
                        cause,
                        "The original snapshot error is returned.",
                    );
                    return Err(original);
                }
                let reason = reported
                    .explanation()
                    .expect("validated failed outcome")
                    .reason
                    .clone();
                *decision = reported;
                Err(io::Error::new(original.kind(), reason))
            }
            _ => Err(wire::invalid()),
        }
    }
}

fn record_warning(logger: &Logger, warning: Warning) {
    let _ = catch_unwind(AssertUnwindSafe(|| logger.record_warning(warning)));
}

fn receive(
    socket: BorrowedFd<'_>,
    operation: &'static str,
    version: Version,
) -> io::Result<wire::Packet> {
    wire::recv_frame(socket, version).map_err(|error| {
        if error.kind() == ErrorKind::WouldBlock {
            io::Error::new(ErrorKind::TimedOut, format!("timed out {operation}"))
        } else {
            error
        }
    })
}

fn grant_denial(version: Version) -> io::Error {
    if version == Version::VerifiedGrants {
        CaptureDenial::GrantDenied.into()
    } else {
        // Older brokers used this response for inconclusive I/O failures too.
        io::Error::new(
            ErrorKind::PermissionDenied,
            "the capture broker could not verify its socket grant",
        )
    }
}

fn check_grant<T>(
    socket: BorrowedFd<'_>,
    version: Version,
    authorization: io::Result<T>,
) -> io::Result<T> {
    authorization.or_else(|error| {
        if verified_denial(&error) {
            wire::command(socket, wire::GRANT_DENIED)?;
        } else if version == Version::VerifiedGrants {
            wire::send_grant_check_failure(socket)?;
        } else {
            wire::send_failure(socket, &error)?;
        }
        Err(error)
    })
}

fn deny(socket: BorrowedFd<'_>, error: io::Error) -> io::Result<()> {
    wire::command(socket, wire::DENIED)?;
    Err(error)
}

fn fail(socket: BorrowedFd<'_>, error: io::Error) -> io::Result<()> {
    wire::send_failure(socket, &error)?;
    Err(error)
}

/// Serve the connected AF_UNIX socket supplied by the system service manager.
/// This process opens a managed output only after checking the root-owned lease.
#[doc(hidden)]
pub fn serve_capture_broker(socket: impl AsFd, stop: impl AsFd) -> io::Result<()> {
    let socket = socket.as_fd();
    let stop = stop.as_fd();
    if !geteuid().is_root() || socket_type(socket)? != SocketType::SEQPACKET {
        return Err(denied(
            "virtual capture broker requires the privileged sequential-packet service",
        ));
    }
    let peer = socket_peercred(socket)?;
    let uid = peer.uid.as_raw();
    verify_socket_owner(Path::new(grants::CAPTURE), uid)?;
    set_socket_timeout(socket, Timeout::Recv, Some(OPEN_TIMEOUT))?;
    set_socket_timeout(socket, Timeout::Send, Some(FRAME_TIMEOUT))?;
    set_socket_passcred(socket, true)?;
    let Some((source, version)) = await_open(socket, stop, peer)? else {
        return Ok(());
    };
    // Both endpoints are provisioned by the administrator for the same
    // graphical account. A group-shared control endpoint leaves ownership
    // handoffs possible without a scanout reset.
    let grants = check_grant(socket, version, SocketGrants::open(uid))?;
    let pool = match Pool::system() {
        Ok(pool) => pool,
        Err(error) => return fail(socket, error),
    };
    let lease = match pool.authorize(source, uid) {
        Ok(lease) => lease,
        Err(error) => return deny(socket, error),
    };
    let locked = match lease.lock(None) {
        Ok(locked) => locked,
        Err(error) if error.kind() == ErrorKind::WouldBlock => return fail(socket, error),
        Err(error) => return deny(socket, error),
    };
    let (writer, reader) = if version.transfers_diagnostics() {
        socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )
        .ok()
        .unzip()
    } else {
        (None, None)
    };
    let diagnostics = broker_logger(Logger::stderr(crate::settings::MODULE_ID), writer);
    let mut device =
        match LinuxDeviceCapture::open(lease.source(), locked.capture_epoch(), diagnostics.clone())
        {
            Ok(device) => device,
            Err(error) => {
                wire::open_result(
                    socket,
                    &[wire::FAILED, wire::failure_code(&error)],
                    reader.as_ref().map(AsFd::as_fd),
                )?;
                return Err(error);
            }
        };
    let pinned_owner = locked.owner.try_clone()?;
    drop(locked);
    check_grant(socket, version, grants.verify())?;
    wire::open_result(socket, &[wire::OPENED], reader.as_ref().map(AsFd::as_fd))?;
    drop(reader);
    set_socket_timeout(socket, Timeout::Recv, None)?;

    let mut snapshots = Snapshots::with_logger(diagnostics);
    let result = (|| {
        while wait_for_request(&socket, &stop, None)? {
            let packet = match wire::recv(socket) {
                Ok(packet) => packet,
                Err(error) if peer_closed(&error) => return Ok(()),
                Err(error) => return Err(error),
            };
            if packet.command(Some(peer))? != [wire::CAPTURE] {
                return Err(wire::invalid());
            }
            check_grant(socket, version, grants.verify())?;
            // A snapshot can complete between calls. Authorize its send under
            // the current pinned lease, just like a direct export.
            let _locked = match lease.lock(Some(&pinned_owner)) {
                Ok(locked) => locked,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    wire::command(socket, wire::EMPTY)?;
                    continue;
                }
                Err(error) => return deny(socket, error),
            };
            let captured = snapshots.capture(&mut device);
            match captured {
                Ok(Some(captured)) => {
                    check_grant(socket, version, grants.verify())?;
                    wire::frame(socket, &captured.frame, version, &captured.decision)?;
                }
                Ok(None) => wire::command(socket, wire::EMPTY)?,
                Err(error) => {
                    if let Some(failure) = error
                        .get_ref()
                        .and_then(|cause| cause.downcast_ref::<snapshots::SnapshotFailure>())
                    {
                        wire::send_snapshot_failure(socket, version, failure.decision())?;
                        return Err(error);
                    }
                    return fail(socket, error);
                }
            }
        }
        Ok(())
    })();
    // The host can close or replace capture independently of the GPU worker.
    // This broker instance keeps an outstanding read alive until it retires.
    let _ = shutdown(socket, Shutdown::Both);
    snapshots.retire();
    result
}

fn await_open(
    socket: BorrowedFd<'_>,
    stop: BorrowedFd<'_>,
    peer: rustix::net::UCred,
) -> io::Result<Option<(VirtualScreenSource, Version)>> {
    // The peer can retire its connection before the service manager starts
    // this instance. A failed greeting then belongs to no capture request.
    match wire::command(socket, wire::READY) {
        Ok(()) => (),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    }
    if !wait_for_request(&socket, &stop, Some(OPEN_TIMEOUT))? {
        return Ok(None);
    }
    match wire::recv(socket) {
        Ok(packet) => packet.source(peer).map(Some),
        Err(error) if peer_closed(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn wait_for_request(
    socket: &impl AsFd,
    stop: &impl AsFd,
    timeout: Option<Duration>,
) -> io::Result<bool> {
    let mut fds = [
        PollFd::new(socket, PollFlags::IN),
        PollFd::new(stop, PollFlags::IN),
    ];
    let timeout = timeout.map(|duration| Timespec {
        tv_sec: duration.as_secs() as i64,
        tv_nsec: duration.subsec_nanos().into(),
    });
    match poll(&mut fds, timeout.as_ref())? {
        0 => Err(io::Error::new(
            ErrorKind::TimedOut,
            "waiting for the capture peer",
        )),
        _ => Ok(fds[1].revents().is_empty()),
    }
}

fn peer_closed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::WouldBlock
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FrameColor, FramePlane, VirtualScreenCapture};
    use rustix::event::{EventfdFlags, eventfd};
    use std::sync::mpsc;
    use vibeshine_sdk::{
        logging::{Diagnostic, Logger},
        outcome::Disposition,
        stream::{
            CaptureProvider,
            dmabuf::{GammaLut, GammaLutSource},
        },
    };

    pub(super) fn test_frame(sequence: u64) -> VirtualFrame {
        VirtualFrame {
            width: 64,
            height: 64,
            fourcc: u32::from_le_bytes(*b"XR24"),
            modifier: 0,
            sequence,
            timestamp_ns: 42,
            color: FrameColor::Srgb,
            gamma_lut: None,
            planes: vec![FramePlane {
                dma_buf: std::fs::File::open("/dev/null").unwrap().into(),
                acquire_fence: None,
                pitch: 256,
                offset: 0,
            }],
        }
    }

    #[test]
    fn a_peer_that_closes_before_ready_does_not_fail_the_broker() {
        let pair = || {
            socketpair(
                AddressFamily::UNIX,
                SocketType::SEQPACKET,
                SocketFlags::CLOEXEC,
                None,
            )
            .unwrap()
        };
        let stop = eventfd(0, EventfdFlags::CLOEXEC).unwrap();
        let (server, client) = pair();
        let peer = socket_peercred(&server).unwrap();
        drop(client);
        assert!(
            await_open(server.as_fd(), stop.as_fd(), peer)
                .unwrap()
                .is_none()
        );

        let (server, client) = pair();
        let peer = socket_peercred(&server).unwrap();
        set_socket_passcred(&server, true).unwrap();
        let source = VirtualScreenSource {
            connector: 8,
            card: Some(2),
        };
        wire::open(client.as_fd(), source, Version::VerifiedGrants).unwrap();
        assert_eq!(
            await_open(server.as_fd(), stop.as_fd(), peer).unwrap(),
            Some((source, Version::VerifiedGrants)),
        );
        assert_eq!(
            wire::recv(client.as_fd()).unwrap().command(None).unwrap(),
            [wire::READY]
        );
    }

    #[test]
    fn grant_wire_distinguishes_inconclusive_io_from_verified_denial() {
        let logger = Logger::new(|_| Ok(()));
        for (version, failure, denial) in [
            (
                Version::VerifiedGrants,
                io::Error::from(rustix::io::Errno::MFILE),
                false,
            ),
            (
                Version::VerifiedGrants,
                io::Error::from(ErrorKind::PermissionDenied),
                false,
            ),
            (
                Version::VerifiedGrants,
                denied("the authorized socket was replaced"),
                true,
            ),
            (Version::Outcomes, denied("legacy grant result"), false),
        ] {
            let (server, client) = socketpair(
                AddressFamily::UNIX,
                SocketType::SEQPACKET,
                SocketFlags::CLOEXEC,
                None,
            )
            .unwrap();
            let mut capture = BrokerCapture::from_negotiated(client, version, None, &logger);
            let result = check_grant::<()>(server.as_fd(), version, Err(failure));
            assert!(
                result.is_err(),
                "any grant failure must prevent frame delivery"
            );
            let error = capture.capture(&mut Decision::default()).unwrap_err();
            assert_eq!(
                error
                    .get_ref()
                    .and_then(|cause| cause.downcast_ref::<CaptureDenial>()),
                denial.then_some(&CaptureDenial::GrantDenied),
            );
            if !denial {
                assert!(
                    error
                        .to_string()
                        .contains("could not verify its socket grant")
                );
            }
        }

        let (server, client) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        let mut capture =
            BrokerCapture::from_negotiated(client, Version::VerifiedGrants, None, &logger);
        check_grant(server.as_fd(), Version::VerifiedGrants, Ok(())).unwrap();
        wire::frame(
            server.as_fd(),
            &test_frame(42),
            Version::VerifiedGrants,
            &Decision::fulfilled(),
        )
        .unwrap();
        assert_eq!(
            capture
                .capture(&mut Decision::default())
                .unwrap()
                .unwrap()
                .sequence,
            42
        );
    }

    #[test]
    fn virtual_screen_broker_client_lifecycle() {
        use vibeshine::stream_layers::{CaptureLayer, VideoLayer};
        use vibeshine_sdk::{
            lifecycle::{
                CleanupResult,
                contract::{self, Fixture},
            },
            stream::{ProviderResult, VideoProvider},
        };

        struct Capture {
            provider: VirtualScreenCapture,
            fixture: Fixture,
            _peer: OwnedFd,
        }
        impl CaptureProvider for Capture {
            type Frame = VirtualFrame;
            fn capture(
                &mut self,
                decision: &mut vibeshine_sdk::outcome::Decision,
            ) -> ProviderResult<Option<VirtualFrame>> {
                self.fixture.operate()?;
                self.provider.capture(decision)
            }
            fn cleanup(&mut self) -> CleanupResult {
                self.provider.cleanup()?;
                let stopped = self.provider.capture(&mut Default::default()).unwrap_err();
                assert_eq!(
                    stopped.downcast_ref::<io::Error>().unwrap().kind(),
                    ErrorKind::NotConnected
                );
                self.fixture.cleanup()
            }
        }
        struct Sink;
        impl VideoProvider<VirtualFrame> for Sink {
            type Output = ();
            fn encode(
                &mut self,
                _: VirtualFrame,
                decision: &mut vibeshine_sdk::outcome::Decision,
            ) -> ProviderResult<Option<()>> {
                *decision = vibeshine_sdk::outcome::Decision::fulfilled();
                Ok(Some(()))
            }
        }
        let video = VideoLayer::start(|| Ok(Sink)).unwrap();
        contract::verify(Duration::from_millis(500), |fixture| {
            let layer = CaptureLayer::start_with_context(
                fixture.logger(),
                move |context| {
                    fixture.prepare_with_cleanup_hook(&context)?;
                    let (client, peer) = socketpair(
                        AddressFamily::UNIX,
                        SocketType::SEQPACKET,
                        SocketFlags::CLOEXEC,
                        None,
                    )?;
                    // Only the external DRM broker is controlled. The ordinary
                    // client serializes CAPTURE, parses EMPTY, and closes its fd.
                    wire::command(peer.as_fd(), wire::EMPTY)?;
                    let provider = VirtualScreenCapture::from_broker(
                        BrokerCapture::from_negotiated(
                            client,
                            Version::Outcomes,
                            None,
                            context.logger(),
                        ),
                        context.logger().clone(),
                    );
                    fixture.start()?;
                    Ok(Capture {
                        provider,
                        fixture,
                        _peer: peer,
                    })
                },
                &video,
            )
            .map_err(|error| error.to_string())?;
            assert!(
                layer
                    .request_frame()
                    .and_then(|pending| pending.wait())
                    .map_err(|error| error.to_string())?
                    .is_none()
            );
            Ok(())
        });
    }

    #[test]
    fn ready_stop_takes_precedence_over_a_queued_capture_request() {
        let (client, server) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        wire::command(client.as_fd(), wire::CAPTURE).unwrap();
        let running = eventfd(0, EventfdFlags::CLOEXEC).unwrap();
        let stopping = eventfd(1, EventfdFlags::CLOEXEC).unwrap();
        assert!(wait_for_request(&server, &running, Some(Duration::ZERO)).unwrap());
        assert!(!wait_for_request(&server, &stopping, Some(Duration::ZERO)).unwrap());
        assert_eq!(
            wire::recv(server.as_fd()).unwrap().command(None).unwrap(),
            [wire::CAPTURE]
        );
    }

    #[test]
    fn a_revoked_lease_warns_once_across_subsequent_ticks_and_cleanup() {
        let (client, server) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        wire::command(server.as_fd(), wire::DENIED).unwrap();
        let (send, warnings) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |warning| {
            send.send(warning.clone()).unwrap();
            Err(io::Error::other("diagnostic sink unavailable"))
        });
        let mut provider = VirtualScreenCapture::from_broker(
            BrokerCapture::from_negotiated(client, Version::Outcomes, None, &logger),
            logger,
        );
        let failure = provider.capture(&mut Default::default()).unwrap_err();
        let error = failure.downcast_ref::<io::Error>().unwrap();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert_eq!(
            error.get_ref().unwrap().downcast_ref::<CaptureDenial>(),
            Some(&CaptureDenial::LeaseEnded)
        );
        assert!(provider.capture(&mut Default::default()).is_err());
        provider.cleanup().unwrap();
        assert!(provider.capture(&mut Default::default()).is_err());
        let Diagnostic::Warning(record) = warnings.try_recv().unwrap() else {
            panic!("expected a capture warning")
        };
        assert_eq!(record.reason, "virtual display lease ended");
        assert!(record.outcome.contains("no longer supplies frames"));
        assert!(warnings.try_recv().is_err());
    }

    #[test]
    fn capture_reports_legacy_calibration_loss_on_each_frame_until_a_compatible_reopen() {
        let (send, warnings) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            send.send(event.clone()).unwrap();
            Err(io::Error::other("diagnostic sink unavailable"))
        });
        let source_gamma = GammaLut::new(
            GammaLutSource {
                drm_card: 0,
                crtc_id: 17,
                blob_id: 21,
            },
            vec![[0; 3], [u16::MAX; 3]],
        )
        .unwrap();
        let mut source = test_frame(1);
        source.gamma_lut = Some(source_gamma.clone());
        for version in [Version::Legacy, Version::Outcomes] {
            let (client, server) = socketpair(
                AddressFamily::UNIX,
                SocketType::SEQPACKET,
                SocketFlags::CLOEXEC,
                None,
            )
            .unwrap();
            let mut provider = VirtualScreenCapture::from_broker(
                BrokerCapture::from_negotiated(client, version, None, &logger),
                logger.clone(),
            );
            let mut decision = Decision::default();
            for _ in 0..2 {
                wire::frame(server.as_fd(), &source, version, &Decision::fulfilled()).unwrap();
                let frame = provider.capture(&mut decision).unwrap().unwrap();
                assert_eq!(
                    wire::recv(server.as_fd()).unwrap().command(None).unwrap(),
                    [wire::CAPTURE]
                );
                assert_eq!(frame.sequence, source.sequence);
                assert_eq!(frame.timestamp_ns, source.timestamp_ns);
                assert_eq!(
                    rustix::fs::fstat(&frame.planes[0].dma_buf).unwrap().st_rdev,
                    rustix::fs::fstat(&source.planes[0].dma_buf)
                        .unwrap()
                        .st_rdev,
                );
                if version.transfers_gamma() {
                    assert_eq!(decision.disposition(), Disposition::Fulfilled);
                    assert_eq!(frame.gamma_lut.as_ref(), Some(&source_gamma));
                } else {
                    assert!(frame.gamma_lut.is_none());
                    let warning = decision.explanation().unwrap();
                    assert_eq!(
                        decision.disposition(),
                        Disposition::Changed(FailureAction::Degrade)
                    );
                    assert_eq!(warning.operation, "virtual_screen.calibration");
                    assert!(warning.outcome.contains("without CRTC gamma calibration"));
                }
                decision.validate().unwrap();
                source.sequence += 1;
            }
            wire::command(server.as_fd(), wire::EMPTY).unwrap();
            assert!(provider.capture(&mut decision).unwrap().is_none());
            assert_eq!(decision.disposition(), Disposition::Fulfilled);
            provider.cleanup().unwrap();
        }
        let Diagnostic::Warning(warning) = warnings.try_recv().unwrap() else {
            panic!("expected the calibration warning");
        };
        assert_eq!(warning.operation, "virtual_screen.calibration");
        assert!(warnings.try_recv().is_err());
    }

    #[test]
    fn broker_diagnostic_reaches_host_before_capture_returns() {
        let (client, server) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        let (diagnostic_writer, diagnostic_reader) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        let server = std::thread::spawn(move || {
            assert_eq!(
                wire::recv(server.as_fd()).unwrap().command(None).unwrap(),
                [wire::CAPTURE]
            );
            wire::command(diagnostic_writer.as_fd(), wire::WARNING).unwrap(); // malformed optional record
            wire::send_warning(
                diagnostic_writer.as_fd(),
                &Warning::new(
                    "Virtual Screen calibration could not be verified",
                    "the calibration read failed",
                    "the frame is sent without a gamma lookup table",
                )
                .for_operation("virtual_screen.calibration", FailureAction::Degrade),
            )
            .unwrap();
            let frame = test_frame(19);
            wire::frame(
                server.as_fd(),
                &frame,
                Version::Diagnostics,
                &Decision::fulfilled(),
            )
            .unwrap();
        });
        let (send, warnings) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            send.send(event.clone()).unwrap();
            Err(io::Error::other("diagnostic sink unavailable"))
        });
        let mut broker = BrokerCapture::from_negotiated(
            client,
            Version::Diagnostics,
            Some(diagnostic_reader),
            &logger,
        );
        let mut decision = Decision::default();
        let frame = broker.capture(&mut decision).unwrap().unwrap();
        assert_eq!(frame.sequence, 19);
        assert_eq!(decision.disposition(), Disposition::Fulfilled);
        let Diagnostic::Warning(warning) = warnings.try_recv().unwrap() else {
            panic!("expected a broker warning")
        };
        assert_eq!(warning.operation, "virtual_screen.calibration");
        assert_eq!(warning.action, FailureAction::Degrade);
        server.join().unwrap();
    }

    #[test]
    fn terminal_capture_delivers_both_warnings_without_using_response_capacity() {
        let pair = || {
            socketpair(
                AddressFamily::UNIX,
                SocketType::SEQPACKET,
                SocketFlags::CLOEXEC,
                None,
            )
            .unwrap()
        };
        let (client, server) = pair();
        let (writer, reader) = pair();
        let logger = broker_logger(Logger::new(|_| Ok(())), Some(writer));
        for operation in ["snapshot.copy", "snapshot.retire"] {
            logger
                .record_warning(
                    Warning::new(
                        "Snapshot unavailable",
                        "GPU read still pending",
                        "Resources remain retained.",
                    )
                    .for_operation(operation, FailureAction::Degrade),
                )
                .unwrap();
        }
        wire::open_result(server.as_fd(), &[wire::OPENED], Some(reader.as_fd())).unwrap();
        let mut opened = wire::recv(client.as_fd()).unwrap();
        let diagnostics = opened.take_diagnostics().unwrap();
        assert_eq!(opened.command(None).unwrap(), [wire::OPENED]);
        wire::send_snapshot_failure(server.as_fd(), Version::Diagnostics, &Decision::default())
            .unwrap();
        drop(logger);
        let (events, warnings) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            events.send(event.clone()).unwrap();
            Ok(())
        });
        let mut broker =
            BrokerCapture::from_negotiated(client, Version::Diagnostics, diagnostics, &logger);
        assert_eq!(
            broker.capture(&mut Decision::default()).unwrap_err().kind(),
            ErrorKind::Other
        );
        let operations: Vec<_> = warnings
            .try_iter()
            .filter_map(|event| match event {
                Diagnostic::Warning(warning) => Some(warning.operation),
                _ => None,
            })
            .collect();
        assert_eq!(operations, ["snapshot.copy", "snapshot.retire"]);
    }

    #[test]
    fn full_diagnostic_channel_preserves_the_frame_and_its_explanation() {
        let pair = || {
            socketpair(
                AddressFamily::UNIX,
                SocketType::SEQPACKET,
                SocketFlags::CLOEXEC,
                None,
            )
            .unwrap()
        };
        let (client, server) = pair();
        let (writer, reader) = pair();
        let warning = Warning::new(
            "Snapshot unavailable",
            "GPU read still pending",
            "Resources remain retained.",
        )
        .for_operation("snapshot.copy", FailureAction::Degrade);
        loop {
            match wire::send_warning(writer.as_fd(), &warning) {
                Ok(()) => (),
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => panic!("could not fill diagnostic channel: {error}"),
            }
        }
        let logger = broker_logger(Logger::new(|_| Ok(())), Some(writer));
        logger.record_warning(warning).unwrap();
        let inline = Decision::with_explanation(
            Warning::new(
                "Snapshot unavailable",
                "The NVIDIA render device could not import the original capture allocation",
                "Capture supplies the protected lease for this frame.",
            )
            .for_operation("virtual_screen.snapshot", FailureAction::UseFallback),
        );
        wire::frame(server.as_fd(), &test_frame(65), Version::Outcomes, &inline).unwrap();
        let mut broker = BrokerCapture::from_negotiated(
            client,
            Version::Outcomes,
            Some(reader),
            &Logger::new(|_| Err(io::Error::other("capture sink unavailable"))),
        );
        let mut decision = Decision::default();
        assert_eq!(broker.capture(&mut decision).unwrap().unwrap().sequence, 65);
        assert_eq!(decision, inline);
    }

    #[test]
    fn capture_layer_diagnoses_invalid_frame_outcomes_and_keeps_the_observed_frame() {
        use vibeshine::stream_layers::{CaptureLayer, VideoLayer};
        use vibeshine_sdk::stream::{ProviderResult, VideoProvider};

        struct Inspect;
        impl VideoProvider<VirtualFrame> for Inspect {
            type Output = (u64, u64);

            fn encode(
                &mut self,
                frame: VirtualFrame,
                decision: &mut Decision,
            ) -> ProviderResult<Option<Self::Output>> {
                Ok(decision.fulfill(Some((frame.sequence, frame.timestamp_ns))))
            }
        }

        let (client, server) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        let (send, diagnostics) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            send.send(event.clone()).unwrap();
            Err(io::Error::other("capture sink unavailable"))
        });
        let video = VideoLayer::start(|| Ok(Inspect)).unwrap();
        let layer = CaptureLayer::start_with_context(
            logger,
            move |context| {
                let logger = context.logger();
                Ok(VirtualScreenCapture::from_broker(
                    BrokerCapture::from_negotiated(client, Version::Outcomes, None, logger),
                    logger.clone(),
                ))
            },
            &video,
        )
        .unwrap();
        let mut source = test_frame(1);
        for (decision, expected) in [
            (Decision::default(), Some("returned without a disposition")),
            (
                Decision::with_explanation(
                    Warning::new("Missing calibration", "", "No calibrated values were sent.")
                        .for_operation("virtual_screen.calibration", FailureAction::Degrade),
                ),
                Some("no reason or effect"),
            ),
            (
                Decision::with_explanation(
                    Warning::new(
                        "Capture failed",
                        "No export committed",
                        "No frame was returned.",
                    )
                    .for_operation("virtual_screen.capture", FailureAction::FailOperation),
                ),
                Some("contradicts"),
            ),
            (Decision::fulfilled(), None),
        ] {
            wire::frame(server.as_fd(), &source, Version::Outcomes, &decision).unwrap();
            assert_eq!(
                layer.request_frame().unwrap().wait().unwrap(),
                Some((source.sequence, source.timestamp_ns)),
            );
            if let Some(cause) = expected {
                let Diagnostic::Warning(warning) = diagnostics.try_recv().unwrap() else {
                    panic!("expected capture outcome diagnostic");
                };
                assert_eq!(warning.operation, "capture.frame");
                assert!(warning.reason.contains(cause));
                assert!(warning.outcome.contains("keeps the supplied output"));
            }
            assert!(diagnostics.try_recv().is_err());
            source.sequence += 1;
        }
    }

    #[test]
    fn snapshot_failure_reaches_provider_as_compatible_failure_packet() {
        let (client, server) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        let server = std::thread::spawn(move || {
            assert_eq!(
                wire::recv(server.as_fd()).unwrap().command(None).unwrap(),
                [wire::CAPTURE]
            );
            wire::send_snapshot_failure(server.as_fd(), Version::Diagnostics, &Decision::default())
                .unwrap();
        });
        let (send, warnings) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |warning| {
            send.send(warning.clone()).unwrap();
            Err(io::Error::other("diagnostic sink unavailable"))
        });
        let mut provider = VirtualScreenCapture::from_broker(
            BrokerCapture::from_negotiated(client, Version::Diagnostics, None, &logger),
            logger,
        );
        let failure = provider.capture(&mut Default::default()).unwrap_err();
        assert_eq!(
            failure.downcast_ref::<io::Error>().unwrap().kind(),
            ErrorKind::Other
        );
        assert_eq!(failure.to_string(), "the DRM capture operation failed");
        let Diagnostic::Warning(record) = warnings.try_recv().unwrap() else {
            panic!("expected a capture warning");
        };
        assert!(record.outcome.contains("no longer supplies frames"));
        server.join().unwrap();
    }

    #[test]
    fn dropped_diagnostics_preserve_the_snapshot_failure_and_allow_a_new_provider() {
        let socket_pair = || {
            socketpair(
                AddressFamily::UNIX,
                SocketType::SEQPACKET,
                SocketFlags::CLOEXEC,
                None,
            )
            .unwrap()
        };
        let (client, server) = socket_pair();
        let (writer, reader) = socket_pair();
        drop(writer);
        let (send, diagnostics) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            send.send(event.clone()).unwrap();
            Err(io::Error::other("capture sink unavailable"))
        });
        let mut provider = VirtualScreenCapture::from_broker(
            BrokerCapture::from_negotiated(client, Version::Outcomes, Some(reader), &logger),
            logger.clone(),
        );
        let reason = "The GPU snapshot worker closed its result channel";
        let failed = Decision::with_explanation(
            Warning::new(
                "Virtual Screen GPU snapshot unavailable",
                reason,
                "Capture stops for this provider. A later attempt can open a new provider.",
            )
            .for_operation("virtual_screen.snapshot", FailureAction::FailOperation)
            .with_audit_id(41),
        );
        wire::send_snapshot_failure(server.as_fd(), Version::Outcomes, &failed).unwrap();
        let mut decision = Decision::default();
        let failure = provider.capture(&mut decision).unwrap_err();
        let error = failure.downcast_ref::<io::Error>().unwrap();
        assert_eq!(error.kind(), ErrorKind::Other);
        assert_eq!(error.to_string(), reason);
        assert_eq!(decision, failed);
        assert!(provider.capture(&mut decision).is_err());
        assert_eq!(decision, failed);
        assert!(diagnostics.try_recv().is_err());
        provider.cleanup().unwrap();

        let (client, server) = socket_pair();
        let mut replacement = VirtualScreenCapture::from_broker(
            BrokerCapture::from_negotiated(client, Version::Outcomes, None, &logger),
            logger,
        );
        wire::frame(
            server.as_fd(),
            &test_frame(12),
            Version::Outcomes,
            &Decision::fulfilled(),
        )
        .unwrap();
        assert_eq!(
            replacement
                .capture(&mut decision)
                .unwrap()
                .unwrap()
                .sequence,
            12
        );
        assert_eq!(decision, Decision::fulfilled());
    }
}
