//! One application desktop with independent, authenticated Moonlight transports.
mod application;
mod audio;
pub(crate) mod calibration;
mod cancellation;
#[cfg(not(target_os = "macos"))]
mod capability;
#[cfg(target_os = "macos")]
mod capability {
    pub(super) mod standard;
}
mod compatibility;
pub(crate) mod console;
mod probes;
mod projection;
pub(crate) use projection::escape;
pub(crate) mod remote;
pub(crate) use projection::{advertisements, discovery_on};
mod client_plan;
mod crypto;
pub(crate) mod delivery;
#[cfg(any(windows, target_os = "macos"))]
mod display_request;
mod enet;
pub(crate) mod extensions;
mod hdr;
#[cfg(target_os = "linux")]
mod hdr_edid;
mod hdr_request;
mod input;
#[cfg(target_os = "linux")]
mod linux_desktop;
pub(crate) use input::direct::Route as PointerRoute;
#[cfg(windows)]
pub(crate) use input::vhf::{Preference as WindowsGamepad, inspect_driver};
mod client_library;
mod library;
#[cfg(windows)]
pub(crate) use library::verify_desktop_user;
#[cfg(target_os = "linux")]
mod local;
#[cfg(windows)]
#[path = "local_windows.rs"]
mod local;
mod local_session;

#[cfg(all(test, unix))]
pub(crate) use library::{lock_test_preparation, wait_for_test_preparation_cleanup};
mod media;
mod negotiation;
pub(crate) mod routed_link;
#[cfg(target_os = "linux")]
mod rtx_hdr;
mod selection;
mod settings;
mod shared;
#[cfg(any(windows, target_os = "linux", test))]
pub(crate) mod worker;
use shared::Channel;
#[cfg(target_os = "linux")]
mod steam_tracking;
mod video;
#[cfg(windows)]
mod windows_display;
#[cfg(windows)]
mod windows_recovery;

#[cfg(test)]
pub(crate) use crypto::{
    Direction as TestDirection, RtspOpener as TestOpener, RtspSealer as TestSealer,
};

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use aws_lc_rs::{digest, rand};
use streaming_host_sdk::logging::{FailureAction, Logger, Warning};
use streaming_host_sdk::network::{NetworkError, Purpose};
use streaming_host_sdk::rtsp::{RtspRequest, RtspServer};
use streaming_host_services::{
    ExchangeAttempt, GovernedRtspServer, ManagedTarget, NetworkHost, PluginNetwork,
    RtspExchangeCodec, RtspExchangeReply, RtspRefusal,
};
use zeroize::Zeroizing;

use crate::{Error, Pairing, frame_limiter, pairing::Failure};
use crypto::{Direction, RtspOpener, RtspSealer, encrypted_rtsp_frame_length};
use media::Sockets;
use negotiation::{Mode, Negotiator};
use settings::StreamSettings;

use crate::client::{self, access};
use streaming_host_sdk::client as protocol;
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
const PLAY_PREPARATION: Duration = Duration::from_secs(10);
// Moonlight Common C waits 15 seconds for a PLAY response. Leave time
// for the final write after the application provider settles.
const PLAY_RESPONSE_BUDGET: Duration = Duration::from_secs(14);
const PLAY_RETRY_DELAY: Duration = Duration::from_millis(250);
const PLAY_RETRY_MAX_DELAY: Duration = Duration::from_secs(1);
#[cfg(target_os = "linux")]
const PLAY_PLACEMENT_BUDGET: Duration = Duration::from_secs(2);

/// Only for prerequisites that can be repeated before reserving the launch.
/// Never retry a provider command or substitute a different app or certificate.
pub(crate) fn launch_requirement<T, E: Into<Error>>(
    logger: &Logger,
    route: &'static str,
    cause: &'static str,
    mut check: impl FnMut() -> Result<T, E>,
) -> Result<T, Failure> {
    if let Ok(result) = check() {
        return Ok(result);
    }
    let _ = logger.log_warning(
        "A required Moonlight launch check failed",
        cause,
        "The host retries the same check once before reserving the stream",
    );
    check().map_err(|error| Failure::StreamPrerequisite {
        route,
        cause,
        source: error.into(),
    })
}

fn launch_preference(value: Option<&str>, logger: &Logger, outcome: &'static str) -> Option<bool> {
    match value {
        None => None,
        Some("0") => Some(false),
        Some("1") => Some(true),
        Some(_) => {
            let _ = logger.log_warning(
                "Ignoring a Moonlight launch preference",
                "The client did not supply a single on or off value",
                outcome,
            );
            None
        }
    }
}

fn effective_hdr_request(client: bool, policy: Option<&str>) -> bool {
    match policy {
        Some("force_on") => true,
        Some("force_off") => false,
        _ => client,
    }
}

pub(crate) struct Sessions {
    activity: crate::activity::Activity,
    parallel: bool,
    primary: Arc<Channel>,
    #[cfg(any(windows, target_os = "macos"))]
    desktop_input: input::DesktopInput,
    additional: Mutex<Vec<Arc<Channel>>>,
    remote: remote::State,
    // Acquire the launch slot before accessing the retained game.
    paused: Mutex<Option<Paused>>,
    console_start: Mutex<Option<Arc<AtomicBool>>>,
    retired: Condvar,
    calibration_active: AtomicBool,
    calibration_cancelled: AtomicBool,
    calibration_preempting: AtomicBool,
    bind: SocketAddr,
    https_port: u16,
    rtsp_port: u16,
    host: NetworkHost,
    stopping: Arc<AtomicBool>,
    logger: Logger,
    #[cfg(not(target_os = "macos"))]
    capabilities: capability::Capabilities,
    standard_capabilities: capability::standard::Standard,
    probes: Arc<probes::Probes>,
    finished: Mutex<mpsc::Receiver<()>>,
}

struct Paused {
    game: shared::Game,
    watch: extensions::Watch,
    owner: Option<[u8; 32]>,
    app: Option<library::App>,
    running: Option<application::Running>,
    // Console launches have no captured output until the first viewer.
    display: Option<media::DisplayHold>,
    mode: Mode,
    player_one: Option<input::PlayerOne>,
    limiter_backend: Arc<OnceLock<frame_limiter::Backend>>,
    _activity: crate::activity::Lease,
}

/// An instance's cancellation flag doubles as its identity on asynchronous
/// completion. A retired worker can release only its own slot.
struct Launch {
    attempt: u64,
    game: shared::Game,
    display: Option<media::DisplayHold>,
    authority: Option<Arc<streaming_host_services::SharedSession>>,
    extension: Option<Arc<crate::client::stream::Session>>,
    owner: [u8; 32],
    peer: IpAddr,
    expires: Instant,
    cancelled: Arc<AtomicBool>,
    key: Zeroizing<[u8; 16]>,
    key_id: u32,
    crypto: Arc<Mutex<Envelope>>,
    negotiation: Negotiator,
    sockets: Option<Arc<Sockets>>,
    active: bool,
    resume: bool,
    #[cfg(not(target_os = "macos"))]
    force_player_one: Option<bool>,
    app: Option<library::App>,
    global_prep: Vec<library::Prep>,
    stream_settings: StreamSettings,
    #[cfg(windows)]
    display_policy: windows_display::Policy,
    limiter: Option<frame_limiter::Policy>,
    limiter_backend: Arc<OnceLock<frame_limiter::Backend>>,
    activity: crate::activity::Lease,
}

impl Launch {
    fn pending(&self) -> bool {
        self.sockets.is_some()
    }

    #[cfg(target_os = "macos")]
    fn player_one(&self, _: bool, _: Option<&input::PlayerOne>) -> Option<input::PlayerOne> {
        None
    }

    #[cfg(not(target_os = "macos"))]
    fn player_one(
        &self,
        primary: bool,
        retained: Option<&input::PlayerOne>,
    ) -> Option<input::PlayerOne> {
        if !primary
            || !self.stream_settings.controller
            || self
                .extension
                .as_ref()
                .is_some_and(|s| !s.can_view() || !s.controller_allowed())
        {
            return None;
        }
        match self.force_player_one {
            Some(false) => None,
            None => retained.cloned(),
            Some(true) => Some(retained.cloned().unwrap_or_else(|| {
                #[cfg(target_os = "linux")]
                {
                    input::PlayerOne::for_family(
                        self.extension.as_ref().and_then(|s| s.gamepad.family()),
                    )
                }
                #[cfg(windows)]
                {
                    input::PlayerOne::new(
                        self.extension
                            .as_ref()
                            .map(|s| s.windows_gamepad)
                            .unwrap_or_default(),
                    )
                }
            })),
        }
    }
}

impl Drop for Launch {
    fn drop(&mut self) {
        // A failed write can discard PLAY without calling either callback.
        // Cancel outstanding preparation even on rollback or replacement.
        // An activated application can outlive its transport in a paused game.
        if let Some(session) = &self.extension {
            session.connected.store(false, Ordering::Release);
        }
        if !self.active {
            self.cancelled.store(true, Ordering::Release);
        }
    }
}

pub(crate) struct LaunchReply {
    pub xml: String,
    rollback: Option<(Weak<Channel>, Arc<AtomicBool>)>,
    #[cfg(any(windows, target_os = "linux", test))]
    worker: Option<mpsc::Sender<bool>>,
}

impl LaunchReply {
    pub fn sent(mut self) {
        self.rollback = None;
        #[cfg(any(windows, target_os = "linux", test))]
        if let Some(ack) = self.worker.take() {
            let _ = ack.send(true);
        }
    }
}

impl Drop for LaunchReply {
    fn drop(&mut self) {
        if let Some((runtime, generation)) = self.rollback.take()
            && let Some(runtime) = runtime.upgrade()
        {
            generation.store(true, Ordering::Release);
            let mut slot = runtime.lock();
            if slot.as_ref().is_some_and(|launch| {
                launch.pending() && Arc::ptr_eq(&launch.cancelled, &generation)
            }) {
                *slot = None;
            }
            drop(slot);
            let _ = runtime.logger.log_warning(
                "Could not deliver the Moonlight launch reply",
                "The HTTPS write did not complete",
                "The host cancels the matching launch and releases its resources",
            );
        }
    }
}

pub(crate) fn monitor_cover(pairing: &Pairing) -> Option<crate::artwork::Cover> {
    projection::provider_cover(
        pairing.protocol.session_menu()?,
        pairing
            .protocol
            .buttons
            .button(protocol::SessionAction::Monitor)?
            .entry
            .id,
        &pairing.protocol.logger,
    )
}

impl Sessions {
    pub(crate) fn start(
        (bind, https_port): (SocketAddr, u16),
        rtsp: SocketAddr,
        host: NetworkHost,
        network: &PluginNetwork,
        pairing: &Arc<Pairing>,
        stopping: Arc<AtomicBool>,
        console: Option<&Self>,
    ) -> Result<Arc<Self>, Error> {
        let parallel = console.is_some();
        // An ephemeral RTSP endpoint needs ephemeral media ports too. A free
        // TCP port is no guarantee that three adjacent UDP ports are free.
        let requested = if rtsp.port() == 0 {
            [0; 3]
        } else {
            let [Some(audio), Some(video), Some(control)] =
                [11, 9, 10].map(|offset| bind.port().checked_add(offset))
            else {
                return Err("The base port leaves no room for the media listeners".into());
            };
            [audio, video, control]
        };
        let media_sockets = Arc::new(Sockets::bind(bind.ip(), requested)?);
        let ports = media_sockets.ports()?;
        let server =
            network.serve_governed_rtsp(rtsp, &Purpose::new("Moonlight RTSP negotiation")?)?;
        let (finished, completion) = mpsc::channel();
        let logger = streaming_host_module_state::diagnostic_logger("moonlight-session");
        let sessions = Arc::new(Self {
            activity: pairing.activity.clone(),
            parallel,
            primary: Arc::new(Channel::new(media_sockets, ports, logger.clone())),
            remote: remote::State::default(),
            additional: Mutex::default(),
            #[cfg(any(windows, target_os = "macos"))]
            desktop_input: Default::default(),
            paused: Mutex::new(None),
            console_start: Mutex::default(),
            retired: Condvar::new(),
            calibration_active: AtomicBool::new(false),
            calibration_cancelled: AtomicBool::new(false),
            calibration_preempting: AtomicBool::new(false),
            bind,
            https_port,
            rtsp_port: server.local_addr().port(),
            host,
            probes: console.map_or_else(
                || Arc::new(probes::Probes::new(stopping.clone())),
                |main| main.probes.clone(),
            ),
            stopping,
            logger,
            #[cfg(not(target_os = "macos"))]
            capabilities: capability::Capabilities::default(),
            standard_capabilities: capability::standard::Standard::default(),
            finished: Mutex::new(completion),
        });
        let server = server.with_logger(&sessions.logger);
        pairing.register_streams(&sessions);
        let runtime = sessions.clone();
        let weak_pairing = Arc::downgrade(pairing);
        thread::Builder::new()
            .name("moonlight-rtsp".into())
            .spawn(move || {
                #[cfg(windows)]
                let recovery = weak_pairing
                    .upgrade()
                    .and_then(|pairing| windows_recovery::start(&runtime, &pairing));
                while !runtime.stopping.load(Ordering::Acquire) {
                    let Some(pairing) = weak_pairing.upgrade() else {
                        break;
                    };
                    runtime.serve(&server, &pairing);
                }
                runtime.stop();
                #[cfg(windows)]
                if let Some(listener) = recovery {
                    let _ = listener.join();
                }
                drop(server);
                let _ = finished.send(());
            })?;
        // Start qualification before clients discover the host. This does not
        // acquire a display or block the HTTP and RTSP listener workers.
        sessions.pyrowave_profiles(pairing);
        sessions.standard_codec_profiles(pairing);
        Ok(sessions)
    }

