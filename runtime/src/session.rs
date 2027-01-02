pub(crate) mod extended;
mod gamestream;
#[cfg(any(target_os = "linux", windows))]
pub(crate) mod limits;
#[cfg(any(target_os = "linux", windows))]
mod peers;
pub(crate) mod provider;
#[cfg(test)]
use crate::control::Endpoint;
#[cfg(sdl_controllers)]
pub(crate) use gamestream::send_desktop;
#[cfg(test)]
use gamestream::*;
pub(crate) use gamestream::{AudioRoute, HOST_MODULE, SESSION_MODULE, TRANSPORT_MODULE};
use provider::StreamIo;
pub(crate) use provider::{command, host_operation};
#[cfg(test)]
use std::ffi::{CStr, CString, c_int};
mod resume_mode;
pub(crate) mod wire;

use crate::{
    control::{Cancellation, Result},
    rgb_oracle::Oracle,
    video::{AccessUnit, DecodePreference, DecodeProgress, OutputSource, Queue, Ullm, with_output},
};
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const FIRST_VIDEO_BUDGET: Duration = Duration::from_secs(10);
fn defer_viewer(launcher: bool) -> bool {
    launcher && cfg!(any(windows, target_os = "macos", target_os = "linux"))
}

// Cocoa creates the SDL window before host admission. Keep the launcher
// visible until the renderer accepts video. DXGI needs a visible swapchain.
fn viewer_ready(submitted: u64) -> bool {
    !cfg!(target_os = "macos") || submitted > 0
}

const START_BUDGET: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(5);
static INGRESS: Mutex<Option<Queue>> = Mutex::new(None);
static VIDEO_AVAILABLE: Condvar = Condvar::new();

// A packet being decoded already has a consumer. Dequeue it once and
// release the transport lock before any decoder or rendering work.
#[cfg(target_os = "linux")]
pub(crate) fn take_vaapi_successor(
    generation: u64,
    current: &AccessUnit,
) -> Option<(u64, AccessUnit)> {
    let mut guard = INGRESS.try_lock().ok()?;
    let queue = guard.as_mut()?;
    let unit = queue.take_vaapi_successor(generation, current)?;
    queue.observe();
    Some(unit)
}

#[cfg(target_os = "linux")]
pub(crate) fn vaapi_backlog(generation: u64, next: &AccessUnit, has_time: bool) -> bool {
    INGRESS.try_lock().ok().is_some_and(|slot| {
        slot.as_ref()
            .is_some_and(|queue| queue.backlogged(generation, next, has_time))
    })
}

// A live Vulkan handoff can finish or receive its successor first. Keep
// the wakeup independent of INGRESS: the presentation worker must never
// queue behind a transport copying a multi-megabyte picture.
#[cfg(linux_pyrowave)]
pub(crate) mod decode_window {
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    #[derive(Clone, Copy, PartialEq)]
    enum State {
        Closed,
        Waiting,
        Arrived,
    }

    pub(crate) struct Window {
        state: Mutex<State>,
        changed: Condvar,
    }

    // Like INGRESS, there is one live stream. finish() joins each handoff
    // before the viewer can arm the next one.
    pub(crate) static SUCCESSOR: Window = Window::new();

    impl Window {
        pub(super) const fn new() -> Self {
            Self {
                state: Mutex::new(State::Closed),
                changed: Condvar::new(),
            }
        }

        pub(crate) fn arm(&self) {
            *self.state.lock().unwrap() = State::Waiting;
        }

        pub(super) fn arrived(&self) {
            let mut state = self.state.lock().unwrap();
            if *state == State::Waiting {
                *state = State::Arrived;
                drop(state);
                self.changed.notify_one();
            }
        }

        pub(crate) fn close(&self) {
            // Called by the native worker. Always release a waiting viewer.
            *self.state.lock().unwrap_or_else(|e| e.into_inner()) = State::Closed;
            self.changed.notify_one();
        }

        pub(crate) fn wait(&self, limit: Duration) -> bool {
            let (state, _) = self
                .changed
                .wait_timeout_while(self.state.lock().unwrap(), limit, |s| *s == State::Waiting)
                .unwrap();
            *state == State::Arrived
        }
    }
}

#[cfg(linux_pyrowave)]
pub(crate) fn take_video_successor(sequence: u32, horizon: u64) -> Option<(u64, AccessUnit)> {
    INGRESS
        .try_lock()
        .ok()?
        .as_mut()?
        .take_successor(sequence, horizon)
}
#[cfg(linux_pyrowave)]
static WAKE_ON_HEADER: AtomicBool = AtomicBool::new(false);

// common-c publishes the sequence and RTP together before this callback.
// Synchronize with wait_timeout_while so an arrival between checking the
// header and sleeping cannot get lost. No video data is copied here.
#[cfg(linux_pyrowave)]
#[unsafe(no_mangle)]
extern "C" fn ml_video_header_available() {
    if WAKE_ON_HEADER.load(Ordering::Acquire)
        && let Ok(_guard) = INGRESS.lock()
    {
        VIDEO_AVAILABLE.notify_one();
    }
}

