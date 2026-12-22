//! Capture from a verified connector on the dedicated Vibeshine DRM card.

mod gamma;
mod plane;
mod uapi;

use self::plane::PrimaryPlane;
use crate::{FramePlane, VirtualFrame, VirtualScreenSource, snapshot::CapturedFrame};
use rustix::fs::{self, FileType, Mode, OFlags};
use rustix::io::Errno;
use std::fs::read_to_string;
use std::io;
use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};
use vibeshine_sdk::{
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
    stream::dmabuf::GammaLut,
};

const DRM_MAJOR: u32 = 226;
const MAX_MINOR: u32 = (1 << 20) - 1;
const VIBESHINE_DRIVER: &[u8] = b"vibeshine_drm";
const PRESENTATION_WAIT: Duration = Duration::from_millis(24);

struct Route {
    encoder: u32,
    crtc: u32,
}

enum Acquisition {
    AtPublication,
    Legacy(PrimaryPlane),
}

/// Used inside the authorized capture broker. The open file pins one device;
/// there is no rediscovery or source switching after a connector is selected.
pub struct LinuxDeviceCapture {
    device: OwnedFd,
    connector: u32,
    connector_id: u32,
    encoder_id: u32,
    crtc_id: u32,
    acquisition: Acquisition,
    frame_acquisition: Decision,
    freshness: Freshness,
    gamma: gamma::CaptureGamma,
}

