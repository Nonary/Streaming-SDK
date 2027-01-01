use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(any(target_os = "linux", windows))]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use streaming_host_network_reporting::{Condition, ReasonCode};
use streaming_host_sdk::application::ApplicationExit;
#[cfg(any(target_os = "linux", windows))]
use streaming_host_sdk::encoder::ColorSpace;
#[cfg(target_os = "linux")]
use streaming_host_sdk::encoder::HdrMetadata;
use streaming_host_sdk::encoder::{
    AccessUnit, Codec, EncoderConfig, EncoderControl, EncoderFrame, FrameKind, FrameRate,
    PyroWaveConfig,
};
use streaming_host_sdk::logging::{FailureAction, Logger, Warning};
use streaming_host_sdk::stream::{GamepadFeedback, InputEvent};
use streaming_host_sdk::trace::{Activity, Outcome, Trace, Track};
use streaming_host_services::desktop_session;
#[cfg(not(target_os = "linux"))]
use streaming_host_services::encoder::EncoderRegistry;
use streaming_host_services::encoder::EncoderVideo;
#[cfg(any(test, target_os = "linux", windows))]
use streaming_host_services::stream_layers::VideoLayer;
use streaming_host_services::stream_layers::{CaptureLayer, InputLayer, LayerError, Pending};
use streaming_host_services::{
    FallbackAssessment, FallbackCandidate, FallbackStatus, HostEvidence, ManagedTarget,
    NetworkHost, Origin,
};

mod audio;
mod console;
#[cfg(target_os = "linux")]
mod deferred;
mod feedback;
mod remote_input;
mod trace;
mod tuning;
use super::crypto::{ControlOpener, ControlSealer, Direction};
use super::delivery;
use super::enet::peer::{Config as PeerConfig, Delivery, Event, Peer, PeerError, State};
use super::hdr::{HDR_MODE, HdrState};
#[cfg(target_os = "linux")]
use super::input::LinuxInput;
use super::input::{InputPacket, decode_for_client};
use super::input::{PlayerOne, PlayerOneRoute};
use super::negotiation::{Config, PyroWire};
use super::video::{VideoConfig, VideoPacketizer};
#[cfg(any(windows, target_os = "macos"))]
use crate::encoder::register_builtin;
use crate::{
    Error, Pairing,
    encoder::{EncoderModule, PyroWavePolicy},
};
#[cfg(target_os = "linux")]
use crate::{
    capture::{FrameColor, VirtualFrame, VirtualScreenSource},
    encoder::KeepFrame,
};
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos::{
    CaptureRetention, SessionFrame, from_encoder_frame, into_encoder_frame, matching_frame,
};
#[cfg(target_os = "macos")]
pub(super) use macos::{DisplayHold, prepare};
#[cfg(windows)]
pub(super) mod windows;
#[cfg(windows)]
use windows::{CaptureRetention, SessionFrame};
#[cfg(windows)]
pub(super) use windows::{DisplayHold, prepare};
#[cfg(target_os = "linux")]
type SessionFrame = VirtualFrame;
#[cfg(target_os = "linux")]
type CaptureRetention = VideoLayer<VirtualFrame, VirtualFrame>;
use audio::{AudioEndpoint, AudioTransport};
use feedback::Feedback;

#[cfg(target_os = "macos")]
const CAPTURE_ROUTE: &str = "macOS desktop capture";
#[cfg(target_os = "macos")]
const INPUT_ROUTE: &str = "macOS desktop input";
const SETUP: Duration = Duration::from_secs(8);
// Moonlight sends its video probe every 500 ms. A late control handshake
// should still leave time for two probes, without renewing the setup budget.
const VIDEO_PROBE_RETRY: Duration = Duration::from_secs(1);
const INPUT_BACKLOG: usize = 64;
const ACTIVE_IDLE: Duration = Duration::from_secs(15);
const ROUTE_RETRY: Duration = Duration::from_millis(250);
#[cfg(target_os = "linux")]
const CAPTURE_ROUTE: &str = "Virtual Screen";
#[cfg(windows)]
const CAPTURE_ROUTE: &str = "Windows desktop capture";
#[cfg(target_os = "linux")]
const INPUT_ROUTE: &str = "Linux uinput";
#[cfg(windows)]
const INPUT_ROUTE: &str = "Windows desktop input";
const CAPTURE_MODE_SETTLE: Duration = Duration::from_secs(3);

pub(super) struct Sockets {
    audio: UdpSocket,
    video: UdpSocket,
    control: UdpSocket,
}

impl Sockets {
    pub fn bind(ip: IpAddr, ports: [u16; 3]) -> io::Result<Self> {
        fn bind(ip: IpAddr, port: u16) -> io::Result<UdpSocket> {
            let socket = UdpSocket::bind(SocketAddr::new(ip, port))?;
            socket.set_nonblocking(true)?;
            Ok(socket)
        }
        let audio = bind(ip, ports[0])?;
        let video = bind(ip, ports[1])?;
        #[cfg(windows)]
        {
            // Standard video emits an entire encoded picture plus FEC in a
            // burst. Winsock's default UDP queue can fill mid-keyframe.
            let socket = socket2::SockRef::from(&video);
            const BURST: usize = 1024 * 1024;
            if !socket.send_buffer_size().is_ok_and(|size| size >= BURST)
                && let Err(error) = socket.set_send_buffer_size(BURST)
            {
                let _ = streaming_host_module_state::diagnostic_logger("moonlight-session")
                    .log_warning(
                        "Windows could not enlarge the video send buffer",
                        &error.to_string(),
                        "The stream keeps the existing buffer and retries brief send stalls",
                    );
            }
        }
        Ok(Self {
            audio,
            video,
            control: bind(ip, ports[2])?,
        })
    }

    pub(super) fn ports(&self) -> io::Result<[u16; 3]> {
        Ok([
            self.audio.local_addr()?.port(),
            self.video.local_addr()?.port(),
            self.control.local_addr()?.port(),
        ])
    }

    pub fn discard_queued(&self) -> io::Result<()> {
        // Discard idle traffic before publishing the next launch. The bound
        // keeps a busy UDP sender from delaying the launch indefinitely.
        // Winsock reports WSAEMSGSIZE for a truncated datagram, even when
        // discarding it. Reuse one full-size buffer for the whole reservation.
        let mut datagram = vec![0; usize::from(u16::MAX)];
        for socket in [&self.audio, &self.video, &self.control] {
            for _ in 0..256 {
                match socket.recv_from(&mut datagram) {
                    Ok(_) => (),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    // A previous client may have closed its port while the
                    // final packet was in flight. Consume its asynchronous
                    // Winsock notification like any other stale datagram.
                    #[cfg(windows)]
                    Err(error) if error.kind() == io::ErrorKind::ConnectionReset => continue,
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }
}

pub(super) struct Context<'a> {
    pub hooks: super::extensions::Bindings,
    pub pairing: &'a Pairing,
    pub host: &'a NetworkHost,
    pub logger: &'a Logger,
    pub cancelled: &'a AtomicBool,
    pub stopping: &'a AtomicBool,
}

impl Context<'_> {
    #[cfg(target_os = "linux")]
    fn open_capture(
        &self,
        display: &DisplayHold,
        retained: &CaptureRetention,
        observers: Option<&std::path::Path>,
        editor: Option<super::local::Editor>,
    ) -> Result<CaptureLayer<VirtualFrame>, LayerError> {
        if let Some(private) = &self.hooks.linux_desktop {
            return (private.capture)(
                self.logger.clone(),
                self.hooks.clone(),
                retained,
                display.mode,
                editor,
            );
        }
        self.pairing.virtual_screen().start_pinned(
            display.source,
            retained,
            observers,
            self.hooks.clone(),
            display.render,
        )
    }

    pub(super) fn stopped(&self) -> bool {
        #[cfg(windows)]
        if self.pairing.greeter_client.is_some() && !crate::capture::desktop::login_active() {
            use crate::handoff::Phase;
            match self.pairing.handoff.as_ref() {
                Some(h) if matches!(h.phase(), Phase::Approved(_) | Phase::Waiting) => (),
                Some(h) if h.phase() == Phase::Playing && h.suspend() => (),
                _ => return true,
            }
        }
        self.cancelled.load(Ordering::Acquire) || self.stopping.load(Ordering::Acquire)
    }

    fn warn(&self, reason: &str, outcome: &str) {
        let _ = self
            .logger
            .log_warning("Moonlight stream operation", reason, outcome);
    }

    fn check_monitor(
        &self,
        display: &DisplayHold,
        target: &mut ManagedTarget,
    ) -> Result<(), Error> {
        if let Some(session) = &self.hooks.client
            && session.remote_monitor().is_some()
            && (!display.matches_monitor(session)
                || !display.owned_virtual()
                || display.share_owner.as_ref() != Some(&session.client.id))
        {
            let cause = "The host could not verify the private display assigned to this device";
            self.assess_source(
                target,
                ReasonCode::CaptureNoViableBackend,
                CAPTURE_ROUTE,
                one_route(CAPTURE_ROUTE, FallbackStatus::Untested),
                cause,
            );
            return Err(io::Error::from(io::ErrorKind::NotConnected).into());
        }
        Ok(())
    }

    fn assess_source(
        &self,
        target: &mut ManagedTarget,
        reason: ReasonCode,
        route: &str,
        evidence: HostEvidence,
        cause: &str,
    ) {
        let receipt = target.assess(
            Origin::component("Moonlight media"),
            Condition {
                reason,
                error: Some(cause.into()),
            },
            evidence,
        );
        let outcome = if receipt.decision == streaming_host_services::Decision::NeedsEvidence {
            "The host has not established the required route and can retry preparation"
        } else {
            "The host cannot provide this required part of the stream"
        };
        self.log_assessment(route, cause, outcome, receipt.audit_id.get());
    }

    fn log_decision(&self, cause: &str, audit_id: u64) {
        self.log_assessment(
            "Moonlight media",
            cause,
            "The host ends the affected stream",
            audit_id,
        );
    }

    fn log_assessment(&self, route: &str, cause: &str, outcome: &str, audit_id: u64) {
        let message = match self.hooks.connection_id {
            Some(id) => format!("Moonlight connection #{id}: {route} operation failed"),
            None => format!("{route} could not fulfill a Moonlight operation"),
        };
        let mut warning = Warning::new(&message, cause, outcome)
            .for_operation("moonlight.media", FailureAction::FailOperation);
        warning.audit_id = Some(audit_id);
        let _ = self.logger.record_warning(warning);
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
pub(super) struct DisplayHold {
    session: Option<Arc<Mutex<streaming_host_display_engine::linux::Session>>>,
    pub(super) mode: super::negotiation::Mode,
    render: streaming_host_display_engine::Mode,
    pub(super) source: VirtualScreenSource,
    pub(super) share_owner: Option<String>,
    hdr_prepared: bool,
}

#[cfg(target_os = "linux")]
impl DisplayHold {
    fn matches_monitor(&self, session: &crate::client::stream::Session) -> bool {
        session
            .remote_monitor()
            .is_some_and(|monitor| monitor.source == self.source)
            && self
                .session
                .as_ref()
                .is_some_and(|s| s.lock().unwrap_or_else(|e| e.into_inner()).monitor_ready())
    }

    pub(super) fn for_other_role(&self) -> Self {
        self.clone()
    }

    pub(super) fn owned_virtual(&self) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        session.lock().unwrap_or_else(|e| e.into_inner()).route()
            == streaming_host_display_engine::linux::Route::Owned
    }
}

#[cfg(all(test, target_os = "linux"))]
impl DisplayHold {
    pub(super) fn fixture(mode: super::negotiation::Mode, logger: Logger) -> Self {
        let source = VirtualScreenSource {
            connector: 9021,
            card: None,
        };
        let session = streaming_host_display_engine::linux::prepare(
            streaming_host_display_engine::linux::Request {
                connector: source.connector,
                card: source.card,
                mode: streaming_host_display_engine::Mode {
                    width: mode.width,
                    height: mode.height,
                    refresh_millihz: mode.fps * 1000,
                },
            },
            false,
            false,
            logger,
            || false,
        )
        .result
        .unwrap();
        Self {
            share_owner: None,
            session: Some(Arc::new(Mutex::new(session))),
            mode,
            render: super::compatibility::display_mode(mode, None),
            source,
            hdr_prepared: false,
        }
    }
}

struct Desktop {
    #[cfg(target_os = "linux")]
    foreground: Option<super::rtx_hdr::Foreground>,
    retained: CaptureRetention,
    #[cfg(target_os = "linux")]
    observers: Option<PathBuf>,
    #[cfg(windows)]
    recovery: windows::Recovery,
    #[cfg(windows)]
    local_adapter: Option<Arc<str>>,
    display: DisplayHold,
    #[cfg(target_os = "linux")]
    launch_color: crate::frame_limiter::proton::LaunchColor,
    #[cfg(target_os = "linux")]
    placement_capture: streaming_host_display_engine::linux::Request,
}

// Both routes keep the host's session authority for control/input and
// capture recovery. A local producer has no codec, keyframes or drain.
enum Output {
    Coded(EncoderVideo),
    #[cfg(any(windows, target_os = "linux"))]
    Local(super::local::Sink, Mutex<ManagedTarget>),
}

impl Output {
    fn coded(&self) -> Option<&EncoderVideo> {
        match self {
            Self::Coded(video) => Some(video),
            #[cfg(any(windows, target_os = "linux"))]
            Self::Local(..) => None,
        }
    }

    fn activate(&self, session: ManagedTarget) -> Result<(), LayerError> {
        match self {
            Self::Coded(video) => video.activate(session),
            #[cfg(any(windows, target_os = "linux"))]
            Self::Local(_, target) => {
                let mut target = target.lock().unwrap_or_else(|e| e.into_inner());
                if target.id().kind() != streaming_host_services::TargetKind::Request
                    || session.id().kind() != streaming_host_services::TargetKind::Session
                {
                    return Err(LayerError::Unavailable("local video session"));
                }
                *target = session;
                Ok(())
            }
        }
    }

    fn assess_target(
        &self,
        condition: Condition,
        evidence: HostEvidence,
    ) -> Result<streaming_host_services::DecisionReceipt, LayerError> {
        match self {
            Self::Coded(video) => video.assess_target(condition, evidence),
            #[cfg(any(windows, target_os = "linux"))]
            Self::Local(_, target) => Ok(target.lock().unwrap_or_else(|e| e.into_inner()).assess(
                Origin::component("Moonlight media"),
                condition,
                evidence,
            )),
        }
    }
}

pub(super) struct Prepared {
    // Drop capture before its downstream retention worker and display.
    capture: Option<CaptureLayer<SessionFrame>>,
    synthetic: Option<CaptureLayer<Vec<AccessUnit>>>,
    desktop: Option<Desktop>,
    input: InputLayer,
    player_one: Option<PlayerOneRoute>,
    initial_units: Vec<AccessUnit>,
    video_traces: trace::Frames,
    hdr_states: VecDeque<(u64, u64, HdrState)>,
    encoder: Output,
    packetizer: VideoPacketizer,
    effective_hdr: bool,
    #[cfg(windows)]
    synthesis: Option<streaming_host_sdk::encoder::RtxHdrSettings>,
    video_wire_bitrate: Option<u64>,
    control: Control,
    audio_key: Option<(zeroize::Zeroizing<[u8; 16]>, u32)>,
    settings: super::settings::StreamSettings,
}

#[cfg(target_os = "linux")]
impl Prepared {
    pub(super) fn local_source(&self) -> Option<Arc<super::local::Source>> {
        let render = self.desktop.as_ref()?.display.render;
        if self.effective_hdr {
            return None;
        }
        super::local::Source::new(render.width, render.height).ok()
    }
    pub(super) fn launch_color(&self) -> Option<crate::frame_limiter::proton::LaunchColor> {
        self.desktop.as_ref().map(|desktop| desktop.launch_color)
    }

    /// Watch for this launch's new windows on the session-owned display.
    pub(super) fn placement(
        &self,
        deadline: Instant,
    ) -> std::io::Result<streaming_host_display_engine::linux::placement::Placement> {
        let desktop = self
            .desktop
            .as_ref()
            .ok_or_else(|| io::Error::other("No desktop for placement"))?;
        desktop
            .display
            .session
            .as_ref()
            .ok_or_else(|| io::Error::other("The worker owns its display"))?
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .placement_before(desktop.placement_capture, deadline)
    }
}

/// Local to one PLAY exchange. Never transfer a fallback to a different source,
/// resume, or a display whose HDR policy is to preserve the user's setting.
#[cfg(target_os = "linux")]
#[derive(Default)]
pub(super) struct CaptureColorRetry<'a> {
    resume: Option<&'a DisplayHold>,
    sdr_source: Option<VirtualScreenSource>,
}

#[cfg(target_os = "linux")]
impl<'a> CaptureColorRetry<'a> {
    pub(super) fn new(resume: Option<&'a DisplayHold>) -> Self {
        Self {
            resume,
            sdr_source: None,
        }
    }

    fn policy(&self, source: VirtualScreenSource, hdr: Option<bool>) -> Option<bool> {
        if self.sdr_source == Some(source) && hdr == Some(true) {
            Some(false)
        } else {
            hdr
        }
    }

    fn can_try_sdr(
        &self,
        source: VirtualScreenSource,
        route: streaming_host_display_engine::linux::Route,
        hdr_prepared: bool,
    ) -> bool {
        self.resume.is_none()
            && self.sdr_source != Some(source)
            && hdr_prepared
            && route == streaming_host_display_engine::linux::Route::Owned
    }

