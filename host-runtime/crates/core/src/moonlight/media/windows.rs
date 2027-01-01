//! Windows desktop preparation. Every capture alternative stays bound to the
//! same selected output. PLAY requires a coded picture or a verified local texture.
mod recovery;
use super::super::windows_display::Policy;
use super::*;
use crate::capture::{
    CaptureOutput, CaptureRequest, CaptureRoute, DesktopCapture, FrameSizeMismatch,
};
pub(super) use recovery::{Recovery, Source, Update};
use std::sync::Mutex;
use streaming_host_display_engine::windows as display;
use streaming_host_display_engine::windows::virtual_display::{self, Ownership};
use streaming_host_sdk::encoder::{BitDepth, NativeFormat, PixelFormat};
use streaming_host_sdk::{
    lifecycle::ProviderContext,
    outcome::Decision,
    stream::{CaptureProvider, ProviderResult, VideoProvider},
};

#[cfg(test)]
mod capture_plugins;

// Copies made while negotiating or pausing one role share its handle.
// Another role gets a separate handle to the same driver lease. A retry
// must never retire that lease out from under another role.
#[derive(Clone)]
struct VirtualLease {
    id: Option<std::num::NonZeroU64>,
    worker: Arc<Mutex<virtual_display::Session>>,
}

#[derive(Clone)]
pub(in crate::moonlight) struct DisplayHold {
    pub(in crate::moonlight) mode: super::super::negotiation::Mode,
    pub(in crate::moonlight) share_owner: Option<String>,
    output: Option<CaptureOutput>,
    _mode: Option<Arc<Mutex<display::Session>>>,
    virtual_session: Option<Arc<VirtualLease>>,
    policy: Policy,
    prefer_ddx: bool,
}

#[cfg(test)]
impl DisplayHold {
    pub(in crate::moonlight) fn fixture(mode: super::super::negotiation::Mode, _: Logger) -> Self {
        Self {
            mode,
            share_owner: None,
            output: None,
            _mode: None,
            virtual_session: None,
            policy: Policy::read(&crate::config::Settings::default(), None, None),
            prefer_ddx: false,
        }
    }
}

impl DisplayHold {
    pub(in crate::moonlight) fn for_other_role(&self) -> Self {
        Self {
            virtual_session: self.virtual_session.as_deref().cloned().map(Arc::new),
            ..self.clone()
        }
    }

    fn shared_lease(&self) -> bool {
        self.virtual_session
            .as_ref()
            .is_some_and(|lease| Arc::strong_count(&lease.worker) > 1)
    }

    pub(super) fn matches_monitor(&self, session: &crate::client::stream::Session) -> bool {
        session.monitor().is_some_and(|monitor| {
            self.virtual_session
                .as_ref()
                .is_some_and(|lease| lease.id == Some(monitor.display_id))
        })
    }

    pub(in crate::moonlight) fn owned_virtual(&self) -> bool {
        self.virtual_session.as_ref().is_some_and(|s| {
            s.worker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .ownership()
                == Ownership::Created
        })
    }

    pub(in crate::moonlight) fn is_virtual_selection(&self) -> bool {
        self.policy.remote_output.is_some()
            || self.virtual_session.is_some()
            || self.output.is_none() && self.policy.virtual_required
    }

    pub(super) fn for_pause(&self, retains_application: bool, logger: &Logger) -> Self {
        let mut paused = self.clone();
        if !self.policy.keep_while_paused
            && self.virtual_session.as_ref().is_some_and(|session| {
                session
                    .worker
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .ownership()
                    != Ownership::Borrowed
            })
        {
            if retains_application {
                let _ = logger.log_warning(
                    "The paused application still needs its Windows virtual display",
                    "Releasing the output would move its existing windows out of the captured desktop",
                    "The host retains this display until the application ends or the client cancels",
                );
            } else {
                paused.share_owner = None;
                paused.output = None;
                paused.virtual_session = None;
            }
        }
        paused
    }

    fn virtual_live(&self) -> bool {
        self.virtual_session.as_ref().is_none_or(|session| {
            session
                .worker
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_live()
        })
    }