impl LinuxDeviceCapture {
    pub(crate) fn open(
        source: VirtualScreenSource,
        capture_epoch: Option<u64>,
        logger: Logger,
    ) -> io::Result<Self> {
        let card = source
            .card
            .filter(|card| *card <= MAX_MINOR)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid DRM card number")
            })?;
        if source.connector == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Virtual Screen connector numbers start at one",
            ));
        }
        let connector_id = read_to_string(format!(
            "/sys/class/drm/card{card}-Virtual-{}/connector_id",
            source.connector
        ))
        .map_err(|error| context("locating the selected Virtual Screen connector", error))?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|id| *id != 0)
        .ok_or_else(|| invalid_data("invalid KMS connector ID"))?;
        let (device, driver_version) = open_card(card)?;
        let route = current_route(&device, connector_id, source.connector)?;
        active_mode(&uapi::crtc(&device, route.crtc)?)?;
        let (acquisition, baseline) =
            match uapi::publication_baseline(&device, route.crtc, connector_id) {
                Ok(sequence) => (Acquisition::AtPublication, sequence),
                Err(error) if unsupported_publication_abi(driver_version, &error) => {
                    let primary = PrimaryPlane::discover(&device, route.crtc)?;
                    let baseline =
                        uapi::presentation(&device, route.crtc, 0, 0).map_err(|error| {
                            source_context("checking completed Vibeshine DRM presentations", error)
                        })?;
                    // Detect missing legacy export support even on an idle output.
                    // Any probe descriptors are released locally.
                    match uapi::export_frame(&device, route.crtc) {
                        Ok(_) => (),
                        Err(error) if retryable(&error) => (),
                        Err(error) => return Err(export_error(error)),
                    }
                    (Acquisition::Legacy(primary), baseline.sequence)
                }
                Err(error) => {
                    return Err(source_context(
                        "checking Vibeshine DRM publication-time frame capture",
                        error,
                    ));
                }
            };
        let legacy = matches!(acquisition, Acquisition::Legacy(_));
        let frame_acquisition = if legacy {
            warn_legacy(&logger)
        } else {
            Decision::fulfilled()
        };
        let gamma = gamma::CaptureGamma::new(&device, card, route.crtc, legacy, logger);
        Ok(Self {
            device,
            connector: source.connector,
            connector_id,
            encoder_id: route.encoder,
            crtc_id: route.crtc,
            acquisition,
            frame_acquisition,
            freshness: Freshness::new(baseline, capture_epoch),
            gamma,
        })
    }

    pub(crate) fn capture(&mut self) -> io::Result<Option<CapturedFrame>> {
        let (mut frame, stable_gamma) = match &self.acquisition {
            Acquisition::AtPublication => match uapi::next_frame(
                &self.device,
                self.crtc_id,
                self.connector_id,
                self.freshness.last_sequence,
                PRESENTATION_WAIT.as_millis() as u32,
            ) {
                Ok(uapi::FrameReply::Ready(frame)) => (frame, None),
                Ok(uapi::FrameReply::Empty(sequence)) => {
                    self.freshness.last_sequence = sequence;
                    return Ok(None);
                }
                Ok(uapi::FrameReply::Timeout(_)) => return Ok(None),
                Ok(uapi::FrameReply::UnsupportedViewport) => return Err(unsupported_viewport()),
                Err(error) if retryable(&error) => return Ok(None),
                Err(error) => {
                    return Err(source_context(
                        "acquiring a completed Vibeshine DRM presentation",
                        error,
                    ));
                }
            },
            Acquisition::Legacy(primary) => match self.capture_legacy(primary)? {
                Some(frame) => frame,
                None => return Ok(None),
            },
        };
        if !self.freshness.offer(&frame) {
            return Ok(None);
        }
        let calibration = self.gamma.attach(&self.device, &mut frame, stable_gamma);
        let captured = CapturedFrame {
            frame,
            decision: self.frame_acquisition.clone(),
        };
        Ok(Some(captured.with_decision(calibration)))
    }

    /// Advance the cursor only once the broker sends this frame or passes it
    /// to a prepared snapshot worker. A probe to start GPU preparation must
    /// not consume an otherwise static scanout.
    pub(crate) fn consume_frame(&mut self, frame: &VirtualFrame) {
        self.freshness.consume(frame.sequence);
    }

    /// The broker must retain this wrapped frame through the final GPU read
    /// of these planes. Only the independent snapshot may leave the broker.
    pub(crate) fn snapshot_source(
        &self,
        leased: &VirtualFrame,
    ) -> io::Result<Option<Vec<FramePlane>>> {
        if leased.sequence != self.freshness.last_sequence {
            return Ok(None);
        }
        match uapi::snapshot_source(&self.device, self.crtc_id, leased) {
            Err(error) if retryable(&error) => Ok(None),
            Err(error)
                if error.raw_os_error().map(Errno::from_raw_os_error) == Some(Errno::NOTTY) =>
            {
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "the Vibeshine DRM driver lacks the native source export",
                ))
            }
            result => {
                result.map_err(|error| source_context("exporting the paired native frame", error))
            }
        }
    }

    fn capture_legacy(&self, primary: &PrimaryPlane) -> io::Result<Option<LegacyFrame>> {
        legacy_capture(
            self.freshness.last_sequence,
            Instant::now() + PRESENTATION_WAIT,
            |after, timeout_ms| uapi::presentation(&self.device, self.crtc_id, after, timeout_ms),
            || {
                self.check_route()?;
                let viewport = self.legacy_viewport(primary)?;
                Ok((viewport, self.gamma.before_legacy_export(&self.device)))
            },
            || uapi::export_frame(&self.device, self.crtc_id),
        )
    }

    fn legacy_viewport(&self, primary: &PrimaryPlane) -> io::Result<(u32, u32)> {
        let crtc = uapi::crtc(&self.device, self.crtc_id)?;
        let (width, height) = active_mode(&crtc)?;
        if !primary.check_viewport(&self.device, self.crtc_id, crtc.fb_id, width, height)? {
            return Err(unsupported_viewport());
        }
        Ok((width, height))
    }

    fn check_route(&self) -> io::Result<()> {
        let route = current_route(&self.device, self.connector_id, self.connector)?;
        if route.encoder != self.encoder_id || route.crtc != self.crtc_id {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the selected virtual display was reassigned to a different scanout",
            ));
        }
        Ok(())
    }
}

/// A connector hotplug may leave latched scanout from before authorization.
/// For an unmanaged lease keep the broker-open sequence fence. A freshly
/// managed lease has an earlier trusted timestamp: this lets an idle display
/// supply its initial modeset frame even when it painted before OPEN.
struct Freshness {
    last_sequence: u64,
    capture_epoch: Option<u64>,
}

impl Freshness {
    fn new(open_sequence: u64, capture_epoch: Option<u64>) -> Self {
        Self {
            last_sequence: if capture_epoch.is_some() {
                0
            } else {
                open_sequence
            },
            capture_epoch,
        }
    }

    fn offer(&mut self, frame: &VirtualFrame) -> bool {
        if frame.sequence <= self.last_sequence {
            return false;
        }
        // Retire rejected presentations so we don't keep exporting old
        // scanout. Valid offers stay retryable until the broker consumes one.
        if self
            .capture_epoch
            .is_some_and(|epoch| frame.timestamp_ns <= epoch)
        {
            self.consume(frame.sequence);
            return false;
        }
        true
    }