    fn observed(
        &mut self,
        source: VirtualScreenSource,
        route: streaming_host_display_engine::linux::Route,
        fresh_hdr_launch: bool,
        cause: &Error,
    ) -> bool {
        if self.can_try_sdr(source, route, fresh_hdr_launch) && cause.is::<UnqualifiedColor>() {
            self.sdr_source = Some(source);
            true
        } else {
            false
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct UnqualifiedColor;
#[cfg(target_os = "linux")]
impl std::fmt::Display for UnqualifiedColor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The selected output presented frames of the requested size but did not establish their transfer characteristics for PyroWave")
    }
}
#[cfg(target_os = "linux")]
impl std::error::Error for UnqualifiedColor {}

#[cfg(target_os = "linux")]
fn pyrowave_render_size(
    rules: &serde_json::Value,
    wire: streaming_host_display_engine::Mode,
) -> Option<(u32, u32)> {
    let requested = format!("{}x{}", wire.width, wire.height);
    rules.as_array()?.iter().find_map(|rule| {
        let resolution = rule.get("requested_resolution")?.as_str()?;
        let fps = rule
            .get("requested_fps")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if resolution != requested
            || (!fps.is_empty()
                && fps.parse::<u32>().ok()?.checked_mul(1000)? != wire.refresh_millihz)
        {
            return None;
        }
        let (w, h) = rule.get("final_resolution")?.as_str()?.split_once('x')?;
        Some((w.parse().ok()?, h.parse().ok()?))
    })
}

#[cfg(target_os = "linux")]
pub(super) fn prepare(
    ctx: &Context<'_>,
    remote_input_key: (&[u8; 16], u32),
    mut config: Config,
    attempt: &streaming_host_services::ExchangeAttempt,
    (settings, player_one): (&super::settings::StreamSettings, Option<PlayerOne>),
    color_retry: &mut CaptureColorRetry<'_>,
    deadline: Instant,
) -> Result<Prepared, Error> {
    #[cfg(test)]
    if ctx.pairing.extensions.test_synthetic_desktop {
        // Use ordinary PLAY, encoding and transport with a black video source.
        // Never acquire a desktop, lease or input device in this test.
        assert!(
            !ctx.hooks
                .client
                .as_ref()
                .unwrap()
                .grants()
                .uses_input_provider()
        );
        return remote_input::prepare(ctx, remote_input_key.0, config, attempt, settings, deadline);
    }
    if ctx.hooks.client.as_ref().is_some_and(|s| s.input_only) {
        return remote_input::prepare(ctx, remote_input_key.0, config, attempt, settings, deadline);
    }
    let (key, key_id) = remote_input_key;
    let mut request = attempt.target();
    let snapshot = ctx.pairing.config.snapshot().inspect_err(|_| {
        ctx.warn(
            "The committed display and video settings could not be read",
            "The host retries before changing the output or applying an encoder budget",
        );
    })?;
    let pyrowave_policy = prepare_pyrowave(ctx, &mut config, &snapshot.value);
    let mut control = Control::new(key, config.connect_data)?;
    control.capture_timing = config.capture_timing;
    control.delivery_reports = config.delivery_reports;
    let video_config = VideoConfig {
        packet_size: config.packet_size,
        capture_timing: config.capture_timing,
        fec_percentage: pyrowave_policy
            .map_or(config.fec_percentage, |p| p.critical_fec_percentage),
        min_parity_shards: config
            .pyrowave
            .map_or(config.min_fec, |p| p.min_parity_shards),
        max_fec_blocks: 4,
    };
    let packetizer = if config.pyrowave.is_some() {
        VideoPacketizer::new_pyrowave(video_config)?
    } else {
        VideoPacketizer::new(video_config)?
    };
    let observers = std::env::var_os("VIBESHINE_CAPTURE_HOOKS").map(PathBuf::from);
    let screen = ctx.pairing.virtual_screen();
    let mut sdr_retry = false;
    let display = if let Some(display) = color_retry.resume {
        display.clone()
    } else if ctx.hooks.linux_desktop.is_some() {
        DisplayHold {
            session: None,
            mode: config.mode,
            render: super::compatibility::display_mode(config.mode, None),
            share_owner: None,
            hdr_prepared: false,
            source: VirtualScreenSource {
                connector: 0,
                card: None,
            },
        }
    } else {
        let monitor = ctx.hooks.client.as_ref().and_then(|s| s.remote_monitor());
        let source = monitor
            .map_or_else(|| screen.session_source(), |m| Ok(m.source))
            .inspect_err(|error| {
                if !ctx.stopped() {
                    let (cause, evidence) = route_failure(CAPTURE_ROUTE, error);
                    ctx.assess_source(
                        &mut request,
                        ReasonCode::CaptureNoViableBackend,
                        CAPTURE_ROUTE,
                        evidence,
                        &cause,
                    );
                }
            })?;
        let mut display_mode = ctx.hooks.virtual_mode(config.mode);
        let wire = super::compatibility::display_mode(config.mode, None);
        if config.pyrowave.is_some() {
            let output = (wire.width, wire.height);
            let mut size = (display_mode.width, display_mode.height);
            let option = |key| {
                snapshot
                    .value
                    .option(key)
                    .and_then(serde_json::Value::as_str)
            };
            // Keep explicit client render dimensions and shared monitor geometry.
            if monitor.is_none() && size == output && option("dd_resolution_option") == Some("auto")
            {
                let group = if option("dd_refresh_rate_option") == Some("auto") {
                    "mixed"
                } else {
                    "resolution_only"
                };
                if let Some(mapped) = snapshot
                    .value
                    .option("dd_mode_remapping")
                    .and_then(|rules| rules.get(group))
                    .and_then(|rules| pyrowave_render_size(rules, wire))
                {
                    size = mapped;
                }
            }
            if !streaming_host_encode_pyrowave::PyroWaveProvider::supports_dmabuf_size(size, output)
            {
                ctx.warn(
                    "The PyroWave render size cannot be downscaled at the stream aspect ratio",
                    "The host uses the stream dimensions and keeps the requested refresh",
                );
                size = output;
            }
            (display_mode.width, display_mode.height) = size;
        }
        let requested_hdr = config.hdr_requested
            && config
                .pyrowave
                .is_some_and(|wire| wire.bit_depth == streaming_host_sdk::encoder::BitDepth::Ten);
        // The display policy can leave the existing HDR mode untouched.
        let hdr_policy = if ctx.pairing.greeter_client.is_some() {
            Some(false)
        } else if snapshot
            .value
            .option("dd_hdr_option")
            .and_then(serde_json::Value::as_str)
            == Some("disabled")
        {
            None
        } else {
            Some(requested_hdr && config.rtx_hdr.is_none())
        };
        let hdr_policy = color_retry.policy(source, hdr_policy);
        sdr_retry = requested_hdr && hdr_policy == Some(false);
        let mut hdr_prepared = hdr_policy == Some(true);
        let prepare_display = |mode, hdr| {
            ctx.pairing
                .display
                .prepare_hdr(source, mode, hdr, monitor.is_some(), || {
                    ctx.stopped() || Instant::now() >= deadline
                })
        };
        let mut display_attempt = prepare_display(display_mode, hdr_policy);
        let base_rate = ctx.hooks.base_display_mode(config.mode).refresh_millihz;
        if display_attempt.is_err()
            && display_mode.refresh_millihz != base_rate
            && !ctx.stopped()
            && Instant::now() < deadline
        {
            ctx.warn(
                "The virtual output could not prepare the doubled Client refresh rate",
                "The host retries the same resolution and color mode at the original display rate",
            );
            display_mode.refresh_millihz = base_rate;
            display_attempt = prepare_display(display_mode, hdr_policy);
        }
        if display_attempt.is_err() && hdr_prepared && !ctx.stopped() && Instant::now() < deadline {
            ctx.warn(
                "The requested HDR Virtual Screen could not be prepared",
                "The host retries the selected output in SDR while retaining ten-bit video",
            );
            hdr_prepared = false;
            sdr_retry = true;
            display_attempt = prepare_display(display_mode, Some(false));
        }
        if display_attempt.is_err()
            && display_mode != wire
            && !ctx.stopped()
            && Instant::now() < deadline
        {
            ctx.warn(
                "The connector could not prepare the Client render mode",
                "The host retries the selected output at the negotiated stream size and refresh",
            );
            display_mode = wire;
            display_attempt = prepare_display(display_mode, hdr_policy.map(|_| hdr_prepared));
        }
        let session = match display_attempt {
            Ok(display) => display,
            Err(error) => {
                // The display provider already tries compatible layouts and the
                // host has tried any eligible SDR fallback. Without a prepared
                // output there is no verified route to this connector yet.
                if !ctx.stopped() {
                    ctx.assess_source(
                        &mut request,
                        ReasonCode::CaptureNoViableBackend,
                        CAPTURE_ROUTE,
                        one_route(CAPTURE_ROUTE, FallbackStatus::Untested),
                        &error.to_string(),
                    );
                }
                return Err(error);
            }
        };
        DisplayHold {
            share_owner: ctx
                .hooks
                .client
                .as_ref()
                .filter(|_| session.owned_extension())
                .map(|s| s.client.id.clone()),
            session: Some(Arc::new(Mutex::new(session))),
            mode: config.mode,
            render: display_mode,
            source,
            hdr_prepared,
        }
    };
    ctx.check_monitor(&display, &mut request)?;
    let render = display.render;
    let source = display.source;
    let hdr_prepared = display.hdr_prepared;
    let (route, wayland) = if let Some(session) = &display.session {
        let session = session.lock().unwrap_or_else(|e| e.into_inner());
        if config.rtx_hdr.is_some() && session.owns_sdr() {
            // Reusing a paused application must not admit a stale PQ frame.
            sdr_retry = true;
            if color_retry.resume.is_some() {
                session.request_sdr_repair();
            }
        }
        (session.route(), session.is_wayland())
    } else {
        (streaming_host_display_engine::linux::Route::Existing, false)
    };
    let retained = if ctx.hooks.linux_desktop.is_some() {
        VideoLayer::start(|| Ok(KeepFrame))?
    } else {
        VideoLayer::start(
            move || Ok(super::hdr_edid::frame_hooks(source, wayland).wrap(KeepFrame)),
        )?
    };
    let grant = ctx
        .pairing
        .extensions
        .local_video
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    // Even an encoded hosted viewer needs periodic pictures on a static
    // desktop. Only a verified shared endpoint can edit the private copy.
    let editor = grant.as_ref().map(|_| super::local::Editor::default());
    let grant = grant.and_then(|video| video.grant);
    let capture = ctx
        .open_capture(&display, &retained, observers.as_deref(), editor.clone())
        .inspect_err(|error| {
            if !ctx.stopped() {
                let (cause, evidence) = route_failure(CAPTURE_ROUTE, error);
                ctx.assess_source(
                    &mut request,
                    ReasonCode::CaptureNoViableBackend,
                    CAPTURE_ROUTE,
                    evidence,
                    &cause,
                );
            }
        })?;
    let hdr_attempt = color_retry.can_try_sdr(source, route, hdr_prepared);
    if sdr_retry && route == streaming_host_display_engine::linux::Route::Owned {
        // A previous PQ frame can still be in the compositor's queue.
        // Wait for a confirmed SDR frame before qualifying this input.
        config.hdr_requested = false;
    }
    let first = first_frame(ctx, &mut request, capture_config(config, render), deadline, hdr_prepared, |until| {
        capture
            .request_frame()?
            .wait_timeout(until.saturating_duration_since(Instant::now()))
    })
    .inspect_err(|cause| {
        if !ctx.stopped() && Instant::now() < deadline
            && color_retry.observed(source, route, hdr_prepared, cause)
        {
            ctx.warn(
                "The owned HDR output did not deliver a frame with verified color for PyroWave",
                "The next PLAY preparation attempt uses SDR on the same connector and keeps the negotiated ten-bit profile",
            );
        }
    })?;
    request.advance_exchange_preparation("The required input provider did not finish preparing");
    config.hdr_requested = matches!(first.color, FrameColor::Bt2020Pq(_));
    let player_one = player_one.and_then(|pad| attach_player_one(pad, ctx.logger));
    let input = open_input(
        ctx.logger,
        ctx.hooks.clone(),
        config.haptics_pcm,
        player_one.clone(),
    )
    .inspect_err(|error| {
        if !ctx.stopped() {
            let (cause, evidence) = route_failure(INPUT_ROUTE, error);
            ctx.assess_source(
                &mut request,
                ReasonCode::InputNoViableBackend,
                INPUT_ROUTE,
                evidence,
                &cause,
            );
        }
    })?;
    let local = grant.zip(editor).and_then(|(grant, editor)| {
        super::local::Sink::open(&grant, &first, ctx.logger.clone(), editor)
            .inspect_err(|_| {
                ctx.warn(
                    "Local video did not qualify the private frame or endpoint",
                    "The host uses normal video encoding for this viewer",
                );
            })
            .ok()
    });
    let (encoder, initial_units, hdr_states, video_traces) = if let Some(sink) = local {
        attempt.retire();
        (
            Output::Local(sink, Mutex::new(request)),
            Vec::new(),
            VecDeque::new(),
            trace::Frames::new(config.encoding_fps()),
        )
    } else {
        request.advance_exchange_preparation(
            "The host did not finish qualifying the encoder against the captured output",
        );
        let mut encode_config = encoder_configuration(
            config,
            config.mode.width,
            config.mode.height,
            FrameKind::DmaBuf,
            pyrowave_policy,
        );
        if let FrameColor::Bt2020Pq(metadata) = first.color {
            // The capture provenance, not the ten-bit profile, identifies PQ.
            encode_config.color.space = ColorSpace::Bt2020Pq;
            encode_config.color.hdr = HdrMetadata::from_drm_pq(&metadata);
            if encode_config.color.hdr.is_none() {
                ctx.warn(
                    "The HDR capture did not provide valid mastering metadata",
                    "The host preserves PQ and sends HDR with unspecified mastering values",
                );
            }
        }
        if first.color == FrameColor::Srgb
            && let Some(settings) = config.rtx_hdr
        {
            super::rtx_hdr::configure(&mut encode_config, settings);
        }
        if config.pyrowave.is_some() {
            control.set_hdr(picture_hdr_state(&first, config));
        }
        ctx.hooks.configure_encoder(&mut encode_config);
        let input_kind = encode_config.input;
        let color = ctx.hooks.prepare_color(&mut encode_config, ctx.logger);
        let mut registry = ctx.pairing.encoder().playback_registry(&encode_config);
        ctx.hooks.attach_encoder_policy(&mut registry);
        // Neither input can establish exhaustion for the other. In particular
        // the preceding PQ observation may itself have been inconclusive.
        if hdr_attempt || sdr_retry {
            registry = registry.with_pending_input_alternative();
        }
        let mut retry_sdr = |error: &Error| {
            if hdr_attempt
                && config.hdr_requested
                && !ctx.stopped()
                && Instant::now() < deadline
                && attempt.target().exchange_is_pending()
                && !matches!(
                    error.downcast_ref::<LayerError>(),
                    Some(
                        LayerError::Provider("capture", _)
                            | LayerError::Unavailable("capture")
                            | LayerError::TimedOut("capture")
                            | LayerError::Busy("capture")
                    )
                )
            {
                color_retry.sdr_source = Some(source);
                ctx.warn(
                "The encoder did not qualify a picture from the owned PQ output",
                "The host retries SDR on the same connector with the negotiated ten-bit profile",
            );
            }
        };
        let hooks = ctx.hooks.clone();
        let encoder = EncoderModule::start_configured(
            &snapshot.value,
            &registry,
            encode_config,
            &mut request,
            ctx.hooks.prefer_encoder(),
            move |context| hooks.desktop_encoder(context, color, input_kind),
        )
        .inspect_err(&mut retry_sdr)?;
        encoder
            .bind_admission(request)
            .inspect_err(|_| attempt.retire())?;
        let mut hdr_states = VecDeque::new();
        let mut video_traces = trace::Frames::new(config.encoding_fps());
        let qualification = qualify_capture_encoder(
            ctx,
            &capture,
            &encoder,
            first,
            capture_config(config, render),
            deadline,
            (&mut hdr_states, &mut video_traces),
        )
        .inspect_err(retry_sdr);
        attempt.retire();
        (
            Output::Coded(encoder),
            qualification?,
            hdr_states,
            video_traces,
        )
    };
    // At this point the first verified capture has replaced the client request.
    // An SDR retry can retain the negotiated ten-bit wire format.
    let launch_color = crate::frame_limiter::proton::LaunchColor::resolve(
        &snapshot.value,
        wayland,
        config.hdr_requested,
        config
            .pyrowave
            .is_some_and(|wire| wire.bit_depth == streaming_host_sdk::encoder::BitDepth::Ten),
    );
    Ok(Prepared {
        synthetic: None,
        capture: Some(capture),
        desktop: Some(Desktop {
            foreground: None,
            retained,
            observers,
            display,
            launch_color,
            placement_capture: streaming_host_display_engine::linux::Request {
                connector: source.connector,
                card: source.card,
                mode: render,
            },
        }),
        input,
        player_one,
        initial_units,
        video_traces,
        hdr_states,
        encoder,
        packetizer,
        effective_hdr: config.hdr_requested,
        video_wire_bitrate: config.pyrowave.map(|wire| wire.wire_bitrate_bps),
        control,
        audio_key: config
            .audio_encrypted
            .then(|| (zeroize::Zeroizing::new(*key), key_id)),
        settings: settings.clone(),
    })
}

/// A prior route that never produced a usable input remains unverified, even
/// when the final route reached its encoder probe.
#[cfg(any(windows, all(test, target_os = "linux")))]
fn other_capture_input_pending(routes: &[FallbackCandidate], current: usize) -> bool {
    routes
        .iter()
        .enumerate()
        .any(|(index, candidate)| index != current && candidate.status == FallbackStatus::Untested)
}

#[cfg(any(target_os = "linux", windows))]
fn prepare_pyrowave(
    ctx: &Context<'_>,
    config: &mut Config,
    settings: &crate::config::Settings,
) -> Option<PyroWavePolicy> {
    let wire = config.pyrowave.as_mut()?;
    if let Some(limit) = settings
        .option("max_bitrate")
        .and_then(serde_json::Value::as_f64)
        .filter(|kbps| *kbps > 0.0)
        .map(|kbps| (kbps * 1000.0).max(1.0) as u64)
        && wire.wire_bitrate_bps > limit
    {
        ctx.warn(
            "The PyroWave video rate exceeds the saved encoder ceiling",
            "The host applies the saved ceiling to the video wire budget",
        );
        wire.wire_bitrate_bps = limit;
    }
    config.bitrate_bps = wire.wire_bitrate_bps;
    Some(EncoderModule::pyrowave_settings(settings))
}

fn encoder_configuration(
    config: Config,
    width: u32,
    height: u32,
    input: FrameKind,
    pyrowave_policy: Option<PyroWavePolicy>,
) -> EncoderConfig {
    let mut encode_config = EncoderConfig::new(
        config
            .pyrowave
            .map_or(config.video.codec, |_| Codec::PyroWave),
        width,
        height,
        match config.encoding_millihz {
            Some(rate) if !rate.is_multiple_of(1000) => FrameRate {
                numerator: rate,
                denominator: 1000,
            },
            _ => FrameRate {
                numerator: config.encoding_fps(),
                denominator: 1,
            },
        },
        config.bitrate_bps,
        input,
    );
    encode_config.max_reference_frames = 1;
    encode_config.color = config.video.color;
    encode_config.bit_depth = config.video.bit_depth;
    encode_config.chroma = config.video.chroma;
    if let (Some(wire), Some(policy)) = (config.pyrowave, pyrowave_policy) {
        encode_config.color = wire.color;
        encode_config.bit_depth = wire.bit_depth;
        encode_config.chroma = wire.chroma;
        encode_config.max_reference_frames = 0;
        encode_config.pyrowave = Some(PyroWaveConfig {
            wire_bitrate_bps: wire.wire_bitrate_bps,
            packet_size: config.packet_size as u32,
            frame_header_bytes: super::video::frame_header_bytes(config.capture_timing) as u32,
            min_parity_shards: u32::from(wire.min_parity_shards),
            critical_fec_percentage: policy.critical_fec_percentage,
            framing: wire.transport.encoder_framing(),
            peer_link_bps: wire.peer_link_bps,
            peer_pace_bps: wire.peer_pace_bps,
        });
    }
    encode_config
}

#[cfg(target_os = "linux")]
fn first_frame(
    ctx: &Context<'_>,
    request: &mut ManagedTarget,
    config: Config,
    deadline: Instant,
    prefer_hdr: bool,
    mut acquire: impl FnMut(Instant) -> Result<Option<VirtualFrame>, LayerError>,
) -> Result<VirtualFrame, Error> {
    let now = Instant::now();
    let available = deadline.saturating_duration_since(now);
    // Leave part of the original PLAY budget for the actual capture encode.
    let reserve = if prefer_hdr {
        (available / 2).min(Duration::from_secs(1))
    } else {
        Duration::ZERO
    };
    let deadline = now + available.saturating_sub(reserve).min(CAPTURE_MODE_SETTLE);
    let mut mismatched = false;
    let mut sdr_fallback = None;
    let mut unknown_color = false;
    let mut warned_busy = false;
    while !ctx.stopped() && Instant::now() < deadline {
        match acquire(deadline) {
            Ok(Some(frame)) if matching_initial_frame(&frame, config) => {
                if prefer_hdr && !matches!(frame.color, FrameColor::Bt2020Pq(_)) {
                    sdr_fallback = Some(frame);
                    thread::sleep(Duration::from_millis(5));
                } else {
                    return Ok(frame);
                }
            }
            Ok(Some(frame)) => {
                unknown_color |= config.pyrowave.is_some()
                    && frame.color == FrameColor::Unknown
                    && (frame.width, frame.height) == (config.mode.width, config.mode.height);
                if !mismatched {
                    warn_capture_mismatch(ctx);
                    mismatched = true;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Ok(None) => thread::sleep(Duration::from_millis(5)),
            // Waiting for an optional upgrade must not discard a compatible
            // frame already acquired from this source. A provider error (in
            // particular a lost lease or denied grant) is NOT a wait timeout.
            Err(LayerError::Busy(_) | LayerError::TimedOut(_)) if sdr_fallback.is_some() => break,
            Err(LayerError::TimedOut(_)) if unknown_color => break,
            Err(LayerError::Busy(_)) => {
                if !warned_busy {
                    ctx.warn(
                        "The capture queue was busy before the first compatible frame",
                        "The host retries the same output within the original capture deadline",
                    );
                    warned_busy = true;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => {
                if !ctx.stopped() {
                    let (cause, evidence) = route_failure(CAPTURE_ROUTE, &error);
                    ctx.assess_source(
                        request,
                        ReasonCode::CaptureNoViableBackend,
                        CAPTURE_ROUTE,
                        evidence,
                        &cause,
                    );
                }
                return Err(error.into());
            }
        }
    }
    if ctx.stopped() {
        return Err(io::Error::from(io::ErrorKind::Interrupted).into());
    }
    if let Some(frame) = sdr_fallback {
        ctx.warn(
            "The preferred PQ frame was not ready during capture preparation",
            "The host uses its observed SDR capture with ten-bit video",
        );
        return Ok(frame);
    }
    if unknown_color {
        ctx.assess_source(
            request,
            ReasonCode::CaptureNoViableBackend,
            CAPTURE_ROUTE,
            one_route(CAPTURE_ROUTE, FallbackStatus::Untested),
            &UnqualifiedColor.to_string(),
        );
        return Err(UnqualifiedColor.into());
    }
    let cause = if mismatched {
        "The configured output did not present a frame with the requested dimensions and color before the deadline"
    } else {
        "The configured output did not present a fresh frame within the startup budget"
    };
    ctx.assess_source(
        request,
        ReasonCode::CaptureNoViableBackend,
        CAPTURE_ROUTE,
        one_route(CAPTURE_ROUTE, FallbackStatus::Untested),
        cause,
    );
    Err(cause.into())
}

/// Open/probe can succeed on synthetic surfaces while the selected compositor
/// publishes an unimportable layout. Require a coded picture from this source
/// before sending PLAY, with recovery still bound to the original request.
fn qualify_capture_encoder(
    ctx: &Context<'_>,
    capture: &CaptureLayer<SessionFrame>,
    encoder: &EncoderVideo,
    first: SessionFrame,
    config: Config,
    deadline: Instant,
    (hdr_states, video_traces): (&mut VecDeque<(u64, u64, HdrState)>, &mut trace::Frames),
) -> Result<Vec<AccessUnit>, Error> {
    use desktop_session::QualificationError;
    let deadline = deadline.min(Instant::now() + Duration::from_secs(4));
    let mut mismatched = false;
    let result = desktop_session::qualify_with(
        capture,
        encoder,
        first,
        deadline,
        || ctx.stopped(),
        |frame| {
            if !matching_frame(&frame, config) {
                if !mismatched {
                    warn_capture_mismatch(ctx);
                    mismatched = true;
                }
                return Ok(None);
            }
            let stamp = frame_stamp(&frame);
            if config.pyrowave.is_some()
                && let Some(state) = picture_hdr_state(&frame, config)
            {
                hdr_states.push_back((stamp.0, stamp.1, state));
                if hdr_states.len() > 256 {
                    hdr_states.pop_front();
                }
            }
            let flow = video_traces.captured(stamp.1);
            let _scope = flow.context();
            let receipt = desktop_session::submit(encoder, into_encoder_frame(frame), deadline)?;
            video_traces.submitted(stamp, flow);
            Ok(Some(receipt))
        },
    );
    match result {
        Ok(units) => {
            video_traces.await_transport(&units);
            Ok(units)
        }
        Err(QualificationError::Capture(error)) => {
            if !ctx.stopped() {
                let (cause, evidence) = route_failure(CAPTURE_ROUTE, &error);
                let receipt = encoder.assess_target(
                    Condition::new(ReasonCode::CaptureNoViableBackend).with_error(&cause),
                    evidence,
                )?;
                ctx.log_assessment(
                    CAPTURE_ROUTE,
                    &cause,
                    "The host applies the capture decision to the pending PLAY exchange",
                    receipt.audit_id.get(),
                );
            }
            Err(error.into())
        }
        Err(QualificationError::Encoder(error)) => Err(error.into()),
        Err(QualificationError::Interrupted) => {
            Err(io::Error::from(io::ErrorKind::Interrupted).into())
        }
        Err(QualificationError::TimedOut) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "No coded picture arrived during Moonlight admission",
        )
        .into()),
    }
}

/// The encoder must accept its session binding before PLAY can commit.
/// No media is submitted on this binding until the response has been written.
pub(super) struct Ready {
    #[cfg(target_os = "linux")]
    deferred: deferred::Launch,
    pub prepared: Prepared,
    settlement: streaming_host_services::SharedSession,
    termination: mpsc::Receiver<streaming_host_services::Enforcement>,
}

#[cfg(target_os = "linux")]
impl Ready {
    pub(super) fn with_foreground(
        mut self,
        config: Config,
        app: Option<&super::library::App>,
        logger: &Logger,
    ) -> Self {
        if config.rtx_hdr.is_some()
            && !self.prepared.effective_hdr
            && let Some(desktop) = self.prepared.desktop.as_mut()
            && let Some(app) = app
        {
            desktop.foreground = super::rtx_hdr::Foreground::start(app, logger);
        }
        self
    }
}

impl Prepared {
    pub(super) fn bind_session(self, ctx: &Context<'_>) -> Result<Ready, Error> {
        let (enforced, termination) = mpsc::channel();
        let client = ctx.hooks.client.as_ref().map(Arc::downgrade);
        let session = ctx.host.manage_session(move |action| {
            if let Some(client) = client.and_then(|weak| weak.upgrade()) {
                client.connected.store(false, Ordering::Release);
            }
            let _ = enforced.send(action);
        });
        let settlement = session.shared_session().expect("session target");
        self.encoder.activate(session).inspect_err(|_| {
            ctx.warn(
                "The encoder could not bind to the proposed Moonlight session",
                "The host retires this attempt and can retry before acknowledging PLAY",
            );
        })?;
        Ok(Ready {
            #[cfg(target_os = "linux")]
            deferred: Default::default(),
            prepared: self,
            settlement,
            termination,
        })
    }
}

pub(super) fn run(
    ctx: Context<'_>,
    claim: super::PlayClaim,
    peer_ip: IpAddr,
    config: Config,
    prepared: Ready,
    application: Option<super::application::Running>,
) {
    let attempt = claim.attempt;
    let _ = ctx.logger.info(format!("Moonlight connection #{attempt}: PLAY reply sent; waiting for authenticated control and UDP video probe"));
    if let Err(error) = stream(&ctx, claim, peer_ip, config, prepared, application) {
        let cause = error.downcast_ref::<io::Error>().map_or_else(
            || "A required media or control operation did not complete".to_owned(),
            |io| format!("A stream I/O operation failed ({})", io.kind()),
        );
        ctx.warn(
            &format!("Connection #{attempt}: {cause}"),
            "The media worker exits and releases its providers",
        );
    }
}

fn stream(
    ctx: &Context<'_>,
    claim: super::PlayClaim,
    peer_ip: IpAddr,
    mut config: Config,
    ready_session: Ready,
    mut application: Option<super::application::Running>,
) -> Result<(), Error> {
    let started = Instant::now();
    let Ready {
        #[cfg(target_os = "linux")]
        mut deferred,
        prepared,
        settlement,
        termination,
    } = ready_session;
    let settlement = Arc::new(settlement);
    claim.bind_authority(settlement.clone());
    #[cfg(any(windows, target_os = "linux"))]
    let local_source = claim
        .channel
        .lock()
        .as_ref()
        .and_then(|l| l.app.as_ref()?.local_video.clone());
    #[cfg(windows)]
    let pointer_mode = claim
        .channel
        .lock()
        .as_ref()
        .and_then(|l| l.app.as_ref()?.launcher_device.as_ref()?.pointer.clone());
    let sockets = claim.sockets();
    let Prepared {
        mut desktop,
        mut capture,
        synthetic,
        input,
        player_one,
        initial_units,
        video_traces,
        mut hdr_states,
        encoder,
        mut packetizer,
        effective_hdr,
        #[cfg(windows)]
        synthesis,
        video_wire_bitrate,
        control: mut peer,
        audio_key,
        settings,
    } = prepared;
    // The capture worker must keep accepting SDR frames during HDR synthesis.
    #[cfg(windows)]
    {
        peer.pointer_mode = pointer_mode;
        config.rtx_hdr = synthesis;
    }
    let output_hdr = effective_hdr || config.rtx_hdr.is_some();
    tuning::observe(ctx, config, output_hdr);
    config.hdr_requested = effective_hdr;
    let mut audio = None;
    let mut audio_key = Some(audio_key);
    let mut audio_endpoint = AudioEndpoint::default();

    #[cfg(windows)]
    let mut console_suspended = false;
    let mut staged = CaptureSlot::default();
    let mut initial_units = Some(initial_units);
    let mut video_peer = None;
    let mut first_control = None;
    let mut frame_clock = FrameClock::new();
    #[cfg(any(windows, target_os = "linux"))]
    let viewer_owner = claim
        .channel
        .lock()
        .as_ref()
        .filter(|s| s.app.as_ref().is_some_and(|app| app.hosted_viewer))
        .map(|s| s.owner);
    #[cfg(any(windows, target_os = "linux"))]
    if viewer_owner.is_some() {
        frame_clock.receipts = Some(Default::default());
    }
    let mut video_output = VideoOutput::new(config, video_wire_bitrate, video_traces);
    let mut tuning = tuning::Live::default();
    if let Some(session) = &ctx.hooks.client
        && !session.input_only
    {
        session.tuning.initialize(
            video_wire_bitrate.unwrap_or(config.bitrate_bps),
            config.pyrowave.is_none().then_some(config.fec_percentage),
        );
    }
    let link_refresh = config.pyrowave.and_then(|wire| {
        match sockets.video.local_addr().and_then(|source| {
            super::routed_link::LinkRefresh::start(source.ip(), peer_ip, wire.host_link_bps)
        }) {
            Ok(refresh) => Some(refresh),
            Err(_) => {
                ctx.warn(
                    "The PyroWave route speed refresh could not start",
                    "The sender keeps the last measured link speed for pacing",
                );
                None
            }
        }
    });
    let mut prior_host_link = config.pyrowave.map_or(0, |wire| wire.host_link_bps);
    let cadence =
        Duration::from_secs(1000) / config.encoding_millihz.unwrap_or(config.mode.fps * 1000);
    streaming_host_priority::raise_current_thread();
    // This is the dedicated per-stream thread, not a shared SDK worker.
    // Default Linux timer slack (usually 50 µs) is a large fraction of a
    // 100 µs send group. Restrict coalescing before using short paced waits.
    #[cfg(target_os = "linux")]
    if config.pyrowave.is_some() && set_pacing_timer_slack().is_err() {
        ctx.warn(
            "Linux did not accept tighter timer slack for PyroWave",
            "The sender keeps using the thread's existing timer slack; video send deadlines may be less precise",
        );
    }
    let media_thread = thread::current();
    #[cfg(not(windows))]
    let mut capture_retry = Instant::now();
    #[cfg(any(windows, target_os = "macos"))]
    let mut next_capture = Instant::now();
    #[cfg(windows)]
    let mut switches = desktop
        .as_ref()
        .and_then(|_| crate::capture::desktop::SwitchMonitor::start(ctx.logger));
    #[cfg(target_os = "linux")]
    let mut next_sdr_repair = Instant::now();
    let mut capture_mismatch = None;
    let mut reported_capture_retry = false;
    let mut next_poll = Instant::now();
    let mut next_black = None;
    let mut capture_pending: Option<Pending<Option<SessionFrame>>> = None;
    let mut encode_pending: Option<Pending<Option<Vec<AccessUnit>>>> = None;
    let mut encoding_stamp = None;
    let mut poll_pending: Option<Pending<Vec<AccessUnit>>> = None;
    let mut keyframe_pending = false;
    let mut keyframe_control: Option<
        Pending<
            streaming_host_sdk::outcome::Completion<
                streaming_host_sdk::stream::ProviderResult<
                    streaming_host_sdk::encoder::ControlResult,
                >,
            >,
        >,
    > = None;
    let mut last_keyframe_request = None;
    let mut input_delivery = InputDelivery::new(input);
    input_delivery.player_one = player_one;
    let mut warned_controller_disabled = false;
    let mut missing_mastering = peer
        .hdr_desired
        .is_some_and(|state| state.enabled && state.metadata.is_none());
    let mut close_code = 0x80030023;
    let mut terminal = false;
    let mut media_connected = false;
    let mut playback = None;
    let mut transition = console::Transition::default();
    let mut paused = false;
    let mut observed_exit = None;
    let mut exit_retry_at = started;
    let stream_result = (|| -> Result<(), Error> {
        while !ctx.stopped() {
            if let Ok(action) = termination.try_recv() {
                close_code = termination_code(action.reason());
                terminal = true;
                break;
            }
            if ctx
                .hooks
                .client
                .as_ref()
                .is_some_and(|s| s.source_retired())
            {
                // A viewer was authorized for exactly one running game. Its
                // lifetime ended, so capturing another desktop is forbidden.
                encoder.assess_target(
                    Condition::new(ReasonCode::AuthorizationDenied)
                        .with_error("The application authorized for this viewer has retired"),
                    HostEvidence::VerifiedSecurityViolation,
                )?;
                continue;
            }
            observed_exit = observed_exit.or_else(|| application.as_mut()?.poll_exit());
            if let Some(exit) = observed_exit
                && Instant::now() >= exit_retry_at
            {
                let (condition, evidence) = application_exit_evidence(exit);
                match encoder.assess_target(condition, evidence) {
                    Ok(receipt) => {
                        if exit == ApplicationExit::Success
                            && receipt.decision == streaming_host_services::Decision::Continue
                        {
                            terminal = true;
                            break;
                        }
                        // Abnormal termination is dispatched by the session's registered callback.
                        observed_exit = None;
                        continue;
                    }
                    Err(_) => {
                        if exit_retry_at == started {
                            ctx.warn(
                                "The host could not assess the observed application exit",
                                "The stream remains active while the host retries the assessment",
                            );
                        }
                        exit_retry_at = Instant::now() + ROUTE_RETRY;
                    }
                }
            }
            receive_probe(&sockets.video, peer_ip, &config.ping_token, &mut video_peer)?;
            let audio_peer = audio_endpoint.poll(Instant::now(), ctx.logger, |peer| {
                receive_probe(&sockets.audio, peer_ip, &config.ping_token, peer)
            });
            if settings.audio
                && peer.authenticated.is_some()
                && let Some(remote) = audio_peer
            {
                if let Some(key) = audio_key.take() {
                    audio =
                        AudioTransport::start(ctx.logger, config.audio_duration_ms, key, &settings);
                }
                if let Some(audio) = &mut audio {
                    audio.tick(ctx, &sockets.audio, remote);
                }
            }
            let mut wait_for_owner = false;
            if let Some(handoff) = &ctx.pairing.handoff {
                use crate::handoff::Phase;
                let phase = handoff.phase();
                if phase == Phase::Closed {
                    break;
                }
                if matches!(phase, Phase::Waiting | Phase::Approved(_)) {
                    let Some(display) = desktop.as_mut() else {
                        break;
                    };
                    if playback.is_none() {
                        break;
                    }
                    if !transition.suspended() {
                        transition.suspend(Instant::now());
                        input_delivery.release_input(ctx.logger);
                        initial_units.take();
                        staged.retire();
                        capture_pending = None;
                        capture_mismatch = None;
                        if let Some(old) = capture.take() {
                            old.retire_async();
                        }
                        #[cfg(windows)]
                        display.recovery.suspend_console();
                        #[cfg(not(windows))]
                        {
                            capture_retry = Instant::now();
                        }
                        keyframe_pending = config.pyrowave.is_none();
                        last_keyframe_request = None;
                        let _ = ctx
                            .logger
                            .info("Console handoff suspended capture and input");
                    }
                    wait_for_owner = !transition.poll(phase, display)?;
                }
            }
            if transition.input_enabled() {
                input_delivery.flush(ctx, &encoder, config.haptics_pcm)?;
            }
            // Keep encrypted liveness and disconnect processing active, but
            // suppress optional client callbacks while no desktop owns input.
            let actions = peer.tick(
                transition.input_enabled().then_some(ctx),
                ControlRoute {
                    socket: &sockets.control,
                    ip: peer_ip,
                    started,
                },
                input_delivery.capacity(),
                &settings,
                false,
            )?;
            if actions.exit.is_some()
                && peer.authenticated.is_some()
                && let Some(session) = ctx.hooks.client.as_ref()
            {
                session.client_disconnected.store(true, Ordering::Release);
            }
            match actions.exit {
                Some(ControlExit::Closed) if peer.authenticated.is_some() => {
                    let _ = encoder.assess_target(
                        Condition::new(ReasonCode::SessionEndedNormally),
                        HostEvidence::Observation,
                    )?;
                    paused = media_connected && observed_exit.is_none();
                    break;
                }
                Some(ControlExit::Expired) => {
                    let _ = encoder.assess_target(
                        Condition::new(ReasonCode::ControlDeadlineExceeded)
                            .with_error(peer.expiry_reason()),
                        HostEvidence::VerifiedSecurityViolation,
                    )?;
                    continue;
                }
                Some(ControlExit::Closed) | None => {}
            }
            #[cfg(target_os = "linux")]
            if transition.owner_visible()
                && let Some(display) = &desktop
            {
                deferred.poll(ctx, &claim, display, &mut application);
            }
            #[cfg(any(windows, target_os = "linux"))]
            if let (Some(owner), Some(receipts), Some(broker)) = (
                viewer_owner,
                frame_clock.receipts.as_mut(),
                ctx.pairing.extensions.broker.as_ref(),
            ) {
                let now = Instant::now();
                receipts.observe(actions.receipts, now);
                if let Some(report) = receipts.report(now, peer.peer.round_trip()) {
                    broker.relay_delivery(&owner, report);
                }
            }
            keyframe_pending |= actions.keyframe && config.pyrowave.is_none();
            if actions.controller_filtered && !warned_controller_disabled {
                let _ = ctx.logger.log_warning(
                    "Moonlight controller input unavailable",
                    "Controller input is disabled in settings",
                    "Gamepad events are ignored. Keyboard and mouse remain available",
                );
                warned_controller_disabled = true;
            }
            if !transition.input_enabled() {
                for (_, flow) in actions.inputs {
                    flow.finish(Outcome::Discarded);
                }
                if wait_for_owner {
                    thread::park_timeout(Duration::from_millis(2));
                    continue;
                }
            } else if actions.input_overflow {
                for (_, flow) in actions.inputs {
                    flow.finish(Outcome::Discarded);
                }
                input_delivery.reset_after_overflow(ctx.logger);
            } else {
                input_delivery.queued.extend(actions.inputs);
            }
            if transition.input_enabled() {
                input_delivery.flush(ctx, &encoder, config.haptics_pcm)?;
            }
            if settings.controller && peer.authenticated.is_some() {
                let mut feedback = input_delivery.poll_feedback(ctx.logger);
                ctx.hooks.filter_feedback(&mut feedback);
                peer.send_feedback(ctx.logger, feedback, started.elapsed().as_millis() as u64);
                peer.flush(&sockets.control, Some(ctx.logger))?;
            }
            let (Some(remote), true) = (video_peer, peer.authenticated.is_some()) else {
                if first_control.is_none()
                    && let Some(at) = peer.authenticated
                {
                    let elapsed = at.saturating_duration_since(started);
                    first_control = Some(elapsed);
                    if elapsed <= SETUP && elapsed + VIDEO_PROBE_RETRY > SETUP {
                        ctx.warn(
                            "Control authenticated near the setup deadline without a video probe",
                            "The host waits for a retransmission on the negotiated video socket",
                        );
                    }
                }
                if let Some((condition, evidence)) =
                    setup_deadline(started.elapsed(), first_control, video_peer.is_some())
                {
                    encoder.assess_target(condition, evidence)?;
                    continue;
                }
                thread::sleep(Duration::from_millis(2));
                continue;
            };
            if !media_connected {
                if let Some(h) = &ctx.pairing.handoff {
                    playback = Some(
                        h.begin()
                            .ok_or_else(|| io::Error::from(io::ErrorKind::PermissionDenied))?,
                    );
                }
                media_connected = true;
                let _ = ctx.logger.info(format!("Moonlight connection #{}: control authenticated and UDP video probe received after {} ms", claim.attempt, started.elapsed().as_millis()));
                if let Some(running) =
                    claim.resume_application(desktop.as_ref().map(|d| &d.display))
                {
                    application = Some(running);
                }
            }
            // UDP pictures must not outrun the reliable color-state update.
            if !peer.hdr_ready() {
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            if let Some(units) = initial_units.take() {
                send_units(
                    ctx,
                    (&sockets.video, remote),
                    &mut packetizer,
                    &mut frame_clock,
                    &mut video_output,
                    &mut hdr_states,
                    units,
                )?;
                // PLAY qualification can predate both model setup and control
                // authentication. Keep its independently decodable picture as
                // a fallback while the ordinary capture loop starts.
                if cfg!(target_os = "linux")
                    && desktop.is_some()
                    && capture.is_some()
                    && let Some(pacer) = &mut video_output.wire
                {
                    pacer.refresh_startup(
                        Instant::now(),
                        super::video::capture_clock_ns(),
                        cadence,
                    );
                }
            }
            if let (Some(refresh), Some(pacer), Some(wire)) =
                (&link_refresh, &mut video_output.wire, config.pyrowave)
            {
                let host_link = refresh.bps();
                if prior_host_link != 0 && host_link == 0 {
                    ctx.warn(
                        "The routed PyroWave link speed became unavailable",
                        "The sender uses the peer limit or negotiated frame demand for pacing",
                    );
                }
                prior_host_link = host_link;
                pacer.link_bps = known_link(host_link, wire.peer_link_bps);
            }
            video_output.tick(
                ctx,
                &sockets.video,
                remote,
                &mut packetizer,
                &mut frame_clock,
                &mut peer,
            )?;
            // A legacy input-only protocol may request just the startup IDR.
            if desktop.is_none() && synthetic.is_none() {
                thread::park_timeout(Duration::from_millis(2));
                continue;
            };
            let now = Instant::now();
            if let Some(encoder) = encoder.coded() {
                #[cfg(target_os = "linux")]
                if let Some(settings) = config.rtx_hdr
                    && let Some(observer) = desktop.as_mut().and_then(|d| d.foreground.as_mut())
                {
                    observer.poll(now, settings, &encoder, ctx.logger);
                }
                if let Some(result) = ready(&mut keyframe_control) {
                    match result {
                        Ok(completion) => {
                            if let Err(error) = completion.result {
                                runtime_error(
                                    ctx,
                                    &encoder,
                                    &LayerError::Provider("encoder", error),
                                );
                            }
                        }
                        Err(error) => runtime_error(ctx, &encoder, &error),
                    }
                }
                tuning.poll(
                    ctx,
                    &mut packetizer,
                    &mut video_output,
                    || {
                        encode_pending.is_none()
                            && poll_pending.is_none()
                            && keyframe_control.is_none()
                            && !keyframe_pending
                    },
                    |bps| encoder.request_bitrate(bps),
                );
                if !transition.input_enabled() && config.pyrowave.is_none() {
                    keyframe_pending = true;
                }
                if keyframe_pending
                    && last_keyframe_request
                        .is_none_or(|time| now.duration_since(time) >= Duration::from_millis(150))
                    && encode_pending.is_none()
                    && poll_pending.is_none()
                    && keyframe_control.is_none()
                {
                    match encoder.request_control(EncoderControl::RequestKeyframe) {
                        Ok(pending) => {
                            keyframe_control = Some(pending);
                            keyframe_pending = false;
                            last_keyframe_request = Some(now);
                        }
                        Err(LayerError::Busy(_)) => {}
                        Err(error) => {
                            runtime_error(ctx, &encoder, &error);
                            keyframe_pending = false;
                        }
                    }
                }
                if let Some(result) = ready(&mut encode_pending) {
                    let stamp = encoding_stamp.take();
                    match result {
                        Ok(units) => send_units(
                            ctx,
                            (&sockets.video, remote),
                            &mut packetizer,
                            &mut frame_clock,
                            &mut video_output,
                            &mut hdr_states,
                            transition.filter(units.unwrap_or_default()),
                        )?,
                        Err(error) => {
                            if let Some(stamp) = stamp {
                                video_output.traces.failed(stamp);
                            }
                            runtime_error(ctx, &encoder, &error);
                        }
                    }
                }
                if let Some(result) = ready(&mut poll_pending) {
                    if let Some((_, flow)) = &staged.waiting {
                        flow.mark("encoder.poll_resumed");
                    }
                    match result {
                        Ok(units) => send_units(
                            ctx,
                            (&sockets.video, remote),
                            &mut packetizer,
                            &mut frame_clock,
                            &mut video_output,
                            &mut hdr_states,
                            transition.filter(units),
                        )?,
                        Err(error) => runtime_error(ctx, &encoder, &error),
                    }
                }
            }
            let Some(desktop) = desktop.as_mut() else {
                let Some(encoder) = encoder.coded() else {
                    break;
                };
                // The v2 synthetic provider feeds the same encoder, controls and
                // packetizer as desktop video. Never enter desktop recovery.
                if let Some(black) = &synthetic
                    && encode_pending.is_none()
                    && poll_pending.is_none()
                {
                    let due = *next_black.get_or_insert(now + cadence);
                    if now >= due {
                        match black.request_frame_and_wake(&media_thread) {
                            Ok(pending) => {
                                encode_pending = Some(pending);
                                next_black = Some(if now.duration_since(due) >= cadence {
                                    now + cadence
                                } else {
                                    due + cadence
                                });
                            }
                            Err(LayerError::Busy(_)) => (),
                            Err(error) => runtime_error(ctx, &encoder, &error),
                        }
                    } else if now >= next_poll && encoder.has_pending_output() {
                        match encoder.request_output_and_wake(&media_thread) {
                            Ok(receipt) => poll_pending = Some(receipt),
                            Err(LayerError::Busy(_)) => (),
                            Err(error) => runtime_error(ctx, &encoder, &error),
                        }
                        next_poll = now + cadence / 2;
                    }
                }
                thread::park_timeout(
                    Duration::from_millis(2).min(
                        next_black
                            .unwrap_or(now)
                            .saturating_duration_since(now)
                            .max(Duration::from_micros(250)),
                    ),
                );
                continue;
            };
            #[cfg(target_os = "macos")]
            let local_frame: Option<Option<SessionFrame>> = None;
            #[cfg(any(windows, target_os = "linux"))]
            let local_frame = local_source.as_ref().and_then(|source| source.poll());
            let console_active = local_frame.is_none();
            #[cfg(windows)]
            {
                if !console_active && !console_suspended {
                    capture_mismatch = None;
                    desktop.recovery.suspend(now);
                    if let Some(layer) = capture.take() {
                        layer.retire_async();
                    }
                }
                console_suspended = !console_active;
            }
            let captured = if let Some(frame) = local_frame {
                capture_pending = None;
                staged.retire();
                frame.map(|frame| Ok(Some(frame)))
            } else {
                #[cfg(windows)]
                let completed = {
                    let result = ready(&mut capture_pending);
                    // A fresh result in the same iteration wins over a speculative
                    // stall probe. Desktop transition events still retire this worker.
                    match &result {
                        Some(Ok(Some(frame))) if matching_frame(frame, config) => {
                            desktop.recovery.delivered(frame, now)
                        }
                        Some(Ok(None)) => desktop.recovery.empty(now),
                        _ => {}
                    }
                    result
                };
                #[cfg(windows)]
                let captured = match desktop.recovery.poll(
                    windows::Source {
                        logger: ctx.logger,
                        display: &desktop.display,
                        retained: &desktop.retained,
                        hooks: &ctx.hooks,
                        desktop: ctx.pairing.desktop_capture(),
                        config,
                    },
                    capture.is_some(),
                    capture_pending.is_some(),
                    switches
                        .as_mut()
                        .is_some_and(|monitor| monitor.changed(now)),
                    now,
                ) {
                    Ok(windows::Update::Keep) => completed,
                    Ok(update) => {
                        desktop.recovery.retire_source();
                        capture_pending = None;
                        capture_mismatch = None;
                        staged.retire();
                        if let Some(old) = capture.take() {
                            old.retire_async();
                        }
                        if let windows::Update::Switch(replacement) = update {
                            let (layer, frame) = *replacement;
                            capture = Some(layer);
                            reported_capture_retry = false;
                            next_capture = now + cadence;
                            Some(Ok(Some(frame)))
                        } else {
                            None
                        }
                    }
                    Err(error) => {
                        assess_reopen(
                            ctx,
                            &encoder,
                            CAPTURE_ROUTE,
                            ReasonCode::CaptureNoViableBackend,
                            &error,
                            &mut reported_capture_retry,
                        )?;
                        completed
                    }
                };
                #[cfg(not(windows))]
                let captured = ready(&mut capture_pending);
                captured
            };
            if let Some(result) = captured {
                match result {
                    Ok(Some(frame)) => {
                        let flow = video_output.traces.captured(frame_stamp(&frame).1);
                        let _scope = flow.context();
                        #[cfg(target_os = "linux")]
                        let expected = capture_config(config, desktop.display.render);
                        #[cfg(not(target_os = "linux"))]
                        let expected = config;
                        if !matching_frame(&frame, expected) {
                            #[cfg(target_os = "linux")]
                            if config.rtx_hdr.is_some()
                                && !config.hdr_requested
                                && frame.color != FrameColor::Srgb
                                && (frame.width, frame.height)
                                    == (expected.mode.width, expected.mode.height)
                                && now >= next_sdr_repair
                            {
                                if let Some(session) = &desktop.display.session {
                                    session
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .request_sdr_repair();
                                }
                                next_sdr_repair = now + Duration::from_secs(1);
                            }
                            let since = capture_mismatch.get_or_insert_with(|| {
                                warn_capture_mismatch(ctx);
                                now
                            });
                            if now.duration_since(*since) >= CAPTURE_MODE_SETTLE {
                                ctx.warn(
                                    "Capture still presents frames outside the negotiated dimensions or color",
                                    "The host drops those frames and reopens capture on the selected output",
                                );
                                staged.retire();
                                capture.take();
                                #[cfg(not(windows))]
                                {
                                    capture_retry = now + ROUTE_RETRY;
                                }
                                *since = now;
                            }
                            flow.finish(Outcome::Discarded);
                            continue;
                        }
                        capture_mismatch = None;
                        // Measure only frames that arrive behind an outstanding
                        // poll, not the entire idle time since the poll began.
                        if poll_pending.is_some() {
                            flow.mark("encoder.poll_blocked");
                        }
                        match &encoder {
                            Output::Coded(_) => staged.offer(frame, flow, ctx.logger),
                            #[cfg(any(windows, target_os = "linux"))]
                            Output::Local(sink, _) => flow.finish(if sink.offer(frame) {
                                Outcome::Completed
                            } else {
                                Outcome::Discarded
                            }),
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        retire_capture(ctx, &error);
                        staged.retire();
                        capture.take();
                    }
                }
            }
            if let Some(encoder) = encoder.coded()
                && encode_pending.is_none()
                && poll_pending.is_none()
            {
                if let Some((frame, flow)) = staged.waiting.take() {
                    let _scope = flow.context();
                    let hdr_state = config
                        .pyrowave
                        .and_then(|_| picture_hdr_state(&frame, config));
                    if let Some(state) = hdr_state {
                        let missing = state.enabled && state.metadata.is_none();
                        if missing && !missing_mastering {
                            ctx.warn("The HDR capture did not provide valid mastering metadata", "The host preserves PQ and sends HDR with unspecified mastering values");
                        }
                        missing_mastering = missing;
                    }
                    let (sequence, timestamp) = frame_stamp(&frame);
                    match encoder
                        .video()
                        .try_encode_and_wake(into_encoder_frame(frame), &media_thread)
                    {
                        Ok(receipt) => {
                            if let Some(state) = hdr_state {
                                hdr_states.push_back((sequence, timestamp, state));
                                while hdr_states.len() > 256 {
                                    hdr_states.pop_front();
                                }
                            }
                            let stamp = (sequence, timestamp);
                            video_output.traces.submitted(stamp, flow);
                            transition.submitted(timestamp);
                            encoding_stamp = Some(stamp);
                            encode_pending = Some(receipt);
                        }
                        Err((LayerError::Busy(_), frame)) => {
                            staged.waiting = from_encoder_frame(frame).map(|frame| (frame, flow));
                        }
                        Err((error, _)) => {
                            flow.finish(Outcome::Failed);
                            runtime_error(ctx, &encoder, &error);
                        }
                    }
                } else if now >= next_poll && encoder.has_pending_output() {
                    match encoder.request_output_and_wake(&media_thread) {
                        Ok(receipt) => poll_pending = Some(receipt),
                        Err(LayerError::Busy(_)) => {}
                        Err(error) => runtime_error(ctx, &encoder, &error),
                    }
                    next_poll = now + cadence / 2;
                }
            }
            // The Virtual Screen is configured at the negotiated refresh and
            // its capture worker waits for the next DRM presentation. Rearm
            // even during a slow PyroWave encode: an unsubmitted picture may
            // be replaced, but never wait for its replacement to start encoding.
            let can_capture = console_active
                && match &encoder {
                    Output::Coded(_) => true,
                    #[cfg(any(windows, target_os = "linux"))]
                    Output::Local(sink, _) => sink.available(),
                }
                && capture_pending.is_none()
                && staged.can_capture(&config, encode_pending.is_some());
            #[cfg(target_os = "linux")]
            let capture_due = true;
            #[cfg(any(windows, target_os = "macos"))]
            let capture_due = now >= next_capture;
            if can_capture && capture_due {
                #[cfg(not(windows))]
                let needs_reopen = capture.is_none() && now >= capture_retry;
                if let Some(layer) = &capture {
                    match layer.request_frame_and_wake(&media_thread) {
                        Ok(receipt) => {
                            capture_pending = Some(receipt);
                            #[cfg(any(windows, target_os = "macos"))]
                            {
                                next_capture = next_capture_deadline(next_capture, now, cadence);
                            }
                        }
                        Err(LayerError::Busy(_)) => {}
                        Err(error) => {
                            retire_capture(ctx, &error);
                            staged.retire();
                            capture.take();
                        }
                    }
                }
                #[cfg(not(windows))]
                if needs_reopen {
                    #[cfg(target_os = "linux")]
                    let reopened = ctx.open_capture(
                        &desktop.display,
                        &desktop.retained,
                        desktop.observers.as_deref(),
                        match &encoder {
                            Output::Local(sink, _) => Some(sink.editor.clone()),
                            Output::Coded(_) => None,
                        },
                    );
                    #[cfg(target_os = "macos")]
                    let reopened = desktop.display.open(ctx, &desktop.retained);
                    match reopened {
                        Ok(layer) => {
                            capture = Some(layer);
                            reported_capture_retry = false;
                        }
                        Err(error) => assess_reopen(
                            ctx,
                            &encoder,
                            CAPTURE_ROUTE,
                            ReasonCode::CaptureNoViableBackend,
                            &error,
                            &mut reported_capture_retry,
                        )?,
                    }
                    capture_retry = Instant::now() + ROUTE_RETRY;
                }
            }
            let instant = Instant::now();
            let delay = video_output.wait_duration(instant);
            #[cfg(windows)]
            let delay = if capture.is_some()
                && capture_pending.is_none()
                && staged.can_capture(&config, encode_pending.is_some())
            {
                delay.min(next_capture.saturating_duration_since(instant))
            } else {
                delay
            };
            if delay.is_zero() {
                thread::yield_now();
            } else {
                // On Windows park_timeout rounds short waits up to a scheduler
                // tick. A single tick can exceed an entire 120 Hz frame, and
                // there can be many send deadlines per picture. Use Rust's
                // waitable timer sleep, bounded by the 1 ms media poll period.
                #[cfg(windows)]
                thread::sleep(delay);
                // Capture, encode and output poll completions wake the loop.
                #[cfg(target_os = "linux")]
                thread::park_timeout(delay);
            }
        }
        Ok(())
    })();
    // Arbitrate the final status while holding the same authority lock used
    // by encoder recovery. An already recorded critical decision wins over
    // an otherwise graceful stop, and later assessments cannot target it.
    if let Some(action) = settle_termination(&settlement, &termination) {
        let cause = format!(
            "{}; elapsed={} ms; control authenticated={}; video probe received={}; media connected={media_connected}",
            action.reason().as_str(),
            started.elapsed().as_millis(),
            peer.authenticated.is_some(),
            video_peer.is_some()
        );
        ctx.log_decision(&cause, action.audit_id().get());
        close_code = termination_code(action.reason());
        terminal = true;
        // A withdrawal retires this connection. The claim checks whether
        // another authorized viewer still needs the same game and output.
        paused = action.reason() == ReasonCode::AuthorizationDenied
            && media_connected
            && observed_exit.is_none()
            && ctx
                .hooks
                .client
                .as_ref()
                .is_some_and(|s| !s.source_retired());
    }
    let player_one = input_delivery
        .player_one
        .take()
        .and_then(|route| route.park());
    // State::pause applies the monitor's retention policy. Only an
    // authenticated, connected instance can retain a private display.
    let monitor = media_connected
        && ctx
            .hooks
            .client
            .as_ref()
            .is_some_and(|s| s.remote_monitor().is_some());
    #[cfg(all(test, target_os = "linux"))]
    if paused && ctx.pairing.extensions.test_synthetic_desktop {
        // Only a real authenticated media disconnect may retain the fixture.
        assert!(desktop.is_none() && synthetic.is_some() && application.is_none());
        claim.retain_game(
            &mut application,
            DisplayHold::fixture(config.mode, ctx.logger.clone()),
            None,
        );
    }
    if (paused || monitor)
        && let Some(Desktop { display, .. }) = desktop.as_ref()
    {
        #[cfg(windows)]
        let paused_display = if monitor {
            display.clone()
        } else {
            display.for_pause(application.is_some() || claim.has_guests(), ctx.logger)
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let paused_display = display.clone();
        claim.retain_game(&mut application, paused_display, player_one);
    }
    // Retirement must start even when the client never completes control
    // authentication. Keep only the transport and reservation on this thread.
    let logger = ctx.logger.clone();
    let retirement: Box<dyn FnOnce() + Send> = Box::new(move || {
        drop(application);
        drop(audio);
        drop(input_delivery);
        drop(capture_pending);
        staged.retire();
        drop(capture);
        drop(synthetic);
        drop(desktop);
        drop(encode_pending);
        drop(poll_pending);
        drop(keyframe_control);
        drop(tuning);
        let deadline = Instant::now() + Duration::from_millis(250);
        let Some(encoder) = encoder.coded() else {
            return;
        };
        if desktop_session::drain(encoder, deadline, drop).is_ok() {
            return;
        }
        let _ = logger.log_warning(
            "Moonlight stream operation",
            "The retired encoder did not complete its drain",
            "The host releases this encoder independently of the finished session",
        );
    });
    let retirement = if terminal {
        retire_in_background(retirement).err().inspect(|_| {
            ctx.warn(
                "The host could not start the media retirement worker",
                "The control notification proceeds and cleanup runs on the session thread",
            );
        })
    } else {
        Some(retirement)
    };
    let finished = claim.finish_transport(
        |sockets| {
            if terminal {
                peer.finish_terminal(
                    ctx,
                    &sockets.control,
                    peer_ip,
                    started,
                    close_code,
                    &settings,
                )
            } else {
                peer.finish(ctx.logger, &sockets.control, started, close_code)
            }
        },
        retirement,
    );
    if finished.is_err() {
        ctx.warn(
            "The control peer did not acknowledge the stop notification",
            "The host still releases all session resources",
        );
    }
    stream_result
}

fn retire_in_background(
    retirement: Box<dyn FnOnce() + Send>,
) -> Result<(), Box<dyn FnOnce() + Send>> {
    let (send, receive) = mpsc::sync_channel::<Box<dyn FnOnce() + Send>>(1);
    if thread::Builder::new()
        .name("moonlight-retirement".into())
        .spawn(move || {
            if let Ok(retirement) = receive.recv() {
                retirement();
            }
        })
        .is_err()
    {
        return Err(retirement);
    }
    send.send(retirement).map_err(|error| error.0)
}

fn settle_termination(
    settlement: &streaming_host_services::SharedSession,
    termination: &mpsc::Receiver<streaming_host_services::Enforcement>,
) -> Option<streaming_host_services::Enforcement> {
    settlement.settle().or_else(|| termination.try_recv().ok())
}

fn application_exit_evidence(exit: ApplicationExit) -> (Condition, HostEvidence) {
    match exit {
        ApplicationExit::Success => (
            Condition::new(ReasonCode::SessionEndedNormally),
            HostEvidence::Observation,
        ),
        ApplicationExit::Unsuccessful => (
            Condition::new(ReasonCode::ApplicationExitedUnsuccessfully),
            // The client authorized this one application instance. A restart
            // or a switch to Desktop requires a new client launch request.
            HostEvidence::Fallbacks(FallbackAssessment::Complete(vec![FallbackCandidate {
                name: "Authorized Library application".into(),
                status: FallbackStatus::Failed("The owned process exited unsuccessfully".into()),
            }])),
        ),
    }
}

fn termination_code(reason: ReasonCode) -> u32 {
    match reason {
        ReasonCode::CaptureNoViableBackend | ReasonCode::EncoderNoViableBackend => 0x800e9403,
        ReasonCode::ApplicationExitedUnsuccessfully => 0x80004005, // E_FAIL
        _ => 0x80030023,
    }
}

fn warn_capture_mismatch(ctx: &Context<'_>) {
    ctx.warn(
        "Capture produced a frame outside the negotiated dimensions or color",
        "The host drops this frame and waits for compatible video from the selected output",
    );
}

fn one_route(route: &str, status: FallbackStatus) -> HostEvidence {
    // This profile binds a single Virtual Screen and a single Linux input
    // route. An inconclusive attempt must remain untested in its inventory.
    HostEvidence::Fallbacks(FallbackAssessment::Complete(vec![FallbackCandidate {
        name: route.into(),
        status,
    }]))
}

#[cfg(target_os = "linux")]
fn route_failure(route: &str, error: &LayerError) -> (String, HostEvidence) {
    use streaming_host_display_engine::capture::CaptureDenial;
    let denial = match error {
        LayerError::Provider("capture", error) => error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
            .and_then(|error| error.downcast_ref::<CaptureDenial>())
            .copied(),
        _ => None,
    };
    let cause = match (denial, error) {
        (Some(denial), _) => denial.to_string(),
        (_, LayerError::Provider(_, error)) => error
            .downcast_ref::<io::Error>()
            .map(|io| format!("{route} operation failed ({})", io.kind()))
            .unwrap_or_else(|| format!("{route} provider could not complete its operation")),
        _ => error.to_string(),
    };
    let verified = match error {
        LayerError::Provider("capture", _) => denial == Some(CaptureDenial::GrantDenied),
        LayerError::Provider("input", error) => {
            error.downcast_ref::<io::Error>().is_some_and(|io| {
                matches!(
                    io.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::PermissionDenied
                        | io::ErrorKind::Unsupported
                        | io::ErrorKind::InvalidInput
                        | io::ErrorKind::InvalidData
                )
            })
        }
        _ => false,
    };
    let status = if verified {
        FallbackStatus::Failed(cause.clone())
    } else {
        FallbackStatus::Untested
    };
    (cause, one_route(route, status))
}

#[cfg(any(windows, target_os = "macos"))]
fn route_failure(route: &str, error: &LayerError) -> (String, HostEvidence) {
    let cause = match error {
        LayerError::Provider(..) => format!("{route} could not complete this operation"),
        _ => error.to_string(),
    };
    // A stalled worker or disappearing desktop leaves availability unverified.
    (cause, one_route(route, FallbackStatus::Untested))
}

fn retire_capture(ctx: &Context<'_>, error: &LayerError) {
    let (cause, _) = route_failure(CAPTURE_ROUTE, error);
    ctx.warn(
        &cause,
        "Video pauses while the host reopens the same output",
    );
}

fn assess_reopen(
    ctx: &Context<'_>,
    encoder: &Output,
    route: &str,
    reason: ReasonCode,
    error: &LayerError,
    reported_retry: &mut bool,
) -> Result<(), LayerError> {
    let (cause, evidence) = route_failure(route, error);
    let unresolved = matches!(&evidence, HostEvidence::Fallbacks(FallbackAssessment::Complete(routes))
        if routes.iter().any(|route| route.status == FallbackStatus::Untested));
    if !unresolved || !*reported_retry {
        let receipt = encoder.assess_target(Condition::new(reason).with_error(&cause), evidence)?;
        ctx.log_assessment(
            route,
            &cause,
            if unresolved {
                "The host retries this temporarily unavailable stream operation"
            } else {
                "The host could not restore this required stream operation"
            },
            receipt.audit_id.get(),
        );
        *reported_retry = unresolved;
    }
    Ok(())
}

fn setup_deadline(
    elapsed: Duration,
    first_control: Option<Duration>,
    video: bool,
) -> Option<(Condition, HostEvidence)> {
    if elapsed < SETUP || (first_control.is_some() && video) {
        return None;
    }
    if first_control.is_none() {
        Some((
            Condition::new(ReasonCode::ControlDeadlineExceeded)
                .with_error("Encrypted control did not authenticate before the setup deadline"),
            HostEvidence::VerifiedSecurityViolation,
        ))
    } else if first_control.is_some_and(|at| at <= SETUP && elapsed < at + VIDEO_PROBE_RETRY) {
        None
    } else {
        let cause = "The required authorized video probe did not arrive before the setup deadline";
        Some((
            Condition::new(ReasonCode::VideoProbeDeadlineExceeded).with_error(cause),
            one_route(
                "Moonlight UDP video probe",
                FallbackStatus::Failed(cause.into()),
            ),
        ))
    }
}

fn attach_player_one(pad: PlayerOne, logger: &Logger) -> Option<PlayerOneRoute> {
    #[cfg(target_os = "linux")]
    {
        Some(PlayerOneRoute::new(pad, logger))
    }
    #[cfg(windows)]
    {
        PlayerOneRoute::open(pad, logger)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = logger;
        match pad {}
    }
}

fn open_input(
    logger: &Logger,
    hooks: super::extensions::Bindings,
    haptics_pcm: bool,
    player_one: Option<PlayerOneRoute>,
) -> Result<InputLayer, LayerError> {
    open_input_for_desktop(logger, hooks, haptics_pcm, player_one, false)
}

fn open_input_for_desktop(
    logger: &Logger,
    hooks: super::extensions::Bindings,
    haptics_pcm: bool,
    player_one: Option<PlayerOneRoute>,
    _owner: bool,
) -> Result<InputLayer, LayerError> {
    if hooks
        .client
        .as_ref()
        .map_or(cfg!(target_os = "macos"), |c| {
            !c.grants().uses_input_provider()
        })
    {
        return InputLayer::start_with_context(logger.clone(), move |context| {
            let (apply, feedback) = hooks.input(
                &context,
                #[cfg(windows)]
                player_one,
            );
            let provider = crate::client::input::ViewOnly(context.logger().clone());
            Ok(feedback.wrap(apply.wrap(provider)))
        });
    }
    #[cfg(target_os = "linux")]
    if let Some(private) = hooks.linux_desktop.clone() {
        return (private.input)(logger.clone(), hooks);
    }
    InputLayer::start_with_context(logger.clone(), move |context| {
        #[cfg(windows)]
        if _owner {
            crate::capture::desktop::bind_owner_input(&context)?;
        }
        #[cfg(target_os = "linux")]
        let provider = LinuxInput::open(context.logger().clone(), haptics_pcm)?
            .with_player_one(player_one)
            .with_gamepad(hooks.client.as_ref().map(|s| s.gamepad).unwrap_or_default());
        #[cfg(any(windows, target_os = "macos"))]
        let provider = {
            #[cfg(target_os = "macos")]
            let _ = player_one;
            #[cfg(windows)]
            let _ = haptics_pcm;
            let member = hooks
                .client
                .as_ref()
                .map(|s| s.input_member())
                .unwrap_or_default();
            hooks
                .desktop_input
                .attach(&member, context.logger().clone())?
        };
        // Keep the device inside both live grant checks, including after hook
        // transformations. Revocation retires the layer and its USB/IP devices.
        #[cfg(target_os = "macos")]
        let provider = streaming_host_input_devices::usbip::with_macusbip_options(
            provider,
            context.logger().clone(),
            haptics_pcm,
            hooks.controller_pcm.as_deref(),
            hooks
                .client
                .as_ref()
                .map(|session| session.mac_gamepad)
                .unwrap_or_default(),
        );
        let (apply, feedback) = hooks.input(
            &context,
            #[cfg(windows)]
            player_one,
        );
        Ok(feedback.wrap(apply.wrap(provider)))
    })
}

fn runtime_error(ctx: &Context<'_>, _encoder: &EncoderVideo, _: &LayerError) {
    ctx.warn(
        "The encoder did not complete an operation",
        "The host checks for an authorized stop or retries encoder recovery",
    );
}

/// One unsubmitted lease. The capture worker can already be waiting for the
/// next presentation while the encoder owns the previous submission.
#[derive(Default)]
struct CaptureSlot {
    waiting: Option<(SessionFrame, Activity)>,
    warned_backlog: bool,
}

impl CaptureSlot {
    fn can_capture(&self, config: &Config, encoding: bool) -> bool {
        self.waiting.is_none()
            || (cfg!(target_os = "linux") && config.pyrowave.is_some() && encoding)
    }

    /// Only offer frames that passed the session's size and color checks.
    fn offer(&mut self, frame: SessionFrame, flow: Activity, logger: &Logger) {
        if let Some((queued, previous)) = self.waiting.take() {
            if frame_stamp(&frame).1 <= frame_stamp(&queued).1 {
                self.waiting = Some((queued, previous));
                let _ = logger.log_warning(
                    "PyroWave capture did not advance",
                    "The next presentation is not newer than the staged frame",
                    "The host keeps the staged picture for encoding",
                );
                flow.finish(Outcome::Discarded);
                return;
            }
            if !self.warned_backlog {
                let _ = logger.log_warning(
                    "PyroWave capture is ahead of encoding",
                    "Another presentation arrived while a picture was waiting for the encoder",
                    "The host skips the older unsubmitted picture and encodes the latest capture",
                );
                self.warned_backlog = true;
            }
            previous.finish(Outcome::Replaced);
        } else {
            self.warned_backlog = false;
        }
        self.waiting = Some((frame, flow));
    }

    fn retire(&mut self) {
        if let Some((_, flow)) = self.waiting.take() {
            flow.finish(Outcome::Interrupted);
        }
    }
}

fn ready<T>(pending: &mut Option<Pending<T>>) -> Option<Result<T, LayerError>> {
    let result = pending.as_ref()?.try_wait();
    if result.is_some() {
        *pending = None;
    }
    result
}

#[cfg(target_os = "linux")]
fn into_encoder_frame(frame: SessionFrame) -> EncoderFrame {
    EncoderFrame::DmaBuf(frame)
}

#[cfg(target_os = "linux")]
fn from_encoder_frame(frame: EncoderFrame) -> Option<SessionFrame> {
    match frame {
        EncoderFrame::DmaBuf(frame) => Some(frame),
        _ => None,
    }
}

fn frame_stamp(frame: &SessionFrame) -> (u64, u64) {
    #[cfg(target_os = "macos")]
    return (frame.sequence(), frame.timestamp_ns());
    #[cfg(any(target_os = "linux", windows))]
    return (frame.sequence, frame.timestamp_ns);
}

fn picture_hdr_state(frame: &SessionFrame, config: Config) -> Option<HdrState> {
    #[cfg(target_os = "macos")]
    {
        let _ = (frame, config);
        Some(HdrState::disabled())
    }
    #[cfg(target_os = "linux")]
    return super::rtx_hdr::state(frame.color, config.hdr_requested, config.rtx_hdr);
    #[cfg(windows)]
    return config
        .rtx_hdr
        .map(|t| HdrState::enabled(t.mastering_metadata()))
        .or_else(|| frame_hdr_state(frame, config.hdr_requested));
}

#[cfg(windows)]
use windows::{frame_hdr_state, from_encoder_frame, into_encoder_frame, matching_frame};

// Pin capture checks to the actual selected display, including on resume.
// Only the encoder scales to the negotiated viewport. Color checks are unchanged.
#[cfg(target_os = "linux")]
fn capture_config(mut config: Config, render: streaming_host_display_engine::Mode) -> Config {
    config.mode.width = render.width;
    config.mode.height = render.height;
    config
}

#[cfg(target_os = "linux")]
fn matching_frame(frame: &VirtualFrame, config: Config) -> bool {
    if (frame.width, frame.height) != (config.mode.width, config.mode.height) {
        return false;
    }
    if config.pyrowave.is_some() && frame.color == FrameColor::Unknown {
        return false;
    }
    if config.hdr_requested {
        config
            .pyrowave
            .is_some_and(|wire| wire.bit_depth == streaming_host_sdk::encoder::BitDepth::Ten)
            && matches!(frame.color, FrameColor::Bt2020Pq(_))
    } else {
        !matches!(frame.color, FrameColor::Bt2020Pq(_))
    }
}

#[cfg(target_os = "linux")]
fn matching_initial_frame(frame: &VirtualFrame, config: Config) -> bool {
    if (frame.width, frame.height) != (config.mode.width, config.mode.height) {
        return false;
    }
    match frame.color {
        FrameColor::Unknown => config.pyrowave.is_none(),
        FrameColor::Bt2020Pq(_) => {
            config.hdr_requested
                && config.pyrowave.is_some_and(|wire| {
                    wire.bit_depth == streaming_host_sdk::encoder::BitDepth::Ten
                })
        }
        _ => true,
    }
}

// Winsock can report ICMP port unreachable for an earlier UDP send on
// recvfrom. Moonlight closes video before disconnecting its control peer.
// Preserve the negotiated endpoint and let the authenticated control
// channel settle pause or expiry. Never use this to accept a new peer.
fn late_media_reset(peer: Option<SocketAddr>, error: &io::Error) -> bool {
    peer.is_some() && error.kind() == io::ErrorKind::ConnectionReset
}

fn receive_probe(
    socket: &UdpSocket,
    ip: IpAddr,
    token: &[u8; 16],
    peer: &mut Option<SocketAddr>,
) -> io::Result<()> {
    let mut bytes = [0; 64];
    for _ in 0..16 {
        let (size, address) = match socket.recv_from(&mut bytes) {
            Ok(datagram) => datagram,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if cfg!(windows) && late_media_reset(*peer, &error) => break,
            Err(error) => return Err(error),
        };
        if size == 20 && address.ip() == ip && &bytes[..16] == token {
            peer.get_or_insert(address);
        }
    }
    Ok(())
}

fn transient_datagram_send(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    ) || super::calibration::is_no_buffers(error)
}

// Keep the entire picture on one retry deadline so a congested socket
// cannot block input and audio for a fresh timeout per datagram.
#[cfg(any(windows, test))]
#[derive(Default)]
struct PictureRetry(Option<Instant>);

#[cfg(any(windows, test))]
impl PictureRetry {
    fn send(&mut self, mut send: impl FnMut() -> io::Result<usize>) -> io::Result<usize> {
        loop {
            match send() {
                Err(error) if transient_datagram_send(&error) => {
                    let now = Instant::now();
                    let deadline = *self.0.get_or_insert(now + Duration::from_millis(3));
                    if now >= deadline {
                        return Err(error);
                    }
                    std::thread::yield_now();
                }
                result => return result,
            }
        }
    }
}

struct FrameClock {
    receipts: Option<delivery::Receipts>,
    first: Option<u64>,
    next_index: u32,
}

impl FrameClock {
    fn new() -> Self {
        Self {
            receipts: None,
            first: None,
            next_index: 1,
        }
    }

    fn stamp(&mut self, timestamp_ns: u64) -> (u32, u32) {
        let epoch = *self.first.get_or_insert(timestamp_ns);
        let index = self.next_index;
        self.next_index = index.wrapping_add(1);
        let ticks = u128::from(timestamp_ns.saturating_sub(epoch)) * 90_000 / 1_000_000_000;
        (index, ticks as u32)
    }
}

/// PyroWave pictures are intra-coded. Keep the picture already on the wire
/// and at most one newer picture, replacing that pending picture when capture
/// outruns the link. Pacing is serviced in bounded batches by the same loop as
/// audio and control, so a large picture cannot monopolize the session.
struct VideoOutput {
    codec: Codec,
    traces: trace::Frames,
    wire: Option<WirePacer>,
}

// Keep catch-up bursts small enough to give audio and control regular turns.
const PYROWAVE_SEND_QUANTUM: Duration = Duration::from_micros(100);
const PYROWAVE_MAX_DUE_GROUPS: u32 = 2;
const PYROWAVE_REBASE_DELAY: Duration = Duration::from_millis(1);
// Brief stalls can be retried without queueing another picture's worth of latency.
const PYROWAVE_SEND_RETRY_BUDGET: Duration = Duration::from_millis(1);
const MEDIA_POLL_INTERVAL: Duration = Duration::from_millis(1);

/// Preserve the negotiated cadence across late wakes without replaying
/// old capture requests when the display or encoder stalls.
#[cfg(any(windows, target_os = "macos", test))]
fn next_capture_deadline(due: Instant, now: Instant, cadence: Duration) -> Instant {
    let next = due + cadence;
    if next > now { next } else { now + cadence }
}

#[cfg(target_os = "linux")]
fn set_pacing_timer_slack() -> rustix::io::Result<()> {
    use rustix::thread::{current_timer_slack, set_current_timer_slack};

    // Preserve a tighter value if the operator already configured one.
    let max_slack_ns = (PYROWAVE_SEND_QUANTUM / 20).as_nanos() as u64;
    if current_timer_slack()? > max_slack_ns {
        set_current_timer_slack(std::num::NonZeroU64::new(max_slack_ns))?;
    }
    Ok(())
}

struct WirePacer {
    transport: PyroWire,
    video_bps: u64,
    link_bps: u64,
    target_bps: u64,
    fps: u32,
    packets: VecDeque<Vec<u8>>,
    pending: Option<(AccessUnit, HdrState, Activity)>,
    refresh_until: Option<Instant>,
    sending: Option<Activity>,
    notice: Option<tuning::Notice>,
    next_send: Option<Instant>,
    packet_interval: Duration,
    stalled_since: Option<Instant>,
    retry_budget: Duration,
    warned_backlog: bool,
}

fn known_link(host: u64, peer: u64) -> u64 {
    match (host, peer) {
        (0, peer) => peer,
        (host, 0) => host,
        (host, peer) => host.min(peer),
    }
}

impl VideoOutput {
    fn new(config: Config, video_wire_bitrate: Option<u64>, traces: trace::Frames) -> Self {
        Self {
            codec: config.video.codec,
            traces,
            wire: config.pyrowave.map(|wire| WirePacer {
                transport: wire.transport,
                video_bps: video_wire_bitrate.unwrap_or(wire.wire_bitrate_bps),
                link_bps: known_link(wire.host_link_bps, wire.peer_link_bps),
                target_bps: wire.peer_pace_bps,
                fps: config.encoding_fps(),
                packets: VecDeque::new(),
                pending: None,
                refresh_until: None,
                sending: None,
                notice: None,
                next_send: None,
                packet_interval: Duration::ZERO,
                stalled_since: None,
                retry_budget: PYROWAVE_SEND_RETRY_BUDGET,
                warned_backlog: false,
            }),
        }
    }

    fn tick(
        &mut self,
        ctx: &Context<'_>,
        socket: &UdpSocket,
        remote: SocketAddr,
        packetizer: &mut VideoPacketizer,
        clock: &mut FrameClock,
        control: &mut Control,
    ) -> io::Result<()> {
        self.tick_with(ctx, packetizer, clock, control, Instant::now, |packet| {
            socket.send_to(packet, remote)
        })
    }

    fn tick_with(
        &mut self,
        ctx: &Context<'_>,
        packetizer: &mut VideoPacketizer,
        clock: &mut FrameClock,
        control: &mut Control,
        now: impl Fn() -> Instant,
        mut send: impl FnMut(&[u8]) -> io::Result<usize>,
    ) -> io::Result<()> {
        let Some(pacer) = &mut self.wire else {
            return Ok(());
        };
        let mut sent = 0;
        let continuing = !pacer.packets.is_empty();
        let mut burst_limit = pacer.burst_limit();
        while sent < burst_limit && !ctx.stopped() {
            if pacer.packets.is_empty() {
                if sent != 0 {
                    break;
                }
                if pacer.pending.is_none() {
                    pacer.warned_backlog = false;
                    break;
                }
                if pacer.refresh_until.is_some_and(|until| now() < until) {
                    break;
                }
                pacer.refresh_until = None;
                if !pacer.color_ready(control) {
                    break;
                }
                let (unit, _, flow) = pacer.pending.take().expect("pending picture checked above");
                let _scope = flow.context();
                flow.mark("video.packetizing");
                let Some(metadata) = unit.pyrowave else {
                    ctx.warn(
                        "The PyroWave encoder omitted its frame metadata",
                        "This picture was dropped; the next intra-coded picture can recover",
                    );
                    flow.finish(Outcome::Discarded);
                    continue;
                };
                let (index, timestamp) = clock.stamp(unit.timestamp_ns);
                if let Some(receipts) = &mut clock.receipts {
                    receipts.sent(index, Instant::now(), unit.after_reference_invalidation);
                }
                let packets = match packetizer.packetize_pyrowave_wire(
                    &unit.bytes,
                    &metadata,
                    pacer.transport,
                    index,
                    timestamp,
                    unit.timestamp_ns,
                ) {
                    Ok(packets) if !packets.is_empty() => packets,
                    _ => {
                        ctx.warn("The PyroWave frame could not be represented by the negotiated packet format", "This picture was dropped; the next intra-coded picture can recover");
                        flow.finish(Outcome::Discarded);
                        continue;
                    }
                };
                let wire_bytes = packets[0].len().saturating_add(118);
                let rate = pacer.rate_for_frame(packets.len(), wire_bytes);
                let nanos =
                    (u128::from(wire_bytes as u64) * 8_000_000_000).div_ceil(u128::from(rate));
                pacer.packet_interval =
                    Duration::from_nanos(nanos.min(u128::from(u64::MAX)) as u64);
                burst_limit = pacer.burst_limit();
                flow.mark("video.paced_send");
                pacer.notice = tuning::Notice::new(ctx, index, timestamp, true, &packets);
                pacer.sending = Some(flow);
                pacer.packets = packets.into();
                pacer.next_send.get_or_insert_with(&now);
            }
            // One wake serves a bounded group. Every accepted datagram
            // charges link time toward the next group's deadline.
            let mut resumed_at = None;
            if sent == 0 {
                let now = now();
                if !pacer.send_due(now, continuing) {
                    break;
                }
                if let Some(since) = pacer.stalled_since {
                    if now.saturating_duration_since(since) >= pacer.retry_budget {
                        pacer.drop_stalled_picture(ctx);
                        break;
                    }
                    // Don't send extra traffic to make up for a full socket.
                    pacer.next_send = Some(now);
                    resumed_at = Some(now);
                }
            }
            let packet = pacer.packets.front().expect("packet queued");
            let _scope = pacer.sending.as_ref().map(Activity::context);
            match tuning::Notice::send(&mut pacer.notice, packet, || send(packet)) {
                Ok(n) if n == packet.len() => {
                    if let Some(now) = resumed_at {
                        pacer.resume_send(now);
                    }
                    pacer.packets.pop_front();
                    if pacer.packets.is_empty() {
                        pacer.finish_picture(ctx, Outcome::Completed);
                    }
                }
                Err(error) if transient_datagram_send(&error) => {
                    // The socket did not accept this datagram. Retain it at the
                    // head of the queue and let audio and control run before retrying.
                    if !pacer.defer_send(now()) {
                        pacer.drop_stalled_picture(ctx);
                    }
                    break;
                }
                error => {
                    pacer.finish_picture(ctx, Outcome::Failed);
                    return Err(error
                        .err()
                        .unwrap_or_else(|| io::ErrorKind::WriteZero.into()));
                }
            }
            pacer.mark_sent();
            sent += 1;
        }
        Ok(())
    }

    fn wait_duration(&self, now: Instant) -> Duration {
        let Some(pacer) = &self.wire else {
            return MEDIA_POLL_INTERVAL;
        };
        if pacer.packets.is_empty() {
            if let Some(until) = pacer.refresh_until {
                return until
                    .saturating_duration_since(now)
                    .min(MEDIA_POLL_INTERVAL);
            }
            return if pacer.pending.is_some() {
                Duration::ZERO
            } else {
                MEDIA_POLL_INTERVAL
            };
        }
        // Slow video pacing must not delay polling the audio and control sockets.
        pacer
            .next_send
            .unwrap_or(now)
            .saturating_duration_since(now)
            .min(MEDIA_POLL_INTERVAL)
    }
}

impl WirePacer {
    /// Allow one capture and one encode for a stale admission picture. Do not
    /// renew the deadline on idle capture, provider errors or a slow encoder.
    fn refresh_startup(&mut self, now: Instant, clock_ns: u64, cadence: Duration) {
        if let Some((unit, _, _)) = &self.pending
            && unit.timestamp_ns != 0
            && Duration::from_nanos(clock_ns.saturating_sub(unit.timestamp_ns)) > cadence * 2
        {
            self.refresh_until = Some(now + (cadence * 2).min(Duration::from_millis(20)));
        }
    }

    /// A new color state is requested only between complete pictures.
    fn color_ready(&self, control: &mut Control) -> bool {
        if !self.packets.is_empty() {
            return true;
        }
        let Some((_, state, _)) = &self.pending else {
            return true;
        };
        if control.hdr_announced == Some(*state) {
            true
        } else {
            control.set_hdr(Some(*state));
            false
        }
    }

    fn enqueue(&mut self, unit: AccessUnit, state: HdrState, flow: Activity) -> bool {
        flow.mark("video.pacing_queue");
        if let Some((_, _, previous)) = self.pending.replace((unit, state, flow)) {
            previous.finish(Outcome::Replaced);
            true
        } else {
            false
        }
    }

    fn defer_send(&mut self, now: Instant) -> bool {
        if self.stalled_since.is_none()
            && let Some(flow) = &self.sending
        {
            flow.mark("video.socket_backpressure");
        }
        let since = *self.stalled_since.get_or_insert(now);
        let deadline = since + self.retry_budget;
        if now >= deadline {
            return false;
        }
        self.next_send = Some((now + PYROWAVE_SEND_QUANTUM).min(deadline));
        true
    }

    fn resume_send(&mut self, now: Instant) {
        if let Some(since) = self.stalled_since.take() {
            // A successful retry does not renew the picture's stall allowance.
            self.retry_budget = self
                .retry_budget
                .saturating_sub(now.saturating_duration_since(since));
        }
    }

    fn drop_stalled_picture(&mut self, ctx: &Context<'_>) {
        let _scope = self.sending.as_ref().map(Activity::context);
        ctx.warn(
            "The video socket could not accept the complete picture",
            "The receiver can recover the missing packets or use the next intra-coded picture",
        );
        self.finish_picture(ctx, Outcome::Failed);
        self.packets.clear();
    }

    fn finish_picture(&mut self, ctx: &Context<'_>, outcome: Outcome) {
        if let Some(notice) = self.notice.take()
            && matches!(outcome, Outcome::Completed)
        {
            notice.submitted(ctx);
        }
        self.stalled_since = None;
        self.retry_budget = PYROWAVE_SEND_RETRY_BUDGET;
        if let Some(flow) = self.sending.take() {
            if matches!(outcome, Outcome::Completed) {
                flow.mark("video.socket_accepted");
            }
            flow.finish(outcome);
        }
    }

    fn burst_limit(&self) -> usize {
        (PYROWAVE_SEND_QUANTUM.as_nanos() / self.packet_interval.as_nanos().max(1)).clamp(1, 64)
            as usize
    }

    fn send_due(&mut self, now: Instant, continuing: bool) -> bool {
        let due = self.next_send.unwrap_or(now);
        let group = self.packet_interval * self.burst_limit() as u32;
        // Keep the original deadline across ordinary scheduler delays. A
        // short delay can make two groups due, but tick_with sends only one
        // per turn so audio and control still run between them. Rebase after
        // longer stalls instead of replaying an unbounded backlog of deadlines.
        let late = now.saturating_duration_since(due);
        self.next_send = Some(if late < group * PYROWAVE_MAX_DUE_GROUPS {
            due
        } else if continuing
            && self.stalled_since.is_none()
            && self.burst_limit() > 1
            && late < PYROWAVE_REBASE_DELAY
        {
            // A wake just past two groups used to lose all credit. Keep
            // only one extra group due, even after several missed wakes.
            // Never carry this credit into a fresh picture or socket retry.
            now - group
        } else {
            now
        });
        due <= now
    }

    fn mark_sent(&mut self) {
        self.next_send = self
            .next_send
            .and_then(|due| due.checked_add(self.packet_interval));
    }

    fn rate_for_frame(&self, packets: usize, wire_bytes: usize) -> u64 {
        let frame_rate = (packets as u128) * (wire_bytes as u128) * 8 * u128::from(self.fps);
        let demand = self
            .video_bps
            .max(frame_rate.min(u128::from(u64::MAX)) as u64);
        let target = if self.target_bps != 0 {
            self.target_bps
        } else {
            self.link_bps.saturating_mul(4) / 5
        };
        let rate = demand.max(target).max(1);
        if self.link_bps == 0 {
            rate
        } else {
            rate.min(self.link_bps)
        }
    }
}

fn send_units(
    ctx: &Context<'_>,
    destination: (&UdpSocket, SocketAddr),
    packetizer: &mut VideoPacketizer,
    clock: &mut FrameClock,
    output: &mut VideoOutput,
    hdr_states: &mut VecDeque<(u64, u64, HdrState)>,
    units: Vec<AccessUnit>,
) -> io::Result<()> {
    for unit in units {
        let flow = output.traces.encoded((unit.sequence, unit.timestamp_ns));
        let _scope = flow.context();
        if let Some(pacer) = &mut output.wire {
            let state = hdr_states
                .iter()
                .position(|(sequence, timestamp, _)| {
                    (*sequence, *timestamp) == (unit.sequence, unit.timestamp_ns)
                })
                .and_then(|position| {
                    hdr_states
                        .drain(..=position)
                        .next_back()
                        .map(|(_, _, state)| state)
                });
            let Some(state) = state else {
                ctx.warn(
                    "The encoded PyroWave picture has no matching capture color state",
                    "This picture was dropped; the next picture can recover",
                );
                flow.finish(Outcome::Discarded);
                continue;
            };
            if pacer.refresh_until.is_some() {
                if !unit.keyframe
                    || unit.pyrowave.is_none()
                    || pacer
                        .pending
                        .as_ref()
                        .is_some_and(|(old, _, _)| unit.timestamp_ns <= old.timestamp_ns)
                {
                    ctx.warn(
                        "The next PyroWave output is not a newer independent picture",
                        "The host keeps the qualified startup picture available",
                    );
                    flow.finish(Outcome::Discarded);
                    continue;
                }
                pacer.refresh_until = None;
                ctx.warn(
                    "The qualification picture predates stream setup",
                    "Playback starts with the newer captured PyroWave picture",
                );
                pacer.enqueue(unit, state, flow);
            } else if pacer.enqueue(unit, state, flow) && !pacer.warned_backlog {
                ctx.warn(
                    "PyroWave output is waiting for the paced video socket",
                    "The older unsent picture was replaced by the newest picture",
                );
                pacer.warned_backlog = true;
            }
            continue;
        }
        flow.mark("video.packetizing");
        let (index, timestamp) = clock.stamp(unit.timestamp_ns);
        if let Some(receipts) = &mut clock.receipts {
            receipts.sent(index, Instant::now(), unit.after_reference_invalidation);
        }
        let packets = match packetizer.packetize_standard(
            output.codec,
            &unit.bytes,
            unit.keyframe,
            index,
            timestamp,
            unit.timestamp_ns,
        ) {
            Ok(packets) => packets,
            Err(_) => {
                ctx.warn("The encoded frame could not be represented by the negotiated video packet format", "This picture was dropped and the client can request a keyframe");
                flow.finish(Outcome::Discarded);
                continue;
            }
        };
        let mut notice = tuning::Notice::new(ctx, index, timestamp, unit.keyframe, &packets);
        flow.mark("video.sending");
        let mut complete = true;
        #[cfg(windows)]
        let mut retry = PictureRetry::default();
        for packet in packets {
            if ctx.stopped() {
                return Ok(());
            }
            let send = || destination.0.send_to(&packet, destination.1);
            #[cfg(windows)]
            let send = || retry.send(send);
            match tuning::Notice::send(&mut notice, &packet, send) {
                Ok(n) if n == packet.len() => {}
                Err(error) if transient_datagram_send(&error) => {
                    ctx.warn(
                        "The video socket could not accept the complete picture",
                        "The receiver can recover the missing packets or request a keyframe",
                    );
                    complete = false;
                    break;
                }
                error => {
                    flow.finish(Outcome::Failed);
                    return Err(error
                        .err()
                        .unwrap_or_else(|| io::ErrorKind::WriteZero.into()));
                }
            }
        }
        if complete {
            if let Some(notice) = notice {
                notice.submitted(ctx);
            }
            flow.mark("video.socket_accepted");
        }
        flow.finish(if complete {
            Outcome::Completed
        } else {
            Outcome::Failed
        });
    }
    Ok(())
}

type TracedInput = (InputEvent, Activity);

struct InputDelivery {
    layer: Option<InputLayer>,
    player_one: Option<PlayerOneRoute>,
    queued: VecDeque<TracedInput>,
    pending: Option<(Pending<()>, Activity)>,
    feedback: Option<Pending<Vec<GamepadFeedback>>>,
    next_feedback: Instant,
    controllers: BTreeMap<u8, InputEvent>,
    polled_controllers: bool,
    replay: VecDeque<InputEvent>,
    retry_at: Instant,
    reported_retry: bool,
}

impl InputDelivery {
    fn new(layer: InputLayer) -> Self {
        Self {
            layer: Some(layer),
            player_one: None,
            queued: VecDeque::new(),
            pending: None,
            feedback: None,
            next_feedback: Instant::now(),
            controllers: BTreeMap::new(),
            polled_controllers: false,
            replay: VecDeque::new(),
            retry_at: Instant::now(),
            reported_retry: false,
        }
    }

    fn capacity(&self) -> usize {
        INPUT_BACKLOG - self.queued.len()
    }

    fn flush(
        &mut self,
        ctx: &Context<'_>,
        encoder: &Output,
        haptics_pcm: bool,
    ) -> Result<(), LayerError> {
        if ctx
            .hooks
            .client
            .as_ref()
            .is_some_and(|s| s.take_input_reset())
        {
            ctx.warn(
                "The operator changed input permissions for this client",
                "The host releases held buttons and discards queued input before reopening permitted devices",
            );
            if ctx
                .hooks
                .client
                .as_ref()
                .is_some_and(|s| !s.controller_allowed())
                && let Some(route) = self.player_one.take()
            {
                // Revoke the retiring worker without reattaching a device
                // for a client that no longer has controller access.
                let _ = route.park();
            }
            self.release_input(ctx.logger);
        }
        if self.layer.is_none() {
            if Instant::now() < self.retry_at {
                return Ok(());
            }
            let player_one = self.player_one.clone();
            if let Err(error) = self.reopen(ctx.logger, |logger| {
                let owner = ctx
                    .pairing
                    .handoff
                    .as_ref()
                    .is_some_and(|h| matches!(h.phase(), crate::handoff::Phase::Approved(_)));
                open_input_for_desktop(logger, ctx.hooks.clone(), haptics_pcm, player_one, owner)
            }) {
                assess_reopen(
                    ctx,
                    encoder,
                    INPUT_ROUTE,
                    ReasonCode::InputNoViableBackend,
                    &error,
                    &mut self.reported_retry,
                )?;
                return Ok(());
            }
        }
        self.deliver(ctx.logger);
        Ok(())
    }

    fn reopen(
        &mut self,
        logger: &Logger,
        open: impl FnOnce(&Logger) -> Result<InputLayer, LayerError>,
    ) -> Result<(), LayerError> {
        self.retry_at = Instant::now() + ROUTE_RETRY;
        self.layer = Some(open(logger)?);
        self.next_feedback = Instant::now();
        self.replay = self.controllers.values().copied().collect();
        self.reported_retry = false;
        Ok(())
    }

    fn deliver(&mut self, logger: &Logger) {
        if let Some((receipt, _)) = &self.pending {
            let Some(result) = receipt.try_wait() else {
                return;
            };
            let (_, flow) = self
                .pending
                .take()
                .expect("input acknowledgement is pending");
            flow.mark(if result.is_ok() {
                "input.acknowledged"
            } else {
                "input.failed"
            });
            flow.result(&result);
            if let Err(error) = result {
                self.retire(logger, &error);
                return;
            }
        }
        let replay = !self.replay.is_empty();
        let queued = self.queued.front();
        if let Some(event) = self
            .replay
            .front()
            .copied()
            .or_else(|| queued.map(|entry| entry.0))
        {
            let _scope = queued.filter(|_| !replay).map(|(_, flow)| flow.context());
            match self
                .layer
                .as_ref()
                .expect("delivery has an input layer")
                .submit(event)
            {
                Ok(receipt) => {
                    let flow = if replay {
                        self.replay.pop_front();
                        Activity::default()
                    } else {
                        let (_, flow) = self.queued.pop_front().expect("input is queued");
                        flow.mark("input.dispatched");
                        self.polled_controllers |= event.controller_slot().is_some();
                        match event {
                            InputEvent::GamepadConnected { pad, .. } => {
                                self.controllers.insert(pad, event);
                            }
                            InputEvent::GamepadState {
                                pad, active_mask, ..
                            } if active_mask & (1 << pad) == 0 => {
                                self.controllers.remove(&pad);
                            }
                            _ => {}
                        }
                        flow
                    };
                    self.pending = Some((receipt, flow));
                }
                Err(LayerError::Busy(_)) => {}
                Err(error) => self.retire(logger, &error),
            }
        }
    }

    fn poll_feedback(&mut self, logger: &Logger) -> Vec<GamepadFeedback> {
        let mut output = Vec::new();
        if let Some(result) = ready(&mut self.feedback) {
            match result {
                Ok(batch) => output = batch,
                Err(error) => {
                    let _ = logger.log_warning(
                        "Moonlight gamepad feedback could not be read",
                        &route_failure(INPUT_ROUTE, &error).0,
                        "The host retries feedback independently of keyboard and mouse delivery",
                    );
                }
            }
        }
        if self.feedback.is_none()
            && self.polled_controllers
            && Instant::now() >= self.next_feedback
            && let Some(layer) = &self.layer
        {
            self.next_feedback = Instant::now() + Duration::from_millis(4);
            match layer.poll_feedback() {
                Ok(pending) => self.feedback = Some(pending),
                Err(LayerError::Busy(_)) => {}
                Err(error) => {
                    let _ = logger.log_warning(
                        "Moonlight gamepad feedback could not be requested",
                        &route_failure(INPUT_ROUTE, &error).0,
                        "The host retries feedback independently of keyboard and mouse delivery",
                    );
                }
            }
        }
        output
    }

    fn reset_player_one_route(&mut self, logger: &Logger) {
        self.player_one = self
            .player_one
            .take()
            .and_then(|old| old.park())
            .and_then(|pad| attach_player_one(pad, logger));
    }

    fn retire(&mut self, logger: &Logger, error: &LayerError) {
        let (cause, _) = route_failure(INPUT_ROUTE, error);
        let _ = logger.log_warning(
            "The desktop input worker could not deliver input",
            &cause,
            "The host releases held input and reopens the keyboard and mouse. Confirmed unsent events stay queued.",
        );
        self.reset_player_one_route(logger);
        self.layer.take();
        self.feedback.take();
        self.retry_at = Instant::now();
    }

    fn reset_after_overflow(&mut self, logger: &Logger) {
        if self.layer.is_some() || !self.queued.is_empty() {
            let _ = logger.log_warning(
                "The Moonlight input queue reached its limit",
                "The input worker could not keep up with the queued operations",
                "The host clears the incomplete input burst and releases held keys and buttons",
            );
        }
        self.release_input(logger);
    }

    fn release_input(&mut self, _logger: &Logger) {
        for (_, flow) in self.queued.drain(..) {
            flow.finish(Outcome::Discarded);
        }
        self.pending.take();
        self.feedback.take();
        self.controllers.clear();
        self.replay.clear();
        self.reset_player_one_route(_logger);
        if self.layer.take().is_some() {
            self.retry_at = Instant::now();
        }
    }
}

#[derive(Clone, Copy)]
enum ControlExit {
    Closed,
    Expired,
}

#[derive(Default)]
struct Actions {
    inputs: Vec<TracedInput>,
    input_overflow: bool,
    controller_filtered: bool,
    keyframe: bool,
    receipts: Vec<delivery::Message>,
    exit: Option<ControlExit>,
}

impl Actions {
    fn queue_input(
        &mut self,
        event: streaming_host_sdk::stream::InputEvent,
        slots: usize,
        settings: &super::settings::StreamSettings,
        flow: Activity,
    ) {
        if !settings.allows(&event) {
            self.controller_filtered = true;
            flow.finish(Outcome::Discarded);
        } else if self.inputs.len() < slots {
            flow.mark("input.queued");
            self.inputs.push((event, flow));
        } else {
            self.input_overflow = true;
            flow.finish(Outcome::Discarded);
        }
    }
}

// Encrypted Gen 7 uses the extended termination message with a big-endian
// HRESULT. 0x0100 is the legacy, unencrypted termination packet type.
const TERMINATION: u16 = 0x0109;

struct Control {
    #[cfg(windows)]
    pointer_mode: Option<Arc<super::local_session::PointerMode>>,
    trace: Trace,
    peer: Peer,
    endpoint: Option<SocketAddr>,
    opener: ControlOpener,
    sealer: ControlSealer,
    authenticated: Option<Instant>,
    client_epoch: u32,
    initial_controllers: BTreeMap<u8, InputEvent>,
    skipped_input: super::input::SkippedInputWarnings,
    gamepad_feedback: Feedback,
    capture_timing: bool,
    delivery_reports: bool,
    hdr_desired: Option<HdrState>,
    hdr_announced: Option<HdrState>,
    hdr_inflight: Option<HdrState>,
    hdr_blocked: Option<Instant>,
    warned_timing: bool,
    client_intervals: [u64; 4],
    warned_poll: bool,
}

#[derive(Clone, Copy)]
struct ControlRoute<'a> {
    socket: &'a UdpSocket,
    ip: IpAddr,
    started: Instant,
}

impl Control {
    fn new(key: &[u8; 16], token: u32) -> Result<Self, Error> {
        Ok(Self {
            trace: Trace::bind("moonlight-session"),
            #[cfg(windows)]
            pointer_mode: None,
            peer: Peer::new(
                PeerConfig {
                    expected_connect_data: token,
                    handshake_timeout_ms: SETUP.as_millis() as u64,
                    ..PeerConfig::default()
                },
                0,
            )?,
            endpoint: None,
            opener: ControlOpener::new(key, Direction::ClientToHost)?,
            sealer: ControlSealer::new(key, Direction::HostToClient)?,
            authenticated: None,
            client_epoch: 0,
            initial_controllers: BTreeMap::new(),
            skipped_input: super::input::SkippedInputWarnings::default(),
            gamepad_feedback: Feedback::default(),
            capture_timing: false,
            delivery_reports: false,
            hdr_desired: None,
            hdr_announced: None,
            hdr_inflight: None,
            hdr_blocked: None,
            warned_timing: false,
            client_intervals: [0; 4],
            warned_poll: false,
        })
    }

    // A paired client can announce each gamepad once before the video probe
    // activates the session. Keep only the latest descriptor per wire slot
    // (0..=15). Never replay buttons, axes or sensor samples from setup.
    fn observe_initial_controller(&mut self, event: InputEvent) {
        match event {
            InputEvent::GamepadConnected { pad, .. } => {
                self.initial_controllers.insert(pad, event);
            }
            InputEvent::GamepadState {
                pad, active_mask, ..
            } if active_mask & (1 << pad) == 0 => {
                self.initial_controllers.remove(&pad);
            }
            _ => {}
        }
    }

    fn set_hdr(&mut self, state: Option<HdrState>) {
        if let Some(state) = state {
            self.hdr_desired = Some(state);
        }
    }

    fn hdr_ready(&self) -> bool {
        self.hdr_inflight.is_none()
            && (self.hdr_desired.is_none() || self.hdr_desired == self.hdr_announced)
    }

    fn expiry_reason(&self) -> &'static str {
        if self.peer.state() == State::TimedOut {
            "The control transport timed out before the next required message or acknowledgement"
        } else if self
            .hdr_blocked
            .is_some_and(|start| start.elapsed() >= ACTIVE_IDLE)
        {
            "The host could not deliver required encrypted color state within the control deadline"
        } else {
            "The peer missed the authenticated control deadline"
        }
    }

    fn finish(
        &mut self,
        logger: &Logger,
        socket: &UdpSocket,
        started: Instant,
        code: u32,
    ) -> Result<(), Error> {
        if self.peer.discard_optional() {
            let _ = logger.log_warning(
                "Unconfirmed client output retired",
                "The stream closed with optional messages still outstanding",
                "The host stops retrying them and continues normal closure",
            );
        }
        if self.authenticated.is_some() && self.peer.state() == State::Connected {
            let now = started.elapsed().as_millis() as u64;
            let packet = self.sealer.seal(TERMINATION, &code.to_be_bytes())?;
            self.peer
                .send(0, &packet, super::enet::peer::Delivery::Reliable, now)?;
            self.flush(socket, Some(logger))?;
            self.peer.disconnect(0, now)?;
            self.flush(socket, Some(logger))?;
        }
        Ok(())
    }

    // A terminal decision may precede the client's first encrypted control
    // message. Continue only the control transport until it authenticates and
    // acknowledges the reliable stop, without admitting input or media work.
    fn finish_terminal(
        &mut self,
        ctx: &Context<'_>,
        socket: &UdpSocket,
        ip: IpAddr,
        started: Instant,
        code: u32,
        settings: &super::settings::StreamSettings,
    ) -> Result<(), Error> {
        self.finish_terminal_until(
            Some(ctx),
            ControlRoute {
                socket,
                ip,
                started,
            },
            code,
            settings,
            || ctx.stopped(),
        )
    }

    fn finish_terminal_until(
        &mut self,
        ctx: Option<&Context<'_>>,
        route: ControlRoute<'_>,
        code: u32,
        settings: &super::settings::StreamSettings,
        stopped: impl Fn() -> bool,
    ) -> Result<(), Error> {
        let mut sent = false;
        let mut deadline = if self.authenticated.is_some() {
            Instant::now() + Duration::from_millis(750)
        } else {
            route.started + SETUP
        };
        while !stopped() && Instant::now() < deadline {
            let actions = self.tick(ctx, route, 0, settings, true)?;
            match actions.exit {
                Some(ControlExit::Closed) if self.authenticated.is_some() => return Ok(()),
                Some(ControlExit::Closed) => {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "control peer closed before authentication",
                    )
                    .into());
                }
                Some(ControlExit::Expired) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "control peer expired before terminal delivery",
                    )
                    .into());
                }
                None => {}
            }
            if !sent && self.authenticated.is_some() && self.peer.state() == State::Connected {
                let now = route.started.elapsed().as_millis() as u64;
                let packet = self.sealer.seal(TERMINATION, &code.to_be_bytes())?;
                self.peer
                    .send(0, &packet, super::enet::peer::Delivery::Reliable, now)?;
                self.flush(route.socket, ctx.map(|x| x.logger))?;
                sent = true;
                deadline = Instant::now() + Duration::from_millis(750);
            } else if sent && !self.peer.has_pending_reliable(0) {
                self.peer
                    .disconnect(0, route.started.elapsed().as_millis() as u64)?;
                self.flush(route.socket, ctx.map(|x| x.logger))?;
                return Ok(());
            }
            thread::sleep(Duration::from_millis(2));
        }
        if stopped() {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "terminal control delivery timed out",
        )
        .into())
    }

    fn send_feedback(&mut self, logger: &Logger, incoming: Vec<GamepadFeedback>, now: u64) {
        self.gamepad_feedback
            .deliver(logger, incoming, now, |kind, body, pcm| {
                let (channel, delivery) = if pcm {
                    (8, Delivery::Unreliable)
                } else {
                    (0, Delivery::Reliable)
                };
                self.peer.can_send(channel, body.len() + 28, delivery)?;
                let packet = self.sealer.seal(kind, body)?;
                self.peer.send(channel, &packet, delivery, now)?;
                Ok(())
            });
    }

    fn queue_control(
        &mut self,
        kind: u16,
        body: &[u8],
        delivery: Delivery,
        now: u64,
    ) -> Result<(), Error> {
        // Reserve space for the encrypted envelope and inner header before
        // consuming a sequence number. A busy queue has accepted no packet.
        self.peer.can_send(0, body.len() + 28, delivery)?;
        let packet = self.sealer.seal(kind, body)?;
        self.peer.send(0, &packet, delivery, now)?;
        Ok(())
    }

    fn queue_optional(
        &mut self,
        packet: crate::client::channels::Packet,
        now: u64,
    ) -> Result<(), Error> {
        use streaming_host_sdk::client::ControlDelivery;
        let lane = packet.delivery.lane();
        let delivery = match packet.delivery {
            ControlDelivery::Unsequenced => Delivery::Unsequenced,
            ControlDelivery::Sequenced(_) => Delivery::Unreliable,
            ControlDelivery::Reliable(_) => Delivery::Reliable,
        };
        self.peer
            .can_send_optional(lane, packet.body.len() + 28, delivery)?;
        let bytes = self.sealer.seal(packet.kind, &packet.body)?;
        self.peer.send_optional(lane, &bytes, delivery, now)?;
        Ok(())
    }

    fn flush(&mut self, socket: &UdpSocket, logger: Option<&Logger>) -> io::Result<()> {
        if let Some(endpoint) = self.endpoint {
            self.flush_to(logger, |reply| socket.send_to(reply, endpoint))?;
        }
        Ok(())
    }

    fn flush_to(
        &mut self,
        logger: Option<&Logger>,
        mut send: impl FnMut(&[u8]) -> io::Result<usize>,
    ) -> io::Result<()> {
        for _ in 0..32 {
            let Some((output, reply)) = self.peer.next_datagram() else {
                break;
            };
            let failure = match send(reply) {
                Ok(size) if size == reply.len() => {
                    self.peer.pop_datagram();
                    continue;
                }
                Err(error) if transient_datagram_send(&error) => break,
                Err(error) => error,
                _ => io::Error::from(io::ErrorKind::WriteZero),
            };
            let Some(channel) = output else {
                return Err(failure);
            };
            self.peer.discard_output(channel);
            if let Some(logger) = logger {
                let _ = logger.log_warning(
                    "Optional control delivery failed",
                    &failure.to_string(),
                    "The host discards this output and keeps serving the other channels",
                );
            }
        }
        Ok(())
    }

    fn tick(
        &mut self,
        ctx: Option<&Context<'_>>,
        route: ControlRoute<'_>,
        input_slots: usize,
        settings: &super::settings::StreamSettings,
        terminal: bool,
    ) -> io::Result<Actions> {
        let mut actions = Actions::default();
        let now = route.started.elapsed().as_millis() as u64;
        let mut bytes = [0; 65_536];
        for _ in 0..32 {
            let (size, sender) = match route.socket.recv_from(&mut bytes) {
                Ok(datagram) => datagram,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            if sender.ip() == route.ip
                && self.endpoint.is_none_or(|endpoint| endpoint == sender)
                && self
                    .peer
                    .receive(&bytes[..size], now)
                    .is_ok_and(|status| status.associated)
            {
                self.endpoint.get_or_insert(sender);
            }
        }
        if let Some(ctx) = ctx
            && let Some(session) = &ctx.hooks.client
        {
            let epoch = session.channels.epoch();
            if (epoch != self.client_epoch || terminal || !session.live())
                && self.peer.discard_optional()
            {
                ctx.warn("The connection closed or access changed during optional delivery",
                    "The host discards outstanding client output without delaying other control traffic");
            }
            if epoch != self.client_epoch || terminal {
                self.initial_controllers.clear();
            } else if !self.initial_controllers.is_empty() && session.live() {
                for event in std::mem::take(&mut self.initial_controllers).into_values() {
                    if session.input(&event, ctx.logger) {
                        let flow = self.trace.queue(
                            "input.delivery",
                            Track::Input,
                            Duration::from_millis(8),
                        );
                        actions.queue_input(event, input_slots, settings, flow);
                    }
                }
            }
            self.client_epoch = epoch;
        }
        match self.peer.poll(now) {
            Ok(()) | Err(PeerError::Busy) => self.warned_poll = false,
            Err(error) => {
                if !self.warned_poll
                    && let Some(ctx) = ctx
                {
                    ctx.warn(
                        &error.to_string(),
                        "The host services queued control events and retries the transport poll",
                    );
                }
                self.warned_poll = true;
            }
        }
        if self.peer.take_expired_output()
            && let Some(ctx) = ctx
        {
            ctx.warn(
                "An optional output channel missed its acknowledgement deadline",
                "The host retires only that channel and continues the stream",
            );
        }
        // Control liveness is independent of the input provider's queue.
        for _ in 0..32 {
            let Some(event) = self.peer.pop_event() else {
                break;
            };
            match event {
                Event::Receive {
                    data, received_ms, ..
                } => {
                    let Ok(message) = self.opener.open(&data) else {
                        continue;
                    };
                    self.authenticated = Some(Instant::now());
                    if terminal {
                        continue;
                    }
                    match message.kind {
                        0x5510 if self.capture_timing && message.payload.len() == 8 => {
                            let received_us = super::video::capture_clock_ns() / 1_000;
                            let mut reply = [0; 24];
                            reply[..8].copy_from_slice(&message.payload);
                            reply[8..16].copy_from_slice(&received_us.to_le_bytes());
                            let sent_us = super::video::capture_clock_ns() / 1_000;
                            reply[16..].copy_from_slice(&sent_us.to_le_bytes());
                            match self.queue_control(0x5511, &reply, Delivery::Unsequenced, now) {
                                Ok(()) => self.warned_timing = false,
                                Err(error) => {
                                    if !self.warned_timing
                                        && let Some(ctx) = ctx
                                    {
                                        ctx.warn(&error.to_string(), "The host skips this capture clock reply and continues processing control messages");
                                    }
                                    self.warned_timing = true;
                                }
                            }
                        }
                        kind @ (0x0301 | 0x0302 | 0x0350 | 0x5502) => {
                            actions.keyframe |= matches!(kind, 0x0301 | 0x0302);
                            actions
                                .receipts
                                .extend(delivery::Message::parse(kind, &message.payload));
                        }
                        0x0100 | TERMINATION => actions.exit = Some(ControlExit::Closed),
                        0x0206 => match decode_for_client(
                            &message.payload,
                            ctx.and_then(|ctx| ctx.hooks.client.as_deref()),
                        ) {
                            InputPacket::Direct(event) => {
                                if let Some(ctx) = ctx
                                    && let Some(client) = &ctx.hooks.client
                                {
                                    let _queued = client.pointers.submit(client, event, ctx.logger);
                                    #[cfg(windows)]
                                    if _queued
                                        && let crate::client::pointer::Event::Position(x, y) = event
                                        && let Some(mode) = &self.pointer_mode
                                    {
                                        mode.set(Some((x, y)));
                                    }
                                }
                            }
                            InputPacket::Event(event) => {
                                if let Some(ctx) = ctx
                                    && let Some(session) = &ctx.hooks.client
                                {
                                    if !session.connected.load(Ordering::Acquire)
                                        && settings.controller
                                        && event.controller_slot().is_some()
                                        && session.can_view()
                                        && session.controller_allowed()
                                    {
                                        self.observe_initial_controller(event);
                                        continue;
                                    }
                                    if !session.input(&event, ctx.logger) {
                                        continue;
                                    }
                                }
                                #[cfg(windows)]
                                if matches!(event, InputEvent::PointerMove { .. })
                                    && let Some(mode) = &self.pointer_mode
                                    && ctx.is_some_and(|ctx| ctx.hooks.client.is_some())
                                {
                                    mode.set(None);
                                }
                                let arrival = route.started + Duration::from_millis(received_ms);
                                let flow = self.trace.queue_at(
                                    "input.delivery",
                                    Track::Input,
                                    Duration::from_millis(8),
                                    arrival,
                                );
                                let scope = flow.enter();
                                flow.mark("control.authenticated");
                                actions.queue_input(event, input_slots, settings, flow);
                                drop(scope);
                            }
                            packet => {
                                if let Some(ctx) = ctx {
                                    self.skipped_input.report(ctx.logger, packet);
                                }
                            }
                        },
                        kind if ctx.is_some_and(|ctx| {
                            ctx.hooks.client.as_ref().is_some_and(|s| {
                                s.negotiated(kind, message.payload.len()).is_some()
                            }) || ctx
                                .pairing
                                .protocol
                                .route(&streaming_host_sdk::client::Source::Control(kind))
                                .is_some()
                        }) =>
                        {
                            if let Some(ctx) = ctx
                                && let Some(session) = &ctx.hooks.client
                            {
                                session.control(
                                    ctx.pairing,
                                    message.kind,
                                    &message.payload,
                                    ctx.logger,
                                );
                            }
                        }
                        _ => {}
                    }
                }
                Event::Disconnected { .. } => actions.exit = Some(ControlExit::Closed),
                Event::TimedOut => actions.exit = Some(ControlExit::Expired),
                Event::Connected { .. } => {}
            }
        }
        // ENet discards outstanding packets on disconnect and timeout. Only
        // a connected peer can acknowledge the reliable color update.
        let connected = self.peer.state() == State::Connected && actions.exit.is_none();
        if connected && self.hdr_inflight.is_some() && !self.peer.has_pending_reliable(0) {
            self.hdr_announced = self.hdr_inflight.take();
        }
        if connected
            && !terminal
            && self.authenticated.is_some()
            && self.hdr_inflight.is_none()
            && !self.hdr_ready()
        {
            let state = self
                .hdr_desired
                .expect("an unannounced HDR state is pending");
            match self.queue_control(HDR_MODE, &state.payload(), Delivery::Reliable, now) {
                Ok(()) => {
                    self.hdr_inflight = Some(state);
                    self.hdr_blocked = None;
                }
                Err(error) => {
                    if self.hdr_blocked.is_none()
                        && let Some(ctx) = ctx
                    {
                        ctx.warn(&error.to_string(), "Pictures wait while the host retries the required encrypted color metadata");
                    }
                    self.hdr_blocked.get_or_insert_with(Instant::now);
                }
            }
        } else if self.hdr_ready() {
            self.hdr_blocked = None;
        }
        // Give mandatory feedback priority. Drain a bounded number of
        // already authorized messages without ever waiting for a worker.
        if connected
            && !terminal
            && self.authenticated.is_some()
            && self.hdr_ready()
            && let Some(ctx) = ctx
            && let Some(session) = &ctx.hooks.client
            && session.live()
        {
            if self.delivery_reports
                && let Some(report) = session.take_delivery()
                && let Err(error) =
                    self.queue_control(delivery::REPORT, &report.body(), Delivery::Unsequenced, now)
            {
                ctx.warn(
                    &error.to_string(),
                    "The host skips this report about the outer connection. The next one replaces it",
                );
            }
            session.poll_intervals(ctx.pairing, now, &mut self.client_intervals, ctx.logger);
            for _ in 0..2 {
                let Some(packet) = session.channels.next(ctx.logger) else {
                    break;
                };
                if let Err(e) = self.queue_optional(packet, now) {
                    ctx.warn(
                        &e.to_string(),
                        "The host skips this optional message and keeps streaming",
                    );
                    break;
                }
            }
        }
        self.flush(route.socket, ctx.map(|x| x.logger))?;
        // Application inactivity can end the session while ENet is still
        // alive. During terminal delivery only the transport deadline applies.
        let application_idle = !terminal
            && self
                .authenticated
                .is_some_and(|last| last.elapsed() >= ACTIVE_IDLE);
        let color_timeout = !terminal
            && connected
            && self
                .hdr_blocked
                .is_some_and(|start| start.elapsed() >= ACTIVE_IDLE);
        // Receiving the peer's close settles the exchange even when its
        // previous authenticated message has just aged out.
        if self.peer.state() == State::Disconnected {
            actions.exit = Some(ControlExit::Closed);
        } else if self.peer.state() == State::TimedOut
            || (actions.exit.is_none() && (application_idle || color_timeout))
        {
            actions.exit = Some(ControlExit::Expired);
        }
        Ok(actions)
    }
}