    fn prepare_virtual(
        ctx: &Context<'_>,
        mode: super::super::negotiation::Mode,
        policy: &Policy,
        prefer_ddx: bool,
        hdr: bool,
        deadline: Instant,
    ) -> Result<Option<Self>, Error> {
        let Some(selection) = policy.virtual_route.clone() else {
            return Ok(None);
        };
        if policy.unsupported_driver {
            ctx.warn(
                "The requested Windows virtual display driver is unavailable",
                "This provider supports the installed Sunshine virtual display driver",
            );
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "The configured virtual display driver has no provider",
            )
            .into());
        }
        let identity = ctx
            .hooks
            .client
            .as_ref()
            .and_then(|session| session.monitor());
        let id = identity.as_ref().map(|m| m.display_id);
        // Remote Monitor requires its own per-device display. The existing
        // RDS sign-in screen cannot satisfy that separate authority.
        if ctx
            .hooks
            .client
            .as_ref()
            .is_some_and(|s| s.remote_monitor().is_some())
            && virtual_display::in_remote_session()?
        {
            ctx.warn(
                "The RDS monitor is already the session desktop",
                "A private additional monitor cannot borrow the sign-in monitor",
            );
            return Err(virtual_display::Failure::Source.into());
        }
        let prepared = virtual_display::prepare_with_layout(
            virtual_display::Request {
                mode: ctx.hooks.virtual_mode(mode),
                selection,
                hdr: hdr && policy.allow_hdr_switch,
            },
            identity,
            policy.remote_layout,
            ctx.logger.clone(),
            || ctx.stopped() || Instant::now() >= deadline,
        );
        if let Err(cause) = prepared.decision.check_result(prepared.result.is_ok()) {
            streaming_host_sdk::outcome::report_violation(
                ctx.logger,
                "display_engine.windows.virtual_display.prepare",
                cause,
                "The host verifies the selected monitor before opening capture",
            );
        }
        let session = prepared.result?;
        let output = CaptureOutput::select(Some(session.device_name()), ctx.logger)?;
        if !session.is_live()
            || !output
                .monitor_interface()
                .is_some_and(|path| path.eq_ignore_ascii_case(session.monitor_interface()))
        {
            ctx.warn(
                "Could not pin the prepared Sunshine virtual monitor",
                "Its capture identity or driver lease changed after preparation",
            );
            return Err(
                io::Error::other("The selected virtual display could not be verified").into(),
            );
        }
        if policy.layout_change_requested && session.ownership() != Ownership::Remote {
            ctx.warn(
                "The requested virtual display layout would change other monitors",
                "The host activates the verified virtual output in an extended layout",
            );
        }
        let mut policy = policy.clone();
        policy.virtual_required = true;
        let share_owner = ctx
            .hooks
            .client
            .as_ref()
            .filter(|s| session.ownership() == Ownership::Created && s.device_monitor(&policy))
            .map(|s| s.client.id.clone());
        Ok(Some(Self {
            mode,
            share_owner,
            output: Some(output),
            _mode: None,
            virtual_session: Some(Arc::new(VirtualLease {
                id,
                worker: Arc::new(Mutex::new(session)),
            })),
            policy,
            prefer_ddx,
        }))
    }
}

impl Prepared {
    pub(in crate::moonlight) fn local_source(&self) -> Option<Arc<super::super::local::Source>> {
        let desktop = self.desktop.as_ref()?;
        let mode = desktop.display.mode;
        super::super::local::Source::new(mode.width, mode.height, desktop.local_adapter.clone()?)
            .ok()
    }

    pub(in crate::moonlight) fn virtual_display_active(&self) -> bool {
        self.desktop
            .as_ref()
            .is_some_and(|d| d.display.virtual_session.is_some() && d.display.virtual_live())
    }

    pub(in crate::moonlight) fn placement(
        &self,
    ) -> io::Result<Option<super::super::library::WindowsPlacement>> {
        let Some(desktop) = &self.desktop else {
            return Ok(None);
        };
        if desktop.display.virtual_session.is_none() && desktop.display.policy.output.is_none() {
            return Ok(None);
        }
        let output = desktop
            .display
            .output
            .as_ref()
            .ok_or_else(|| io::Error::other("The selected monitor is unavailable"))?;
        let interface = output.monitor_interface().ok_or_else(|| {
            io::Error::other("The selected monitor has no verified device interface")
        })?;
        Ok(Some(super::super::library::WindowsPlacement::new(
            output.name.clone(),
            interface.to_owned(),
        )))
    }
}

pub(in crate::moonlight) struct SessionFrame {
    pub(in crate::moonlight) frame: EncoderFrame,
    replay: bool,
    pub(super) sequence: u64,
    pub(super) timestamp_ns: u64,
    adapter: Option<Arc<str>>,
}

pub(super) fn into_encoder_frame(frame: SessionFrame) -> EncoderFrame {
    frame.frame
}

pub(super) fn from_encoder_frame(frame: EncoderFrame) -> Option<SessionFrame> {
    Some(wrap_frame(frame, None))
}

pub(in crate::moonlight) fn wrap_frame(
    frame: EncoderFrame,
    adapter: Option<Arc<str>>,
) -> SessionFrame {
    SessionFrame {
        replay: false,
        sequence: frame.sequence(),
        timestamp_ns: frame.timestamp_ns(),
        frame,
        adapter,
    }
}

fn is_scrgb_frame(frame: &SessionFrame) -> bool {
    frame.frame.kind() == FrameKind::Native(NativeFormat::D3d11Texture(PixelFormat::Rgba16Float))
}