    fn consume(&mut self, sequence: u64) {
        self.last_sequence = self.last_sequence.max(sequence);
    }
}

type LegacyGamma = Option<io::Result<Option<GammaLut>>>;
type LegacyFrame = (VirtualFrame, LegacyGamma);

fn legacy_capture(
    last_sequence: u64,
    deadline: Instant,
    mut presentation: impl FnMut(u64, u32) -> io::Result<uapi::Presentation>,
    mut inspect: impl FnMut() -> io::Result<((u32, u32), LegacyGamma)>,
    mut export: impl FnMut() -> io::Result<Option<VirtualFrame>>,
) -> io::Result<Option<LegacyFrame>> {
    let mut observed = last_sequence;
    let mut retry_current = false;
    loop {
        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u32;
        if remaining_ms == 0 {
            return Ok(None);
        }
        // A no-op commit or another reader can make export temporarily busy
        // without advancing the sequence. Wait briefly for a flip, then retry
        // the current presentation if it is still newer than our baseline.
        let timeout_ms = if retry_current { 1 } else { remaining_ms };
        let present = match presentation(observed, timeout_ms) {
            Ok(present) => present,
            Err(error) if retryable(&error) => return Ok(None),
            Err(error) => {
                return Err(source_context(
                    "checking completed Vibeshine DRM presentations",
                    error,
                ));
            }
        };
        if present.sequence <= last_sequence || (!retry_current && present.sequence == observed) {
            return Ok(None);
        }
        observed = present.sequence;
        retry_current = true;
        if present.pending {
            continue;
        }
        // Query KMS before exporting. Once we hold a lease, a modeset may
        // wait for its release while holding the locks these queries need.
        let (viewport, gamma) = match inspect() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let current = presentation(observed, 0).map_err(|error| {
                    source_context("checking the completed KMS presentation", error)
                })?;
                if current.sequence == observed && !current.pending {
                    return Err(error);
                }
                continue;
            }
        };
        match export() {
            Ok(Some(frame)) if frame.sequence == observed => {
                // GET_FRAME_COLOR grants a lease only with no retiring
                // commit. The unchanged sequence binds our KMS snapshot to
                // that export. A commit queued AFTER that lease is pinned
                // cannot invalidate the leased frame; it must wait for it.
                if viewport != (frame.width, frame.height) {
                    return Err(unsupported_viewport());
                }
                return Ok(Some((frame, gamma)));
            }
            Ok(Some(_)) => continue, // A newer flip needs its own KMS snapshot.
            Ok(None) => retry_current = false, // A blank presentation needs a new flip.
            Err(error) if retryable(&error) => continue,
            Err(error) => return Err(export_error(error)),
        }
    }
}

fn open_card(card: u32) -> io::Result<(OwnedFd, (i32, i32))> {
    let device = fs::open(
        format!("/dev/dri/card{card}"),
        OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|error| context("opening the selected DRM device", error.into()))?;
    let info = fs::fstat(&device)?;
    if FileType::from_raw_mode(info.st_mode) != FileType::CharacterDevice
        || info.st_rdev != fs::makedev(DRM_MAJOR, card)
    {
        return Err(wrong_device());
    }
    let driver = uapi::driver(&device)?;
    if driver.name != VIBESHINE_DRIVER {
        return Err(wrong_device());
    }
    uapi::release_unintended_master(&device)?;
    Ok((device, driver.version))
}

fn wrong_device() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "the selected device is not the Vibeshine DRM primary node",
    )
}

fn current_route(device: &OwnedFd, id: u32, index: u32) -> io::Result<Route> {
    let connector = uapi::connector(device, id)?;
    if connector.connector_id != id
        || connector.connector_type != uapi::DRM_MODE_CONNECTOR_VIRTUAL
        || connector.connector_type_id != index
    {
        return Err(invalid_data(
            "KMS did not identify the selected virtual connector",
        ));
    }
    if connector.connection != uapi::DRM_MODE_CONNECTED || connector.encoder_id == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "the selected Virtual Screen connector has no active encoder",
        ));
    }
    let encoder = uapi::encoder(device, connector.encoder_id)?;
    if encoder.crtc_id == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "the selected Virtual Screen connector has no active CRTC",
        ));
    }
    Ok(Route {
        encoder: connector.encoder_id,
        crtc: encoder.crtc_id,
    })
}