// The Vulkan decoder already submitted the current frame. Observe at most
// the next header within remaining draw slack. Never hold ingress while
// waiting, and leave immediately for a queued picture or shutdown.
#[cfg(linux_pyrowave)]
pub(crate) fn wait_video_header(limit: Duration, unchanged: impl Fn() -> bool) {
    if limit.is_zero() || !WAKE_ON_HEADER.load(Ordering::Acquire) {
        return;
    }
    if let Ok(guard) = INGRESS.try_lock() {
        drop(
            VIDEO_AVAILABLE.wait_timeout_while(guard, limit.min(POLL), |q| {
                q.as_ref().is_some_and(Queue::empty) && unchanged()
            }),
        );
    }
}

#[derive(Default)]
pub(crate) struct ConnectionProgress {
    viewer: Arc<crate::viewer::Viewer>,
    #[cfg(any(windows, target_os = "linux"))]
    allow_local: bool,
    #[cfg(any(windows, target_os = "linux"))]
    local: Mutex<Option<crate::video::local::Channel>>,
    #[cfg(sdl_controllers)]
    pub(crate) stats_toggle: AtomicBool,
    pub(crate) muted: AtomicBool,
    pub(crate) presented: std::sync::atomic::AtomicU64,
    // Long desktop admission can have its own provider-declared timeout.
    // Once admitted, the normal media deadline applies again.
    startup_deadline: Mutex<Option<Instant>>,
    started: Mutex<Option<Instant>>,
    pub(crate) request_idr: AtomicBool,
}

impl ConnectionProgress {
    #[cfg(sdl_controllers)]
    pub(crate) fn viewer_controls(&self) -> Arc<crate::viewer::controls::Controls> {
        self.viewer.controls.clone()
    }

    fn allow_startup(&self, now: Instant, budget: Duration) -> Result<()> {
        let until = now
            .checked_add(budget)
            .ok_or("invalid host startup timeout")?;
        *self.startup_deadline.lock().expect("startup clock") = Some(until);
        Ok(())
    }

    fn startup_expired(&self, requested: Instant, now: Instant) -> bool {
        now >= self
            .startup_deadline
            .lock()
            .expect("startup clock")
            .unwrap_or(requested + START_BUDGET)
    }
}

#[derive(Default)]
pub struct Options {
    #[cfg(any(target_os = "linux", windows))]
    peer_group: Option<streaming_plugin_groups::Group>,
    constraints: Option<Box<crate::participation::ViewerHooks>>,
    reviewed_rate: Option<(u64, u64)>,
    live_horizon: Option<Arc<crate::viewer::limits::Horizon>>,
    pub launcher_handoff: bool,
    pub invocation: Option<Vec<u8>>,
    pub profile_name: Option<String>,
    pub channels: Option<u32>,
    pub channel_layout: Option<String>,
    managed_plugins: Vec<crate::plugins::ActivePlugin>,
    pub mode: Option<crate::video::Mode>,
    pub pace: Option<i32>,
    pub bitrate_kbps: Option<u64>,
    pub presentation: Option<crate::video::Presentation>,
    pub decoder_policy: Option<crate::video::DecoderPolicy>,
    pub display_name: Option<String>,
    pub display_origin: Option<(i32, i32)>,
    pub layout: streaming_client_sdk::timing_feed::StatsLayout,
    pub timing_file: Option<std::path::PathBuf>,
    pub trace_dir: Option<std::path::PathBuf>,
    #[cfg(windows)]
    pub hosted_pointer: Option<[u8; 8]>,
    pub placement: Option<crate::video::Placement>,
    pub launch_action: Option<crate::plugins::launch::Request>,
    pub require_local_audio: Option<&'static str>,
    pub library_host: Option<String>,
    pub resume_requested: Option<bool>,
    pub verify_rgb: bool,
    pub stereo: bool,
    pub pad: crate::input::Intent,
    #[cfg(sdl_controllers)]
    pub haptics: Option<crate::HapticsOutput>,
    pub desktop: crate::desktop::Intent,
    pub stats: bool,
    pub host_speakers: bool,
    pub mute_inactive: bool,
    pub optimize: bool,
    pub filter: Option<crate::plugins::Filter>,
    pub overlay: bool,
    pub wayland_feedback: bool,
    pub decoder: DecodePreference,
    #[cfg(sdl_presenter)]
    pub repair_tolerance_us: Option<u32>,
    pub vrr: Option<crate::video::VrrSettings>,
    pub ultra_low_latency: Ullm,
    #[cfg(test)]
    pub inject_vaapi_failure: bool,
}

impl Options {
    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn approve_peers(&mut self, review: &std::path::Path, receipt: &str) -> Result<()> {
        if !crate::plugins::authority::isolated() {
            return Err("peer streams require isolated core providers".into());
        }
        let proposal = streaming_plugin_groups::inspect(crate::application().id, review)?;
        self.peer_group = Some(proposal.launch(receipt)?);
        Ok(())
    }

    fn video_output(
        &self,
        mode: crate::video::Mode,
        providers: crate::video::Providers,
    ) -> crate::video::OutputConfig {
        crate::video::OutputConfig {
            providers,
            #[cfg(linux_pyrowave)]
            verify_rgb: self.verify_rgb,
            // The launcher keeps the progress screen until the viewer takes focus.
            hide_until_connected: defer_viewer(self.launcher_handoff),
            placement: self.placement.clone(),
            display_name: self.display_name.clone(),
            display_origin: self.display_origin,
            #[cfg(sdl_presenter)]
            repair_tolerance_us: self.repair_tolerance_us,
            vrr: self.vrr,
            ultra_low_latency: self.ultra_low_latency,
            layout: self.layout,
            timing_feed: self.timing_file.is_some(),
            mode,
            presentation: self.presentation,
            decoder: self.decoder_policy.unwrap_or_default(),
        }
    }