pub(super) fn matching_frame(frame: &SessionFrame, config: Config) -> bool {
    let (width, height) = frame.frame.dimensions();
    let geometry_matches = match frame.frame.kind() {
        FrameKind::Native(_) => width != 0 && height != 0,
        _ => (width, height) == (config.mode.width, config.mode.height),
    };
    geometry_matches
        && frame.frame.color().is_some_and(|color| {
            matches!(color.space, ColorSpace::Srgb | ColorSpace::Bt709)
                && compatible_transfer(
                    config.hdr_requested,
                    is_scrgb_frame(frame),
                    color.hdr.is_some(),
                )
        })
}

// FP16 identifies the source transfer. An SDR stream can use a linear
// texture when the display provider selected an SDR route without HDR metadata.
fn compatible_transfer(requested_hdr: bool, scrgb: bool, has_hdr_metadata: bool) -> bool {
    if requested_hdr {
        scrgb
    } else {
        !has_hdr_metadata
    }
}

#[test]
fn sdr_accepts_linear_desktop_duplication_without_advertising_hdr() {
    assert!(compatible_transfer(false, true, false));
    assert!(compatible_transfer(false, false, false));
    assert!(!compatible_transfer(false, true, true));
    assert!(!compatible_transfer(true, false, false));
    assert!(compatible_transfer(true, true, false));
    assert!(compatible_transfer(true, true, true));
}

pub(super) fn frame_hdr_state(frame: &SessionFrame, requested: bool) -> Option<HdrState> {
    if requested && is_scrgb_frame(frame) {
        Some(
            frame
                .frame
                .color()
                .and_then(|color| color.hdr)
                .map_or_else(HdrState::enabled_unknown, HdrState::enabled),
        )
    } else {
        Some(HdrState::disabled())
    }
}

struct KeepFrame;
impl VideoProvider<SessionFrame> for KeepFrame {
    type Output = SessionFrame;

    fn encode(
        &mut self,
        frame: SessionFrame,
        decision: &mut Decision,
    ) -> ProviderResult<Option<SessionFrame>> {
        *decision = Decision::fulfilled();
        Ok(Some(frame))
    }
}

pub(super) type CaptureRetention = Arc<VideoLayer<SessionFrame, SessionFrame>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct WindowsRoute(CaptureRoute);

impl WindowsRoute {
    fn cpu(self) -> bool {
        matches!(
            self.0,
            CaptureRoute::WindowsGraphicsCaptureCpu
                | CaptureRoute::DesktopDuplicationCpu
                | CaptureRoute::Gdi
        )
    }

    fn open(
        self,
        logger: &Logger,
        display: &DisplayHold,
        retained: &VideoLayer<SessionFrame, SessionFrame>,
        hooks: &crate::moonlight::extensions::Bindings,
        desktop: &DesktopCapture,
    ) -> Result<CaptureLayer<SessionFrame>, LayerError> {
        let replay = Arc::new(AtomicBool::new(false));
        let capture_replay = replay.clone();
        self.open_with(
            logger,
            display,
            retained,
            hooks,
            desktop,
            replay,
            move |request, context| {
                let (mut source, adapter) = request.open_builtin(context)?;
                source.track_replays(capture_replay);
                Ok((source, adapter))
            },
        )
    }

    fn open_with<P: CaptureProvider<Frame = EncoderFrame> + 'static>(
        self,
        logger: &Logger,
        display: &DisplayHold,
        retained: &VideoLayer<SessionFrame, SessionFrame>,
        hooks: &crate::moonlight::extensions::Bindings,
        desktop: &DesktopCapture,
        replay: Arc<AtomicBool>,
        owner: impl FnOnce(&CaptureRequest, &ProviderContext) -> ProviderResult<(P, Option<String>)>
        + Send
        + 'static,
    ) -> Result<CaptureLayer<SessionFrame>, LayerError> {
        if !display.virtual_live() {
            let _ = logger.log_warning(
                "Windows virtual display capture is unavailable",
                "The display worker no longer confirms its lease",
                "The host keeps capture on the selected output and does not switch to a physical desktop",
            );
            return Err(LayerError::Unavailable("capture"));
        }
        let request = CaptureRequest {
            output: display
                .output
                .clone()
                .ok_or(LayerError::Unavailable("capture"))?,
            route: self.0,
            width: display.mode.width,
            height: display.mode.height,
            fps: display.mode.fps,
        };
        // Publish the selected provider's GPU before the first texture
        // reaches the encoder. The original hooks also see replacement frames.
        let adapter = Arc::new(std::sync::OnceLock::new());
        let capture_adapter = Arc::clone(&adapter);
        let hooks = hooks.clone();
        desktop.start_mapped(
            logger.clone(),
            request,
            retained,
            move |context, _, identity, active| {
                let _ = capture_adapter.set(identity.map(Arc::from));
                active.append(hooks.capture(context));
            },
            owner,
            move |frame| {
                let mut mapped = wrap_frame(frame, adapter.get().cloned().flatten());
                mapped.replay = replay.swap(false, Ordering::Relaxed);
                mapped
            },
        )
    }
}