fn active_mode(crtc: &uapi::Crtc) -> io::Result<(u32, u32)> {
    if crtc.mode_valid == 0 || crtc.mode.hdisplay == 0 || crtc.mode.vdisplay == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "the selected Virtual Screen connector has no active mode",
        ));
    }
    Ok((crtc.mode.hdisplay.into(), crtc.mode.vdisplay.into()))
}

fn retryable(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error().map(Errno::from_raw_os_error),
        Some(Errno::BUSY | Errno::AGAIN | Errno::INTR)
    )
}

fn unsupported_publication_abi(version: (i32, i32), error: &io::Error) -> bool {
    // DRM core can report EINVAL for an unregistered private command. Only
    // versions before 1.6 may lack NEXT_FRAME after this valid probe.
    version.0 == 1
        && (0..6).contains(&version.1)
        && matches!(
            error.raw_os_error().map(Errno::from_raw_os_error),
            Some(Errno::NOTTY | Errno::INVAL)
        )
}

fn warn_legacy(logger: &Logger) -> Decision {
    let warning = Warning::new(
        "Virtual Screen cannot acquire frames at presentation time",
        "The running Vibeshine DRM driver does not support publication-time frame leases.",
        "Capture will use the existing viewport-verified frame export and may miss frames during frequent display updates.",
    )
    .for_operation("virtual_screen.open", FailureAction::Degrade);
    Decision::explained(logger, warning)
}

fn unsupported_viewport() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "the primary plane of the virtual output does not show a complete untransformed framebuffer",
    )
}

fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn context(action: &'static str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{action}: {error}"))
}

fn source_context(action: &'static str, error: io::Error) -> io::Error {
    let kind = match error.raw_os_error().map(Errno::from_raw_os_error) {
        Some(Errno::NOENT | Errno::NODEV | Errno::NXIO | Errno::NOLINK) => {
            io::ErrorKind::NotConnected
        }
        _ => error.kind(),
    };
    io::Error::new(kind, format!("{action}: {error}"))
}