    fn lock(&self) -> MutexGuard<'_, Option<Launch>> {
        self.primary.lock()
    }

    fn paused(&self) -> MutexGuard<'_, Option<Paused>> {
        self.paused
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn reap_paused_application(&self) {
        let slot = self.lock();
        let mut paused = self.paused();
        // Release expired negotiations, including their display references.
        let _ = self.additional();
        let exited = slot.is_none()
            && paused.as_mut().is_some_and(|paused| {
                paused.game.terminate_on_pause && !self.viewing(&paused.game)
                    || paused
                        .running
                        .as_mut()
                        .and_then(|app| app.poll_exit())
                        .is_some()
            });
        let game = if exited { paused.take() } else { None };
        drop(paused);
        drop(slot);
        drop(game);
    }

    #[cfg(test)]
    pub(crate) fn current_app(&self) -> Option<u32> {
        self.current_app_for(None)
    }

    pub(crate) fn visible_game(&self, cert: &[u8]) -> Option<u32> {
        self.current_app_for(Some(cert))
    }

    fn current_app_for(&self, cert: Option<&[u8]>) -> Option<u32> {
        let slot = self.lock();
        let paused = self.paused();
        if cert.is_some_and(|cert| !self.expose_game(cert, slot.as_ref(), paused.as_ref())) {
            return None;
        }
        // Remote Input can borrow the transport while a game stays paused.
        paused
            .as_ref()
            .map(|p| p.app.as_ref().map_or(1, |a| a.id))
            .or_else(|| {
                slot.as_ref()
                    .filter(|l| l.active && !l.cancelled.load(Ordering::Acquire))
                    .map(|l| l.app.as_ref().map_or(1, |a| a.id))
            })
            .or_else(|| self.input_entry().map(|e| e.id))
    }

    pub(crate) fn frame_limiter_backend(&self) -> Option<frame_limiter::Backend> {
        let slot = self.lock();
        slot.as_ref()
            .filter(|launch| launch.active && !launch.cancelled.load(Ordering::Acquire))
            .and_then(|launch| launch.limiter_backend.get().copied())
            .or_else(|| self.paused().as_ref()?.limiter_backend.get().copied())
    }

    /// Reserve the session's network capacity for one optional calibration.
    /// Checking and setting the reservation under the launch mutex prevents a
    /// pending or active stream from racing with a new probe.
    pub(crate) fn try_calibration(&self) -> Option<CalibrationPermit<'_>> {
        let activity = self.activity.enter()?;
        let slot = self.lock();
        if slot.is_some()
            || self.console_busy()
            || !self.additional().is_empty()
            || self.paused().is_some()
            || self.stopping.load(Ordering::Acquire)
            || self.calibration_preempting.load(Ordering::Acquire)
            || self.calibration_active.swap(true, Ordering::AcqRel)
        {
            return None;
        }
        self.calibration_cancelled.store(false, Ordering::Release);
        drop(slot);
        Some(CalibrationPermit {
            sessions: self,
            _activity: activity,
        })
    }

    pub(crate) fn calibration_local_ip(&self, peer: IpAddr) -> io::Result<IpAddr> {
        local_ip(self.bind.ip(), peer)
    }

    fn stop_calibration_for_launch<'a>(
        &'a self,
        mut slot: MutexGuard<'a, Option<Launch>>,
    ) -> MutexGuard<'a, Option<Launch>> {
        if self.calibration_active.load(Ordering::Acquire) && !self.stopping.load(Ordering::Acquire)
        {
            // A diagnostic probe must never prevent a requested stream. Stop
            // it and give the bounded sender time to retire its socket.
            self.calibration_preempting.store(true, Ordering::Release);
            self.calibration_cancelled.store(true, Ordering::Release);
            let (next, wait) = self
                .retired
                .wait_timeout_while(slot, Duration::from_secs(2), |_| {
                    self.calibration_active.load(Ordering::Acquire)
                        && !self.stopping.load(Ordering::Acquire)
                })
                .unwrap_or_else(|error| error.into_inner());
            slot = next;
            if wait.timed_out() {
                let _ = self.logger.log_warning(
                    "PyroWave calibration is still retiring",
                    "The cancelled diagnostic probe did not finish promptly",
                    "The stream launch continues while the probe finishes independently",
                );
            }
            // The launch still holds the slot mutex, so a new probe cannot
            // start before the launch reserves or releases that slot.
            self.calibration_preempting.store(false, Ordering::Release);
        }
        slot
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn pyrowave_profiles(&self, _: &Pairing) -> u32 {
        // The native VideoToolbox path accepts standard codecs only.
        0
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn pyrowave_profiles(&self, pairing: &Pairing) -> u32 {
        let idle = self.lock().is_none() && self.additional().is_empty();
        self.capabilities.profiles(pairing, idle, self)
    }

    pub(crate) fn standard_codec_profiles(&self, pairing: &Pairing) -> u32 {
        let idle = self.lock().is_none() && self.additional().is_empty();
        self.standard_capabilities
            .profiles(pairing, idle, self)
            .standard
    }

    pub(crate) fn app_list(
        &self,
        pairing: &Pairing,
        profile: &client::Profile,
        certificate: &[u8],
        isolated_games: bool,
    ) -> Result<String, Failure> {
        if !profile.policy.grants().catalog() {
            let _ = self.logger.log_warning(
                "Application list restricted",
                "The paired device lacks library access",
                "The client receives only a permission notice",
            );
            return Ok(projection::list(
                profile,
                &[],
                &[],
                None,
                false,
                &self.logger,
            ));
        }
        if let Some(allowed) = pairing.greeter_client {
            if !allowed.permits(certificate) {
                return Err(Failure::Forbidden(
                    "This device has no sign-in display grant",
                ));
            }
            let grants = profile.policy.grants();
            let mut apps = Vec::new();
            if pairing.deferred_library() && grants.view() && grants.allows(access::LAUNCH) {
                match library::catalog(pairing) {
                    Ok(saved) => apps = saved,
                    Err(_) => {
                        let _ = self.logger.log_warning(
                            "Sign-in Library unavailable",
                            "The saved catalog could not be read",
                            "Desktop remains available",
                        );
                    }
                }
                apps.retain(|app| app.sign_in_eligible(pairing));
                if profile.catalog.saved_order {
                    apps.sort_by_key(|app| app.order);
                }
            }
            return Ok(library::xml(&apps, false));
        }
        // A 10-bit encoder alone does not prove that this display can
        // present HDR. Unknown connector capabilities leave the claim off.
        #[cfg(target_os = "linux")]
        let hdr_supported = self.pyrowave_profiles(pairing) & 0x0600_0000 != 0
            && pairing
                .virtual_screen()
                .session_source()
                .is_ok_and(hdr_edid::supports);
        #[cfg(target_os = "macos")]
        let hdr_supported = false;
        #[cfg(windows)]
        let hdr_supported = self
            .standard_capabilities
            .profiles(
                pairing,
                self.lock().is_none() && self.additional().is_empty(),
                self,
            )
            .hdr
            != 0;
        let mut apps = match library::catalog(pairing) {
            Ok(apps) => apps,
            Err(_) => {
                let _ = self.logger.log_warning(
                    "Moonlight Library is unavailable",
                    "The local application catalog could not be read",
                    "Desktop remains available while configured applications are omitted",
                );
                Vec::new()
            }
        };
        if isolated_games {
            // Only ordinary launch targets can be sent to a desktop worker.
            // In particular, do not project a second copy of the running console app.
            apps.retain(|app| client_library::game(pairing, app));
            if !profile.active {
                return Ok(library::xml(&apps, hdr_supported));
            }
            if profile.catalog.saved_order {
                apps.sort_by_key(|app| app.order);
            }
            let mut entries = vec![profile.desktop()];
            entries.extend(apps.iter().map(library::App::entry));
            return Ok(projection::list(
                profile,
                &entries,
                &apps,
                None,
                hdr_supported,
                &self.logger,
            ));
        }
        let record = pairing.device_record(certificate)?;
        let permits = |op: &str| pairing.protocol.permits(&record, op);
        let buttons = &pairing.protocol.buttons;
        let (mut catalog, lifetime) = self.session_facts(
            certificate,
            profile,
            buttons,
            permits(protocol::operations::RESUME),
        );
        catalog.hidden = crate::catalog_store::hidden_controls(pairing.host.records.as_ref(),buttons)
            .unwrap_or_else(|_| {
                let _ = self.logger.log_warning(
                    "Remote session visibility could not be read",
                    "The library store did not return the removed system apps",
                    "New Remote Input and Remote Monitor tiles are omitted until the next successful refresh",
                );
                buttons.launchers().map(|(_,b)|b.action).collect()
            });
        #[cfg(target_os = "macos")]
        if !catalog.hidden.contains(&protocol::SessionAction::Monitor) {
            catalog.hidden.push(protocol::SessionAction::Monitor);
        }
        if cfg!(target_os = "macos")
            || catalog.monitor
            || catalog.input
            || !catalog.view
            || !catalog.launch
            || !permits(protocol::operations::LAUNCH)
        {
            apps.retain(|app| app.monitor_overrides.is_none());
        }
        let (
            protocol::SessionMenu {
                entries: controls,
                leading,
            },
            copy,
        ) = self.session_controls(pairing, &catalog, lifetime, profile, &apps, permits);
        apps.retain(|app| app.visible_in_catalog(buttons));
        let (mut result, offset) = if profile.active {
            if profile.catalog.saved_order {
                apps.sort_by_key(|a| a.order);
            }
            let mut entries =
                compatibility::entries(profile, &apps, compatibility::virtual_ready(pairing));
            // A deliberately enabled legacy dialect keeps its wire aliases.
            // Even a hidden Core tile must never appear to select a legacy role.
            for entry in &mut entries {
                if profile.catalog.tiles.iter().any(|t| t.entry.id == entry.id)
                    && (buttons.reserved_title(&entry.name)
                        || controls.iter().any(|c| c.name.trim() == entry.name))
                {
                    entry.name.push_str(" (compatibility)");
                }
            }
            (
                projection::list(
                    profile,
                    &entries,
                    &apps,
                    self.visible_game(certificate),
                    hdr_supported,
                    &self.logger,
                ),
                entries.len(),
            )
        } else {
            apps.retain(|app| !app.preset);
            (library::xml(&apps, hdr_supported), apps.len() + 1)
        };
        if !controls.is_empty() {
            let page = protocol::Page {
                offset,
                total: offset + controls.len(),
                entries: controls,
                hdr: hdr_supported,
                ..Default::default()
            };
            if let Some(xml) = pairing
                .protocol
                .session_menu()
                .and_then(|provider| provider.call(protocol::PAGE, &page))
                .and_then(|rows| projection::page_xml(&page, rows, Some((leading, &result))))
            {
                result = xml;
                if let Some(tile) = copy {
                    self.remote.remember(certificate_id(certificate), tile);
                }
            } else {
                let _ = self.logger.log_warning(
                    "Session controls could not be listed",
                    "The provider returned no complete catalog page",
                    "The client can still select the ordinary applications",
                );
            }
        }
        Ok(result)
    }

    pub(crate) fn app_cover(
        &self,
        pairing: &Pairing,
        target: &compatibility::Target,
        profile: &client::Profile,
    ) -> Result<Option<crate::artwork::Cover>, Failure> {
        if pairing.greeter_client.is_some() {
            let grants = profile.policy.grants();
            if !grants.view()
                || !grants.allows(access::LAUNCH)
                || target.control.is_some()
                || target.special.is_some()
            {
                return Ok(None);
            }
            return match library::find_app(pairing, target.id)? {
                Some(app) if app.sign_in_eligible(pairing) => {
                    Ok(crate::artwork::resolve(pairing, &app.cover)?)
                }
                _ => Ok(None),
            };
        }
        if target.control == Some(protocol::SessionAction::RunningGame) {
            if let Some(app) = library::find_app(pairing, target.id)?
                && let Some(cover) = crate::artwork::resolve(pairing, &app.cover)?
            {
                return Ok(Some(cover));
            }
            return Ok(pairing.protocol.session_menu().and_then(|p| {
                projection::provider_cover(
                    p,
                    pairing
                        .protocol
                        .buttons
                        .button(protocol::SessionAction::RunningGame)?
                        .entry
                        .id,
                    &self.logger,
                )
            }));
        }
        if target.control.is_some() {
            return Ok(pairing
                .protocol
                .session_menu()
                .and_then(|p| projection::provider_cover(p, target.id, &self.logger)));
        }
        if profile.active && (target.id == 1 || target.special.is_some()) {
            return Ok(projection::cover(profile, target.id, &self.logger));
        }
        match library::find_app(pairing, target.id)?
            .filter(|app| profile.catalog.include_presets || !app.preset)
        {
            Some(app) if app.monitor_overrides.is_some() => Ok(crate::artwork::resolve(
                pairing, &app.cover,
            )?
            .or_else(|| monitor_cover(pairing))),
            Some(app) => Ok(crate::artwork::resolve(pairing, &app.cover)?),
            None => Ok(None),
        }
    }

    pub(crate) fn reserve(
        self: &Arc<Self>,
        pairing: &Pairing,
        peer: IpAddr,
        certificate: &[u8],
        fields: &BTreeMap<std::borrow::Cow<'_, str>, std::borrow::Cow<'_, str>>,
        wire_resume: bool,
        request_context: &client::hooks::RequestContext,
    ) -> Result<LaunchReply, Failure> {
        use protocol::hooks::{Outcome, Stage};
        use selection::Role;
        let _admission = pairing
            .activity
            .enter()
            .ok_or(Failure::StreamCapacity("Host is retiring"))?;
        if pairing.handoff.as_ref().is_some_and(|h| !h.admitting()) {
            return Err(Failure::Forbidden(
                "Console handoff already owns this stream",
            ));
        }
        pairing.authorize_launch(certificate, || Ok(()))?;
        if pairing
            .greeter_client
            .is_some_and(|allowed| !allowed.permits(certificate))
        {
            return Err(Failure::Forbidden(
                "This device has no sign-in display grant",
            ));
        }
        let exclusive = pairing.extensions.exclusive(fields)?;
        if self.parallel
            != pairing
                .extensions
                .parallel
                .is_some_and(|b| fields.contains_key(b.selector))
        {
            return Err(Failure::StreamTargetUnavailable(
                "The selected target does not own this channel",
            ));
        }
        self.reap_paused_application();
        let path = if wire_resume { "/resume" } else { "/launch" };
        let client = launch_requirement(
            &self.logger,
            "Paired client permissions",
            "The host could not verify the stored client policy",
            || {
                pairing.request_client(Some(certificate), path, |name| {
                    fields.get(name).map(|v| v.as_ref())
                })
            },
        )?;
        let provider = client
            .profile
            .provider
            .as_ref()
            .map_or("standard", |provider| provider.owner.as_str());
        let device = if client.name.trim().is_empty() {
            "unnamed"
        } else {
            &client.name
        };
        let _ = self.logger.info(format!(
            "Moonlight connection #{}: paired device={:?} from {peer}; protocol provider={provider}",
            request_context.log_id(), device.chars().take(80).collect::<String>()
        ));
        let owner = certificate_id(certificate);
        let select = |client: &client::Client| {
            if !client.current(pairing)? {
                let access = pairing
                    .protocol
                    .grants(&pairing.device_record(certificate)?);
                if !access.view() || (!wire_resume && !access.allows(access::LAUNCH)) {
                    return Err(Failure::Forbidden(
                        "The saved stream permission was withdrawn before launch",
                    ));
                }
                return Err(Failure::StreamTargetUnavailable(
                    "The selected application policy changed during launch",
                ));
            }
            self.select(
                pairing,
                &client.profile,
                fields,
                owner,
                wire_resume,
                exclusive,
            )
        };
        use selection::{Intent, Reservation};
        let request = Reservation {
            pairing,
            peer,
            fields,
            wire_resume,
            owner,
        };
        let intent = pairing.authorize_launch(certificate, || {
            Ok(match select(&client)? {
                Intent::Stream(selected) => {
                    Intent::Stream(client_plan::Preview::new(&client, &selected, fields))
                }
                Intent::Close(target) => Intent::Close(target),
            })
        })?;
        let mut preview = match intent {
            Intent::Stream(preview) => preview,
            Intent::Close(target) => {
                let message = target.message();
                self.close_selected(pairing, certificate, &client, target, request_context)?;
                return Err(Failure::Terminated(message));
            }
        };
        let mut event = client::hooks::Observation::begin(
            pairing,
            request_context,
            match preview.role {
                Role::Join | Role::Resume => protocol::operations::RESUME,
                Role::RemoteInput | Role::Remote(remote::Role::Input) => {
                    protocol::operations::INPUT
                }
                Role::Remote(remote::Role::Monitor(_)) if preview.monitor_resume => {
                    protocol::operations::RESUME
                }
                Role::Remote(remote::Role::Monitor(_)) | Role::Launch => {
                    protocol::operations::LAUNCH
                }
            },
            true,
        );
        let hooks = pairing.protocol.hooks.enabled();
        let result = (|| {
            if hooks {
                event.verified(certificate, pairing.connected(certificate));
                event.check(Stage::BeforeLaunch, Some(preview.facts.app.id))?;
            }
            let plan = match preview.role {
                Role::Remote(remote::Role::Monitor(_)) => {
                    client_plan::monitor_plan(pairing, &client, &preview.facts, &self.logger)
                }
                Role::Remote(remote::Role::Input) => protocol::Plan::default(),
                _ => client_plan::propose(&client.profile, &preview.facts, &self.logger),
            };
            event.revalidate()?;
            if let Some(target) = preview.replacement.take() {
                #[cfg(target_os = "macos")]
                if display_request::needs_virtual(&preview.facts, &plan) {
                    return Err(Failure::StreamTargetUnavailable(
                        "Replacing this application requires a private or virtual display",
                    ));
                }
                self.close_selected(pairing, certificate, &client, target, request_context)?;
                event.revalidate()?;
            }
            // No plugin runs under either the stream registration or the
            // channel mutex. Re-read the pin, policy, target and lifetime.
            pairing.extensions.exclusive(fields)?;
            pairing.authorize_launch(certificate, || {
                let Intent::Stream(selected) = select(&client)? else {
                    return Err(Failure::StreamTargetUnavailable(
                        "The selected operation changed before launch",
                    ));
                };
                if !preview.matches(&client_plan::Preview::new(&client, &selected, fields)) {
                    return Err(Failure::StreamTargetUnavailable(
                        "The selected session changed before launch",
                    ));
                }
                self.commit_launch(
                    request,
                    client,
                    selected,
                    preview.facts,
                    plan,
                    request_context.log_id(),
                )
            })
        })();
        if hooks {
            event.finish(
                Stage::AfterLaunch,
                match &result {
                    Ok(_) | Err(Failure::Terminated(_)) => Outcome::Completed,
                    Err(Failure::Deny(..) | Failure::Forbidden(_)) => Outcome::Denied,
                    Err(_) => Outcome::Failed,
                },
            );
        }
        result
    }

    fn commit_launch(
        self: &Arc<Self>,
        request: selection::Reservation<'_, '_>,
        client: client::Client,
        selected: selection::Selection<'_>,
        facts: protocol::Launch,
        plan: protocol::Plan,
        attempt: u64,
    ) -> Result<LaunchReply, Failure> {
        let selection::Reservation {
            pairing,
            peer,
            fields,
            wire_resume,
            owner,
        } = request;
        let grants = client.profile.policy.grants();
        let selection::Selection {
            mut slot,
            mut app,
            mut game,
            source,
            shared_display,
            limiter_backend,
            role,
            mode,
            #[cfg(windows)]
            client_virtual,
            key,
            key_id,
            ..
        } = selected;
        use selection::Role;
        if pairing.greeter_client.is_some()
            && (!matches!(
                (wire_resume, role),
                (false, Role::Launch) | (true, Role::Resume)
            ) || app.as_ref().is_some_and(|app| {
                !grants.catalog() || !app.sign_in_eligible(pairing) || app.sign_in_record.is_none()
            }) || source.is_some())
        {
            return Err(Failure::Forbidden("Only the sign-in desktop is available"));
        }
        let joining = role == Role::Join;
        let remote_role = match role {
            Role::Remote(kind) => Some(kind),
            _ => None,
        };
        let input_only = role == Role::RemoteInput || remote_role == Some(remote::Role::Input);
        let extra = input_only || joining || remote_role.is_some();
        let resume = matches!(role, Role::Resume | Role::Join);
        if !resume && app.is_none() {
            game.desktop_uuid.clone_from(&facts.app.uuid);
        }
        // This signals that the client can use a 10-bit HDR-capable profile;
        // the selected display and captured frame determine whether output is PQ.
        let preference = |name: &str, outcome| {
            launch_preference(
                fields.get(name).map(|value| value.as_ref()),
                &self.logger,
                outcome,
            )
        };
        let client_hdr = preference(
            "hdrMode",
            "The host uses the default HDR preference and saved display policy",
        )
        .unwrap_or(false);
        let settings = launch_requirement(
            &self.logger,
            "Committed host configuration",
            "The host could not verify the saved launch and display policies",
            || pairing.config.snapshot(),
        )?;
        #[cfg(target_os = "macos")]
        let macos_output = if input_only {
            None
        } else {
            display_request::macos_output(
                &settings.value,
                app.as_ref().map(|app| &app.display),
                display_request::needs_virtual(&facts, &plan),
            )?
        };
        let global_prep = if pairing.greeter_client.is_some() || resume {
            Vec::new()
        } else {
            library::launch_prep(&settings.value, app.as_ref())?
        };
        let hdr_requested = effective_hdr_request(
            client_hdr,
            settings
                .value
                .option("dd_hdr_request_override")
                .and_then(serde_json::Value::as_str),
        );
        if hdr_requested != client_hdr {
            let _ = self.logger.log_warning(
                "Moonlight HDR request was overridden",
                "The saved HDR request policy differs from the client's preference",
                "The host applies the saved display preference when the negotiated format supports it",
            );
        }
        // The calibration wait releases the launch mutex. Recheck both
        // service and ownership before touching the shared media sockets.
        slot = self.stop_calibration_for_launch(slot);
        if self.stopping.load(Ordering::Acquire) {
            return Err(Failure::StreamTargetUnavailable(
                "The host is shutting down its Desktop service",
            ));
        }
        if self.console_busy()
            || !extra && (slot.is_some() || !resume && self.paused().is_some())
            || source
                .as_ref()
                .is_some_and(|source| source.strong_count() == 0)
        {
            return Err(Failure::StreamCapacity(
                "The desktop reservation changed before the launch could start",
            ));
        }
        let channel = self.allocate_channel(peer, owner, extra, remote_role)?;
        launch_requirement(
            &self.logger,
            "Reserved Moonlight media sockets",
            "The host could not clear previous traffic from the negotiated media ports",
            || channel.sockets.discard_queued(),
        )?;
        let local = launch_requirement(
            &self.logger,
            "Routed RTSP endpoint",
            "The host could not determine its local address for the paired client",
            || local_ip(self.bind.ip(), peer),
        )?;
        let crypto = launch_requirement(
            &self.logger,
            "Authenticated RTSP transport",
            "The host could not initialize encryption with the negotiated session key",
            || Envelope::new(&key),
        )?;
        // A plugin may keep history across host restarts. Give its opaque
        // PLAY handle a fresh seed independent of all transport tokens.
        let mut seeds = [[0; 24]; 2];
        launch_requirement(
            &self.logger,
            "Fresh Moonlight launch tokens",
            "The host could not generate new session and probe tokens",
            || rand::fill(seeds.as_flattened_mut()),
        )?;
        let [nonce, play_nonce] = seeds;
        let generation = Arc::new(AtomicBool::new(false));
        let mut stream_settings = StreamSettings::read(
            Some(&settings.value),
            &self.logger,
            preference(
                "localAudioPlayMode",
                "The host uses its default local audio playback policy",
            )
            .unwrap_or(false),
        );
        #[cfg(target_os = "macos")]
        {
            stream_settings.macos_output = macos_output;
        }
        if pairing.greeter_client.is_some() {
            stream_settings.audio = false;
            stream_settings.controller = false;
        } else if input_only {
            stream_settings.audio = false;
        } else if let Some(remote::Role::Monitor(monitor)) = remote_role {
            stream_settings.local_audio = true;
            if monitor.policy.mute {
                stream_settings.audio = false;
            }
        } else if joining && let Some(primary) = slot.as_ref() {
            stream_settings.local_audio = primary.stream_settings.local_audio;
            stream_settings
                .sink
                .clone_from(&primary.stream_settings.sink);
        }
        if !grants.allows(access::CONTROLLER) && stream_settings.controller {
            let _ = self.logger.log_warning(
                "Controller input restricted",
                "The pairing does not grant controller input",
                "The host keeps other permitted input devices available",
            );
            // Keep the host capability so a live grant can restore this input.
            // Every control event checks the current per-client permission.
        }
        let mut session =
            crate::client::stream::Session::for_play(client, generation.clone(), play_nonce);
        // A monitor borrows the display lease, never the application's
        // lifetime or its authority to launch commands.
        session.source = source.filter(|_| remote_role.is_none());
        session.playback = game.playback.clone();
        session.input_only = input_only;
        session.remote = remote_role;
        self.configure_session(
            &mut session,
            app.as_mut(),
            fields,
            &facts,
            plan,
            (hdr_requested, stream_settings.local_audio),
        );
        if pairing.greeter_client.is_some() {
            // An app selection is only an intent until the verified desktop
            // takes over. Disconnect/reconnect must not execute state hooks.
            session.client_commands = false;
            session.terminate_on_pause = false;
            session.state_commands.clear();
        }
        let profile = &session.client.profile;
        stream_settings.controller = !profile.view_only()
            && client::policy::gamepad_enabled(
                session.gamepad,
                stream_settings.controller,
                &self.logger,
            );
        #[cfg(target_os = "macos")]
        {
            if preference("gcpersist", "Controller retention is unavailable on macOS") == Some(true)
            {
                let _ = self.logger.log_warning(
                    "Controller retention unavailable",
                    "macOS USB/IP gamepads belong to a single connection",
                    "Each connection releases its controllers on disconnect",
                );
            }
            if stream_settings.controller
                && !streaming_host_input_devices::usbip::macusbip_available()
            {
                stream_settings.controller = false;
                if grants.allows(access::CONTROLLER) {
                    let _ = self.logger.log_warning(
                        "Controller input unavailable",
                        "The signed MacUSBIP receiver is unavailable",
                        "The session keeps supported keyboard and pointer input available",
                    );
                }
            }
            if stream_settings.controller {
                session.mac_gamepad = input::macusbip::for_launch(
                    session.gamepad,
                    settings.value.option("gamepad").and_then(|v| v.as_str()),
                    settings
                        .value
                        .option("macos_xbox_gamecontroller")
                        .and_then(|v| v.as_bool())
                        == Some(true),
                    &self.logger,
                );
            }
            session.disabled_desktop_inputs =
                access::disabled_desktop_inputs(Some(&settings.value));
        }
        session.controller_enabled = stream_settings.controller;
        session.parallel_display = self.parallel;
        #[cfg(windows)]
        {
            session.disabled_desktop_inputs =
                access::disabled_desktop_inputs(Some(&settings.value));
            if grants.allows(session.disabled_desktop_inputs) {
                let _ = self.logger.log_warning(
                    "Windows desktop input restricted",
                    "The host disabled one or more devices granted to this client",
                    "The session ignores input from those devices and keeps the enabled devices available",
                );
            }
            if session.grants().allows(access::KEYBOARD | access::MOUSE)
                && !matches!(
                    settings
                        .value
                        .option("keyboard_mouse_backend")
                        .and_then(|v| v.as_str()),
                    Some("auto" | "sendinput")
                )
            {
                let _ = self.logger.log_warning(
                    "Windows keyboard and mouse provider unavailable",
                    "The configured backend has no desktop input provider in this build",
                    "The host uses Windows SendInput for keyboard and relative pointer events",
                );
            }
            // Replacement providers need the same launch preference, not a
            // second device. Device creation remains gated at input binding.
            if session.controller_enabled {
                session.windows_gamepad = WindowsGamepad::for_launch(
                    session.gamepad,
                    &settings.value,
                    fields.get("psmap").map(|value| value.as_ref()),
                    fields.get("ds5map").map(|value| value.as_ref()),
                    &self.logger,
                );
            }
        }
        if session.controller_enabled
            && profile.suppress_rumble
            && grants.allows(access::CONTROLLER)
        {
            let _ = self.logger.log_warning(
                "Controller rumble disabled",
                "The operator setting disables ordinary motor feedback",
                "The client receives other supported controller effects without rumble",
            );
        }
        let mut negotiation = Negotiator::new(mode, channel.ports, nonce);
        negotiation.delivery_reports = pairing.extensions.managed_desktop && peer.is_loopback();
        negotiation.set_rates(std::mem::take(&mut session.rates));
        negotiation.channels = session.channels.clone();
        if profile.direct_pointers
            && session.grants().allows(access::PEN | access::TOUCH)
            && input::direct::available()
        {
            negotiation.enable_direct_pointers();
        }
        negotiation.set_hdr_requested(hdr_requested);
        if hdr_requested && !input_only && remote_role.is_none() {
            negotiation.rtx_hdr = app
                .as_ref()
                .and_then(|app| hdr_request::request(app, &settings.value, &self.logger));
        }
        negotiation.set_audio_enabled(stream_settings.audio);
        negotiation.set_host_link_bps(routed_link::routed_link_bps(local, peer));
        // The launch pins the same already-qualified profiles as discovery.
        // Never start a new GPU probe while a launch owns the slot.
        #[cfg(not(target_os = "macos"))]
        if !input_only {
            negotiation.set_pyrowave_profiles(self.capabilities.profiles(pairing, false, self));
        }
        negotiation.set_standard_codec_profiles(
            self.standard_capabilities
                .profiles(pairing, false, self)
                .standard,
        );
        let limiter =
            if pairing.greeter_client.is_some() || resume || input_only || remote_role.is_some() {
                None
            } else {
                frame_limiter::Policy::read(
                    &settings.value,
                    app.as_ref().and_then(|app| app.limiter_overrides.as_ref()),
                )
            };
        #[cfg(windows)]
        let display_policy = windows_display::Policy::read(
            &settings.value,
            app.as_ref().map(|app| &app.display),
            session
                .plan
                .as_ref()
                .map_or(client_virtual, |p| p.virtual_display),
        )
        .with_isolation(
            session.plan.as_ref().is_some_and(|plan| plan.isolate),
            &self.logger,
        );
        #[cfg(windows)]
        let mut display_policy = if pairing.greeter_client.is_some() {
            display_policy.sign_in()
        } else if let Some(output) = &pairing.extensions.remote_output {
            display_policy.remote_desktop(output.clone())
        } else if self.parallel || session.remote_monitor().is_some() {
            display_policy.private_monitor()
        } else {
            display_policy
        };
        #[cfg(target_os = "linux")]
        let managed = role == Role::Launch && pairing.display.manages_screen();
        #[cfg(windows)]
        let managed = role == Role::Launch
            && matches!(display_policy.virtual_route,
            Some(streaming_host_display_engine::windows::virtual_display::Selection::Create |
                 streaming_host_display_engine::windows::virtual_display::Selection::CreateExclusive |
                 streaming_host_display_engine::windows::virtual_display::Selection::CreateIsolated));
        #[cfg(not(target_os = "macos"))]
        let shared_display = if managed {
            #[cfg(windows)]
            let device = session.device_monitor(&display_policy);
            #[cfg(target_os = "linux")]
            let device = true;
            match self.game_display(owner, &settings.value, device) {
                #[cfg(windows)]
                Err(Failure::StreamCapacity(cause)) if !display_policy.virtual_required => {
                    let _ = self.logger.log_warning(
                        "Automatic virtual display selection is unavailable",
                        cause,
                        "The application tries the normal physical display route without using another client's monitor",
                    );
                    display_policy.virtual_route = None;
                    None
                }
                result => result?,
            }
        } else {
            shared_display
        };
        game.terminate_on_pause |= session.terminate_on_pause;
        let force_player_one = preference(
            "gcpersist",
            "The host keeps the existing player-one retention policy",
        );
        // The retained route opens a built-in device before input hooks run.
        // A replacement owns its whole lifetime, including resume.
        #[cfg(any(windows, test))]
        let force_player_one = if pairing.extensions.replaces_gamepads() {
            if force_player_one == Some(true) {
                let _ = self.logger.log_warning(
                    "Persistent player one is unavailable",
                    "The selected controller provider manages device lifetime",
                    "The stream uses only the selected provider's controllers",
                );
            }
            Some(false)
        } else {
            force_player_one
        };
        let app_label = app.as_ref().map_or_else(
            || "desktop".to_owned(),
            |app| {
                format!(
                    "{:?} (id={})",
                    app.name.chars().take(100).collect::<String>(),
                    app.id
                )
            },
        );
        let launch = Launch {
            activity: pairing
                .activity
                .enter()
                .ok_or(Failure::StreamCapacity("Host is retiring"))?,
            attempt,
            game,
            display: shared_display,
            authority: None,
            extension: Some(Arc::new(session)),
            owner,
            peer,
            expires: Instant::now() + LAUNCH_TIMEOUT,
            cancelled: generation.clone(),
            key,
            key_id,
            crypto: Arc::new(Mutex::new(crypto)),
            negotiation,
            sockets: Some(channel.sockets.clone()),
            active: false,
            resume: role == Role::Resume,
            #[cfg(not(target_os = "macos"))]
            force_player_one,
            app,
            global_prep,
            stream_settings,
            #[cfg(windows)]
            display_policy,
            limiter,
            limiter_backend,
        };
        self.remote.clear_confirmation(owner);
        if remote_role == Some(remote::Role::Input) {
            // Only retire a retry's predecessor once its replacement is fully
            // authorized and owns a complete set of independent sockets.
            self.stop_remote(owner, protocol::SessionAction::DisconnectInput);
        }
        if extra {
            self.publish_channel(channel.clone(), launch);
        } else {
            *slot = Some(launch);
        }
        let [audio, video, control] = channel.ports;
        let _ = self.logger.info(format!("Moonlight connection #{attempt}: reserved {app_label} {}x{} at {} fps; waiting for RTSP OPTIONS on TCP {}; UDP audio={audio} video={video} control={control}", mode.width, mode.height, mode.fps, self.rtsp_port));
        let url = SocketAddr::new(local, self.rtsp_port);
        let result = if wire_resume { "resume" } else { "gamesession" };
        Ok(LaunchReply {
            xml: format!("<{result}>1</{result}><sessionUrl0>rtspenc://{url}</sessionUrl0>"),
            rollback: Some((Arc::downgrade(&channel), generation)),
            #[cfg(any(windows, target_os = "linux", test))]
            worker: None,
        })
    }

    pub(crate) fn revoke(&self, certificate: &[u8]) {
        // Pairing::forget serializes this against new reservations. Apply
        // the same audited, generation-bound withdrawal as a grant edit.
        self.update_access(certificate, false, access::Grants(0));
        let owner = certificate_id(certificate);
        let slot = self.lock();
        let mut paused = self.paused();
        let game = match paused.as_mut() {
            Some(game) if game.owner == Some(owner) && self.viewing(&game.game) => {
                // The removed device can no longer own this retained game.
                // A different viewer still has an authorized live stream.
                game.owner = None;
                None
            }
            Some(game) if game.owner == Some(owner) => paused.take(),
            _ => None,
        };
        drop(paused);
        drop(slot);
        drop(game);
    }

    pub(crate) fn shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
        self.stop();
        let completion = self
            .finished
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if completion
            .recv_timeout(streaming_host_services::plugin_cleanup::CLEANUP_GRACE)
            .is_err()
        {
            let _ = self.logger.log_warning("Moonlight listener retirement is still pending", "An RTSP exchange or media preparation outlasted the retirement deadline", "The host continues shutdown and the listener releases its socket when the in-flight operation returns");
        }
        // Allow one encoder startup timeout across both desktop targets and
        // both codec families. No new qualifications may start after stop.
        if !self.probes.retire(Duration::from_secs(5)) {
            let _ = self.logger.log_warning(
                "Encoder discovery is still retiring",
                "An encoder probe outlasted the shutdown deadline",
                "The host continues shutdown while the outstanding probe finishes separately",
            );
        }
    }

    fn stop(&self) {
        self.calibration_cancelled.store(true, Ordering::Release);
        let mut slot = self.lock();
        self.cancel_console_start();
        for channel in self.additional() {
            cancel_launch(&mut channel.lock());
        }
        let game = self.paused().take();
        self.remote.clear();
        if let Some(launch) = slot.take() {
            launch.cancelled.store(true, Ordering::Release);
        }
        self.retired.notify_all();
        drop(slot);
        drop(game);
    }

    fn serve(self: &Arc<Self>, server: &GovernedRtspServer, pairing: &Arc<Pairing>) {
        let captured_launch = RefCell::new(None);
        let connection = std::cell::Cell::new(None);
        match server.serve_exchange(
            |peer| {
                let channel = self.pending_channel(peer.ip())?;
                let slot = channel.lock();
                let launch = pending_launch(slot.as_ref(), peer.ip())?;
                connection.set(Some(launch.attempt));
                captured_launch.replace(Some((channel.clone(), launch.cancelled.clone())));
                Ok(Box::new(SharedEnvelope(launch.crypto.clone())))
            },
            |peer, request, admission| {
                let (channel, generation) =
                    captured_launch.take().expect("codec selected a launch");
                self.exchange(pairing, peer.ip(), channel, generation, request, admission)
            },
        ) {
            Ok(false) => {
                self.reap_paused_application();
                thread::sleep(Duration::from_millis(5));
            }
            Ok(true) => {}
            Err(error) => {
                let (reason, audit_id) = match error {
                    NetworkError::Denied { reason, audit_id } => {
                        (crate::network_denial_message(reason), audit_id)
                    }
                    NetworkError::Io { source, audit_id } => (
                        format!("RTSP transport I/O failed ({})", source.kind()),
                        audit_id,
                    ),
                };
                let reason = match connection.get() {
                    Some(id) => format!("Connection #{id}: {reason}"),
                    None => format!("RTSP exchange not associated with a launch: {reason}"),
                };
                let mut warning = Warning::new(
                    "Moonlight RTSP exchange did not complete",
                    &reason,
                    "The host closed the transaction socket",
                )
                .for_operation("moonlight.rtsp", FailureAction::FailOperation);
                warning.audit_id = Some(audit_id);
                let _ = self.logger.record_warning(warning);
            }
        }
    }

    fn exchange(
        self: &Arc<Self>,
        pairing: &Arc<Pairing>,
        peer: IpAddr,
        channel: Arc<Channel>,
        generation: Arc<AtomicBool>,
        request: &RtspRequest,
        admission: ManagedTarget,
    ) -> Result<RtspExchangeReply, RtspRefusal> {
        #[cfg(windows)]
        let (display_policy, activity);
        let player_one;
        let primary = Arc::ptr_eq(&channel, &self.primary);
        let (
            response,
            config,
            key,
            app,
            global_prep,
            key_id,
            stream_settings,
            expires,
            resume_display,
            resuming,
            retained_id,
            extension,
            limiter,
            limiter_backend,
            target_receipt,
            claim,
        ) = {
            let mut slot = channel.lock();
            let launch = pending_launch(slot.as_ref(), peer)?;
            if !Arc::ptr_eq(&launch.cancelled, &generation) {
                return Err(RtspRefusal::Unauthorized(
                    "The authenticated launch was replaced",
                ));
            }
            let launch = slot.as_mut().expect("verified pending launch");
            if launch
                .extension
                .as_ref()
                .is_some_and(|s| s.source_retired())
            {
                let claim = PlayClaim::take(self, &channel, launch);
                return Ok(claim.refusal(RtspRefusal::Unauthorized(
                    "The authorized application has retired",
                )));
            }
            let attempt = launch.attempt;
            let reply = match launch
                .negotiation
                .advance(request, &self.logger)
                .inspect_err(|failure| {
                    let reason = match failure {
                        RtspRefusal::Unauthorized(s)
                        | RtspRefusal::Invalid(s)
                        | RtspRefusal::EncryptionRequired(s)
                        | RtspRefusal::IncompatibleProfile(s) => *s,
                        _ => "RTSP negotiation did not advance",
                    };
                    let _ = self.logger.info(format!(
                        "Moonlight connection #{attempt}: RTSP request not accepted ({}): {reason}",
                        launch.negotiation.progress()
                    ));
                }) {
                Ok(reply) => reply,
                Err(
                    failure @ (RtspRefusal::IncompatibleProfile(_)
                    | RtspRefusal::EncryptionRequired(_)),
                ) => {
                    // A correctly bound ANNOUNCE selected a wire profile the
                    // host cannot use. Stock Moonlight abandons that launch.
                    // Keep the reservation until authorization. If the cleanup
                    // worker cannot start, dropping its closure still retires it.
                    let claim = PlayClaim::take(self, &channel, launch);
                    return Ok(RtspExchangeReply::Refusal {
                        failure,
                        on_authorized: Box::new(move |_| drop(claim)),
                    });
                }
                Err(failure) => return Err(failure),
            };
            let Some(config) = reply.play else {
                let _ = self.logger.info(format!(
                    "Moonlight connection #{attempt}: RTSP {}",
                    launch.negotiation.progress()
                ));
                return Ok(RtspExchangeReply::Success(reply.response));
            };
            let paused = launch.resume.then(|| self.paused());
            let game = if let Some(paused) = &paused {
                Some(paused.as_ref().ok_or(RtspRefusal::Unauthorized(
                    "The paused session is no longer available",
                ))?)
            } else {
                None
            };
            let resume_display = game
                .and_then(|game| game.display.clone())
                .or_else(|| launch.display.clone());
            player_one = launch.player_one(primary, game.and_then(|game| game.player_one.as_ref()));
            #[cfg(windows)]
            {
                display_policy = launch.display_policy.clone();
                activity = launch.game.activity.clone();
            }
            (
                reply.response,
                config,
                Zeroizing::new(*launch.key),
                launch.app.clone(),
                launch.global_prep.clone(),
                launch.key_id,
                launch.stream_settings.clone(),
                launch.expires,
                resume_display,
                // A new game can already hold the first monitor's lease.
                // It still needs its own application and prep commands.
                launch.resume || !primary && launch.display.is_some(),
                game.and_then(|game| game.watch.session_id())
                    .or_else(|| self.remote.session_id(launch)),
                launch.extension.clone(),
                launch.limiter.clone(),
                launch.limiter_backend.clone(),
                launch.game.target.clone(),
                PlayClaim::take(self, &channel, launch),
            )
        };
        let started = Instant::now();
        let attempt = claim.attempt;
        let _ = self.logger.info(format!("Moonlight connection #{attempt}: RTSP PLAY received; preparing {:?} {:?} {:?} at {} bps", config.video.codec, config.video.chroma, config.video.bit_depth, config.bitrate_bps));
        let deadline = expires.min(started + PLAY_PREPARATION);
        // No provider call while holding a session or registration lock.
        if target_receipt
            .as_ref()
            .is_some_and(|target| !target.current())
        {
            return Ok(claim.refusal(RtspRefusal::Unauthorized(
                "The selected launch target was withdrawn before PLAY",
            )));
        }
        if config.encoding_millihz.is_some()
            && let Some(session) = &extension
        {
            session.remember_pacing(pairing);
        }
        let scoped = pairing
            .extensions
            .for_connection(pairing, extension.as_ref(), primary);
        let (mut hooks, watch) = scoped.begin(
            config,
            &stream_settings,
            app.as_ref().map_or(1, |app| app.id),
            retained_id,
            deadline,
        );
        hooks.activity = Some(claim.activity.clone());
        hooks.connection_id = Some(attempt);
        hooks.client = extension.clone();
        #[cfg(target_os = "linux")]
        {
            hooks.linux_desktop = scoped.linux_desktop.clone();
        }
        #[cfg(any(windows, target_os = "macos"))]
        {
            hooks.desktop_input = self.desktop_input.clone();
            #[cfg(target_os = "macos")]
            {
                hooks.controller_pcm = scoped.controller_pcm.clone();
            }
        }
        claim.watch.replace(watch);
        let admission = Arc::new(admission);
        let stopped =
            || generation.load(Ordering::Acquire) || self.stopping.load(Ordering::Acquire);
        let prepared = retry_setup(
            &self.logger,
            deadline,
            || stopped() || !admission.exchange_is_pending(),
            "The media preparation worker could not start or stopped before returning a result",
            || {
                let hooks = hooks.clone();
                let (ready, preparation) = mpsc::sync_channel(1);
                let runtime = self.clone();
                let pairing = pairing.clone();
                let generation = generation.clone();
                let admission = admission.clone();
                let stream_settings = stream_settings.clone();
                let resume_display = resume_display.clone();
                let key = key.clone();
                let player_one = player_one.clone();
                #[cfg(windows)]
                let display_policy = display_policy.clone();
                thread::Builder::new()
                    .name("moonlight-prepare".into())
                    .spawn(move || {
                        let context = media::Context {
                            hooks,
                            pairing: &pairing,
                            host: &runtime.host,
                            logger: &runtime.logger,
                            cancelled: &generation,
                            stopping: &runtime.stopping,
                        };
                        #[cfg(target_os = "linux")]
                        let mut color_retry =
                            media::CaptureColorRetry::new(resume_display.as_ref());
                        let result = prepare_play(&context, &admission, deadline, |attempt| {
                            let prepared = media::prepare(
                                &context,
                                (&key, key_id),
                                config,
                                attempt,
                                (&stream_settings, player_one.clone()),
                                #[cfg(any(windows, target_os = "macos"))]
                                resume_display.as_ref(),
                                #[cfg(target_os = "linux")]
                                &mut color_retry,
                                #[cfg(windows)]
                                &display_policy,
                                deadline,
                            )?;
                            if context.stopped()
                                || !admission.exchange_is_pending()
                                || Instant::now() >= deadline
                            {
                                return Err(io::Error::from(io::ErrorKind::Interrupted).into());
                            }
                            admission.advance_exchange_preparation(
                                "The encoder did not bind to the proposed session",
                            );
                            prepared.bind_session(&context)
                        });
                        let _ = ready.send(result);
                    })
                    .ok()?;
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if stopped() || remaining.is_zero() {
                        return None;
                    }
                    match preparation.recv_timeout(remaining.min(Duration::from_millis(25))) {
                        Ok(result) => return result,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
            },
        );
        let Some(ready_session) = prepared else {
            return Ok(claim.preparation_ended(deadline));
        };
        if stopped() || !admission.exchange_is_pending() || Instant::now() >= deadline {
            return Ok(claim.preparation_ended(deadline));
        }
        #[cfg(target_os = "linux")]
        let ready_session = if pairing.greeter_client.is_some() {
            ready_session.defer_until_sign_in(pairing, app.as_ref())
        } else {
            ready_session.with_foreground(config, app.as_ref(), &self.logger)
        };
        // Reserve media execution before starting any application commands.
        // Only the worker creation is repeatable, never an application launch.
        let deadline = expires.min(started + PLAY_RESPONSE_BUDGET);
        admission.advance_exchange_preparation(
            "The host did not start a media worker before the PLAY deadline",
        );
        let start = retry_setup(
            &self.logger,
            deadline,
            stopped,
            "The host could not start the media worker",
            || {
                let hooks = hooks.clone();
                let (start, ready) =
                    mpsc::channel::<(PlayClaim, media::Ready, Option<application::Running>)>();
                let pairing = pairing.clone();
                thread::Builder::new()
                    .name("moonlight-stream".into())
                    .spawn(move || {
                        let Ok((claim, prepared, running)) = ready.recv() else {
                            return;
                        };
                        let runtime = claim.runtime.clone();
                        let generation = claim.generation.clone();
                        let context = media::Context {
                            hooks,
                            pairing: &pairing,
                            host: &runtime.host,
                            logger: &runtime.logger,
                            cancelled: &generation,
                            stopping: &runtime.stopping,
                        };
                        if !context.stopped() {
                            media::run(context, claim, peer, config, prepared, running);
                        } else {
                            drop(claim);
                        }
                    })
                    .ok()?;
                Some(start)
            },
        );
        let Some(start) = start else {
            return Ok(claim.preparation_ended(deadline));
        };
        #[cfg(not(target_os = "macos"))]
        let prepared = &ready_session.prepared;
        #[cfg(target_os = "linux")]
        if app.as_ref().is_none_or(|app| !app.has_command())
            && limiter.as_ref().is_some_and(|policy| {
                policy.requested(library::desktop().limiter_context(config.mode.fps))
            })
        {
            frame_limiter::warn(
                &self.logger,
                "The stream has no application command to receive a launch limit",
            );
        }
        #[cfg(target_os = "macos")]
        if app.is_none()
            && global_prep.is_empty()
            && limiter.as_ref().is_some_and(|policy| {
                policy.requested(library::desktop().limiter_context(config.mode.fps))
            })
        {
            frame_limiter::warn(&self.logger);
        }
        #[cfg(windows)]
        let desktop_limiter = app.is_none()
            && limiter.as_ref().is_some_and(|policy| {
                let context = streaming_host_sdk::frame_limiter::AutomaticPolicy {
                    virtual_display_active: prepared.virtual_display_active(),
                    ..library::desktop().limiter_context(config.mode.fps)
                };
                policy.requested(context)
            });
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let desktop_limiter = false;
        // The greeter never starts an application or any preparation commands.
        let running = if pairing.greeter_client.is_none()
            && !resuming
            && !extension
                .as_ref()
                .is_some_and(|s| s.input_only || s.remote.is_some())
            && (app.is_some() || !global_prep.is_empty() || desktop_limiter)
        {
            admission.begin_single_use_preparation(
                "The required application did not start before the PLAY deadline",
            );
            let mut selected = app.unwrap_or_else(library::desktop);
            if let Some(session) = &extension
                && session.plan.is_some()
            {
                selected.environment = session.environment.clone();
            }
            selected.bind_viewer(self.bind.port(), &pairing.host.id);
            if selected.hosted_viewer {
                match claim.launcher_grant(pairing) {
                    Ok(grant) => selected.launcher_grant = Some(grant),
                    Err(error) => {
                        let _ = self.logger.log_warning(
                            "Local viewer launch authorization failed",
                            "The host could not bind a private launcher identity to this active device",
                            "The requested launcher cannot start. Other applications remain available",
                        );
                        return Ok(claim.application_failed(error));
                    }
                }
                #[cfg(any(windows, target_os = "linux"))]
                match prepared
                    .local_source()
                    .and_then(|source| claim.local_viewer(source).ok())
                {
                    Some(source) => {
                        selected.local_video = Some(source);
                    }
                    None => {
                        let _ = self.logger.log_warning(
                            "Launcher local video unavailable",
                            "The console has no compatible SDR output or private frame channel",
                            "The launcher uses ordinary isolated playback",
                        );
                    }
                }
            }
            let app_id = selected.id;
            let resource = library::resource(&selected);
            let launch_plan = hooks.launch_plan();
            let provider = || {
                #[cfg(target_os = "linux")]
                let placement = if selected.has_command() {
                    match prepared.placement(deadline.min(Instant::now() + PLAY_PLACEMENT_BUDGET)) {
                        Ok(placement) => Some(placement),
                        Err(_) => {
                            let _ = self.logger.log_warning(
                                "Application window placement is unavailable",
                                "The configured display provider cannot target a launched window",
                                "The application may appear on another display",
                            );
                            None
                        }
                    }
                } else {
                    None
                };
                #[cfg(windows)]
                let placement = if selected.has_command() {
                    prepared.placement().unwrap_or_else(|error| {
                        let _ = self.logger.log_warning(
                            "Application window placement is unavailable",
                            &error.to_string(),
                            "The application may appear on another display",
                        );
                        None
                    })
                } else {
                    None
                };
                #[cfg(target_os = "macos")]
                let placement = None;
                let provider = library::Provider::new(
                    selected.clone(),
                    global_prep.clone(),
                    self.logger.clone(),
                    placement,
                )
                .with_launch_plan(launch_plan.clone())
                .with_limiter(
                    limiter.clone(),
                    config.mode.fps,
                    limiter_backend.clone(),
                );
                #[cfg(not(target_os = "macos"))]
                let provider = provider.with_pairing(pairing.clone());
                #[cfg(target_os = "linux")]
                let provider = provider.with_launch_color(prepared.launch_color());
                #[cfg(windows)]
                let provider = provider
                    .with_desktop_hooks(&scoped)
                    .with_activity(activity.clone())
                    .with_virtual_display(prepared.virtual_display_active())
                    .with_gamepad_environment(scoped.gamepad_environment(extension.as_deref()));
                provider
            };
            match application::launch_for_play_with_hooks(
                provider,
                streaming_host_sdk::application::LaunchRequest::new(app_id, generation.clone())
                    .with_stopping(self.stopping.clone()),
                self.logger.clone(),
                resource,
                deadline,
                hooks,
            ) {
                Ok(running) => Some(running),
                Err(_) if stopped() || Instant::now() >= deadline => {
                    return Ok(claim.preparation_ended(deadline));
                }
                Err(error) => return Ok(claim.application_failed(error)),
            }
        } else {
            None
        };
        if stopped() || Instant::now() >= deadline {
            return Ok(claim.preparation_ended(deadline));
        }
        if target_receipt
            .as_ref()
            .is_some_and(|target| !target.current())
        {
            return Ok(claim.refusal(RtspRefusal::Unauthorized(
                "The selected launch target was withdrawn during PLAY",
            )));
        }
        let resources = (claim, ready_session, running);
        Ok(RtspExchangeReply::AfterWrite(
            response,
            Box::new(move || {
                if !resources.0.activate() {
                    let _ = resources.0.runtime.logger.log_warning(
                        "Moonlight PLAY was cancelled during response delivery",
                        "The launch generation was retired before activation",
                        "Only the cancelled generation releases its prepared media and application",
                    );
                } else if let Err(undelivered) = start.send(resources) {
                    let (claim, _, _) = undelivered.0;
                    let _ = claim.runtime.logger.log_warning(
                        "Moonlight PLAY handoff failed",
                        "The waiting media worker stopped before receiving its session",
                        "The host releases the matching reservation and its prepared providers",
                    );
                }
            }),
        ))
    }
}