    /// Resolve controller permutations before opening a host or display.
    /// A bad selection never silently falls back to stock playback.
    pub fn apply_plugins(
        &mut self,
        modules: crate::plugins::Selected,
        managed_plugins: Vec<crate::plugins::ActivePlugin>,
    ) -> Result<()> {
        if let Some((_, map)) = modules.pad {
            self.pad.face_map = Some(match self.pad.face_map {
                Some(first) => first.followed_by(map)?,
                None => map,
            });
        }
        self.filter = modules.filter;
        self.managed_plugins = managed_plugins;
        Ok(())
    }
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) fn reviewed_stream(
    address: &str,
    app: &str,
    signal: &Arc<AtomicBool>,
    options: Options,
    file: &std::path::Path,
    receipt: &str,
) -> Result<()> {
    // Bind both grants after session rotation. A subsequent rotation revokes
    // the activation and can never renew it on behalf of the caller.
    crate::plugins::authority::rotate();
    let _grant = crate::plugins::native::protocol::peer::review::activate(
        file,
        receipt,
        &["stream", address, app],
    )?;
    stream_active(address, app, signal, options)
}

pub fn stream(address: &str, app: &str, signal: &Arc<AtomicBool>, options: Options) -> Result<()> {
    // A reconnect reuses the command scope but never its worker authority.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    crate::plugins::authority::rotate();
    stream_active(address, app, signal, options)
}