fn export_error(error: io::Error) -> io::Error {
    if error.raw_os_error().map(Errno::from_raw_os_error) == Some(Errno::NOTTY) {
        return io::Error::new(
            io::ErrorKind::Unsupported,
            "the Vibeshine DRM driver lacks the color-aware leased frame ABI",
        );
    }
    source_context("exporting a color-aware leased virtual frame", error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::logging::Diagnostic;

    fn frame(sequence: u64) -> VirtualFrame {
        VirtualFrame {
            sequence,
            width: 3840,
            height: 2160,
            fourcc: u32::from_le_bytes(*b"XR24"),
            modifier: 0,
            timestamp_ns: sequence * 1_000_000,
            color: crate::FrameColor::Srgb,
            gamma_lut: None,
            planes: Vec::new(),
        }
    }

    #[test]
    fn managed_startup_accepts_one_verified_frame_that_painted_before_open() {
        let mut state = Freshness::new(42, Some(41_500_000));
        assert_eq!(state.last_sequence, 0);
        assert!(!state.offer(&frame(41)), "latched before the grant");
        assert_eq!(
            state.last_sequence, 41,
            "never reserve that stale scanout again"
        );
        let startup = frame(42);
        assert!(
            state.offer(&startup),
            "painted after the grant but before OPEN"
        );
        assert!(
            state.offer(&startup),
            "release and retry the lease after GPU preparation"
        );
        state.consume(startup.sequence);
        assert!(
            !state.offer(&startup),
            "only deliver each completed scanout once"
        );
        assert!(state.offer(&frame(43)));
    }

    #[test]
    fn external_output_still_requires_a_presentation_after_broker_open() {
        let mut state = Freshness::new(42, None);
        assert!(!state.offer(&frame(42)));
        assert!(state.offer(&frame(43)));
    }

    fn verified_viewport() -> io::Result<((u32, u32), LegacyGamma)> {
        Ok(((3840, 2160), None))
    }

    #[test]
    fn legacy_capture_hands_off_a_verified_lease_even_with_next_flip_queued() {
        let queued = std::cell::Cell::new(false);
        let (frame, _) = legacy_capture(
            41,
            Instant::now() + Duration::from_secs(1),
            |_, _| {
                Ok(uapi::Presentation {
                    sequence: 42,
                    pending: queued.get(),
                })
            },
            verified_viewport,
            || {
                // The driver grants a lease for 42 before the compositor can
                // queue 43. Any later WAIT_PRESENT reports 42 and PENDING.
                queued.set(true);
                Ok(Some(frame(42)))
            },
        )
        .unwrap()
        .expect("queuing the next flip does not invalidate the pinned frame");
        assert_eq!(frame.sequence, 42);
    }

    #[test]
    fn legacy_capture_retries_a_fresh_sequence_after_pending_and_busy() {
        let mut presentations = [(41, true), (42, false), (42, false)].into_iter();
        let mut exports = [Err(Errno::BUSY.into()), Ok(Some(frame(42)))].into_iter();
        let (frame, _) = legacy_capture(
            41,
            Instant::now() + Duration::from_secs(1),
            |after, timeout| {
                let (expected_after, pending) = presentations.next().expect("extra wait");
                assert_eq!(after, expected_after);
                if after == 42 {
                    assert_eq!(timeout, 1);
                }
                Ok(uapi::Presentation {
                    sequence: 42,
                    pending,
                })
            },
            verified_viewport,
            || exports.next().expect("extra export"),
        )
        .unwrap()
        .expect("retry the same fresh sequence without requiring another flip");
        assert_eq!(frame.sequence, 42);
        assert!(presentations.next().is_none() && exports.next().is_none());
    }

    #[test]
    fn legacy_capture_does_not_export_a_frame_from_before_open() {
        let result = legacy_capture(
            41,
            Instant::now() + Duration::from_secs(1),
            |_, _| {
                Ok(uapi::Presentation {
                    sequence: 41,
                    pending: false,
                })
            },
            || panic!("stale sequence must not be inspected"),
            || panic!("stale sequence must not be exported"),
        )
        .unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn legacy_capture_verifies_the_viewport_for_the_exact_exported_sequence() {
        let mut presentations = [42, 43].into_iter();
        let mut viewports = [Ok(((3840, 2160), None)), Ok(((1920, 1080), None))].into_iter();
        let result = legacy_capture(
            41,
            Instant::now() + Duration::from_secs(1),
            |_, _| {
                Ok(uapi::Presentation {
                    sequence: presentations.next().expect("extra wait"),
                    pending: false,
                })
            },
            || viewports.next().expect("extra viewport inspection"),
            || Ok(Some(frame(43))),
        );
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::Unsupported));
        assert!(viewports.next().is_none());
    }

    #[test]
    fn legacy_capture_never_exports_a_stably_reassigned_route() {
        let result = legacy_capture(
            41,
            Instant::now() + Duration::from_secs(1),
            |_, _| {
                Ok(uapi::Presentation {
                    sequence: 42,
                    pending: false,
                })
            },
            || Err(io::ErrorKind::NotConnected.into()),
            || panic!("an unverified route must not be exported"),
        );
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::NotConnected));
    }

    #[test]
    fn disconnected_device_errors_survive_capture_context() {
        for error in [Errno::NOENT, Errno::NODEV, Errno::NXIO, Errno::NOLINK] {
            assert_eq!(
                export_error(error.into()).kind(),
                io::ErrorKind::NotConnected
            );
        }
        assert_eq!(
            export_error(Errno::NOTTY.into()).kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(
            export_error(Errno::ACCESS.into()).kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn only_a_missing_ioctl_on_a_legacy_drm_version_selects_legacy_capture() {
        for error in [Errno::NOTTY, Errno::INVAL] {
            assert!(unsupported_publication_abi((1, 5), &error.into()));
            assert!(!unsupported_publication_abi((1, 6), &error.into()));
            assert!(!unsupported_publication_abi((2, 0), &error.into()));
        }
        for error in [Errno::ACCESS, Errno::BUSY, Errno::NODEV, Errno::INTR] {
            assert!(!unsupported_publication_abi((1, 5), &error.into()));
        }
        assert!(!unsupported_publication_abi(
            (1, 5),
            &invalid_data("bad reply")
        ));
    }

    #[test]
    fn legacy_warning_identifies_lost_capability_and_possible_frame_loss() {
        let (send, receive) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |record| {
            send.send(record.clone()).unwrap();
            Err(io::Error::other("diagnostic sink unavailable"))
        });
        let decision = warn_legacy(&logger);
        let Diagnostic::Warning(warning) = receive.try_recv().unwrap() else {
            panic!("expected a structured warning");
        };
        assert_eq!(warning.action, FailureAction::Degrade);
        assert!(warning.reason.contains("publication-time frame leases"));
        assert!(warning.outcome.contains("viewport-verified frame export"));
        assert!(warning.outcome.contains("may miss frames"));
        assert_eq!(decision.explanation(), Some(&warning));
        assert!(receive.try_recv().is_err());
    }
}