pub(crate) struct CalibrationPermit<'a> {
    _activity: crate::activity::Lease,
    sessions: &'a Sessions,
}

impl CalibrationPermit<'_> {
    pub(crate) fn cancelled(&self) -> &AtomicBool {
        &self.sessions.calibration_cancelled
    }
}

impl Drop for CalibrationPermit<'_> {
    fn drop(&mut self) {
        let _slot = self
            .sessions
            .primary
            .slot
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.sessions
            .calibration_active
            .store(false, Ordering::Release);
        self.sessions.retired.notify_all();
    }
}

/// Retry only setup work that cannot replay external application commands.
/// A worker that outlives the deadline is cancelled, never run concurrently.
fn retry_setup<T>(
    logger: &Logger,
    deadline: Instant,
    stopped: impl Fn() -> bool,
    cause: &'static str,
    mut start: impl FnMut() -> Option<T>,
) -> Option<T> {
    let mut delay = PLAY_RETRY_DELAY;
    while !stopped() && Instant::now() < deadline {
        if let Some(result) = start() {
            return Some(result);
        }
        if stopped() || Instant::now() >= deadline {
            break;
        }
        if delay == PLAY_RETRY_DELAY {
            let _ = logger.log_warning(
                "Moonlight PLAY preparation will be retried",
                cause,
                "The host retries within the original PLAY exchange",
            );
        }
        let next = deadline.min(Instant::now() + delay);
        while !stopped() && Instant::now() < next {
            thread::sleep(
                next.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(25)),
            );
        }
        delay = (delay * 2).min(PLAY_RETRY_MAX_DELAY);
    }
    None
}