fn capture_routes(prefer_ddx: bool, hdr: bool) -> impl Iterator<Item = WindowsRoute> {
    CaptureRoute::candidates(prefer_ddx, hdr)
        .into_iter()
        .map(WindowsRoute)
}

pub(in crate::moonlight) fn prepare(
    ctx: &Context<'_>,
    remote_input_key: (&[u8; 16], u32),
    mut config: Config,
    attempt: &streaming_host_services::ExchangeAttempt,
    (settings, player_one): (&super::super::settings::StreamSettings, Option<PlayerOne>),
    resume_display: Option<&DisplayHold>,
    launch_policy: &Policy,
    deadline: Instant,
) -> Result<Prepared, Error> {
    if ctx.hooks.client.as_ref().is_some_and(|s| s.input_only) {
        return remote_input::prepare(ctx, remote_input_key.0, config, attempt, settings, deadline);
    }
    let (key, key_id) = remote_input_key;
    let mut request = attempt.target();
    let snapshot = ctx.pairing.config.snapshot().map_err(|error| {
        ctx.warn(
            "The committed desktop capture settings could not be read",
            "The host retries preparation before opening a Windows output",
        );
        error
    })?;
    let option = |name| {
        snapshot
            .value
            .option(name)
            .and_then(serde_json::Value::as_str)
    };
    if std::env::var_os("VIBESHINE_CAPTURE_HOOKS").is_some() {
        ctx.warn(
            "The signed capture-observer launcher is unavailable on Windows",
            "The host continues with built-in desktop capture without observer notifications",
        );
    }
    let preference = option("capture");
    if matches!(preference, Some("wgcc")) {
        ctx.warn(
            "Constant-cadence Windows Graphics Capture is unavailable",
            "The host follows the selected monitor's frame arrivals",
        );
    } else if matches!(preference, Some(preference) if !matches!(preference, "" | "ddx" | "wgc")) {
        ctx.warn(
            "The requested Windows capture preference has no provider in this build",
            "The host tries Graphics Capture and Desktop Duplication on the selected monitor",
        );
    }
    let greeter = ctx.pairing.greeter_client.is_some();
    if greeter && !crate::capture::desktop::login_active() {
        return Err("The Windows sign-in desktop has retired".into());
    }
    let requested_hdr = !greeter && config.hdr_requested && config.video.bit_depth == BitDepth::Ten;
    let private = ctx
        .hooks
        .client
        .as_ref()
        .is_some_and(|s| s.remote_monitor().is_some());
    let policy = if private {
        launch_policy
    } else {
        resume_display.map_or(launch_policy, |display| &display.policy)
    };
    if let Some(output) = &policy.remote_output {
        let pinned = resume_display
            .and_then(|display| display.output.as_ref())
            .unwrap_or(output);
        crate::capture::verify_remote_output(pinned, ctx.logger)?;
    }
    let prefer_ddx = resume_display.map_or(preference == Some("ddx"), |display| display.prefer_ddx);
    let retained = resume_display.filter(|display| {
        if display.output.is_none() || !display.virtual_live() {
            return false;
        }
        // An unshared RDS monitor can be resized in place on resume. The
        // old service connection restores first. Viewers never change it.
        if !display.shared_lease()
            && let Some(lease) = &display.virtual_session
        {
            let worker = lease.worker.lock().unwrap_or_else(|e| e.into_inner());
            if worker.ownership() == Ownership::Remote
                && (worker.mode() != ctx.hooks.virtual_mode(config.mode)
                    || worker.hdr_enabled() != (requested_hdr && policy.allow_hdr_switch))
            {
                return false;
            }
        }
        true
    });
    if let Some(display) = resume_display {
        ctx.check_monitor(display, &mut request)?;
    }
    if retained.is_none()
        && (resume_display.is_some_and(DisplayHold::shared_lease)
            || ctx
                .hooks
                .client
                .as_ref()
                .is_some_and(|session| session.source.is_some()))
    {
        ctx.warn(
            "The shared display is no longer verified",
            "The host retries this connection on the same output without releasing another session's display",
        );
        return Err(io::Error::from(io::ErrorKind::NotConnected).into());
    }
    if retained.is_none()
        && let Some(session) = resume_display.and_then(|display| display.virtual_session.as_ref())
    {
        session
            .worker
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retire();
    }
    let virtual_display = if retained.is_none() {
        match DisplayHold::prepare_virtual(
            ctx,
            config.mode,
            policy,
            prefer_ddx,
            requested_hdr,
            deadline,
        ) {
            Ok(display) => display,
            Err(error)
                if policy.virtual_required
                    || ctx.stopped()
                    || (virtual_display::in_remote_session() != Ok(false)
                        && error.downcast_ref::<virtual_display::Failure>()
                            != Some(&virtual_display::Failure::RemoteUnavailable)) =>
            {
                let cause = "The configured virtual output could not be verified and the launch requires that output";
                ctx.warn(
                    cause,
                    "The launch keeps its virtual selection; no physical desktop is used as a substitute",
                );
                if !ctx.stopped() {
                    let definitive = error
                        .downcast_ref::<virtual_display::Failure>()
                        .is_some_and(|error| {
                            matches!(error, virtual_display::Failure::Unavailable)
                        })
                        || policy.unsupported_driver;
                    let status = if definitive {
                        FallbackStatus::Failed(
                            "The selected virtual driver or interface cannot supply this output"
                                .into(),
                        )
                    } else {
                        FallbackStatus::Untested
                    };
                    ctx.assess_source(
                        &mut request,
                        ReasonCode::CaptureNoViableBackend,
                        "Windows virtual display",
                        one_route("Windows virtual display", status),
                        cause,
                    );
                }
                return Err(error);
            }
            Err(_) => {
                ctx.warn(
                    "The automatic virtual display could not be prepared",
                    if virtual_display::in_remote_session()==Ok(true) {
                        "The host tries capture on the current RDP desktop without modifying it"
                    } else { "The host tries the configured physical desktop for this automatic selection" },
                );
                None
            }
        }
    } else {
        None
    };
    let mut display = if let Some(mut display) = retained.cloned().or(virtual_display) {
        // The output and its lease are shared. GDI scaling targets this
        // connection's negotiated dimensions, independent of the owner.
        display.mode = config.mode;
        display
    } else {
        let output = match &policy.remote_output {
            Some(output) => output.clone(),
            None => CaptureOutput::select(policy.output.as_deref(), ctx.logger)?,
        };
        let requested_mode = ctx.hooks.base_display_mode(config.mode);
        let physical_policy = option("dd_configuration_option");
        let requested_manage = !greeter
            && matches!(
                physical_policy,
                Some("ensure_active" | "ensure_primary" | "ensure_only_display")
            );
        if matches!(
            physical_policy,
            Some("ensure_primary" | "ensure_only_display")
        ) {
            ctx.warn(
                "The Windows physical-output provider does not change primary or exclusive topology",
                "The host keeps the current topology and prepares only the selected monitor",
            );
        }
        let automatic_mode = option("dd_resolution_option") == Some("auto")
            && option("dd_refresh_rate_option") == Some("auto");
        let interface = output.monitor_interface().filter(|_| {
            requested_manage && automatic_mode && virtual_display::in_remote_session() == Ok(false)
        });
        let mode = if let Some(interface) = interface {
            let prepared = display::prepare(
                display::Request {
                    device_name: output.name.clone(),
                    mode: requested_mode,
                    expected_monitor_interface: Some(interface.to_owned()),
                    allow_temporary_mode: true,
                },
                ctx.logger.clone(),
                || ctx.stopped() || Instant::now() >= deadline,
            );
            if let Err(cause) = prepared.decision.check_result(prepared.result.is_ok()) {
                streaming_host_sdk::outcome::report_violation(
                    ctx.logger,
                    "display_engine.windows.prepare",
                    cause,
                    "The host preserves the observed display preparation result",
                );
            }
            match prepared.result {
                Ok(session) => Some(Arc::new(Mutex::new(session))),
                Err(error) if ctx.stopped() || Instant::now() >= deadline => {
                    return Err(error.into());
                }
                Err(_) => {
                    ctx.warn(
                        "The selected Windows output did not confirm the requested temporary mode",
                        "The host continues on its current desktop and can scale the captured picture",
                    );
                    None
                }
            }
        } else {
            if requested_manage {
                ctx.warn(
                    if virtual_display::in_remote_session()!=Ok(false) { "Windows owns mode changes for the selected RDP desktop" }
                    else if automatic_mode { "The selected Windows display has no unambiguous monitor interface" }
                    else { "The Windows physical-output provider supports automatic resolution and refresh together" },
                    "The host leaves display settings intact and can scale the captured picture",
                );
            }
            None
        };
        DisplayHold {
            mode: config.mode,
            share_owner: None,
            output: Some(output),
            _mode: mode,
            virtual_session: None,
            policy: policy.clone(),
            prefer_ddx,
        }
    };
    ctx.check_monitor(&display, &mut request)?;
    let hdr_available = requested_hdr
        && display
            .output
            .as_ref()
            .is_some_and(|output| output.hdr_state().is_ok_and(|state| state.is_some()))
        && display.virtual_session.as_ref().is_none_or(|lease| {
            let worker = lease.worker.lock().unwrap_or_else(|e| e.into_inner());
            worker.ownership() != Ownership::Remote
                || !policy.allow_hdr_switch
                || worker.hdr_enabled()
        });
    if config.hdr_requested && !hdr_available {
        ctx.warn(
            "The selected Windows output has no verified HDR presentation for this codec",
            "The host prepares SDR video on the same monitor with the negotiated codec and bit depth",
        );
    }
    let pyrowave_policy = prepare_pyrowave(ctx, &mut config, &snapshot.value);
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
    let mut control = Control::new(key, config.connect_data)?;
    control.capture_timing = config.capture_timing;
    control.delivery_reports = config.delivery_reports;
    request.advance_exchange_preparation(
        "The required Windows input provider did not finish preparing",
    );
    if let Some(client) = &ctx.hooks.client {
        *client
            .pointers
            .output
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = display.output.clone();
    }
    let player_one = player_one
        .filter(|_| {
            !ctx.stopped()
                && ctx
                    .hooks
                    .client
                    .as_ref()
                    .is_none_or(|s| s.can_view() && s.controller_allowed())
        })
        .and_then(|pad| attach_player_one(pad, ctx.logger));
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
    request.advance_exchange_preparation(
        "The selected desktop did not produce a compatible coded picture",
    );
    let retained = Arc::new(VideoLayer::start(|| Ok(KeepFrame))?);
    let mut registry = EncoderRegistry::default();
    register_builtin(&mut registry);
    ctx.hooks.attach_encoder_policy(&mut registry);
    let desktop_state = crate::capture::desktop::observe();
    let secure = greeter || desktop_state.secure == Some(true);
    let temporary = secure || desktop_state.saver == Some(true);
    if temporary && !display.prefer_ddx {
        ctx.warn(
            "A secure desktop or screen saver is active",
            "The host tries Desktop Duplication on the pinned monitor until the desktop returns",
        );
    }
    // Preserve native HDR first. Qualify enhancement on native SDR textures
    // before the ordinary SDR fallbacks. A failed effect cannot cost a session.
    let source_live = ctx
        .hooks
        .begin_desktop_media(!temporary && desktop_state.secure == Some(false));
    let mut cpu_registry = (!requested_hdr && config.pyrowave.is_none() && !temporary)
        .then(|| {
            ctx.pairing.encoder().cpu_capture_registry(
                &snapshot.value,
                ctx.hooks.prefer_encoder(),
                source_live.clone(),
            )
        })
        .flatten();
    let mut capture: Vec<_> = capture_routes(display.prefer_ddx || temporary, hdr_available)
        .filter(|route| !secure || route.duplication())
        .collect();
    if let Some(cpu) = &mut cpu_registry {
        ctx.hooks.attach_encoder_policy(cpu);
        capture.sort_by_key(|route| !route.0.cpu());
    }
    let enhancement = config.rtx_hdr.filter(|_| requested_hdr);
    let routes: Vec<_> = capture
        .iter()
        .copied()
        .filter(|r| r.0.hdr())
        .map(|r| (r, None))
        .chain(
            capture
                .iter()
                .copied()
                .filter(|r| !r.0.hdr() && !r.0.cpu())
                .filter_map(|r| enhancement.map(|hdr| (r, Some(hdr)))),
        )
        .chain(
            capture
                .iter()
                .copied()
                .filter(|r| !r.0.hdr())
                .map(|r| (r, None)),
        )
        .collect();
    let mut inventory: Vec<_> = routes
        .iter()
        .map(|(route, hdr)| FallbackCandidate {
            name: if hdr.is_some() {
                format!("{} SDR to PQ", route.0.name())
            } else {
                route.0.name().into()
            },
            status: FallbackStatus::Untested,
        })
        .collect();
    let mut earlier_encode_inconclusive = false;
    let mut last_error: Error = io::Error::from(io::ErrorKind::Interrupted).into();
    let mut grant = ctx
        .pairing
        .extensions
        .local_video
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .and_then(|video| video.grant);
    let count = routes.len();

    for (index, (route, synthesis)) in routes.into_iter().enumerate() {
        if ctx.stopped() || Instant::now() >= deadline {
            break;
        }
        let more_routes = index + 1 < count;
        // The same negotiated codec and bit depth can carry SDR if no HDR capture
        // and encode route can verify the requested output. Never relabel pixels.
        let mut candidate = config;
        candidate.hdr_requested = route.0.hdr();
        candidate.rtx_hdr = synthesis;
        if !route.0.hdr() && candidate.video.color.space == ColorSpace::Bt2020Pq {
            candidate.video.color.space = ColorSpace::Bt709;
        }
        // Use fixed stage descriptions here. Provider errors can contain
        // device paths or other details unsuitable for the session log.
        // Two desktops can initialize FP16 swap chains on the same GPU
        // concurrently. Both HDR providers need a cold-start opportunity
        // before falling back to SDR. Keep the overall PLAY deadline.
        let budget = Duration::from_millis(match (route.0.hdr(), index) {
            (true, 0) => 2500,
            (true, _) => 1000,
            (false, 0) => 1500,
            _ => 250,
        });
        let timeout = budget.min(deadline.saturating_duration_since(Instant::now()));
        let mut cause = "capture initialization failed";
        let result = (|| {
            let capture = route
                .open(
                    ctx.logger,
                    &display,
                    &retained,
                    &ctx.hooks,
                    &ctx.pairing.desktop_capture().with_startup_timeout(timeout),
                )
                .inspect_err(|error| {
                    if matches!(error, LayerError::TimedOut(_)) {
                        cause = "capture initialization timed out";
                    }
                    if let LayerError::Provider(_, cause) = error
                        && cause.is::<FrameSizeMismatch>()
                    {
                        inventory[index].status = FallbackStatus::Incompatible(
                            "This route cannot match the negotiated frame dimensions".into(),
                        );
                    }
                })?;
            cause = "capture did not return a matching first frame";
            let first = wait_for_first_frame(ctx, &capture, candidate, deadline)?;
            let hdr_state = picture_hdr_state(&first, candidate);
            let local_adapter = (!config.hdr_requested
                && config.pyrowave.is_none()
                && first.frame.kind()
                    == FrameKind::Native(NativeFormat::D3d11Texture(PixelFormat::Bgra8))
                && first.frame.dimensions() == (config.mode.width, config.mode.height))
                .then(|| first.adapter.clone())
                .flatten();
            if let Some(grant) = grant.take() {
                if let Some(adapter) = &local_adapter
                    && let Ok(sink) = super::super::local::Sink::open(
                        &grant,
                        &first.frame,
                        adapter,
                        ctx.logger.clone(),
                        deadline,
                    )
                {
                    return Ok((
                        capture,
                        Output::Local(sink, Mutex::new(attempt.target())),
                        VecDeque::new(),
                        Vec::new(),
                        trace::Frames::new(config.encoding_fps()),
                        hdr_state,
                        None,
                    ));
                }
                ctx.warn(
                    "The local D3D11 texture or processor could not be qualified for this capture",
                    "The isolated desktop keeps ordinary encoded video",
                );
            }

            let mut encode_config = encoder_configuration(
                candidate,
                config.mode.width,
                config.mode.height,
                first.frame.kind(),
                pyrowave_policy,
            );
            encode_config.adapter = first.adapter.as_deref().map(str::to_owned);
            // Discovery can lack an adapter when DXGI was temporarily
            // unavailable. Pin the verified capture GPU for later reopens.
            if let Some(output) = display.output.as_mut()
                && output.adapter.is_none()
            {
                output.adapter.clone_from(&encode_config.adapter);
            }
            if let Some(settings) = synthesis {
                settings.write_tuning(&mut encode_config.tuning)?;
                encode_config.color.space = ColorSpace::Bt2020Pq;
                encode_config.color.hdr = Some(settings.mastering_metadata());
            } else if route.0.hdr() {
                encode_config.color.space = ColorSpace::Bt2020Pq;
                encode_config.color.hdr = hdr_state.and_then(|state| state.metadata);
                if encode_config.color.hdr.is_none() {
                    ctx.warn(
                        "The Windows HDR capture supplied no valid mastering metadata",
                        "The stream keeps PQ and reports unspecified mastering values",
                    );
                }
            }
            // The real request can be denied only after its alternate capture
            // inputs are accounted for. Keep inconclusive attempts recoverable.
            // The worker can never see native textures, adapter handles or HDR states.
            let registry = cpu_registry
                .as_ref()
                .filter(|_| route.0.cpu() && matches!(encode_config.input, FrameKind::Cpu(_)))
                .unwrap_or(&registry);
            let pending = other_capture_input_pending(&inventory, index)
                .then(|| registry.with_pending_input_alternative());
            earlier_encode_inconclusive = true;
            let hooks = ctx.hooks.clone();
            hooks.configure_encoder(&mut encode_config);
            let input_kind = encode_config.input;
            let color = hooks.prepare_color(&mut encode_config, ctx.logger);
            cause = "encoder initialization failed for the captured format";
            let encoder = EncoderModule::start_configured(
                &snapshot.value,
                pending.as_ref().unwrap_or(registry),
                encode_config,
                &mut request,
                ctx.hooks.prefer_encoder(),
                move |context| hooks.desktop_encoder(context, color, input_kind),
            )?;
            cause = "the encoder could not bind to the pending PLAY request";
            encoder.bind_admission(attempt.target())?;
            let mut hdr_states = VecDeque::new();
            let mut video_traces = trace::Frames::new(config.encoding_fps());
            cause = "the encoder did not return a compatible first picture";
            let initial_units = qualify_capture_encoder(
                ctx,
                &capture,
                &encoder,
                first,
                candidate,
                deadline,
                (&mut hdr_states, &mut video_traces),
            )?;
            Ok::<_, Error>((
                capture,
                Output::Coded(encoder),
                hdr_states,
                initial_units,
                video_traces,
                hdr_state,
                local_adapter,
            ))
        })();
        match result {
            Ok((
                capture,
                encoder,
                hdr_states,
                initial_units,
                video_traces,
                hdr_state,
                local_adapter,
            )) => {
                if config.hdr_requested || config.pyrowave.is_some() {
                    control.set_hdr(hdr_state);
                }
                if (hdr_available || enhancement.is_some())
                    && !candidate.hdr_requested
                    && synthesis.is_none()
                {
                    ctx.warn(
                        "A compatible Windows HDR capture and encode route could not be established",
                        "The host sends SDR on the selected monitor using the negotiated ten-bit codec",
                    );
                }
                if index != 0 {
                    inventory[index].status = FallbackStatus::Available;
                    let cause = "An earlier route did not deliver a compatible coded picture";
                    let receipt = request.assess(
                        Origin::component(CAPTURE_ROUTE),
                        Condition::new(ReasonCode::CaptureNoViableBackend).with_error(cause),
                        HostEvidence::Fallbacks(FallbackAssessment::Complete(inventory)),
                    );
                    let mut warning = Warning::new(
                        "Windows desktop capture selected a fallback",
                        cause,
                        &format!(
                            "{} delivers the requested picture from the pinned monitor",
                            route.0.name()
                        ),
                    )
                    .for_operation("capture.route", FailureAction::UseFallback);
                    warning.audit_id = Some(receipt.audit_id.get());
                    let _ = ctx.logger.record_warning(warning);
                }
                let _ = ctx.logger.info(format!(
                    "Windows capture route {} qualified {:?} at {}x{} ({})",
                    route.0.name(),
                    candidate.video.codec,
                    config.mode.width,
                    config.mode.height,
                    if synthesis.is_some() {
                        "SDR to HDR PQ"
                    } else if candidate.hdr_requested {
                        "HDR PQ"
                    } else {
                        "SDR"
                    },
                ));
                attempt.retire();
                return Ok(Prepared {
                    synthetic: None,
                    capture: Some(capture),
                    desktop: Some(Desktop {
                        local_adapter,
                        retained,
                        recovery: Recovery::new(
                            route,
                            display.prefer_ddx,
                            desktop_state,
                            Instant::now(),
                        )
                        .with_source_lease(source_live),
                        display,
                    }),
                    input,
                    player_one,
                    initial_units,
                    video_traces,
                    hdr_states,
                    encoder,
                    packetizer,
                    effective_hdr: candidate.hdr_requested,
                    synthesis,
                    video_wire_bitrate: config.pyrowave.map(|wire| wire.wire_bitrate_bps),
                    control,
                    audio_key: config
                        .audio_encrypted
                        .then(|| (zeroize::Zeroizing::new(*key), key_id)),
                    settings: settings.clone(),
                });
            }
            Err(error) => {
                ctx.warn(
                    &format!("{}: {cause}", route.0.name()),
                    if more_routes {
                        "The host checks the next route for the same output"
                    } else {
                        "The host returns the result to admission policy"
                    },
                );
                last_error = error;
            }
        }
    }
    if !ctx.stopped() && request.exchange_is_pending() && !earlier_encode_inconclusive {
        ctx.assess_source(
            &mut request,
            ReasonCode::CaptureNoViableBackend,
            CAPTURE_ROUTE,
            HostEvidence::Fallbacks(FallbackAssessment::Complete(inventory)),
            "No Windows capture route delivered a frame matching the selected output and requested format",
        );
    }
    Err(last_error)
}

fn wait_for_first_frame(
    ctx: &Context<'_>,
    capture: &CaptureLayer<SessionFrame>,
    config: Config,
    deadline: Instant,
) -> Result<SessionFrame, Error> {
    let deadline = deadline.min(Instant::now() + Duration::from_millis(950));
    while !ctx.stopped() && Instant::now() < deadline {
        if let Some(frame) = capture
            .request_frame()?
            .wait_timeout(deadline.saturating_duration_since(Instant::now()))?
            && matching_frame(&frame, config)
        {
            return Ok(frame);
        }
        thread::sleep(Duration::from_millis(5));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "No fresh SDR frame matched the negotiated dimensions",
    )
    .into())
}