#[cfg(windows)]
#[test]
fn reconnect_reuses_media_ports_after_the_previous_receiver_closes() {
    let ip = IpAddr::from([127, 0, 0, 1]);
    let sockets = Sockets::bind(ip, [0; 3]).unwrap();
    let channels = [&sockets.audio, &sockets.video, &sockets.control];
    let next = UdpSocket::bind((ip, 0)).unwrap();
    let previous = UdpSocket::bind((ip, 0)).unwrap();
    let closed = previous.local_addr().unwrap();
    drop(previous);
    for socket in channels {
        socket.send_to(b"last", closed).unwrap();
    }
    // Give loopback time to report ICMP before the next reservation.
    thread::sleep(Duration::from_millis(100));
    sockets.discard_queued().unwrap();
    for socket in channels {
        next.send_to(b"new", socket.local_addr().unwrap()).unwrap();
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = [0; 3];
        assert_eq!(
            socket.recv_from(&mut buf).unwrap(),
            (3, next.local_addr().unwrap())
        );
        assert_eq!(&buf, b"new");
    }
}

#[test]
fn reconnect_discards_queued_datagrams_on_all_media_sockets() {
    let ip = IpAddr::from([127, 0, 0, 1]);
    let sockets = Sockets::bind(ip, [0; 3]).unwrap();
    let peer = UdpSocket::bind((ip, 0)).unwrap();
    let channels = [&sockets.audio, &sockets.video, &sockets.control];
    for socket in channels {
        // Model several late packets from the retiring receiver. A
        // short receive buffer reports WSAEMSGSIZE on Windows.
        let target = socket.local_addr().unwrap();
        for bytes in [32, 1280, 4096] {
            peer.send_to(&vec![1; bytes], target).unwrap();
        }
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(socket.peek_from(&mut [0; 4096]).unwrap().0, 32);
        socket.set_nonblocking(true).unwrap();
    }
    sockets.discard_queued().unwrap();
    for socket in channels {
        assert_eq!(
            socket.recv_from(&mut [0; 4096]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        peer.send_to(b"new", socket.local_addr().unwrap()).unwrap();
        socket.set_nonblocking(false).unwrap();
        let mut buf = [0; 3];
        assert_eq!(socket.recv_from(&mut buf).unwrap().0, 3);
        assert_eq!(&buf, b"new");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn standard_video_retries_only_transient_stalls_within_one_picture_budget() {
        let mut retry = PictureRetry::default();
        let mut attempts = 0;
        let sent = retry.send(|| {
            attempts += 1;
            if attempts == 1 {
                Err(io::ErrorKind::WouldBlock.into())
            } else {
                Ok(123)
            }
        });
        assert_eq!(sent.unwrap(), 123);
        assert_eq!(attempts, 2);
        assert!(retry.0.is_some());
        retry.0 = Some(Instant::now());
        let mut calls = 0;
        let result = retry.send(|| {
            calls += 1;
            Err(io::ErrorKind::WouldBlock.into())
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert_eq!(calls, 1);
        let mut fatal = PictureRetry::default();
        let result = fatal.send(|| Err(io::ErrorKind::PermissionDenied.into()));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert!(fatal.0.is_none());
    }

    #[test]
    fn windows_capture_deadline_keeps_phase_and_skips_stale_requests() {
        let start = Instant::now();
        let period = Duration::from_nanos(8_333_333);
        let mut due = start;
        for i in 1..=120 {
            let now = due + Duration::from_micros(450);
            due = next_capture_deadline(due, now, period);
            assert_eq!(due, start + period * i);
        }
        let stalled = due + period * 10;
        assert_eq!(
            next_capture_deadline(due, stalled, period),
            stalled + period
        );
        assert_eq!(
            next_capture_deadline(due, due + period, period),
            due + period * 2
        );
    }
    use super::*;
    use std::num::NonZeroUsize;
    use std::sync::Arc;

    #[cfg(target_os = "linux")]
    mod apollo;
    #[cfg(target_os = "linux")]
    mod capture_color;
    mod dialect;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    const NO_BUFFERS: i32 = rustix::io::Errno::NOBUFS.raw_os_error();
    #[cfg(windows)]
    const NO_BUFFERS: i32 = windows_sys::Win32::Networking::WinSock::WSAENOBUFS;

    fn test_pacer() -> WirePacer {
        WirePacer {
            transport: PyroWire::Records,
            video_bps: 800_000_000,
            link_bps: 1_000_000_000,
            target_bps: 0,
            fps: 120,
            packets: VecDeque::new(),
            pending: None,
            refresh_until: None,
            sending: None,
            notice: None,
            next_send: None,
            packet_interval: Duration::ZERO,
            stalled_since: None,
            retry_budget: PYROWAVE_SEND_RETRY_BUDGET,
            warned_backlog: false,
        }
    }

    fn test_unit(sequence: u64) -> AccessUnit {
        AccessUnit {
            bytes: vec![sequence as u8],
            sequence,
            timestamp_ns: sequence * 1_000_000,
            keyframe: true,
            after_reference_invalidation: false,
            pyrowave: Some(streaming_host_sdk::encoder::PyroWaveFrame {
                critical_bytes: 1,
                detail_fec_percentage: 0,
                frame_wire_budget: 4096,
            }),
        }
    }

    #[test]
    fn a_video_trace_follows_the_encoded_frame_to_the_actual_socket() {
        let (events, _) = streaming_host_sdk::trace::install(8192).unwrap();
        let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
        let audit = Arc::new(streaming_host_services::MemoryAuditRecorder::new(
            NonZeroUsize::new(8).unwrap(),
        ));
        let host = NetworkHost::new(audit, Arc::new(streaming_host_services::StderrEmergencyLog));
        let cancelled = AtomicBool::new(false);
        let logger = Logger::stderr("moonlight-session");
        let ctx = Context {
            hooks: Default::default(),
            pairing: &pairing,
            host: &host,
            logger: &logger,
            cancelled: &cancelled,
            stopping: &cancelled,
        };
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut packetizer = VideoPacketizer::new(VideoConfig {
            packet_size: 256,
            fec_percentage: 20,
            min_parity_shards: 2,
            max_fec_blocks: 4,
            capture_timing: false,
        })
        .unwrap();
        let picture = vec![
            0, 0, 0, 1, 0x67, 0x84, 0, 0, 0, 1, 0x68, 0x84, 0, 0, 0, 1, 0x65, 0x88,
        ];
        let unit = AccessUnit {
            bytes: picture.clone(),
            timestamp_ns: super::super::video::capture_clock_ns().saturating_sub(12_000_000),
            pyrowave: None,
            ..test_unit(17)
        };
        let mut output = VideoOutput {
            codec: Codec::H264,
            traces: trace::Frames::new(120),
            wire: None,
        };
        let flow = output.traces.captured(unit.timestamp_ns);
        flow.mark("fixture.video_before_encode");
        output
            .traces
            .submitted((unit.sequence, unit.timestamp_ns), flow);
        send_units(
            &ctx,
            (&sender, receiver.local_addr().unwrap()),
            &mut packetizer,
            &mut FrameClock::new(),
            &mut output,
            &mut VecDeque::new(),
            vec![unit],
        )
        .unwrap();

        let mut datagram = [0; 512];
        let (len, _) = receiver.recv_from(&mut datagram).unwrap();
        assert!(len >= 40 + picture.len());
        assert_eq!(&datagram[40..40 + picture.len()], picture);
        let report: Vec<_> = events.try_iter().collect();
        use streaming_host_sdk::trace::Event as Observation;
        let id = report
            .iter()
            .find_map(|item| match item {
                Observation::Stage { name, id, .. }
                    if name.as_ref() == "fixture.video_before_encode" =>
                {
                    Some(*id)
                }
                _ => None,
            })
            .expect("fixture flow is recorded");
        let stages: Vec<&str> = report
            .iter()
            .filter_map(|item| match item {
                Observation::Stage {
                    id: action, name, ..
                } if *action == id => Some(name.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(
            stages,
            [
                "capture.observed",
                "fixture.video_before_encode",
                "encoder.submitted",
                "encoder.output_observed",
                "video.packetizing",
                "video.sending",
                "video.socket_accepted"
            ]
        );
        assert!(report.iter().any(|item| matches!(item,
            Observation::Finished { id: action, outcome: Outcome::Completed, .. } if *action == id)));
    }

    #[cfg(target_os = "linux")]
    fn pyrowave_test_config() -> Config {
        use super::super::negotiation::{Mode, PyroWaveNegotiation};
        use streaming_host_sdk::encoder::{BitDepth, Chroma, ColorInfo, ColorRange, ColorSpace};
        let color = ColorInfo {
            space: ColorSpace::Bt2020,
            range: ColorRange::Full,
            hdr: None,
        };
        Config {
            video: Default::default(),
            mode: Mode {
                width: 1920,
                height: 1080,
                fps: 120,
            },
            bitrate_bps: 600_000_000,
            encoding_millihz: None,
            packet_size: 1392,
            min_fec: 1,
            fec_percentage: 20,
            ping_token: [0; 16],
            connect_data: 0,
            audio_duration_ms: 5,
            capture_timing: false,
            delivery_reports: false,
            hdr_requested: false,
            rtx_hdr: None,
            audio_encrypted: false,
            haptics_pcm: false,
            pyrowave: Some(PyroWaveNegotiation {
                wire_bitrate_bps: 600_000_000,
                transport: PyroWire::Records,
                min_parity_shards: 2,
                peer_link_bps: 1_000_000_000,
                peer_pace_bps: 850_000_000,
                host_link_bps: 0,
                color,
                chroma: Chroma::Yuv444,
                bit_depth: BitDepth::Ten,
            }),
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn negotiated_pyrowave_settings_reach_encoder() {
        use super::super::negotiation::PyroWaveNegotiation;
        use streaming_host_sdk::encoder::{BitDepth, Chroma};
        let config = pyrowave_test_config();
        let color = config.pyrowave.unwrap().color;
        let encoder = encoder_configuration(
            config,
            1920,
            1080,
            FrameKind::DmaBuf,
            Some(PyroWavePolicy {
                enabled: true,
                critical_fec_percentage: 25,
            }),
        );
        assert_eq!(encoder.codec, Codec::PyroWave);
        assert_eq!(encoder.input, FrameKind::DmaBuf);
        assert_eq!(encoder.color, color);
        assert_eq!(encoder.chroma, Chroma::Yuv444);
        assert_eq!(encoder.bit_depth, BitDepth::Ten);
        assert_eq!(encoder.bitrate_bps, 600_000_000);
        let wire = encoder.pyrowave.unwrap();
        assert_eq!((wire.packet_size, wire.frame_header_bytes), (1392, 8));
        assert_eq!(
            (wire.critical_fec_percentage, wire.min_parity_shards),
            (25, 2)
        );
        assert_eq!(
            wire.framing,
            streaming_host_sdk::encoder::PyroWaveFraming::Records
        );
        assert_eq!(
            (wire.peer_link_bps, wire.peer_pace_bps),
            (1_000_000_000, 850_000_000)
        );
        encoder.validate().unwrap();

        let mut frame = VirtualFrame {
            width: 1920,
            height: 1080,
            fourcc: 0,
            modifier: 0,
            sequence: 1,
            timestamp_ns: 1,
            color: FrameColor::Srgb,
            gamma_lut: None,
            planes: vec![],
        };
        let hdr_candidate = Config {
            hdr_requested: true,
            ..config
        };
        assert!(matching_initial_frame(&frame, hdr_candidate));
        assert!(!matching_frame(&frame, hdr_candidate));
        assert!(matching_frame(&frame, config));
        frame.color = FrameColor::Bt2020Pq([0; 32]);
        assert!(matching_initial_frame(&frame, hdr_candidate));
        assert!(matching_frame(&frame, hdr_candidate));
        assert!(!matching_frame(&frame, config));
        let eight_bit = Config {
            pyrowave: Some(PyroWaveNegotiation {
                bit_depth: BitDepth::Eight,
                ..config.pyrowave.unwrap()
            }),
            ..hdr_candidate
        };
        assert!(!matching_initial_frame(&frame, eight_bit));
        assert!(!matching_initial_frame(
            &frame,
            Config {
                pyrowave: None,
                ..hdr_candidate
            }
        ));

        let ordinary = encoder_configuration(
            Config {
                pyrowave: None,
                ..config
            },
            1920,
            1080,
            FrameKind::DmaBuf,
            None,
        );
        assert_eq!(ordinary.codec, Codec::H264);
        assert!(ordinary.pyrowave.is_none());
    }

    #[test]
    fn pyrowave_pacer_keeps_inflight_picture_and_latest_unsent_picture() {
        let mut pacer = test_pacer();
        pacer.packets.extend([vec![1], vec![2]]);
        assert!(!pacer.enqueue(test_unit(10), HdrState::disabled(), Activity::default()));
        assert!(pacer.enqueue(test_unit(11), HdrState::disabled(), Activity::default()));
        assert_eq!(pacer.packets, VecDeque::from([vec![1], vec![2]]));
        assert_eq!(pacer.pending.as_ref().unwrap().0.sequence, 11);
        assert_eq!(pacer.pending.as_ref().unwrap().0.timestamp_ns, 11_000_000);
    }

    #[test]
    fn hdr_metadata_changes_only_after_current_picture_drains() {
        let mut pacer = test_pacer();
        let mut control = Control::new(&[42; 16], 1).unwrap();
        let old = HdrState::disabled();
        let new = HdrState::enabled_unknown();
        control.hdr_announced = Some(old);
        control.hdr_desired = Some(old);
        pacer.packets.push_back(vec![1]);
        pacer.enqueue(test_unit(1), new, Activity::default());
        assert!(pacer.color_ready(&mut control));
        assert_eq!(control.hdr_desired, Some(old));
        pacer.packets.clear();
        assert!(!pacer.color_ready(&mut control));
        assert_eq!(control.hdr_desired, Some(new));
        assert!(!control.hdr_ready());
        control.hdr_announced = Some(new); // represents reliable acknowledgement
        assert!(pacer.color_ready(&mut control));
        assert!(control.hdr_ready());
    }

    #[test]
    fn pyrowave_pacer_does_not_replay_milliseconds_of_missed_deadlines() {
        let mut pacer = test_pacer();
        let start = Instant::now();
        pacer.next_send = Some(start);
        pacer.packet_interval = Duration::from_nanos(5_549);
        let now = start + Duration::from_millis(4);
        assert_eq!(pacer.burst_limit(), 18);
        assert!(pacer.send_due(now, true));
        for _ in 0..pacer.burst_limit() {
            pacer.mark_sent();
        }
        assert!(!pacer.send_due(now, true));
        assert_eq!(pacer.next_send, Some(now + pacer.packet_interval * 18));

        assert_eq!(pacer.rate_for_frame(100, 1526), 800_000_000);
        pacer.target_bps = 1_200_000_000;
        assert_eq!(pacer.rate_for_frame(100, 1526), 1_000_000_000);
    }

    #[test]
    fn pyrowave_catch_up_is_bounded_to_one_extra_group_in_flight() {
        let mut pacer = test_pacer();
        pacer.packet_interval = Duration::from_nanos(6_104);
        let start = Instant::now();
        let now = start + Duration::from_micros(900);
        for (continuing, blocked, groups) in [(false, false, 1), (true, true, 1), (true, false, 2)]
        {
            pacer.next_send = Some(start);
            pacer.stalled_since = blocked.then_some(start);
            for _ in 0..groups {
                assert!(pacer.send_due(now, continuing));
                for _ in 0..pacer.burst_limit() {
                    pacer.mark_sent();
                }
            }
            assert!(!pacer.send_due(now, continuing));
        }
    }

    #[test]
    fn pyrowave_pacer_keeps_group_deadlines_across_regular_late_wakes() {
        let mut pacer = test_pacer();
        let start = Instant::now();
        pacer.next_send = Some(start);
        pacer.packet_interval = Duration::from_nanos(5_549);
        let group = pacer.packet_interval * pacer.burst_limit() as u32;
        let late = Duration::from_micros(50);
        for group_number in 0..30 {
            let due = start + group * group_number;
            assert!(pacer.send_due(due + late, true));
            for _ in 0..pacer.burst_limit() {
                pacer.mark_sent();
            }
            assert_eq!(pacer.next_send, Some(due + group));
            assert!(!pacer.send_due(due + late, true));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pyrowave_tightens_only_the_media_threads_timer_slack() {
        use rustix::thread::{current_timer_slack, set_current_timer_slack};
        use std::num::NonZeroU64;

        let caller = current_timer_slack().unwrap();
        thread::spawn(|| {
            set_current_timer_slack(NonZeroU64::new(50_000)).unwrap();
            set_pacing_timer_slack().unwrap();
            assert_eq!(current_timer_slack().unwrap(), 5_000);
            set_current_timer_slack(NonZeroU64::new(1_000)).unwrap();
            set_pacing_timer_slack().unwrap();
            assert_eq!(current_timer_slack().unwrap(), 1_000);
        })
        .join()
        .unwrap();
        assert_eq!(current_timer_slack().unwrap(), caller);
    }

    #[test]
    fn pyrowave_short_scheduler_delays_do_not_erase_high_rate_send_deadlines() {
        for wake_delay in [150, 200, 250] {
            check_high_rate_deadline(Duration::from_micros(wake_delay));
        }
    }

    fn check_high_rate_deadline(wake_delay: Duration) {
        let mut video = PacedVideoFixture::new();
        let pacer = video.output.wire.as_mut().unwrap();
        // Model a 4K picture on a 2.5 Gbps route. The old pacer charges
        // 150-250 us of scheduling delay to every ~100 us send group.
        pacer.packet_interval = Duration::from_nanos(6_104);
        pacer.packets = (0..720)
            .map(|index| u16::to_be_bytes(index).to_vec())
            .collect();
        let burst = pacer.burst_limit();
        let started = Instant::now();
        pacer.next_send = Some(started);
        let deadline = started + Duration::from_secs(1) / 116;
        let mut now = started + wake_delay;
        let mut sent = 0u16;
        let mut wake_start = sent;
        while now < deadline && sent < 720 {
            let before = sent;
            video
                .tick(now, |packet| {
                    assert_eq!(packet, sent.to_be_bytes());
                    sent += 1;
                    Ok(packet.len())
                })
                .unwrap();
            assert!(
                usize::from(sent - before) <= burst,
                "one bounded group per turn"
            );
            assert!(
                usize::from(sent - wake_start) <= 2 * burst,
                "no large catch-up burst"
            );
            let wait = video.output.wait_duration(now);
            if !wait.is_zero() {
                now += wait + wake_delay;
                wake_start = sent;
            }
        }
        assert_eq!(
            sent, 720,
            "missed the frame deadline with {wake_delay:?} wakes"
        );
    }

    #[test]
    fn pyrowave_video_tick_sends_one_due_group_in_order() {
        let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
        let audit = Arc::new(streaming_host_services::MemoryAuditRecorder::new(
            NonZeroUsize::new(8).unwrap(),
        ));
        let host = NetworkHost::new(audit, Arc::new(streaming_host_services::StderrEmergencyLog));
        let cancelled = AtomicBool::new(false);
        let logger = Logger::stderr("moonlight-session");
        let ctx = Context {
            hooks: Default::default(),
            pairing: &pairing,
            host: &host,
            logger: &logger,
            cancelled: &cancelled,
            stopping: &cancelled,
        };
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut pacer = test_pacer();
        pacer.packet_interval = Duration::from_micros(20);
        pacer.packets.extend((0..9).map(|shard| vec![shard]));
        let mut output = VideoOutput {
            codec: Codec::PyroWave,
            traces: trace::Frames::new(120),
            wire: Some(pacer),
        };
        let mut packetizer = VideoPacketizer::new(VideoConfig {
            packet_size: 256,
            fec_percentage: 20,
            min_parity_shards: 2,
            max_fec_blocks: 4,
            capture_timing: false,
        })
        .unwrap();
        output
            .tick(
                &ctx,
                &sender,
                receiver.local_addr().unwrap(),
                &mut packetizer,
                &mut FrameClock::new(),
                &mut Control::new(&[42; 16], 1).unwrap(),
            )
            .unwrap();
        assert_eq!(output.wire.unwrap().packets.len(), 4);
        for shard in 0..5 {
            let mut received = [255];
            assert_eq!(receiver.recv_from(&mut received).unwrap().0, 1);
            assert_eq!(received, [shard]);
        }
    }

    struct PacedVideoFixture {
        _database: crate::tests::Database,
        pairing: Arc<Pairing>,
        host: NetworkHost,
        logger: Logger,
        warnings: mpsc::Receiver<streaming_host_sdk::logging::Diagnostic>,
        output: VideoOutput,
        packetizer: VideoPacketizer,
        clock: FrameClock,
        control: Control,
    }

    impl PacedVideoFixture {
        fn new() -> Self {
            let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
            let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(8).unwrap()));
            let (record, warnings) = mpsc::channel();
            let logger = Logger::with_diagnostics(move |event| {
                record.send(event.clone()).unwrap();
                Ok(())
            });
            let mut pacer = test_pacer();
            pacer.transport = PyroWire::LengthPrefixed;
            pacer.packet_interval = Duration::from_micros(20);
            pacer.packets.extend((0..3).map(|shard| vec![shard]));
            Self {
                _database,
                pairing,
                host: NetworkHost::new(audit, Arc::new(StderrEmergencyLog)),
                logger,
                warnings,
                output: VideoOutput {
                    codec: Codec::PyroWave,
                    traces: trace::Frames::new(120),
                    wire: Some(pacer),
                },
                packetizer: VideoPacketizer::new(VideoConfig {
                    packet_size: 256,
                    fec_percentage: 20,
                    min_parity_shards: 2,
                    max_fec_blocks: 4,
                    capture_timing: false,
                })
                .unwrap(),
                clock: FrameClock::new(),
                control: Control::new(&[42; 16], 1).unwrap(),
            }
        }

        fn tick(
            &mut self,
            now: Instant,
            send: impl FnMut(&[u8]) -> io::Result<usize>,
        ) -> io::Result<()> {
            let cancelled = AtomicBool::new(false);
            let ctx = Context {
                hooks: Default::default(),
                pairing: &self.pairing,
                host: &self.host,
                logger: &self.logger,
                cancelled: &cancelled,
                stopping: &cancelled,
            };
            self.output.tick_with(
                &ctx,
                &mut self.packetizer,
                &mut self.clock,
                &mut self.control,
                || now,
                send,
            )
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pyrowave_stall_keeps_one_fresh_unsubmitted_capture() {
        let config = pyrowave_test_config();
        let mut slot = CaptureSlot::default();
        let (send, warnings) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            send.send(event.clone()).unwrap();
            Err(io::ErrorKind::BrokenPipe.into())
        });
        let offer = |slot: &mut CaptureSlot, sequence, timestamp_ns| {
            let frame = VirtualFrame {
                width: config.mode.width,
                height: config.mode.height,
                fourcc: u32::from_le_bytes(*b"XR24"),
                modifier: 0,
                sequence,
                timestamp_ns,
                color: FrameColor::Srgb,
                gamma_lut: None,
                planes: vec![],
            };
            slot.offer(frame, Activity::default(), &logger);
        };
        assert!(slot.can_capture(&config, false));
        offer(&mut slot, 1, 8_000_000);
        assert!(!slot.can_capture(&config, false));
        assert!(!slot.can_capture(
            &Config {
                pyrowave: None,
                ..config
            },
            true
        ));
        for sequence in 2..=49 {
            assert!(slot.can_capture(&config, true));
            offer(&mut slot, sequence, sequence * 8_000_000);
        }
        assert_eq!(warnings.try_iter().count(), 1);
        offer(&mut slot, 50, 8_000_000);
        let (frame, _) = slot.waiting.take().unwrap();
        assert_eq!((frame.sequence, frame.timestamp_ns), (49, 392_000_000));
        assert_eq!(warnings.try_iter().count(), 1);
        offer(&mut slot, 51, 408_000_000);
        slot.retire();
        assert!(slot.waiting.is_none());
        assert!(slot.can_capture(&config, false));
    }

    #[test]
    fn pyrowave_startup_refresh_preserves_wire_timing_and_idle_fallback() {
        let start = Instant::now();
        let cadence = Duration::from_millis(8);
        let color = HdrState::disabled();
        for (age_ms, next, expected) in [(900, Some(20), 20), (900, None, 17), (2, None, 17)] {
            let mut video = PacedVideoFixture::new();
            video.control.hdr_announced = Some(color);
            let picture = |seq| {
                let mut unit = test_unit(seq);
                unit.pyrowave.as_mut().unwrap().critical_bytes = 0;
                unit
            };
            let pacer = video.output.wire.as_mut().unwrap();
            pacer.packets.clear();
            pacer.enqueue(picture(17), color, Activity::default());
            pacer.refresh_startup(start, (17 + age_ms) * 1_000_000, cadence);
            let mut now = start;
            if age_ms == 900 {
                video
                    .tick(now, |_| panic!("sent a stale picture early"))
                    .unwrap();
                assert_eq!(video.output.wait_duration(now), MEDIA_POLL_INTERVAL);
                if let Some(seq) = next {
                    now += cadence;
                    let cancelled = AtomicBool::new(false);
                    let ctx = Context {
                        hooks: Default::default(),
                        pairing: &video.pairing,
                        host: &video.host,
                        logger: &video.logger,
                        cancelled: &cancelled,
                        stopping: &cancelled,
                    };
                    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
                    let unit = picture(seq);
                    send_units(
                        &ctx,
                        (&socket, socket.local_addr().unwrap()),
                        &mut video.packetizer,
                        &mut video.clock,
                        &mut video.output,
                        &mut VecDeque::from([(seq, unit.timestamp_ns, color)]),
                        vec![unit],
                    )
                    .unwrap();
                } else {
                    now += cadence * 2;
                    video
                        .tick(now - Duration::from_micros(1), |_| panic!("early fallback"))
                        .unwrap();
                }
            }
            let mut sent = Vec::new();
            video
                .tick(now, |packet| {
                    sent.push(packet[40]);
                    Ok(packet.len())
                })
                .unwrap();
            assert_eq!(sent, [expected]);
            assert_eq!(video.clock.first, Some(u64::from(expected) * 1_000_000));
            assert_eq!(video.clock.next_index, 2);
        }
    }

    #[test]
    fn pyrowave_single_packet_wakes_deliver_a_picture_within_its_frame_period() {
        let mut video = PacedVideoFixture::new();
        let color = HdrState::disabled();
        video.control.hdr_announced = Some(color);
        let pacer = video.output.wire.as_mut().unwrap();
        pacer.packets.clear();
        pacer.fps = 60;
        pacer.video_bps = 10_000_000;
        pacer.target_bps = 10_000_000;
        let mut unit = test_unit(1);
        unit.pyrowave.as_mut().unwrap().critical_bytes = 0;
        unit.bytes = vec![42; 11_500]; // 48 data packets, 312 µs apart at 10 Mbps.
        pacer.enqueue(unit, color, Activity::default());

        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let remote = receiver.local_addr().unwrap();
        let start = Instant::now();
        let deadline = start + Duration::from_secs(1) / 60;
        let mut now = start;
        let mut received = 0u16;
        while now < deadline {
            let before = received;
            video
                .tick(now, |packet| {
                    let sent = sender.send_to(packet, remote)?;
                    let mut bytes = [0; 1500];
                    let read = receiver.recv(&mut bytes)?;
                    assert_eq!(&bytes[..read], packet);
                    assert_eq!(u16::from_be_bytes([bytes[2], bytes[3]]), received);
                    received += 1;
                    Ok(sent)
                })
                .unwrap();
            assert!(received - before <= 1, "no catch-up burst");
            // The socket always accepts the packet. The scheduler wakes 150 µs
            // late: more than a send quantum, but less than one packet interval.
            now += video.output.wait_duration(now) + Duration::from_micros(150);
        }
        assert_eq!(received, 48, "picture missed its frame period");
        assert!(video.warnings.try_recv().is_err());
    }

    #[test]
    fn pyrowave_video_tick_retries_the_unsent_shard_before_following_shards() {
        let mut video = PacedVideoFixture::new();
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let remote = receiver.local_addr().unwrap();
        let start = Instant::now();
        video
            .tick(start, |packet| {
                if packet == [1] {
                    Err(io::ErrorKind::WouldBlock.into())
                } else {
                    sender.send_to(packet, remote)
                }
            })
            .unwrap();
        assert_eq!(video.output.wire.as_ref().unwrap().packets.len(), 2);
        assert_eq!(video.output.wait_duration(start), PYROWAVE_SEND_QUANTUM);
        video
            .tick(start + Duration::from_micros(50), |_| {
                panic!("no immediate retry after backpressure")
            })
            .unwrap();
        let recovered_at = start + Duration::from_micros(150);
        video
            .tick(recovered_at, |packet| sender.send_to(packet, remote))
            .unwrap();
        let pacer = video.output.wire.as_ref().unwrap();
        assert!(pacer.packets.is_empty());
        assert_eq!(
            pacer.next_send,
            Some(recovered_at + pacer.packet_interval * 2)
        );
        for shard in 0..3 {
            let mut received = [255];
            assert_eq!(receiver.recv_from(&mut received).unwrap().0, 1);
            assert_eq!(received, [shard]);
        }
        assert!(video.warnings.try_recv().is_err());
    }

    #[test]
    fn pyrowave_video_tick_drops_expired_picture_and_sends_next_picture() {
        use streaming_host_sdk::logging::Diagnostic;

        let mut video = PacedVideoFixture::new();
        let start = Instant::now();
        let color = HdrState::disabled();
        video.control.hdr_announced = Some(color);
        video.control.hdr_desired = Some(color);
        let mut unit = test_unit(17);
        unit.pyrowave.as_mut().unwrap().critical_bytes = 0;
        video
            .output
            .wire
            .as_mut()
            .unwrap()
            .enqueue(unit, color, Activity::default());
        let mut accepted = Vec::new();
        video
            .tick(start, |packet| {
                if packet == [0] {
                    accepted.extend_from_slice(packet);
                    Ok(packet.len())
                } else {
                    Err(io::Error::from_raw_os_error(NO_BUFFERS))
                }
            })
            .unwrap();
        // Progress between two stalls must not refresh the retry budget.
        video
            .tick(start + Duration::from_micros(150), |packet| {
                if packet == [1] {
                    accepted.extend_from_slice(packet);
                    Ok(packet.len())
                } else {
                    Err(io::ErrorKind::Interrupted.into())
                }
            })
            .unwrap();
        video
            .tick(start + Duration::from_micros(950), |packet| {
                assert_eq!(packet, [2]);
                Err(io::ErrorKind::WouldBlock.into())
            })
            .unwrap();
        assert_eq!(accepted, [0, 1]);
        assert!(video.warnings.try_recv().is_err());
        let cutoff = start + PYROWAVE_SEND_RETRY_BUDGET;
        video
            .tick(cutoff, |_| {
                panic!("expired picture must not attempt a send")
            })
            .unwrap();
        let Diagnostic::Warning(warning) = video.warnings.try_recv().unwrap() else {
            panic!("picture loss must be logged");
        };
        assert_eq!(
            warning.reason,
            "The video socket could not accept the complete picture"
        );
        assert_eq!(
            warning.outcome,
            "The receiver can recover the missing packets or use the next intra-coded picture"
        );
        let pacer = video.output.wire.as_ref().unwrap();
        assert!(pacer.packets.is_empty());
        assert!(pacer.pending.is_some());
        // The surviving unit goes through normal packetization on the next turn.
        let mut next = Vec::new();
        video
            .tick(cutoff, |packet| {
                next.push(packet.to_vec());
                Ok(packet.len())
            })
            .unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0][40], 17);
        assert!(video.warnings.try_recv().is_err());
    }

    #[test]
    fn slow_pyrowave_pacing_does_not_set_the_media_poll_interval() {
        let start = Instant::now();
        let mut pacer = test_pacer();
        pacer.packets.push_back(vec![1]);
        pacer.next_send = Some(start + Duration::from_millis(10));
        let output = VideoOutput {
            codec: Codec::PyroWave,
            traces: trace::Frames::new(120),
            wire: Some(pacer),
        };
        assert_eq!(output.wait_duration(start), MEDIA_POLL_INTERVAL);
        assert_eq!(
            output.wait_duration(start + Duration::from_micros(9900)),
            Duration::from_micros(100)
        );
        assert_eq!(
            output.wait_duration(start + Duration::from_millis(10)),
            Duration::ZERO
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_missing_display_lease_leaves_capture_eligible_for_recovery() {
        use streaming_host_display_engine::capture::CaptureDenial;
        for (denial, expected) in [
            (CaptureDenial::NoLease, FallbackStatus::Untested),
            (CaptureDenial::LeaseEnded, FallbackStatus::Untested),
            (
                CaptureDenial::GrantDenied,
                FallbackStatus::Failed(CaptureDenial::GrantDenied.to_string()),
            ),
        ] {
            let error = LayerError::Provider("capture", io::Error::from(denial).into());
            let (cause, evidence) = route_failure(CAPTURE_ROUTE, &error);
            assert_eq!(cause, denial.to_string());
            assert_eq!(evidence, one_route(CAPTURE_ROUTE, expected));
        }
    }

    #[test]
    fn transient_udp_queue_pressure_does_not_retire_the_media_worker() {
        assert!(transient_datagram_send(&io::Error::from_raw_os_error(
            NO_BUFFERS,
        )));
        assert!(transient_datagram_send(&io::ErrorKind::WouldBlock.into()));
        assert!(!transient_datagram_send(
            &io::ErrorKind::PermissionDenied.into()
        ));
    }
    use streaming_host_sdk::{
        lifecycle::CleanupResult,
        stream::{InputEvent, InputProvider, ProviderResult},
    };
    use streaming_host_services::{Decision, MemoryAuditRecorder, StderrEmergencyLog};

    #[test]
    fn media_error_retains_pending_critical_termination() {
        let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(16).unwrap()));
        let host = NetworkHost::new(audit, Arc::new(StderrEmergencyLog));
        let (send, recv) = mpsc::channel();
        let mut session = host.manage_session(move |action| send.send(action).unwrap());
        let settlement = session.shared_session().unwrap();
        let receipt = session.assess(
            Origin::component("encoder"),
            Condition::new(ReasonCode::EncoderNoViableBackend),
            HostEvidence::Fallbacks(FallbackAssessment::Complete(vec![])),
        );
        let original = io::Error::new(io::ErrorKind::BrokenPipe, "video send failed");
        let action = settle_termination(&settlement, &recv).unwrap();
        assert_eq!(action.audit_id(), receipt.audit_id);
        assert_eq!(action.reason(), ReasonCode::EncoderNoViableBackend);
        assert_control_stop_on_loopback(termination_code(action.reason()));
        assert_eq!(original.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(
            settle_termination(&settlement, &recv).unwrap().audit_id(),
            receipt.audit_id
        );
    }

    #[test]
    fn application_exit_assessment_audits_and_targets_only_its_session() {
        let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(16).unwrap()));
        let host = NetworkHost::new(audit.clone(), Arc::new(StderrEmergencyLog));
        let (failed_send, failed_recv) = mpsc::channel();
        let mut failed = host.manage_session(move |action| failed_send.send(action).unwrap());
        let (other_send, other_recv) = mpsc::channel();
        let mut other = host.manage_session(move |action| other_send.send(action).unwrap());

        let (condition, evidence) = application_exit_evidence(ApplicationExit::Unsuccessful);
        let receipt = failed.assess(Origin::component("moonlight"), condition, evidence);
        assert_eq!(receipt.decision, Decision::Terminate);
        let action = failed_recv.try_recv().unwrap();
        assert_eq!(action.target(), failed.id());
        assert_eq!(action.reason(), ReasonCode::ApplicationExitedUnsuccessfully);
        assert_eq!(action.audit_id(), receipt.audit_id);
        assert_eq!(termination_code(action.reason()), 0x80004005);
        assert_control_stop_on_loopback(termination_code(action.reason()));
        assert!(other_recv.try_recv().is_err());

        let (condition, evidence) = application_exit_evidence(ApplicationExit::Success);
        let normal = other.assess(Origin::component("moonlight"), condition, evidence);
        assert_eq!(normal.decision, Decision::Continue);
        assert!(other_recv.try_recv().is_err());
        let events = audit.snapshot().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(
            (events[0].id, events[0].target, events[0].condition.reason),
            (
                receipt.audit_id,
                failed.id(),
                ReasonCode::ApplicationExitedUnsuccessfully
            )
        );
        assert_eq!(
            (events[1].id, events[1].target, events[1].condition.reason),
            (
                normal.audit_id,
                other.id(),
                ReasonCode::SessionEndedNormally
            )
        );
    }

    // Even loopback delivery can complete after send_to returns. The tests
    // below intentionally give the nonblocking receiver exactly one tick.
    fn deliver_datagram(peer: &UdpSocket, host: &UdpSocket, payload: &[u8]) {
        assert_eq!(
            peer.send_to(payload, host.local_addr().unwrap()).unwrap(),
            payload.len()
        );
        host.set_nonblocking(false).unwrap();
        host.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (size, sender) = host.peek_from(&mut [0; 4096]).unwrap();
        host.set_nonblocking(true).unwrap();
        assert_eq!((size, sender), (payload.len(), peer.local_addr().unwrap()));
    }

    fn connected_control() -> (Control, UdpSocket, UdpSocket) {
        use super::super::enet::{
            self, CONTROL_CHANNEL, Command, CommandBody, Connect, Datagram, FLAG_ACKNOWLEDGE,
            Header, Limits, UNCONNECTED_PEER,
        };
        let key = [42; 16];
        let mut control = Control::new(&key, 0x11223344).unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let host = UdpSocket::bind("127.0.0.1:0").unwrap();
        let encode = |header, commands| {
            enet::encode(&Datagram { header, commands }, &Limits::default()).unwrap()
        };
        let connect = encode(
            Header {
                peer_id: UNCONNECTED_PEER,
                session_id: 0,
                sent_time: Some(0),
            },
            vec![Command {
                channel_id: CONTROL_CHANNEL,
                reliable_sequence: 1,
                flags: FLAG_ACKNOWLEDGE,
                body: CommandBody::Connect(Connect {
                    outgoing_peer_id: 0,
                    incoming_session_id: 255,
                    outgoing_session_id: 255,
                    mtu: 1392,
                    window_size: 65536,
                    channel_count: 48,
                    incoming_bandwidth: 0,
                    outgoing_bandwidth: 0,
                    packet_throttle_interval: 5000,
                    packet_throttle_acceleration: 2,
                    packet_throttle_deceleration: 2,
                    connect_id: [1, 2, 3, 4],
                    data: 0x11223344,
                }),
            }],
        );
        assert!(control.peer.receive(&connect, 0).unwrap().associated);
        control.peer.pop_datagram().unwrap();
        let ack = encode(
            Header {
                peer_id: 0,
                session_id: 0,
                sent_time: Some(1),
            },
            vec![Command {
                channel_id: CONTROL_CHANNEL,
                reliable_sequence: 1,
                flags: 0,
                body: CommandBody::Acknowledge {
                    received_sequence: 1,
                    received_sent_time: 0,
                },
            }],
        );
        control.peer.receive(&ack, 1).unwrap();
        assert_eq!(control.peer.state(), State::Connected);
        // Authentication is seeded; handshake and finish use the production ENet peer.
        control.authenticated = Some(Instant::now());
        control.endpoint = Some(client.local_addr().unwrap());
        (control, host, client)
    }

    #[test]
    fn gamepad_feedback_uses_encrypted_control_and_a_separate_pcm_channel() {
        use super::super::enet::{self, CommandBody, Limits};
        use streaming_host_sdk::stream::{GAMEPAD_HAPTICS_BYTES, GamepadEffect};

        let (mut control, host, client) = connected_control();
        let logger = Logger::stderr("feedback loopback");
        let mut left = [0; 11];
        left[..3].copy_from_slice(&[0x21, 0x02, 0x30]);
        let mut samples = Box::new([0; GAMEPAD_HAPTICS_BYTES]);
        samples[..4].copy_from_slice(&[0x00, 0x80, 0xff, 0x7f]);
        control.send_feedback(
            &logger,
            vec![
                GamepadFeedback {
                    pad: 3,
                    effect: GamepadEffect::Rumble {
                        low: 0x1234,
                        high: 0xabcd,
                    },
                },
                GamepadFeedback {
                    pad: 3,
                    effect: GamepadEffect::AdaptiveTriggers {
                        left: Some(left),
                        right: None,
                    },
                },
                GamepadFeedback {
                    pad: 3,
                    effect: GamepadEffect::HapticsPcm(samples),
                },
            ],
            2,
        );
        control.flush(&host, None).unwrap();
        let mut opener = ControlOpener::new(&[42; 16], Direction::HostToClient).unwrap();
        let mut seen = BTreeMap::new();
        while seen.len() < 3 {
            let mut bytes = [0; 2048];
            let (size, _) = client.recv_from(&mut bytes).unwrap();
            let datagram = enet::decode(&bytes[..size], &Limits::default()).unwrap();
            for command in datagram.commands {
                let data = match command.body {
                    CommandBody::SendReliable { data } => {
                        assert_eq!(command.channel_id, 0);
                        data
                    }
                    CommandBody::SendUnreliable { data, .. } => {
                        assert_eq!(command.channel_id, 8);
                        data
                    }
                    other => panic!("unexpected feedback command {other:?}"),
                };
                let message = opener.open(&data).unwrap();
                seen.insert(message.kind, message.payload);
            }
        }
        assert_eq!(
            seen[&0x010b],
            [0xee, 0xff, 0xc0, 0, 3, 0, 0x34, 0x12, 0xcd, 0xab]
        );
        assert_eq!(seen[&0x5503].len(), 25);
        assert_eq!(seen[&0x5503][..7], [3, 0, 8, 0x21, 0, 2, 0x30]);
        assert_eq!(seen[&0x5601].len(), 12 + GAMEPAD_HAPTICS_BYTES);
        assert_eq!(
            seen[&0x5601][..16],
            [1, 1, 3, 0, 0, 0, 0, 0, 240, 0, 0, 0, 0, 0x80, 0xff, 0x7f]
        );

        // An independent subsequent stop preserves the affected client slot.
        control.send_feedback(
            &logger,
            vec![GamepadFeedback {
                pad: 3,
                effect: GamepadEffect::Rumble { low: 0, high: 0 },
            }],
            3,
        );
        control.flush(&host, None).unwrap();
        let mut bytes = [0; 2048];
        let (size, _) = client.recv_from(&mut bytes).unwrap();
        let datagram = enet::decode(&bytes[..size], &Limits::default()).unwrap();
        let CommandBody::SendReliable { data } = &datagram.commands[0].body else {
            panic!("missing reliable stop");
        };
        let stop = opener.open(data).unwrap();
        assert_eq!(stop.kind, 0x010b);
        assert_eq!(stop.payload[4..], [3, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn hdr_color_state_waits_for_reliable_ack_and_keeps_later_update() {
        use super::super::enet::{self, Command, CommandBody, Datagram, Header, Limits};
        let (mut control, host, client) = connected_control();
        host.set_nonblocking(true).unwrap();
        let settings = super::super::settings::StreamSettings {
            audio: false,
            controller: false,
            sink: None,
            local_audio: true,
            #[cfg(target_os = "macos")]
            macos_output: None,
        };
        let route = ControlRoute {
            socket: &host,
            ip: host.local_addr().unwrap().ip(),
            started: Instant::now() - Duration::from_millis(10),
        };
        let mut opener = ControlOpener::new(&[42; 16], Direction::HostToClient).unwrap();
        let mut receive_and_ack = |control: &mut Control, enabled: bool| {
            let mut bytes = [0; 2048];
            let (size, _) = client.recv_from(&mut bytes).unwrap();
            let datagram = enet::decode(&bytes[..size], &Limits::default()).unwrap();
            let command = datagram
                .commands
                .iter()
                .find(|command| {
                    matches!(command.body, CommandBody::SendReliable { .. })
                        && command.channel_id == 0
                })
                .unwrap();
            let CommandBody::SendReliable { data } = &command.body else {
                unreachable!()
            };
            let message = opener.open(data).unwrap();
            assert_eq!(message.kind, HDR_MODE);
            assert_eq!(message.payload[0], u8::from(enabled));
            let ack = Datagram {
                header: Header {
                    peer_id: 0,
                    session_id: 0,
                    sent_time: Some(1),
                },
                commands: vec![Command {
                    channel_id: 0,
                    reliable_sequence: command.reliable_sequence,
                    flags: 0,
                    body: CommandBody::Acknowledge {
                        received_sequence: command.reliable_sequence,
                        received_sent_time: datagram.header.sent_time.unwrap(),
                    },
                }],
            };
            let bytes = enet::encode(&ack, &Limits::default()).unwrap();
            control
                .peer
                .receive(&bytes, route.started.elapsed().as_millis() as u64)
                .unwrap();
        };
        control.set_hdr(Some(HdrState::enabled_unknown()));
        control.tick(None, route, 0, &settings, false).unwrap();
        assert!(!control.hdr_ready());
        control.set_hdr(Some(HdrState::disabled()));
        receive_and_ack(&mut control, true);
        control.tick(None, route, 0, &settings, false).unwrap();
        assert!(!control.hdr_ready());
        receive_and_ack(&mut control, false);
        control.tick(None, route, 0, &settings, false).unwrap();
        assert!(control.hdr_ready());
    }

    fn fill_control_queue(control: &mut Control, now: u64) -> usize {
        for count in 0..1024 {
            match control.peer.send(0, b"queued", Delivery::Unsequenced, now) {
                Ok(()) => {}
                Err(PeerError::Busy) => return count,
                Err(error) => panic!("unexpected send error {error}"),
            }
        }
        panic!("control queue accepted unbounded traffic");
    }

    #[test]
    fn negotiated_capture_clock_replies_on_encrypted_control() {
        use super::super::enet::{
            self, Command, CommandBody, Datagram, FLAG_UNSEQUENCED, Header, Limits,
        };
        let key = [42; 16];
        let (mut control, host, client) = connected_control();
        host.set_nonblocking(true).unwrap();
        let settings = super::super::settings::StreamSettings {
            audio: false,
            controller: false,
            sink: None,
            local_audio: true,
            #[cfg(target_os = "macos")]
            macos_output: None,
        };
        let route = ControlRoute {
            socket: &host,
            ip: host.local_addr().unwrap().ip(),
            started: Instant::now() - Duration::from_millis(10),
        };
        let mut sealer = ControlSealer::new(&key, Direction::ClientToHost).unwrap();
        let request = 123_456u64.to_le_bytes();
        let before_us = super::super::video::capture_clock_ns() / 1_000;
        for (group, enabled, payload) in [
            (1, false, request.as_slice()),
            (2, true, &request[..7]),
            (3, true, request.as_slice()),
            (4, true, request.as_slice()),
        ] {
            control.capture_timing = enabled;
            let queued = if group == 3 {
                fill_control_queue(&mut control, route.started.elapsed().as_millis() as u64)
            } else {
                0
            };
            let data = sealer.seal(0x5510, payload).unwrap();
            let datagram = Datagram {
                header: Header {
                    peer_id: 0,
                    session_id: 0,
                    sent_time: None,
                },
                commands: vec![Command {
                    channel_id: 0,
                    reliable_sequence: 0,
                    flags: FLAG_UNSEQUENCED,
                    body: CommandBody::SendUnsequenced { group, data },
                }],
            };
            deliver_datagram(
                &client,
                &host,
                &enet::encode(&datagram, &Limits::default()).unwrap(),
            );
            assert!(
                control
                    .tick(None, route, 0, &settings, false)
                    .unwrap()
                    .exit
                    .is_none()
            );
            assert_eq!(control.warned_timing, group == 3);
            if group == 3 {
                // A temporary WouldBlock does not mean loopback delivery has
                // finished. Account for every pressure packet before testing
                // the real reply, using the fixture's bounded receive timeout.
                let unsent = std::iter::from_fn(|| control.peer.pop_datagram()).count();
                assert!(unsent <= queued);
                for _ in unsent..queued {
                    let mut bytes = [0; 2048];
                    let (size, _) = client.recv_from(&mut bytes).unwrap();
                    let datagram = enet::decode(&bytes[..size], &Limits::default()).unwrap();
                    assert!(matches!(
                        datagram.commands.as_slice(),
                        [Command { body: CommandBody::SendUnsequenced { data, .. }, .. }]
                            if data == b"queued"
                    ));
                }
            }
        }
        let mut bytes = [0; 2048];
        let (length, _) = client.recv_from(&mut bytes).unwrap();
        let datagram = enet::decode(&bytes[..length], &Limits::default()).unwrap();
        let [command] = datagram.commands.as_slice() else {
            panic!("expected one clock reply command");
        };
        let CommandBody::SendUnsequenced { data, .. } = &command.body else {
            panic!("expected an unsequenced clock reply");
        };
        assert_eq!(command.channel_id, 0);
        let reply = ControlOpener::new(&key, Direction::HostToClient)
            .unwrap()
            .open(data)
            .unwrap();
        assert_eq!(reply.kind, 0x5511);
        assert_eq!(reply.sequence, 0, "queue pressure must not consume a nonce");
        assert_eq!(&reply.payload[..8], &request);
        let received_us = u64::from_le_bytes(reply.payload[8..16].try_into().unwrap());
        let sent_us = u64::from_le_bytes(reply.payload[16..].try_into().unwrap());
        assert!(before_us <= received_us && received_us <= sent_us);
        assert!(sent_us <= super::super::video::capture_clock_ns() / 1_000);
        client.set_nonblocking(true).unwrap();
        assert_eq!(
            client.recv_from(&mut bytes).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    fn assert_control_stop_on_loopback(code: u32) {
        use super::super::enet::{self, CommandBody, Limits};
        let (mut control, host, client) = connected_control();
        control
            .finish(
                &Logger::stderr("stop-fixture"),
                &host,
                Instant::now() - Duration::from_millis(2),
                code,
            )
            .unwrap();
        let mut bytes = [0; 2048];
        let (length, sender) = client.recv_from(&mut bytes).unwrap();
        assert_eq!(sender, host.local_addr().unwrap());
        let datagram = enet::decode(&bytes[..length], &Limits::default()).unwrap();
        let packet = datagram
            .commands
            .iter()
            .find_map(|command| match &command.body {
                CommandBody::SendReliable { data } if command.channel_id == 0 => Some(data),
                _ => None,
            })
            .expect("control stop reliable command");
        let message = ControlOpener::new(&[42; 16], Direction::HostToClient)
            .unwrap()
            .open(packet)
            .unwrap();
        assert_eq!(message.kind, 0x0109);
        assert_eq!(message.payload, code.to_be_bytes());
    }

    #[test]
    fn required_color_retries_a_full_queue_within_the_control_deadline() {
        for expired in [false, true] {
            let (mut control, host, _client) = connected_control();
            host.set_nonblocking(true).unwrap();
            let settings = super::super::settings::StreamSettings {
                audio: false,
                controller: false,
                sink: None,
                local_audio: true,
                #[cfg(target_os = "macos")]
                macos_output: None,
            };
            let route = ControlRoute {
                socket: &host,
                ip: host.local_addr().unwrap().ip(),
                started: Instant::now() - Duration::from_millis(10),
            };
            control.set_hdr(Some(HdrState::enabled_unknown()));
            fill_control_queue(&mut control, 2);
            assert!(
                control
                    .tick(None, route, 0, &settings, false)
                    .unwrap()
                    .exit
                    .is_none()
            );
            assert!(control.hdr_blocked.is_some());
            assert!(control.hdr_inflight.is_none());
            assert!(!control.hdr_ready());
            if expired {
                control.hdr_blocked = Some(Instant::now() - ACTIVE_IDLE);
                fill_control_queue(&mut control, route.started.elapsed().as_millis() as u64);
                let result = control.tick(None, route, 0, &settings, false).unwrap();
                assert!(matches!(result.exit, Some(ControlExit::Expired)));
                assert!(control.expiry_reason().contains("color"));
            } else {
                assert!(
                    control
                        .tick(None, route, 0, &settings, false)
                        .unwrap()
                        .exit
                        .is_none()
                );
                assert!(control.hdr_blocked.is_none());
                assert_eq!(control.hdr_inflight, control.hdr_desired);
            }
            assert!(!control.hdr_ready());
            assert!(control.hdr_announced.is_none());
        }
    }

    #[test]
    fn confirmed_control_disconnect_is_not_an_idle_timeout() {
        use super::super::enet::{
            self, CONTROL_CHANNEL, Command, CommandBody, Datagram, FLAG_ACKNOWLEDGE, Header, Limits,
        };
        let (mut control, host, client) = connected_control();
        host.set_nonblocking(true).unwrap();
        let settings = super::super::settings::StreamSettings {
            audio: false,
            controller: false,
            sink: None,
            local_audio: true,
            #[cfg(target_os = "macos")]
            macos_output: None,
        };
        let route = ControlRoute {
            socket: &host,
            ip: host.local_addr().unwrap().ip(),
            started: Instant::now() - Duration::from_millis(10),
        };
        control.authenticated = Some(Instant::now() - ACTIVE_IDLE);
        let disconnect = Datagram {
            header: Header {
                peer_id: 0,
                session_id: 0,
                sent_time: Some(2),
            },
            commands: vec![Command {
                channel_id: CONTROL_CHANNEL,
                reliable_sequence: 2,
                flags: FLAG_ACKNOWLEDGE,
                body: CommandBody::Disconnect { data: 0 },
            }],
        };
        deliver_datagram(
            &client,
            &host,
            &enet::encode(&disconnect, &Limits::default()).unwrap(),
        );
        let actions = control.tick(None, route, 0, &settings, false).unwrap();
        assert_eq!(control.peer.state(), State::Disconnected);
        assert!(matches!(actions.exit, Some(ControlExit::Closed)));
    }

    #[test]
    fn pending_hdr_cannot_hide_a_control_timeout_or_count_it_as_an_ack() {
        for queued in [false, true] {
            let (mut control, host, _client) = connected_control();
            host.set_nonblocking(true).unwrap();
            let settings = super::super::settings::StreamSettings {
                audio: false,
                controller: false,
                sink: None,
                local_audio: true,
                #[cfg(target_os = "macos")]
                macos_output: None,
            };
            let mut route = ControlRoute {
                socket: &host,
                ip: host.local_addr().unwrap().ip(),
                started: Instant::now() - Duration::from_millis(2),
            };
            control.set_hdr(Some(HdrState::enabled_unknown()));
            if queued {
                control.tick(None, route, 0, &settings, false).unwrap();
                assert!(control.hdr_inflight.is_some());
            }
            route.started = Instant::now() - Duration::from_secs(20);
            let actions = control.tick(None, route, 0, &settings, false).unwrap();
            assert!(matches!(actions.exit, Some(ControlExit::Expired)));
            assert!(!control.hdr_ready());
            assert!(control.hdr_announced.is_none());
        }
    }

    #[test]
    fn authenticated_idle_does_not_expire_the_terminal_transport() {
        let (mut control, host, _client) = connected_control();
        host.set_nonblocking(true).unwrap();
        let settings = super::super::settings::StreamSettings {
            audio: false,
            controller: false,
            sink: None,
            local_audio: true,
            #[cfg(target_os = "macos")]
            macos_output: None,
        };
        let route = ControlRoute {
            socket: &host,
            ip: host.local_addr().unwrap().ip(),
            started: Instant::now() - Duration::from_millis(2),
        };
        control.authenticated = Some(Instant::now() - ACTIVE_IDLE);
        let active = control.tick(None, route, 0, &settings, false).unwrap();
        assert!(matches!(active.exit, Some(ControlExit::Expired)));
        let terminal = control.tick(None, route, 0, &settings, true).unwrap();
        assert!(terminal.exit.is_none());
        assert_eq!(control.peer.state(), State::Connected);
    }

    #[test]
    fn terminal_before_authentication_retransmits_until_ack_and_allows_next_peer() {
        use super::super::enet::{
            self, CONTROL_CHANNEL, Command, CommandBody, Connect, Datagram, FLAG_ACKNOWLEDGE,
            Header, Limits, UNCONNECTED_PEER,
        };

        fn session(code: u32) {
            let key = [42; 16];
            let host = UdpSocket::bind("127.0.0.1:0").unwrap();
            host.set_nonblocking(true).unwrap();
            let host_addr = host.local_addr().unwrap();
            let client = UdpSocket::bind("127.0.0.1:0").unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let (retiring, retired) = mpsc::channel();
            let (release, hold) = mpsc::channel();
            let worker = thread::spawn(move || {
                assert!(
                    retire_in_background(Box::new(move || {
                        retiring.send(()).unwrap();
                        hold.recv_timeout(Duration::from_secs(3)).unwrap();
                    }))
                    .is_ok()
                );
                let settings = super::super::settings::StreamSettings {
                    audio: false,
                    controller: false,
                    sink: None,
                    local_audio: true,
                    #[cfg(target_os = "macos")]
                    macos_output: None,
                };
                let mut control = Control::new(&key, 0x11223344).unwrap();
                control
                    .finish_terminal_until(
                        None,
                        ControlRoute {
                            socket: &host,
                            ip: "127.0.0.1".parse().unwrap(),
                            started: Instant::now(),
                        },
                        code,
                        &settings,
                        || false,
                    )
                    .unwrap();
            });
            // Retirement is running before authentication, and may stall
            // without blocking control handshake or terminal delivery.
            retired.recv_timeout(Duration::from_secs(1)).unwrap();
            let encode = |header, commands| {
                enet::encode(&Datagram { header, commands }, &Limits::default()).unwrap()
            };
            let header = |peer_id, time| Header {
                peer_id,
                session_id: 0,
                sent_time: Some(time),
            };
            let connect = Command {
                channel_id: CONTROL_CHANNEL,
                reliable_sequence: 1,
                flags: FLAG_ACKNOWLEDGE,
                body: CommandBody::Connect(Connect {
                    outgoing_peer_id: 0,
                    incoming_session_id: 255,
                    outgoing_session_id: 255,
                    mtu: 900,
                    window_size: 65536,
                    channel_count: 48,
                    incoming_bandwidth: 0,
                    outgoing_bandwidth: 0,
                    packet_throttle_interval: 5000,
                    packet_throttle_acceleration: 2,
                    packet_throttle_deceleration: 2,
                    connect_id: [1, 2, 3, 4],
                    data: 0x11223344,
                }),
            };
            client
                .send_to(
                    &encode(header(UNCONNECTED_PEER, 0), vec![connect]),
                    host_addr,
                )
                .unwrap();
            let mut buf = [0; 2048];
            let (n, _) = client.recv_from(&mut buf).unwrap();
            let verify = enet::decode(&buf[..n], &Limits::default()).unwrap();
            assert!(
                verify
                    .commands
                    .iter()
                    .any(|c| matches!(c.body, CommandBody::VerifyConnect(_)))
            );
            let ack = |channel, sequence, sent_time| Command {
                channel_id: channel,
                reliable_sequence: sequence,
                flags: 0,
                body: CommandBody::Acknowledge {
                    received_sequence: sequence,
                    received_sent_time: sent_time,
                },
            };
            client
                .send_to(
                    &encode(
                        header(0, 1),
                        vec![ack(CONTROL_CHANNEL, 1, verify.header.sent_time.unwrap())],
                    ),
                    host_addr,
                )
                .unwrap();
            // No status is disclosed by the ENet handshake alone.
            client
                .set_read_timeout(Some(Duration::from_millis(80)))
                .unwrap();
            assert!(client.recv_from(&mut buf).is_err());
            let payload = ControlSealer::new(&key, Direction::ClientToHost)
                .unwrap()
                .seal(0x0305, &[])
                .unwrap();
            let auth = Command {
                channel_id: 0,
                reliable_sequence: 1,
                flags: FLAG_ACKNOWLEDGE,
                body: CommandBody::SendReliable { data: payload },
            };
            client
                .send_to(&encode(header(0, 2), vec![auth]), host_addr)
                .unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut opener = ControlOpener::new(&key, Direction::HostToClient).unwrap();
            let mut first = None;
            loop {
                let (n, _) = client.recv_from(&mut buf).unwrap();
                let datagram = enet::decode(&buf[..n], &Limits::default()).unwrap();
                for command in &datagram.commands {
                    if let CommandBody::SendReliable { data } = &command.body {
                        if command.channel_id != 0 {
                            continue;
                        }
                        if let Some((sequence, original)) = first.as_ref() {
                            assert_eq!((command.reliable_sequence, data), (*sequence, original));
                            client
                                .send_to(
                                    &encode(
                                        header(0, 3),
                                        vec![ack(0, *sequence, datagram.header.sent_time.unwrap())],
                                    ),
                                    host_addr,
                                )
                                .unwrap();
                            worker.join().unwrap();
                            release.send(()).unwrap();
                            return;
                        } else {
                            let message = opener.open(data).unwrap();
                            assert_eq!(message.kind, 0x0109);
                            assert_eq!(message.payload, code.to_be_bytes());
                            first = Some((command.reliable_sequence, data.clone()));
                        }
                    }
                }
            }
        }
        session(0x80004005);
        session(0x80030023);
    }

    #[test]
    fn terminal_wait_obeys_setup_deadline_and_cancellation() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let settings = super::super::settings::StreamSettings {
            audio: false,
            controller: false,
            sink: None,
            local_audio: true,
            #[cfg(target_os = "macos")]
            macos_output: None,
        };
        let mut control = Control::new(&[42; 16], 1).unwrap();
        let now = Instant::now();
        assert!(
            control
                .finish_terminal_until(
                    None,
                    ControlRoute {
                        socket: &socket,
                        ip: "127.0.0.1".parse().unwrap(),
                        started: now - SETUP
                    },
                    0x80004005,
                    &settings,
                    || false
                )
                .is_err()
        );
        assert!(
            control
                .finish_terminal_until(
                    None,
                    ControlRoute {
                        socket: &socket,
                        ip: "127.0.0.1".parse().unwrap(),
                        started: now
                    },
                    0x80004005,
                    &settings,
                    || true
                )
                .is_ok()
        );
        assert!(now.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn disabled_gamepads_cannot_overflow_the_keyboard_queue() {
        let settings = crate::moonlight::settings::StreamSettings {
            audio: false,
            controller: false,
            sink: None,
            local_audio: true,
            #[cfg(target_os = "macos")]
            macos_output: None,
        };
        let mut actions = Actions::default();
        actions.queue_input(
            InputEvent::GamepadArrival { pad: 0 },
            0,
            &settings,
            Activity::default(),
        );
        let key = InputEvent::Key {
            usage: 4,
            pressed: true,
        };
        actions.queue_input(key, 1, &settings, Activity::default());
        assert!(actions.controller_filtered);
        assert!(!actions.input_overflow);
        assert_eq!(actions.inputs[0].0, key);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn optional_hdr_wait_preserves_sdr_but_not_after_denial_or_cancellation() {
        let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
        let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(16).unwrap()));
        let host = NetworkHost::new(audit.clone(), Arc::new(StderrEmergencyLog));
        let cancelled = AtomicBool::new(false);
        let logger = Logger::stderr("first frame fixture");
        let ctx = Context {
            hooks: Default::default(),
            pairing: &pairing,
            host: &host,
            logger: &logger,
            cancelled: &cancelled,
            stopping: &cancelled,
        };
        let config = Config {
            hdr_requested: true,
            ..pyrowave_test_config()
        };
        let captured = || VirtualFrame {
            width: config.mode.width,
            height: config.mode.height,
            fourcc: 0,
            modifier: 0,
            sequence: 17,
            timestamp_ns: 1,
            color: FrameColor::Srgb,
            gamma_lut: None,
            planes: vec![],
        };
        let run = |error, cancel: bool, request: &mut ManagedTarget| {
            let mut frame = Some(captured());
            let mut error = Some(error);
            first_frame(
                &ctx,
                request,
                config,
                Instant::now() + Duration::from_secs(2),
                true,
                |_| {
                    if let Some(frame) = frame.take() {
                        return Ok(Some(frame));
                    }
                    cancelled.store(cancel, Ordering::Release);
                    Err(error.take().expect("no third acquisition"))
                },
            )
        };
        let mut request = host.manage_request(|_| panic!("optional HDR blocked PLAY"));
        for transient in [
            LayerError::Busy("capture"),
            LayerError::TimedOut("operation"),
        ] {
            let frame = run(transient, false, &mut request).unwrap();
            assert_eq!(frame.sequence, 17);
            assert_eq!(frame.color, FrameColor::Srgb);
        }
        let mut attempts = [Err(LayerError::Busy("capture")), Ok(Some(captured()))].into_iter();
        let recovered = first_frame(
            &ctx,
            &mut request,
            config,
            Instant::now() + Duration::from_secs(2),
            false,
            |_| attempts.next().expect("no third acquisition"),
        )
        .unwrap();
        assert_eq!(recovered.sequence, 17);
        assert!(audit.snapshot().unwrap().is_empty());
        assert!(run(LayerError::Busy("capture"), true, &mut request).is_err());
        cancelled.store(false, Ordering::Release);
        let mut denied = host.manage_request(|_| {});
        let denial =
            io::Error::from(streaming_host_display_engine::capture::CaptureDenial::GrantDenied);
        assert!(
            run(
                LayerError::Provider("capture", denial.into()),
                false,
                &mut denied
            )
            .is_err()
        );
        assert_eq!(
            audit.snapshot().unwrap().last().unwrap().decision,
            Decision::Reject
        );
        // A deadline without even one compatible frame must not manufacture a
        // fallback or authorize a terminal decision. The caller can retry PLAY.
        assert!(
            first_frame(&ctx, &mut request, config, Instant::now(), true, |_| {
                panic!("capture attempted after deadline")
            })
            .is_err()
        );
        assert_eq!(
            audit.snapshot().unwrap().last().unwrap().decision,
            Decision::NeedsEvidence
        );
    }

    #[test]
    fn late_udp_reset_keeps_the_established_peer_for_control_disconnect() {
        let source = Some(SocketAddr::from(([127, 0, 0, 1], 30000)));
        let reset = io::Error::from(io::ErrorKind::ConnectionReset);
        assert!(late_media_reset(source, &reset));
        assert!(!late_media_reset(None, &reset));
        assert!(!late_media_reset(
            source,
            &io::ErrorKind::PermissionDenied.into()
        ));
    }

    #[test]
    fn late_control_allows_a_bounded_video_probe_retransmission() {
        let at = SETUP - Duration::from_millis(100);
        let retry = SETUP + Duration::from_millis(500);
        let socket = Sockets::bind(IpAddr::from([127, 0, 0, 1]), [0; 3]).unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        let source = client.local_addr().unwrap();
        let send = |bytes: &[u8]| deliver_datagram(&client, &socket.video, bytes);
        let mut peer = None;
        send(&[2; 20]);
        receive_probe(&socket.video, source.ip(), &[1; 16], &mut peer).unwrap();
        assert!(peer.is_none());
        assert!(setup_deadline(retry, Some(at), false).is_none());
        let (condition, _) = setup_deadline(at + VIDEO_PROBE_RETRY, Some(at), false).unwrap();
        assert_eq!(condition.reason, ReasonCode::VideoProbeDeadlineExceeded);
        send(&[1; 20]);
        receive_probe(&socket.video, source.ip(), &[1; 16], &mut peer).unwrap();
        assert_eq!(peer, Some(source));
        assert!(setup_deadline(retry, Some(at), peer.is_some()).is_none());
        assert_eq!(
            setup_deadline(SETUP, None, true).unwrap().0.reason,
            ReasonCode::ControlDeadlineExceeded
        );
    }

    #[test]
    fn temporary_sources_stay_unresolved_and_setup_deadlines_terminate_once() {
        let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(16).unwrap()));
        let host = NetworkHost::new(audit.clone(), Arc::new(StderrEmergencyLog));
        let mut request = host.manage_request(|_| panic!("capture contention blocked PLAY"));
        for error in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::WouldBlock,
            io::ErrorKind::ConnectionReset,
        ] {
            let (cause, evidence) = route_failure(
                CAPTURE_ROUTE,
                &LayerError::Provider("capture", io::Error::from(error).into()),
            );
            let result = request.assess(
                Origin::component("test"),
                Condition::new(ReasonCode::CaptureNoViableBackend).with_error(cause),
                evidence,
            );
            assert_eq!(result.decision, Decision::NeedsEvidence);
        }
        assert!(setup_deadline(SETUP - Duration::from_millis(1), None, false).is_none());
        assert!(setup_deadline(SETUP, Some(Duration::ZERO), true).is_none());
        for (control, video, reason) in [
            (
                Some(Duration::ZERO),
                false,
                ReasonCode::VideoProbeDeadlineExceeded,
            ),
            (None, true, ReasonCode::ControlDeadlineExceeded),
        ] {
            let (send, recv) = mpsc::channel();
            let mut active = host.manage_session(move |action| send.send(action).unwrap());
            let (condition, evidence) = setup_deadline(SETUP, control, video).unwrap();
            let result = active.assess(
                Origin::component("test"),
                condition.clone(),
                evidence.clone(),
            );
            assert_eq!(result.decision, Decision::Terminate);
            let action = recv.try_recv().unwrap();
            assert_eq!(action.reason(), reason);
            assert_eq!(action.target(), active.id());
            assert_eq!(action.audit_id(), result.audit_id);
            assert_eq!(
                active
                    .assess(Origin::component("test"), condition, evidence)
                    .decision,
                Decision::AlreadyEnforced
            );
        }
    }

    #[test]
    fn required_input_reopens_after_failure_and_delivers_confirmed_unsent_events() {
        struct Device {
            fail: bool,
            logger: Logger,
            events: mpsc::Sender<Option<InputEvent>>,
        }
        impl InputProvider for Device {
            fn apply(
                &mut self,
                event: InputEvent,
                decision: &mut streaming_host_sdk::outcome::Decision,
            ) -> ProviderResult<()> {
                if self.fail {
                    *decision = streaming_host_sdk::outcome::Decision::explained(
                        &self.logger,
                        Warning::new(
                            "Input event failed",
                            "Fixture device closed",
                            "The event may require recovery",
                        )
                        .for_operation("moonlight.input", FailureAction::FailOperation),
                    );
                    return Err(io::Error::from(io::ErrorKind::BrokenPipe).into());
                }
                self.events.send(Some(event)).unwrap();
                decision.fulfill(());
                Ok(())
            }
            fn cleanup(&mut self) -> CleanupResult {
                let _ = self.events.send(None);
                Ok(())
            }
        }
        let (send, results) = mpsc::channel();
        let logger = Logger::stderr("input fixture");
        let open = |fail, logger: &Logger| {
            let events = send.clone();
            InputLayer::start_with_context(logger.clone(), move |ctx| {
                Ok(Device {
                    fail,
                    events,
                    logger: ctx.logger().clone(),
                })
            })
        };
        let mut input = InputDelivery::new(open(true, &logger).unwrap());
        let unknown = InputEvent::Key {
            usage: 4,
            pressed: true,
        };
        let unsent = InputEvent::Key {
            usage: 5,
            pressed: true,
        };
        input
            .queued
            .extend([unknown, unsent].map(|event| (event, Activity::default())));
        input.deliver(&logger);
        let deadline = Instant::now() + Duration::from_secs(1);
        while input.layer.is_some() && Instant::now() < deadline {
            input.deliver(&logger);
            thread::yield_now();
        }
        assert!(input.layer.is_none());
        assert_eq!(results.recv_timeout(Duration::from_secs(1)).unwrap(), None);
        let busy = input.reopen(&logger, |_| {
            Err(LayerError::Provider(
                "input",
                io::Error::from(io::ErrorKind::WouldBlock).into(),
            ))
        });
        assert!(matches!(route_failure(INPUT_ROUTE, &busy.unwrap_err()).1,
            HostEvidence::Fallbacks(FallbackAssessment::Complete(routes))
                if routes[0].status == FallbackStatus::Untested));
        let unavailable = LayerError::Provider(
            "input",
            io::Error::from(io::ErrorKind::PermissionDenied).into(),
        );
        let HostEvidence::Fallbacks(FallbackAssessment::Complete(routes)) =
            route_failure(INPUT_ROUTE, &unavailable).1
        else {
            panic!("Expected the desktop input assessment");
        };
        #[cfg(target_os = "linux")]
        assert!(matches!(routes[0].status, FallbackStatus::Failed(_)));
        // Losing access to the desktop can be temporary.
        #[cfg(any(windows, target_os = "macos"))]
        assert_eq!(routes[0].status, FallbackStatus::Untested);
        input.reopen(&logger, |logger| open(false, logger)).unwrap();
        input.deliver(&logger);
        assert_eq!(
            results.recv_timeout(Duration::from_secs(1)).unwrap(),
            Some(unsent)
        );
        assert!(input.queued.is_empty());
    }
}