fn prepare_play<T>(
    context: &media::Context<'_>,
    admission: &ManagedTarget,
    deadline: Instant,
    mut prepare: impl FnMut(&ExchangeAttempt) -> Result<T, Error>,
) -> Option<T> {
    retry_setup(
        context.logger,
        deadline,
        || context.stopped() || !admission.exchange_is_pending(),
        "The current attempt did not verify all required stream providers",
        || {
            let attempt = admission.begin_exchange_attempt(
                "The host did not finish initial media preparation for the selected desktop source",
            )?;
            prepare(&attempt).ok()
        },
    )
}

fn cancel_launch(slot: &mut Option<Launch>) -> Option<Arc<AtomicBool>> {
    let launch = slot.as_ref()?;
    launch.cancelled.store(true, Ordering::Release);
    if launch.pending() {
        *slot = None;
        None
    } else {
        Some(launch.cancelled.clone())
    }
}

/// Owns the generation and its sockets until a reply commits the transition.
struct PlayClaim {
    attempt: u64,
    watch: RefCell<extensions::Watch>,
    runtime: Arc<Sessions>,
    channel: Arc<Channel>,
    generation: Arc<AtomicBool>,
    sockets: Option<Arc<Sockets>>,
    activity: crate::activity::Lease,
}

impl PlayClaim {
    fn take(runtime: &Arc<Sessions>, channel: &Arc<Channel>, launch: &mut Launch) -> Self {
        Self {
            attempt: launch.attempt,
            watch: RefCell::default(),
            runtime: runtime.clone(),
            channel: channel.clone(),
            generation: launch.cancelled.clone(),
            activity: launch.activity.clone(),
            sockets: Some(launch.sockets.take().expect("verified pending launch")),
        }
    }