fn stream_active(
    address: &str,
    app: &str,
    signal: &Arc<AtomicBool>,
    mut options: Options,
) -> Result<()> {
    #[cfg(sdl_controllers)]
    use crate::plugins::native::Controllers;
    use crate::plugins::native::{Desktop, Factories, Factory};
    let mut preferences = crate::plugins::preferences();
    let host = provider::select(&mut preferences)?;
    let mut session = host.authorize(address, app, &mut options, &mut preferences)?;
    let plan = session.negotiate(&mut options)?;
    #[cfg(any(target_os = "linux", windows))]
    let _controls = peers::Controls::start(&mut preferences, options.peer_group.take(), signal)?;
    let profile = options.decoder.profile();
    let bitrate_kbps = options.bitrate_kbps.unwrap_or_default();
    if signal.load(Ordering::Acquire) {
        return Ok(());
    }
    if cfg!(windows) && (options.verify_rgb || options.wayland_feedback) {
        return Err("DXGI does not support the SDL RGB oracle or Wayland feedback".into());
    }
    let requested = options.mode.unwrap_or_default();
    let Some(mode) = plan.video else {
        return provider::without_video(session, &plan, signal, &options);
    };
    let providers = crate::video::Providers::select(&mut preferences, options.filter.take())?;
    providers.check_display(options.wayland_feedback, options.verify_rgb)?;
    #[cfg(sdl_controllers)]
    let controllers = Factory::<Controllers>::select(&mut preferences)?;
    let desktop_mappers = Factories::<Desktop>::select(&mut preferences)?;
    #[cfg(any(windows, target_os = "linux"))]
    let allow_local = providers.local_supported(profile);
    let output = options.video_output(mode, providers);
    let mut reveal_on_connect = output.hide_until_connected;
    #[cfg(sdl_controllers)]
    let haptics = options.haptics.take().or_else(crate::HapticsOutput::probe);
    let source = OutputSource::Stream;
    let result = with_output(source, signal, &options.decoder, output, |playback| {
        if playback.quit_requested(signal) {
            return Ok(());
        }
        if let Some((min, max)) = options.reviewed_rate {
            let step = if profile.0 >= 0x10000 { 5000 } else { 500 };
            playback
                .viewer
                .install_rate(min, max.min(bitrate_kbps), step)?;
        }
        if let Some(horizon) = options.live_horizon.clone() {
            playback.viewer.install_horizon(horizon)?;
        }
        if let Some(path) = &options.timing_file {
            playback.feed = Some(crate::diagnostics::feed::Feed::open(path)?);
        }
        if let Some(dir) = &options.trace_dir {
            playback.start_trace(
                    dir,
                    format!(
                        "Requested: {mode:?}, {profile:?}, {bitrate_kbps} kbps; presentation {:?}; VRR {:?}; ultra-low-latency requested: {:?}; scheduled Composition active: {}",
                        options.presentation, options.vrr, options.ultra_low_latency, playback.composition_active()
                    ),
                );
        }
        let desktop = session.desktop();
        #[cfg(windows)]
        desktop.set_hosted(options.hosted_pointer);
        playback.capture(desktop.clone(), options.desktop, desktop_mappers)?;
        playback.viewer.set(options.stats);
        playback.viewer.profile(
            bitrate_kbps,
            options.presentation.unwrap_or_default().vsync,
            options.vrr,
        );
        if options.overlay {
            playback.start_overlay();
        }
        if options.wayland_feedback {
            playback.enable_wayland_feedback();
        }
        let report_layers = options.wayland_feedback || options.trace_dir.is_some();
        if report_layers {
            playback.start_draw_counts();
        }
        if options.verify_rgb {
            playback.oracle = Some(Oracle::new());
            println!("[rgb] Verifying three rotating bars at 36%, 50%, 64% x and 52% y");
        }
        let mut output_guard = session.open_outputs(&options, playback.viewer.clone());
        if let Some(reason) = options.require_local_audio
            && output_guard.as_ref().is_some_and(|o| o.host_fallback())
        {
            return Err(reason.into());
        }
        // Keep the launcher in front until the transport is connected. Only
        // a real preflight warning gets the reference 3.5s reading interval.
        if cfg!(windows) && reveal_on_connect {
            let mut warned = false;
            let (vrr, ullm) = if let Some(hz) = playback.ullm_rate_limit_hz()
                && !playback.composition_active()
            {
                let active = playback.vrr_active();
                let fps = mode.fps;
                crate::incident::warn(
                    "stream.preflight",
                    "ullm-rate",
                    format!(
                        "Scheduled VRR requires less than {hz} FPS on this output, session uses {fps} FPS"
                    ),
                    if active {
                        "VRR remains active"
                    } else {
                        "Standard presentation is used"
                    },
                );
                // The launcher uses the original request for fresh-launch advice.
                println!(
                    "ui-warning ullm-rate {fps} {hz} {} {} {}",
                    requested.fps,
                    u8::from(plan.resume),
                    u8::from(active)
                );
                warned = true;
                (None, None)
            } else {
                presentation_warnings(
                    options.vrr.is_some_and(|v| v.0[0] == 1),
                    options.ultra_low_latency,
                    playback.vrr_active(),
                    playback.composition_active(),
                )
            };
            for (code, reason, outcome) in vrr.into_iter().chain(ullm).chain(
                [
                    (
                        options.desktop.absolute,
                        "absolute-mouse",
                        "Absolute pointer mode is enabled",
                        "Pointer positions, not relative motion, are sent",
                    ),
                    (
                        !playback.hardware_decoder(),
                        "software",
                        "The active decoder is not hardware accelerated",
                        "The CPU decodes this stream",
                    ),
                    (
                        output_guard.as_ref().is_some_and(|o| o.host_fallback()),
                        "host-audio",
                        "Requested local sink did not open",
                        "Host playback requested",
                    ),
                ]
                .into_iter()
                .filter_map(|(active, code, reason, outcome)| {
                    active.then_some((code, reason, outcome))
                }),
            ) {
                crate::incident::warn("stream.preflight", code, reason, outcome);
                println!("ui-warning {code}");
                warned = true;
            }
            if warned {
                let until = Instant::now() + Duration::from_millis(3500);
                while Instant::now() < until {
                    if playback.quit_requested(signal) {
                        return Ok(());
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
        #[cfg(sdl_controllers)]
        let (mut pad_capture, pad_feed, pad_intent, pads) = crate::input::Capture::open(
            options.pad,
            playback.input_focused(),
            controllers,
            plan.attributes,
            haptics,
        )?;
        #[cfg(not(sdl_controllers))]
        let (pad_intent, pads) = (options.pad, crate::input::LaunchPads::default());
        let cancellation = Cancellation::default();
        let progress = ConnectionProgress {
            viewer: playback.viewer.clone(),
            #[cfg(any(windows, target_os = "linux"))]
            allow_local,
            ..Default::default()
        };
        *INGRESS.lock().expect("queue lock") = Some(Queue::default());
        #[cfg(linux_pyrowave)]
        WAKE_ON_HEADER.store(playback.packet_header().is_some(), Ordering::Release);
        let requested = Instant::now();

        thread::scope(|scope| {
            let (sound, mut output) = provider::sound();
            let io = StreamIo {
                cancellation: &cancellation,
                progress: &progress,
                desktop: &desktop,
                pad: pad_intent,
                pads,
                sound,
                video: Some(profile),
                #[cfg(sdl_controllers)]
                pad_feed,
                launcher_plugins: options.launcher_handoff.then_some(&options.managed_plugins),
            };
            let worker = scope.spawn(move || session.run(io));
            let mut stopped_by_user = false;
            let mut recovery_started: Option<Instant> = None;
            #[cfg(test)]
            let mut injected_at = None;
            let mut last_stage = 0;
            playback.enable_input_overlap();
            #[cfg(any(windows, target_os = "linux"))]
            let mut local = None;
            let outcome = loop {
                if let Some(report) = plan.stage {
                    report(&mut last_stage);
                }
                let muted = options.mute_inactive && !playback.focused;
                progress.muted.store(muted, Ordering::Release);
                if let Err(e) = output.drain(muted) {
                    break Err(e);
                }
                progress
                    .presented
                    .store(playback.stats.presented, Ordering::Release);
                if worker.is_finished() {
                    break Ok(());
                }
                #[cfg(sdl_controllers)]
                if progress.stats_toggle.swap(false, Ordering::AcqRel) {
                    playback.viewer.toggle();
                }
                if playback.quit_requested(signal) {
                    stopped_by_user = true;
                    break Ok(());
                }
                #[cfg(sdl_controllers)]
                if let Err(e) = pad_capture.refresh_viewer(
                    playback.input_focused(),
                    playback.pad_buttons(),
                    &progress.viewer,
                    playback.desktop_capture(),
                ) {
                    // Follow the same teardown path as a failed video frame.
                    break Err(e);
                }
                #[cfg(sdl_controllers)]
                if pad_capture.feedback_ready()
                    && let Some((at, report)) = desktop.take_feedback().or(wire::take_feedback())
                    && desktop.live()
                    && playback.input_focused()
                {
                    pad_capture.local_feedback(at, report);
                }
                if let Some(oracle) = playback.oracle.as_ref()
                    && let Err(error) = oracle.check_deadline()
                {
                    break Err(error);
                }
                let since_started = progress
                    .started
                    .lock()
                    .expect("start lock")
                    .map(|time| time.elapsed());
                if let Some(guard) = output_guard.as_mut() {
                    guard.update(muted, since_started);
                }
                if reveal_on_connect
                    && since_started.is_some()
                    && viewer_ready(playback.stats.presented)
                {
                    // The launcher hides on this message. Raise the viewer first
                    // so Windows doesn't transfer focus to an unrelated window
                    // and suppress foreground-only gamepad input.
                    playback.reveal();
                    println!("live media connection started");
                    reveal_on_connect = false;
                }
                if since_started.is_none() && progress.startup_expired(requested, Instant::now()) {
                    break Err("live media startup deadline exceeded".into());
                }
                if since_started.is_some_and(|elapsed| elapsed >= FIRST_VIDEO_BUDGET)
                    && playback.stats.presented == 0
                {
                    break Err("first video presentation deadline exceeded".into());
                }
                if recovery_started.is_some_and(|at| at.elapsed() >= FIRST_VIDEO_BUDGET)
                    && playback.recovering()
                {
                    break Err("software IDR recovery deadline exceeded".into());
                }
                #[cfg(any(windows, target_os = "linux"))]
                // DXGI must open the broker's texture before the seat commits PLAY.
                if cfg!(windows) || since_started.is_some() {
                    if local.is_none() {
                        local = progress.local.lock().unwrap().take();
                    }
                    if playback.stats.units != 0 {
                        // The host qualified encoded fallback for this session.
                        local = None;
                    }
                    if let Some(channel) = &mut local {
                        match channel.pump(playback) {
                            Ok(true) => {
                                if let Some(queue) = INGRESS.lock().unwrap().as_mut() {
                                    queue.local_picture = Some(Instant::now());
                                }
                                continue;
                            }
                            Ok(false) => {}
                            Err(error)
                                if error.downcast_ref::<std::io::Error>().is_some_and(|e| {
                                    matches!(
                                        e.kind(),
                                        std::io::ErrorKind::UnexpectedEof
                                            | std::io::ErrorKind::ConnectionReset
                                    )
                                }) =>
                            {
                                // The host may have selected encoded fallback during PLAY.
                                local = None;
                            }
                            Err(error) => break Err(error),
                        }
                    }
                }
                // Wake on arrival; the timeout only bounds input/UI service when idle.
                if let Err(e) = playback.service_handoff() {
                    break Err(e);
                }
                // Wake on the OS statistic instead of waiting a whole source
                // interval for another packet. Bound the wait for input/quit.
                let waiting = playback.awaiting_handoff();
                if waiting
                    && INGRESS
                        .lock()
                        .expect("queue lock")
                        .as_ref()
                        .is_some_and(Queue::empty)
                {
                    playback.wait_for_handoff();
                    if let Err(e) = playback.service_handoff() {
                        break Err(e);
                    }
                }
                // The first fragment may change the forecast before the
                // final fragment wakes decode. Snapshot before planning.
                let header = playback.packet_header();
                let timeout = if waiting {
                    Duration::ZERO
                } else {
                    #[cfg(any(windows, target_os = "linux"))]
                    let poll = if local.is_some() {
                        Duration::from_millis(1)
                    } else {
                        POLL
                    };
                    #[cfg(not(any(windows, target_os = "linux")))]
                    let poll = POLL;
                    playback.idle_timeout(poll)
                };
                // Keep plugin calls outside the ingress lock.
                let early = playback.take_predecoded();
                // The worker has already exited. Only application-owned
                // constraints run here, before the ingress lock.
                let horizon_us = playback.queue_horizon_us(options.constraints.as_deref());
                let (mut guard, _) = VIDEO_AVAILABLE
                    .wait_timeout_while(INGRESS.lock().expect("queue lock"), timeout, |q| {
                        early.is_none()
                            && q.as_ref().is_some_and(Queue::empty)
                            && (header.is_none() || header == playback.packet_header())
                    })
                    .expect("queue wait");
                let unit = early.or_else(|| {
                    guard.as_mut().and_then(|q| {
                        q.pop_for_playback(
                            cfg!(target_os = "linux") && playback.composition_active(),
                            mode.fps,
                            horizon_us,
                        )
                    })
                });
                if let Some(q) = guard.as_ref() {
                    q.observe();
                }
                let idle = unit.is_none() && guard.as_ref().is_some_and(Queue::can_predict);
                drop(guard);
                match unit {
                    Some((epoch, unit)) => {
                        let sequence = unit.sequence;
                        let idr = unit.idr;
                        let recovering = playback.recovering();
                        #[cfg(test)]
                        if options.inject_vaapi_failure
                            && injected_at.is_none()
                            && playback.stats.presented >= 5
                        {
                            if let Err(error) = playback.inject_vaapi_output_failure() {
                                break Err(error);
                            }
                            injected_at = Some(sequence);
                            println!(
                                "[test-vaapi] injecting output failure at network sequence {sequence} after {} hardware presents",
                                playback.stats.presented
                            );
                        }
                        match playback.process(epoch, unit) {
                                Ok(DecodeProgress::NeedIdr) => {
                                    if let Some(queue) =
                                        INGRESS.lock().expect("queue lock").as_mut()
                                    {
                                        queue.break_chain();
                                    }
                                    progress.request_idr.store(true, Ordering::Release);
                                    worker.thread().unpark();
                                    recovery_started = Some(Instant::now());
                                }
                                Ok(DecodeProgress::Normal) => {
                                    if recovering && !playback.recovering() {
                                        #[cfg(test)]
                                        if let Some(failed) = injected_at
                                            && (!idr
                                                || sequence.wrapping_sub(failed) >= (1 << 31)
                                                || sequence == failed)
                                        {
                                            break Err("test software recovery did not present a fresh network IDR".into());
                                        }
                                        println!(
                                            "[decode] software recovery presented after network {} sequence {sequence}",
                                            if idr { "IDR" } else { "access unit" }
                                        );
                                    }
                                }
                                Err(error) => break Err(format!("video processing failed at sequence {sequence}, profile {profile:?}, {mode:?}: {error}").into()),
                            }
                    }
                    None if idle => {
                        if let Err(error) = playback.on_idle() {
                            break Err(error);
                        }
                    }
                    // Waiting for a fresh IDR. A former picture's expired
                    // proposals must not keep waking the viewer.
                    None => playback.discard_spare(),
                }
            };

            let (lost, pending) = INGRESS
                .lock()
                .expect("queue lock")
                .as_mut()
                .map_or((0, 0), Queue::close_counts);
            // A decoded successor has already left INGRESS, but the viewer
            // has not offered it to the renderer. It is pending on stop.
            #[cfg(target_os = "linux")]
            let pending = pending + u64::from(playback.has_pending_download());
            let dropped = lost + pending;
            cancellation.stop();
            let stopping = Instant::now();
            while !worker.is_finished() {
                if let Some(interrupt) = plan.interrupt {
                    interrupt();
                }
                worker.thread().unpark();
                thread::sleep(POLL);
            }
            let worker_result = worker.join().map_err(|_| "native session worker panicked");
            #[cfg(linux_pyrowave)]
            WAKE_ON_HEADER.store(false, Ordering::Release);
            INGRESS.lock().expect("queue lock").take();
            playback.report();
            if report_layers {
                println!("stream ingress: discarded={lost} pending_at_stop={pending}");
                playback.report_draw_counts("stream");
            }
            println!(
                "transport worker joined after {} ms; ingress released ({dropped} discarded units)",
                stopping.elapsed().as_millis()
            );
            drop(output_guard);
            outcome?;
            let worker_result = worker_result?;
            if stopped_by_user {
                if playback
                    .oracle
                    .as_ref()
                    .is_some_and(|oracle| !oracle.complete())
                {
                    return Err("RGB verification stopped before completion".into());
                }
                return Ok(());
            }
            worker_result
        })
    });
    println!("local decoder and SDL window released");
    result
}

type PresentationWarning = (&'static str, &'static str, &'static str);

fn presentation_warnings(
    vrr_requested: bool,
    ullm_requested: Ullm,
    vrr_active: bool,
    composition_active: bool,
) -> (Option<PresentationWarning>, Option<PresentationWarning>) {
    let vrr = (vrr_requested && !vrr_active).then_some(
        if ullm_requested == Ullm::Scheduled && composition_active {
            (
                "vrr-fixed-ullm",
                "VRR is unavailable for this session",
                "Fixed-refresh Ultra Low Latency is used",
            )
        } else {
            (
                "vrr",
                "VRR is unavailable for this session",
                "Standard presentation is used",
            )
        },
    );
    let ullm =
        (ullm_requested == Ullm::Scheduled && !composition_active).then_some(if vrr_active {
            (
                "ultra-low-latency-vrr",
                "Scheduled Ultra Low Latency is unavailable on the active VRR path",
                "VRR remains active",
            )
        } else {
            (
                "ultra-low-latency",
                "Ultra Low Latency is unavailable on the selected presentation path",
                "Normal presentation is used",
            )
        });
    (vrr, ullm)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::client_protocol::Attribute;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream, UdpSocket},
    };

    // common-c allows only one active connection in this process.
    pub(super) static TRANSPORT: Mutex<()> = Mutex::new(());

    #[cfg(linux_pyrowave)]
    #[test]
    fn decode_window_wakes_on_picture_or_gate_and_forgets_previous_arrivals() {
        let window = decode_window::Window::new();
        window.arm();
        window.arrived();
        assert!(window.wait(Duration::ZERO)); // arrived while polling input
        window.close();
        window.arrived();
        assert!(!window.wait(Duration::ZERO)); // late packet, gate is closed
        window.arm();
        assert!(!window.wait(Duration::ZERO));
        thread::scope(|scope| {
            scope.spawn(|| window.arrived());
            assert!(window.wait(Duration::from_secs(1)));
        });
        window.arm();
        thread::scope(|scope| {
            scope.spawn(|| window.close());
            assert!(!window.wait(Duration::from_secs(1)));
        });
    }

    #[cfg(linux_pyrowave)]
    #[test]
    fn live_ingress_wakes_one_early_decode_without_consuming_the_picture_twice() {
        let _transport = TRANSPORT.lock().unwrap();
        let window = &decode_window::SUCCESSOR;
        *INGRESS.lock().unwrap() = Some(Queue::default());
        window.arm();
        assert!(take_video_successor(41, 25_000).is_none());
        assert!(StreamIo::ingest(1, true, 1, || Some(AccessUnit {
            sequence: 42,
            rtp: 900,
            data: vec![1],
            pyro_packets: vec![Default::default()],
            critical_packets: 0,
            idr: true,
            source_us: 0,
            receive_us: 10,
            reassembled_us: 20,
            capture_host_us: 0,
            modeled_lead_us: 0,
            hdr: false,
            full_range: false,
            mastering: None,
            arrived: Instant::now(),
        })));
        assert!(window.wait(Duration::ZERO));
        assert_eq!(take_video_successor(41, 25_000).unwrap().1.sequence, 42);
        assert!(take_video_successor(41, 25_000).is_none());
        window.close();
        assert!(INGRESS.lock().unwrap().take().unwrap().empty());
    }

    #[test]
    fn warns_for_the_unavailable_feature_without_mislabeling_the_fallback() {
        let codes = |vrr, ullm, active_vrr, comp| {
            let (vrr, ullm) = presentation_warnings(
                vrr,
                if ullm { Ullm::Scheduled } else { Ullm::Off },
                active_vrr,
                comp,
            );
            (vrr.map(|w| w.0), ullm.map(|w| w.0))
        };
        assert_eq!(
            codes(true, true, false, true),
            (Some("vrr-fixed-ullm"), None)
        );
        assert_eq!(codes(true, true, true, true), (None, None));
        assert_eq!(
            codes(true, true, true, false),
            (None, Some("ultra-low-latency-vrr"))
        );
        assert_eq!(
            codes(true, true, false, false),
            (Some("vrr"), Some("ultra-low-latency"))
        );
        assert_eq!(codes(false, true, false, true), (None, None));
        assert_eq!(
            codes(false, true, false, false),
            (None, Some("ultra-low-latency"))
        );
        assert_eq!(codes(true, false, false, false), (Some("vrr"), None));
    }

    #[test]
    fn slow_desktop_admission_does_not_consume_the_media_deadline() {
        let progress = ConnectionProgress::default();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        assert!(progress.startup_expired(start, at(30)));
        progress
            .allow_startup(start, Duration::from_secs(85))
            .unwrap();
        assert!(!progress.startup_expired(start, at(31)));
        assert!(progress.startup_expired(start, at(85)));
        progress.allow_startup(at(31), START_BUDGET).unwrap();
        assert!(!progress.startup_expired(start, at(60)));
        assert!(progress.startup_expired(start, at(61)));
    }

    #[test]
    fn launcher_handoff_defers_viewer_visibility() {
        assert_eq!(viewer_ready(0), !cfg!(target_os = "macos"));
        assert!(viewer_ready(1));
        for launcher_handoff in [false, true] {
            let options = Options {
                launcher_handoff,
                ..Default::default()
            };
            let output = options.video_output(Default::default(), Default::default());
            assert_eq!(
                output.hide_until_connected,
                cfg!(any(windows, target_os = "macos", target_os = "linux")) && launcher_handoff
            );
        }
    }

    #[test]
    fn baseline_swap_precedes_signed_controller_permutation() {
        let module = || crate::plugins::Selected {
            pad: Some((
                "test.pad".into(),
                crate::input::FaceMap::parse(&[0, 1, 3, 2]).unwrap(),
            )),
            filter: None,
        };
        let ids = vec![crate::plugins::ActivePlugin {
            id: "test.pad".into(),
            name: "Test pad".into(),
            revision: "00".repeat(32),
        }];
        let mut options = Options::default();
        options.pad = crate::input::Intent::parse("1,0,0,0").unwrap();
        options.apply_plugins(module(), ids.clone()).unwrap();
        assert_eq!(
            options.pad.face_map.unwrap().apply(0xa001_5001),
            0xa001_6001
        );
        assert_eq!(options.managed_plugins, ids);
        options.pad = crate::input::Intent::default();
        options.apply_plugins(module(), ids.clone()).unwrap();
        assert!(options.pad.face_map.is_some());
        assert_eq!(options.managed_plugins, ids);
    }

    #[test]
    #[ignore = "requires the paired loopback VA-API integration sandbox"]
    fn live_vaapi_decoder_fallback() {
        let _transport = TRANSPORT.lock().unwrap();
        // Reopen the profile the selected client paired inside this sandbox.
        static ID: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
            std::env::var("STREAMING_TEST_CLIENT_ID").expect("test application ID")
        });
        let _client = crate::Application::new("VA-API test", &ID)
            .initialize()
            .unwrap();
        let endpoint = Endpoint::parse(
            &std::env::var("MOONLIGHT_TEST_LIVE_ENDPOINT").expect("isolated sandbox endpoint"),
        )
        .unwrap();
        assert!(endpoint.0.ip().is_loopback());
        let app_id: u32 = std::env::var("MOONLIGHT_TEST_LIVE_APP")
            .expect("isolated sandbox app")
            .parse()
            .unwrap();
        let node =
            std::env::var_os("MOONLIGHT_TEST_RENDER_NODE").expect("scoped Intel render node");
        let options = Options {
            decoder: DecodePreference::vaapi(crate::VaapiDevice::Path(node.into()), None).unwrap(),
            inject_vaapi_failure: true,
            ..Options::default()
        };
        stream(
            &endpoint.0.to_string(),
            &app_id.to_string(),
            &crate::interrupt().unwrap(),
            options,
        )
        .unwrap();
    }

    fn loopback() -> (TcpListener, CString) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = CString::new(format!("rtsp://{}", listener.local_addr().unwrap())).unwrap();
        (listener, url)
    }

    fn start_loopback(url: &CStr, version: &CStr, announce: &[Attribute]) -> c_int {
        let transport = TransportPlan::prepare(
            version.to_str().unwrap(),
            crate::video::Profile::H264,
            [true; 7],
            false,
            false,
        )
        .unwrap();
        ConnectRequest {
            address: c"127.0.0.1",
            version,
            gfe: Some(c"3.23.0.74"),
            url,
            codecs: 1,
            legacy_pyrowave: false,
            key: [0; 16],
            iv: [0; 16],
            profile: crate::video::Profile::H264,
            transport,
            surround: (3 << 16) | 2,
            bitrate: 8000,
            width: 1280,
            height: 720,
            fps: 60,
            pace: 0,
            attributes: announce,
        }
        .connect()
    }

    fn accept(
        listener: &TcpListener,
        worker: &thread::ScopedJoinHandle<'_, c_int>,
    ) -> Option<TcpStream> {
        let wait = Instant::now();
        while !worker.is_finished() && wait.elapsed() < Duration::from_secs(2) {
            if let Ok((stream, _)) = listener.accept() {
                // Windows accepted sockets inherit the listener's nonblocking mode.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                return Some(stream);
            }
            thread::sleep(POLL);
        }
        None
    }

    pub(super) fn read_announce(version: &CStr, announce: &[Attribute]) -> String {
        let (listener, url) = loopback();
        // Keep common-c's audio setup pings inside this test.
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = udp.local_addr().unwrap().port();
        thread::scope(|scope| {
            let worker = scope.spawn(|| start_loopback(&url, version, announce));
            let mut body = Vec::new();
            for verb in ["OPTIONS", "DESCRIBE", "SETUP", "SETUP", "SETUP", "ANNOUNCE"] {
                let mut peer = BufReader::new(accept(&listener, &worker).expect(verb));
                let mut lines = (&mut peer).lines();
                let request = lines.next().unwrap().unwrap();
                assert_eq!(request.split_whitespace().next(), Some(verb));
                let mut length = 0;
                for line in lines {
                    let line = line.unwrap();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(value) = line.strip_prefix("Content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                body.resize(length, 0);
                peer.read_exact(&mut body).unwrap();
                // End startup after ANNOUNCE, before PLAY or decoder initialization.
                let status = if verb == "ANNOUNCE" {
                    "400 Bad Request"
                } else {
                    "200 OK"
                };
                let sdp = if verb == "DESCRIBE" {
                    "v=0\r\ns=Sample\r\na=x-ss-general.encryptionSupported:1\r\na=x-sample.flags:0x18\r\n"
                } else {
                    ""
                };
                write!(
                    peer.get_mut(),
                    "RTSP/1.0 {status}\r\nSession: test\r\nTransport: unicast;server_port={port}\r\nContent-length: {}\r\n\r\n{sdp}",
                    sdp.len(),
                ).unwrap();
            }
            assert_eq!(worker.join().unwrap(), 400);
            String::from_utf8(body).unwrap()
        })
    }

    #[test]
    fn native_announce_adds_video_attributes_only_to_the_requested_sunshine_start() {
        let _transport = TRANSPORT.lock().unwrap();
        let settings = serde_json::from_str::<Vec<_>>(
            r#"[{
            "key":"count","kind":"integer","label":"Sample count",
            "min":0,"max":2147483647,"default":2147483647
        }]"#,
        )
        .unwrap();
        let protocol = crate::plugins::client_protocol::Protocol::fixture(
            br#"{"announce":[{"field":"x-ml-video.sampleCount","setting":"count"}]}"#,
            &settings,
        );
        let attrs = protocol.announce();
        let body = read_announce(c"7.1.431.-1", &attrs);
        assert_eq!(
            body.matches("a=x-ml-video.sampleCount:2147483647 \r\n")
                .count(),
            1
        );
        assert_eq!(
            body.matches("a=x-ml-video.configuredBitrateKbps:8000 \r\n")
                .count(),
            1
        );
        assert!(!read_announce(c"7.1.431.-1", &[]).contains("sampleCount"));
        assert!(!read_announce(c"7.1.431.1", &attrs).contains("sampleCount"));
    }

    #[test]
    fn native_stop_interrupts_stalled_rtsp_and_allows_a_second_start() {
        let _transport = TRANSPORT.lock().unwrap();
        for _ in 0..2 {
            let (listener, url) = loopback();
            thread::scope(|scope| {
                let worker = scope.spawn(|| start_loopback(&url, c"7.1.431.-1", &[]));
                let peer = accept(&listener, &worker);
                // Read the request first so the native client has reached
                // the response wait. Keep the peer open and silent afterward.
                let mut request = [0; 8];
                let options_received = peer.as_ref().is_some_and(|mut stream| {
                    stream.read_exact(&mut request).is_ok() && &request == b"OPTIONS "
                });
                let stopping = Instant::now();
                while !worker.is_finished() {
                    // SAFETY: documented interruption of an in-progress start.
                    interrupt_transport();
                    thread::sleep(POLL);
                }
                let status = worker.join().unwrap();
                assert!(
                    options_received,
                    "test never reached the RTSP response wait"
                );
                assert_ne!(status, 0);
                assert!(stopping.elapsed() < Duration::from_secs(2));
            });
        }
    }
}