    fn bind_authority(&self, target: Arc<streaming_host_services::SharedSession>) {
        if let Some(launch) = self.channel.lock().as_mut()
            && Arc::ptr_eq(&launch.cancelled, &self.generation)
        {
            launch.authority = Some(target);
        }
    }

    fn activate(&self) -> bool {
        let mut slot = self.channel.lock();
        if let Some(launch) = slot.as_mut().filter(|launch| {
            Arc::ptr_eq(&launch.cancelled, &self.generation)
                && !launch.cancelled.load(Ordering::Acquire)
                && !self.runtime.stopping.load(Ordering::Acquire)
        }) {
            launch.active = true;
            self.watch.borrow_mut().activate();
            return true;
        }
        false
    }

    fn resume_application(
        &self,
        display: Option<&media::DisplayHold>,
    ) -> Option<application::Running> {
        let mut slot = self.channel.lock();
        let launch = slot.as_mut()?;
        if !Arc::ptr_eq(&launch.cancelled, &self.generation)
            || self.generation.load(Ordering::Acquire)
        {
            return None;
        }
        let running = if launch.resume {
            let mut game = self.runtime.paused().take()?;
            game.watch.reattach();
            game.running
        } else {
            None
        };
        #[cfg(windows)]
        if Arc::ptr_eq(&self.channel, &self.runtime.primary) {
            launch.game.activity.set_connected(true);
        }
        self.runtime.remote.connected(launch);
        launch.display = display.cloned();
        if let Some(session) = &launch.extension {
            session.connected.store(true, Ordering::Release);
        }
        self.watch.borrow_mut().connected();
        running
    }

    #[cfg(windows)]
    fn has_guests(&self) -> bool {
        Arc::ptr_eq(&self.channel, &self.runtime.primary)
            && self.channel.lock().as_ref().is_some_and(|launch| {
                Arc::ptr_eq(&launch.cancelled, &self.generation)
                    && self.runtime.viewing(&launch.game)
            })
    }

    fn retain_game(
        &self,
        running: &mut Option<application::Running>,
        display: media::DisplayHold,
        player_one: Option<input::PlayerOne>,
    ) {
        let slot = self.channel.lock();
        if let Some(launch) = slot.as_ref().filter(|launch| {
            Arc::ptr_eq(&launch.cancelled, &self.generation)
                && !self.generation.load(Ordering::Acquire)
                && !self.runtime.stopping.load(Ordering::Acquire)
        }) {
            if !Arc::ptr_eq(&self.channel, &self.runtime.primary) {
                if launch
                    .extension
                    .as_ref()
                    .is_some_and(|s| s.remote_monitor().is_some())
                {
                    self.runtime.remote.pause(launch, display, &self.watch);
                } else {
                    self.watch.borrow_mut().pause();
                }
                return;
            }
            let removed = launch.extension.as_ref().is_some_and(|s| !s.can_view());
            if (removed || launch.game.terminate_on_pause) && !self.runtime.viewing(&launch.game) {
                return;
            }
            let mut paused = self.runtime.paused();
            if paused.is_some() {
                return;
            }
            #[cfg(windows)]
            {
                launch.game.activity.set_connected(false);
            }
            let mut watch = self.watch.take();
            watch.pause();
            *paused = Some(Paused {
                _activity: launch.activity.clone(),
                game: launch.game.clone(),
                watch,
                owner: (!removed).then_some(launch.owner),
                app: launch.app.clone(),
                running: running.take(),
                mode: display.mode,
                display: Some(display),
                player_one: if removed { None } else { player_one },
                limiter_backend: launch.limiter_backend.clone(),
            });
        }
    }

    fn sockets(&self) -> &Sockets {
        self.sockets.as_deref().expect("PLAY owns media sockets")
    }

    fn finish_transport(
        self,
        finish: impl FnOnce(&Sockets) -> Result<(), Error>,
        retirement: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<(), Error> {
        let _retiring = self.activity.clone();
        let result = finish(self.sockets());
        // After the last socket operation, only the retiring providers own
        // resources. Their cleanup must not hold admission for the next launch.
        drop(self);
        if let Some(retirement) = retirement {
            retirement();
        }
        result
    }

    fn application_failed(self, error: io::Error) -> RtspExchangeReply {
        let failure = match error.kind() {
            io::ErrorKind::ResourceBusy => RtspRefusal::ApplicationResourceFenced,
            _ => RtspRefusal::ApplicationUnavailable,
        };
        self.refusal(failure)
    }

    fn preparation_ended(self, deadline: Instant) -> RtspExchangeReply {
        // Only a cancelled or already-rejected generation can leave the
        // preparation loop early. A published rejection always wins.
        let failure = if self.generation.load(Ordering::Acquire)
            || self.runtime.stopping.load(Ordering::Acquire)
        {
            RtspRefusal::LaunchEnded
        } else {
            RtspRefusal::preparation_deadline(deadline).unwrap_or(RtspRefusal::LaunchEnded)
        };
        self.refusal(failure)
    }

    fn refusal(self, failure: RtspRefusal) -> RtspExchangeReply {
        RtspExchangeReply::Refusal {
            failure,
            on_authorized: Box::new(move |action| {
                let logger = self.runtime.logger.clone();
                let attempt = self.attempt;
                self.generation.store(true, Ordering::Release);
                // Release only this generation, after authorization and before
                // the client sees the reply and can request another launch.
                drop(self);
                let mut warning = Warning::new(
                    &format!(
                        "Moonlight connection #{attempt}: RTSP negotiation could not complete"
                    ),
                    action.reason().summary(),
                    "The host releases this reservation so the client can start a new launch",
                )
                .for_operation("moonlight.rtsp", FailureAction::FailOperation);
                warning.audit_id = Some(action.audit_id().get());
                let _ = logger.record_warning(warning);
            }),
        }
    }
}

impl Drop for PlayClaim {
    fn drop(&mut self) {
        let mut slot = self.channel.lock();
        // Publish the old generation's release before a later PLAY can start.
        drop(self.watch.take());
        if slot.as_ref().is_some_and(|launch| {
            Arc::ptr_eq(&launch.cancelled, &self.generation) && !launch.pending()
        }) {
            drop(self.sockets.take());
            *slot = None;
            self.runtime.retired.notify_all();
        }
    }
}

pub(crate) fn certificate_id(certificate: &[u8]) -> [u8; 32] {
    digest::digest(&digest::SHA256, certificate)
        .as_ref()
        .try_into()
        .expect("SHA-256 size")
}

fn pending_launch(launch: Option<&Launch>, peer: IpAddr) -> Result<&Launch, RtspRefusal> {
    launch
        .filter(|launch| {
            launch.pending()
                && !launch.cancelled.load(Ordering::Acquire)
                && launch.peer == peer.to_canonical()
        })
        .ok_or(RtspRefusal::Unauthorized(
            "No authorized pending launch for the RTSP peer",
        ))
}

fn local_ip(bind: IpAddr, peer: IpAddr) -> io::Result<IpAddr> {
    if !bind.is_unspecified() {
        return Ok(bind);
    }
    let probe = UdpSocket::bind(SocketAddr::new(bind, 0))?;
    probe.connect(SocketAddr::new(peer, 9))?;
    Ok(probe.local_addr()?.ip())
}

struct Envelope {
    opener: RtspOpener,
    sealer: RtspSealer,
}

impl Envelope {
    fn new(key: &[u8; 16]) -> Result<Self, crypto::CryptoError> {
        Ok(Self {
            opener: RtspOpener::new(key, Direction::ClientToHost)?,
            sealer: RtspSealer::new(key, Direction::HostToClient)?,
        })
    }
}

struct SharedEnvelope(Arc<Mutex<Envelope>>);

impl RtspExchangeCodec for SharedEnvelope {
    fn open(&mut self, wire: &mut dyn Read) -> io::Result<Option<Vec<u8>>> {
        let mut prefix = [0; 4];
        if wire.read(&mut prefix[..1])? == 0 {
            return Ok(None);
        }
        wire.read_exact(&mut prefix[1..])
            .map_err(incomplete_envelope)?;
        let length = encrypted_rtsp_frame_length(&prefix)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
            .expect("complete length prefix");
        let mut frame = vec![0; length];
        frame[..4].copy_from_slice(&prefix);
        wire.read_exact(&mut frame[4..])
            .map_err(incomplete_envelope)?;
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let message = state
            .opener
            .open(&frame)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(Some(message.plaintext))
    }

    fn seal(&mut self, response: &[u8]) -> io::Result<Vec<u8>> {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .sealer
            .seal(response)
            .map_err(io::Error::other)
    }
}

fn incomplete_envelope(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        io::Error::new(io::ErrorKind::InvalidData, error)
    } else {
        error
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn hdr_launch_policy_parses_client_request_and_saved_override() {
        let logger = Logger::stderr("launch");
        let parse = |value| launch_preference(value, &logger, "Use the default HDR preference");
        assert_eq!(parse(None), None);
        assert_eq!(parse(Some("0")), Some(false));
        assert_eq!(parse(Some("1")), Some(true));
        assert_eq!(parse(Some("2")), None);
        assert!(!super::effective_hdr_request(false, Some("auto")));
        assert!(super::effective_hdr_request(true, Some("auto")));
        assert!(super::effective_hdr_request(false, Some("force_on")));
        assert!(!super::effective_hdr_request(true, Some("force_off")));
    }
    use super::*;
    use std::io::Write;
    use std::net::TcpStream;
    use std::num::NonZeroUsize;
    use streaming_host_network_reporting::{Condition, ReasonCode};
    use streaming_host_services::{
        Decision, FallbackAssessment, HostEvidence, MemoryAuditRecorder, Origin,
        PluginNetworkGrants, StderrEmergencyLog,
    };

    pub(super) fn sessions_fixture() -> (Arc<Sessions>, Arc<MemoryAuditRecorder>) {
        let ip = IpAddr::from([127, 0, 0, 1]);
        let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(16).unwrap()));
        let host = NetworkHost::new(audit.clone(), Arc::new(StderrEmergencyLog));
        let stopping = Arc::new(AtomicBool::new(false));
        let sessions = Arc::new(Sessions {
            activity: Default::default(),
            parallel: false,
            primary: Arc::new(Channel::new(
                Arc::new(Sockets::bind(ip, [0; 3]).unwrap()),
                [0; 3],
                Logger::stderr("PLAY fixture"),
            )),
            remote: remote::State::default(),
            additional: Mutex::default(),
            #[cfg(any(windows, target_os = "macos"))]
            desktop_input: Default::default(),
            paused: Mutex::new(None),
            console_start: Mutex::default(),
            retired: Condvar::new(),
            calibration_active: AtomicBool::new(false),
            calibration_cancelled: AtomicBool::new(false),
            calibration_preempting: AtomicBool::new(false),
            https_port: 0,
            bind: SocketAddr::new(ip, 0),
            rtsp_port: 0,
            host,
            probes: Arc::new(probes::Probes::new(stopping.clone())),
            stopping,
            logger: Logger::stderr("PLAY fixture"),
            #[cfg(not(target_os = "macos"))]
            capabilities: capability::Capabilities::default(),
            standard_capabilities: capability::standard::Standard::default(),
            finished: Mutex::new(mpsc::channel().1),
        });
        (sessions, audit)
    }

    pub(super) fn reserve_desktop(
        sessions: &Arc<Sessions>,
        pairing: &Pairing,
    ) -> Result<LaunchReply, Failure> {
        reserve_desktop_with(sessions, pairing, &[])
    }

    pub(super) fn reserve_desktop_with(
        sessions: &Arc<Sessions>,
        pairing: &Pairing,
        options: &[(&str, &str)],
    ) -> Result<LaunchReply, Failure> {
        pairing
            .host
            .trust(b"paired fixture certificate", None)
            .unwrap();
        let mut fields = BTreeMap::from([
            ("appid".into(), "1".into()),
            ("mode".into(), "1280x720x60".into()),
            ("rikey".into(), "00000000000000000000000000000000".into()),
            ("rikeyid".into(), "1".into()),
        ]);
        fields.extend(
            options
                .iter()
                .map(|&(key, value)| (key.into(), value.into())),
        );
        sessions.reserve(
            pairing,
            sessions.bind.ip(),
            b"paired fixture certificate",
            &fields,
            false,
            &crate::client::hooks::RequestContext::new(),
        )
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_reservations_require_physical_capture_and_report_only_supported_devices() {
        let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
        let (sessions, _) = sessions_fixture();
        assert!(!compatibility::virtual_ready(&pairing));
        assert_eq!(sessions.pyrowave_profiles(&pairing), 0);
        let grants = pairing.advertised_grants(access::Grants(u32::MAX), true);
        let receiver = streaming_host_input_devices::usbip::macusbip_available();
        assert_eq!(grants.allows(access::CONTROLLER), receiver);
        assert!(!grants.allows(access::TOUCH | access::PEN));
        assert!(grants.view() && grants.catalog());
        if !streaming_host_input_devices::desktop_input_available() {
            assert!(!grants.allows(access::KEYBOARD | access::MOUSE));
        }

        assert!(matches!(
            reserve_desktop_with(&sessions, &pairing, &[("virtualDisplay", "1")]),
            Err(Failure::StreamTargetUnavailable(_))
        ));
        assert!(sessions.lock().is_none());
        let launch = reserve_desktop_with(
            &sessions,
            &pairing,
            &[("virtualDisplay", "0"), ("gcpersist", "1")],
        )
        .unwrap_or_else(|_| panic!("physical capture should remain available"));
        {
            let slot = sessions.lock();
            let current = slot.as_ref().unwrap();
            assert_eq!(current.stream_settings.controller, receiver);
            assert!(current.player_one(true, None).is_none());
            assert!(current.stream_settings.macos_output.is_none());
            let session = current.extension.as_ref().unwrap();
            session.update(access::Grants(u32::MAX));
            assert!(!session.grants().allows(access::TOUCH | access::PEN));
            assert_eq!(session.controller_allowed(), receiver);
            let _ = session.take_input_reset();
            session.update(access::Grants(!access::CONTROLLER));
            assert!(!session.controller_allowed());
            assert_eq!(session.take_input_reset(), receiver);
            session.update(access::Grants(u32::MAX));
            assert_eq!(session.controller_allowed(), receiver);
        }
        drop(launch);
        assert!(sessions.lock().is_none());
    }

    fn claim_play(sessions: &Arc<Sessions>) -> PlayClaim {
        let mut slot = sessions.lock();
        PlayClaim::take(
            sessions,
            &sessions.primary,
            slot.as_mut().expect("launch reserved"),
        )
    }

    #[test]
    fn seat_resume_requires_the_original_owner_and_paused_app() {
        let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
        let pairing = Arc::try_unwrap(pairing)
            .ok()
            .unwrap()
            .with_client_feature(crate::ClientFeature {
                provider: "multiuser",
                exclusive: Some(streaming_host_sdk::session::ExclusiveLaunch {
                    namespace: "seat-v1",
                    selector: "pairedSeatV1",
                }),
                feature: "multiseat",
                version: 1,
                client: "core.multiseat",
                capability: || Some("isolated"),
            })
            .unwrap();
        let (sessions, _) = sessions_fixture();
        let owner = b"paired fixture certificate";
        let other = b"other paired device";
        pairing.host.trust(other, None).unwrap();
        reserve_desktop_with(&sessions, &pairing, &[("pairedSeatV1", "isolated")])
            .unwrap_or_else(|_| panic!("initial seat refused"))
            .sent();
        let claim = claim_play(&sessions);
        assert!(claim.activate());
        let resume = |device: &[u8], app: &str| {
            let fields = BTreeMap::from([
                ("appid".into(), app.into()),
                ("pairedSessionApp".into(), app.into()),
                ("pairedSeatV1".into(), "isolated".into()),
                ("mode".into(), "1280x720x60".into()),
                ("rikey".into(), "11111111111111111111111111111111".into()),
                ("rikeyid".into(), "2".into()),
            ]);
            sessions.reserve(
                &pairing,
                sessions.bind.ip(),
                device,
                &fields,
                true,
                &crate::client::hooks::RequestContext::new(),
            )
        };
        assert!(resume(owner, "1").is_err());
        let display = media::DisplayHold::fixture(
            Mode::parse("1280x720x60").unwrap(),
            sessions.logger.clone(),
        );
        claim.retain_game(&mut None, display, None);
        drop(claim);
        assert!(resume(other, "1").is_err());
        assert!(resume(owner, "2").is_err());
        assert!(
            reserve_desktop_with(&sessions, &pairing, &[("pairedSeatV1", "isolated")]).is_err()
        );
        let admitted = resume(owner, "1").unwrap_or_else(|_| panic!("owner resume refused"));
        assert!(admitted.xml.contains("<resume>1</resume>"));
        drop(admitted);
        assert!(resume(owner, "1").is_ok());
    }

    #[test]
    fn operator_status_follows_play_pause_and_retirement() {
        let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
        assert!(pairing.system_tray_enabled());
        pairing
            .config
            .save(&serde_json::json!({"system_tray":false}), false, None)
            .unwrap();
        assert!(!pairing.system_tray_enabled());
        let (sessions, _) = sessions_fixture();
        pairing.register_streams(&sessions);
        reserve_desktop(&sessions, &pairing)
            .unwrap_or_else(|_| panic!("launch refused"))
            .sent();
        assert_eq!(pairing.session_status(), crate::SessionStatus::default());
        assert!(!pairing.retire_for_update(), "pending negotiation");
        let claim = claim_play(&sessions);
        assert!(claim.activate());
        assert!(!pairing.retire_for_update(), "active");
        let live = pairing.session_status();
        assert_eq!(live.active_sessions, 1);
        assert_eq!(live.application.as_deref(), Some("Desktop"));
        assert!(!live.paused());
        let mode = Mode::parse("1280x720x60").unwrap();
        let display = media::DisplayHold::fixture(mode, sessions.logger.clone());
        claim.retain_game(&mut None, display, None);
        drop(claim);
        assert!(pairing.session_status().paused());
        assert!(!pairing.retire_for_update(), "retained game");
        assert!(sessions.cancel_paired(Some(1)).is_ok());
        assert_eq!(pairing.session_status(), crate::SessionStatus::default());
        assert!(pairing.retire_for_update());
        assert!(reserve_desktop(&sessions, &pairing).is_err());
    }

    #[test]
    fn paired_clients_share_a_paused_session_across_interrupted_resume_and_quit() {
        let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
        let (sessions, _) = sessions_fixture();
        let owner = b"paired fixture certificate";
        reserve_desktop(&sessions, &pairing)
            .unwrap_or_else(|_| panic!("initial launch was refused"))
            .sent();
        let claim = claim_play(&sessions);
        assert!(claim.activate());
        let mode = Mode::parse("1280x720x60").unwrap();
        let display = media::DisplayHold::fixture(mode, sessions.logger.clone());
        #[cfg(windows)]
        let epoch = {
            let epoch = sessions.lock().as_ref().unwrap().game.activity.reader();
            assert_eq!(epoch.generation(), None);
            assert!(claim.resume_application(Some(&display)).is_none());
            assert_eq!(epoch.generation(), Some(1));
            epoch
        };
        claim.retain_game(&mut None, display, None);
        #[cfg(windows)]
        assert_eq!(epoch.generation(), None);
        drop(claim);
        assert_eq!(sessions.current_app(), Some(1));
        assert!(matches!(
            reserve_desktop(&sessions, &pairing),
            Err(Failure::StreamCapacity(_))
        ));

        let mut fields = BTreeMap::from([
            ("mode".into(), "1920x1080x60".into()),
            ("rikey".into(), "11111111111111111111111111111111".into()),
            ("rikeyid".into(), "2".into()),
        ]);
        assert!(matches!(
            sessions.reserve(
                &pairing,
                sessions.bind.ip(),
                owner,
                &fields,
                true,
                &crate::client::hooks::RequestContext::new()
            ),
            Err(Failure::StreamTargetUnavailable(_))
        ));
        fields.insert("mode".into(), "1280x720x60".into());
        #[cfg(windows)]
        {
            let mut switch_display = fields.clone();
            switch_display.insert("virtualDisplay".into(), "1".into());
            assert!(matches!(
                sessions.reserve(
                    &pairing,
                    sessions.bind.ip(),
                    owner,
                    &switch_display,
                    true,
                    &crate::client::hooks::RequestContext::new()
                ),
                Err(Failure::StreamTargetUnavailable(_))
            ));
        }
        let reserve_resume = |certificate: &[u8]| {
            sessions.reserve(
                &pairing,
                sessions.bind.ip(),
                certificate,
                &fields,
                true,
                &crate::client::hooks::RequestContext::new(),
            )
        };
        let other = b"other certificate";
        pairing.host.trust(other, None).unwrap();
        let mut mismatched = fields.clone();
        mismatched.insert("appid".into(), "2".into());
        assert!(
            sessions
                .reserve(
                    &pairing,
                    sessions.bind.ip(),
                    other,
                    &mismatched,
                    true,
                    &crate::client::hooks::RequestContext::new()
                )
                .is_err()
        );

        let resume =
            reserve_resume(other).unwrap_or_else(|_| panic!("standard shared resume was refused"));
        assert!(resume.xml.contains("<resume>1</resume>"));
        drop(resume); // A reply write failure must leave the game paused.
        assert_eq!(sessions.current_app(), Some(1));

        reserve_resume(owner)
            .unwrap_or_else(|_| panic!("resume retry was refused"))
            .sent();
        let claim = claim_play(&sessions);
        assert!(claim.activate());
        drop(claim); // An unsuccessful connection never takes the paused game.
        assert_eq!(sessions.current_app(), Some(1));
        assert!(sessions.cancel_paired(Some(2)).is_err());
        assert_eq!(sessions.current_app(), Some(1));
        let mut shared = fields.clone();
        shared.insert("pairedSessionApp".into(), "2".into());
        assert!(
            sessions
                .reserve(
                    &pairing,
                    sessions.bind.ip(),
                    other,
                    &shared,
                    true,
                    &crate::client::hooks::RequestContext::new()
                )
                .is_err()
        );
        shared.insert("pairedSessionApp".into(), "1".into());
        let resumed = sessions
            .reserve(
                &pairing,
                sessions.bind.ip(),
                other,
                &shared,
                true,
                &crate::client::hooks::RequestContext::new(),
            )
            .unwrap_or_else(|_| panic!("paired resume was refused"));
        assert!(resumed.xml.contains("<resume>1</resume>"));
        #[cfg(windows)]
        {
            assert_eq!(epoch.generation(), None);
            resumed.sent();
            let claim = claim_play(&sessions);
            assert!(claim.activate());
            let display = media::DisplayHold::fixture(mode, sessions.logger.clone());
            assert!(claim.resume_application(Some(&display)).is_none());
            assert_eq!(epoch.generation(), Some(3));
            claim.retain_game(&mut None, display, None);
            assert_eq!(epoch.generation(), None);
        }
        #[cfg(not(windows))]
        drop(resumed);
        assert!(sessions.cancel_paired(Some(1)).is_ok());
        assert_eq!(sessions.current_app(), None);
        assert!(matches!(
            reserve_resume(owner),
            Err(Failure::StreamTargetUnavailable(_))
        ));
        assert!(reserve_desktop(&sessions, &pairing).is_ok());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn quit_retires_the_paused_steam_game_and_preserves_the_baseline() {
        use streaming_host_sdk::library::{
            Artwork, LibraryCoverage, LibraryEntry, LibraryEntryKind, LibraryProvider,
            LibrarySnapshot,
        };
        use streaming_host_sdk::{outcome::Decision, stream::ProviderResult};
        struct SteamFixture(std::path::PathBuf);
        impl LibraryProvider for SteamFixture {
            fn discover(
                &self,
                _: &Logger,
                decision: &mut Decision,
            ) -> ProviderResult<LibrarySnapshot> {
                *decision = Decision::fulfilled();
                Ok(LibrarySnapshot {
                    coverage: LibraryCoverage::Complete,
                    source_location: None,
                    entries: vec![LibraryEntry {
                        id: "42".into(),
                        name: "Owned game".into(),
                        kind: LibraryEntryKind::Game,
                        last_played: None,
                        install_dir: Some(self.0.clone()),
                    }],
                })
            }

            fn artwork(
                &self,
                _: &str,
                _: usize,
                _: &Logger,
                _: &mut Decision,
            ) -> ProviderResult<Option<Artwork>> {
                unreachable!()
            }
        }
        impl Drop for SteamFixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let (_database, mut pairing) = crate::tests::moonlight_pairing_fixture();
        let dir = std::env::temp_dir().join(format!("vibeshine-quit-steam-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let fixture = SteamFixture(dir.clone());
        std::fs::copy("/usr/bin/sleep", dir.join("game")).unwrap();
        // An older instance of this same executable must survive Quit.
        let mut baseline = std::process::Command::new(dir.join("game"))
            .arg("15")
            .spawn()
            .unwrap();
        Arc::get_mut(&mut pairing).unwrap().library_source = Box::new(fixture);
        let (sessions, _) = sessions_fixture();
        let uuid = "quit-owned-game";
        let id = crate::catalog_store::moonlight_app_id(uuid);
        crate::catalog_store::CatalogStore::new(pairing.host.database.clone())
            .update(None, |_| {
                Ok(vec![serde_json::json!({
                    "uuid": uuid, "name": "Owned game", "steam-id": "42", "exit-timeout": 0,
                    "working-dir": dir,
                    "cmd": "./game 15 & echo $! > game.pid"
                })])
            })
            .unwrap();
        pairing
            .host
            .trust(b"paired fixture certificate", None)
            .unwrap();
        sessions
            .reserve(
                &pairing,
                sessions.bind.ip(),
                b"paired fixture certificate",
                &BTreeMap::from([
                    ("appid".into(), id.to_string().into()),
                    ("mode".into(), "1280x720x60".into()),
                    ("rikey".into(), "00000000000000000000000000000000".into()),
                    ("rikeyid".into(), "1".into()),
                ]),
                false,
                &crate::client::hooks::RequestContext::new(),
            )
            .unwrap_or_else(|_| panic!("game launch was refused"))
            .sent();
        let app = sessions.lock().as_ref().unwrap().app.clone().unwrap();
        let resource = library::resource(&app);
        let claim = claim_play(&sessions);
        let mut running = Some(
            application::launch(
                library::Provider::new(app, vec![], sessions.logger.clone(), None)
                    .with_pairing(pairing.clone()),
                streaming_host_sdk::application::LaunchRequest::new(id, claim.generation.clone()),
                sessions.logger.clone(),
                resource.clone(),
            )
            .unwrap(),
        );
        assert!(claim.activate());
        assert_eq!(sessions.current_app(), Some(id));
        let game_pid = std::fs::read_to_string(dir.join("game.pid")).unwrap();
        let game_pid = rustix::process::Pid::from_raw(game_pid.trim().parse().unwrap()).unwrap();
        let game =
            rustix::process::pidfd_open(game_pid, rustix::process::PidfdFlags::empty()).unwrap();
        let display = media::DisplayHold::fixture(
            Mode::parse("1280x720x60").unwrap(),
            sessions.logger.clone(),
        );
        claim.retain_game(&mut running, display, None);
        assert!(running.is_none());
        claim.finish_transport(|_| Ok(()), None).unwrap();
        assert_eq!(sessions.current_app(), Some(id));
        assert!(sessions.cancel_paired(None).is_ok());
        assert_eq!(sessions.current_app(), None);

        // The provider confirms this resource only after verifying process cleanup.
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            if let Ok(claim) = resource.clone().claim(&sessions.logger) {
                claim.confirm_release();
                break;
            }
            assert!(Instant::now() < deadline, "game cleanup was not confirmed");
            thread::sleep(Duration::from_millis(20));
        }
        let mut fds = [rustix::event::PollFd::new(
            &game,
            rustix::event::PollFlags::IN,
        )];
        assert_eq!(
            rustix::event::poll(&mut fds, Some(&rustix::event::Timespec::default())).unwrap(),
            1
        );
        let remained = baseline.try_wait().unwrap().is_none();
        let _ = baseline.kill();
        baseline.wait().unwrap();
        assert!(remained);
    }

    #[test]
    fn desktop_relaunch_can_reserve_while_provider_cleanup_is_running() {
        let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
        let (sessions, _) = sessions_fixture();
        reserve_desktop(&sessions, &pairing)
            .unwrap_or_else(|_| panic!("initial launch was refused"))
            .sent();
        let claim = claim_play(&sessions);
        assert!(claim.activate());
        assert!(matches!(
            reserve_desktop(&sessions, &pairing),
            Err(Failure::StreamCapacity(_))
        ));
        let (cleaning, started_cleanup) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let retiring_sessions = sessions.clone();
        let transport = thread::spawn(move || {
            claim
                .finish_transport(
                    |_| {
                        assert_eq!(retiring_sessions.current_app(), Some(1));
                        Ok(())
                    },
                    Some(Box::new(move || {
                        cleaning.send(()).unwrap();
                        wait.recv_timeout(Duration::from_secs(5)).unwrap();
                    })),
                )
                .unwrap();
        });
        started_cleanup
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert!(!pairing.retire_for_update(), "transport retirement");
        let next = reserve_desktop(&sessions, &pairing);
        release.send(()).unwrap();
        transport.join().unwrap();
        let Ok(next) = next else {
            panic!("old provider cleanup must not consume the new admission slot");
        };
        assert!(sessions.lock().as_ref().unwrap().pending());
        assert!(next.xml.contains("<gamesession>1</gamesession>"));
    }

    #[test]
    fn play_reports_the_application_failure_after_capture_recovers() {
        #[cfg(unix)]
        let _serial = library::lock_test_preparation();
        let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
        let (sessions, audit) = sessions_fixture();
        reserve_desktop(&sessions, &pairing)
            .unwrap_or_else(|_| panic!("initial launch was refused"))
            .sent();
        let claim = claim_play(&sessions);
        let cancelled = claim.generation.clone();
        let bind = sessions.bind;
        let mut grants = PluginNetworkGrants::default();
        grants.allow_rtsp(bind, [bind.ip()]);
        let server = sessions
            .host
            .plugin_network("PLAY fixture", grants)
            .serve_governed_rtsp(bind, &Purpose::new("Negotiate PLAY").unwrap())
            .unwrap();
        let key = [0x43; 16];
        let mut wire = TcpStream::connect(server.local_addr()).unwrap();
        wire.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut sealer = RtspSealer::new(&key, Direction::ClientToHost).unwrap();
        wire.write_all(&sealer.seal(b"PLAY / RTSP/1.0\r\nCSeq: 1\r\n\r\n").unwrap())
            .unwrap();
        let mut capture_receipt = None;
        let rejected = crate::tests::rtsp_fixture::serve_pending(
            &server,
            |_| {
                Ok(Box::new(SharedEnvelope(Arc::new(Mutex::new(
                    Envelope::new(&key).unwrap(),
                )))))
            },
            |_, _, request| {
                let context = media::Context {
                    hooks: Default::default(),
                    pairing: &pairing,
                    host: &sessions.host,
                    logger: &sessions.logger,
                    cancelled: &cancelled,
                    stopping: &sessions.stopping,
                };
                let ready = prepare_play(
                    &context,
                    &request,
                    Instant::now() + Duration::from_secs(5),
                    |attempt| {
                        if capture_receipt.is_some() {
                            return Ok(());
                        }
                        capture_receipt = Some(
                            attempt.target().assess(
                                Origin::component("Virtual Screen fixture"),
                                Condition::new(ReasonCode::CaptureNoViableBackend)
                                    .with_error("The selected display is still being prepared"),
                                HostEvidence::Fallbacks(FallbackAssessment::Incomplete(vec![])),
                            ),
                        );
                        Err("The selected display has no frame yet".into())
                    },
                );
                assert_eq!(ready, Some(()));

                let app = library::desktop();
                let resource = library::resource(&app);
                let prep = library::global_prep(Some(&serde_json::json!([
                    {"do": "false", "undo": ""}
                ])))
                .unwrap();
                let provider = library::Provider::new(app, prep, sessions.logger.clone(), None);
                let Err(error) = application::launch(
                    provider,
                    streaming_host_sdk::application::LaunchRequest::new(1, cancelled.clone()),
                    sessions.logger.clone(),
                    resource,
                ) else {
                    panic!("the preparation command unexpectedly succeeded");
                };
                Ok(claim.application_failed(error))
            },
        );

        let mut packet = Vec::new();
        wire.read_to_end(&mut packet).unwrap();
        let mut opener = RtspOpener::new(&key, Direction::HostToClient).unwrap();
        let reply = String::from_utf8(opener.open(&packet).unwrap().plaintext).unwrap();
        assert!(reply.starts_with("RTSP/1.0 503"));
        assert!(
            !reply.contains("Retry-After:"),
            "application commands must not be replayed"
        );
        assert!(
            reply.contains("X-Vibeshine-Reason: STREAM_PREREQUISITE_UNAVAILABLE\r\n"),
            "{reply}"
        );
        let audit_id: u64 = reply
            .lines()
            .find_map(|line| line.strip_prefix("X-Vibeshine-Audit-ID: "))
            .unwrap()
            .parse()
            .unwrap();
        let capture = capture_receipt.unwrap();
        assert_ne!(audit_id, capture.audit_id.get());
        let events = audit.snapshot().unwrap();
        let original = events
            .iter()
            .find(|event| event.id == capture.audit_id)
            .unwrap();
        let failure = events
            .iter()
            .find(|event| event.id.get() == audit_id)
            .unwrap();
        assert_eq!(original.decision, Decision::NeedsEvidence);
        assert_eq!(failure.target, original.target);
        assert!(
            matches!(rejected, Err(NetworkError::Denied { reason, audit_id: id })
            if id == audit_id && reason == ReasonCode::StreamPrerequisiteUnavailable.as_str())
        );
        assert_eq!(
            failure.condition.reason,
            ReasonCode::StreamPrerequisiteUnavailable
        );
        assert_eq!(failure.decision, Decision::Reject);
        let observation = events
            .iter()
            .find(|event| {
                event.target == original.target
                    && event.condition.reason == ReasonCode::ApplicationLaunchFailed
            })
            .unwrap();
        assert_eq!(observation.decision, Decision::Continue);
        assert!(observation.id.get() < audit_id);
        assert_eq!(failure.condition.error, observation.condition.error);
        assert_eq!(
            events
                .iter()
                .filter(|e| e.target == original.target && e.decision == Decision::Reject)
                .count(),
            1
        );
        assert!(cancelled.load(Ordering::Acquire));
        assert!(sessions.lock().is_none());
    }

    #[test]
    fn shutdown_during_calibration_retirement_cannot_publish_a_new_launch() {
        let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
        let (sessions, _) = sessions_fixture();
        let permit = sessions.try_calibration().expect("idle diagnostic");
        thread::scope(|scope| {
            let reserve = scope.spawn(|| reserve_desktop(&sessions, &pairing));
            let deadline = Instant::now() + Duration::from_secs(2);
            while !permit.cancelled().load(Ordering::Acquire) {
                assert!(
                    Instant::now() < deadline,
                    "launch did not preempt the probe"
                );
                thread::yield_now();
            }
            sessions.shutdown();
            drop(permit);
            assert!(matches!(
                reserve.join().unwrap(),
                Err(Failure::StreamTargetUnavailable(_))
            ));
        });
        assert!(sessions.lock().is_none());
        assert!(matches!(
            reserve_desktop(&sessions, &pairing),
            Err(Failure::StreamTargetUnavailable(_))
        ));
    }

    #[test]
    fn play_delivery_preserves_or_releases_only_its_own_reservation() {
        let (sessions, _) = sessions_fixture();
        let ip = sessions.bind.ip();
        let probe = sessions.try_calibration().expect("idle calibration starts");
        assert!(sessions.try_calibration().is_none());
        assert!(!probe.cancelled().load(Ordering::Acquire));
        drop(probe);
        assert!(!sessions.calibration_active.load(Ordering::Acquire));
        let (started, wait_started) = mpsc::channel();
        let worker_sessions = sessions.clone();
        let worker = thread::spawn(move || {
            let permit = worker_sessions.try_calibration().unwrap();
            started.send(()).unwrap();
            while !permit.cancelled().load(Ordering::Acquire) {
                thread::yield_now();
            }
            drop(permit);
        });
        wait_started.recv().unwrap();
        let slot = sessions.stop_calibration_for_launch(sessions.lock());
        assert!(slot.is_none());
        drop(slot);
        worker.join().unwrap();
        assert!(!sessions.calibration_active.load(Ordering::Acquire));
        let register = || {
            let generation = Arc::new(AtomicBool::new(false));
            *sessions.lock() = Some(Launch {
                activity: Default::default(),
                attempt: 1,
                game: Default::default(),
                display: None,
                authority: None,
                extension: None,
                owner: [0; 32],
                peer: ip,
                expires: Instant::now() + LAUNCH_TIMEOUT,
                cancelled: generation.clone(),
                key: Zeroizing::new([0; 16]),
                key_id: 0,
                crypto: Arc::new(Mutex::new(Envelope::new(&[0; 16]).unwrap())),
                negotiation: Negotiator::new(Mode::parse("1280x720x60").unwrap(), [0; 3], [0; 24]),
                sockets: None,
                active: false,
                resume: false,
                #[cfg(not(target_os = "macos"))]
                force_player_one: None,
                app: None,
                global_prep: vec![],
                limiter: None,
                limiter_backend: Arc::default(),
                #[cfg(windows)]
                display_policy: windows_display::Policy::read(
                    &crate::config::Settings::default(),
                    None,
                    None,
                ),
                stream_settings: StreamSettings {
                    #[cfg(target_os = "macos")]
                    macos_output: None,
                    audio: true,
                    controller: true,
                    sink: None,
                    local_audio: true,
                },
            });
            PlayClaim {
                activity: Default::default(),
                attempt: 1,
                watch: RefCell::default(),
                runtime: sessions.clone(),
                channel: sessions.primary.clone(),
                generation,
                sockets: Some(sessions.primary.sockets.clone()),
            }
        };

        let claim = register();
        assert!(sessions.try_calibration().is_none());
        let generation = claim.generation.clone();
        let RtspExchangeReply::Refusal {
            failure: RtspRefusal::PreparationDeadline(_),
            on_authorized,
        } = claim.preparation_ended(Instant::now())
        else {
            unreachable!()
        };
        assert!(sessions.lock().is_some());
        assert!(!generation.load(Ordering::Acquire));
        let (send, recv) = mpsc::channel();
        let mut request = sessions
            .host
            .manage_request(move |action| send.send(action).unwrap());
        let receipt = request.assess(
            Origin::component("PLAY fixture"),
            Condition::new(ReasonCode::StreamPreparationDeadlineExceeded),
            HostEvidence::PreparationDeadline {
                deadline: Instant::now(),
                pending: None,
            },
        );
        assert_eq!(receipt.decision, Decision::Reject);
        on_authorized(recv.try_recv().unwrap());
        assert!(generation.load(Ordering::Acquire));
        assert!(sessions.lock().is_none());

        // A failed seal or write drops the reply without invoking its
        // activation callback. Any preparation helper must see cancellation.
        let undelivered = register();
        let cancelled = undelivered.generation.clone();
        let reply = RtspExchangeReply::AfterWrite(
            streaming_host_sdk::rtsp::RtspResponse::ok(),
            Box::new(move || assert!(undelivered.activate())),
        );
        assert!(!cancelled.load(Ordering::Acquire));
        drop(reply);
        assert!(cancelled.load(Ordering::Acquire));
        assert!(sessions.lock().is_none());

        let stale = register();
        let retired = stale.generation.clone();
        let current = register();
        drop(stale);
        assert!(retired.load(Ordering::Acquire));
        assert!(!current.generation.load(Ordering::Acquire));
        assert!(current.activate());
        assert_eq!(sessions.current_app(), Some(1));
        assert!(sessions.try_calibration().is_none());
        drop(current);
        assert!(sessions.lock().is_none());
        assert!(sessions.try_calibration().is_some());
    }
}
