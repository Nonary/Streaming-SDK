//! A capability local to one certificate and one PLAY generation. The media
//! thread never reads the database, calls desktop helpers or starts commands.
use super::actions::Environment;
use super::*;
use std::{
    process::{Command, Stdio},
    sync::{
        Weak,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    thread,
};
#[cfg(any(test, not(target_os = "macos")))]
use streaming_host_sdk::client::DisplayMode;
#[cfg(windows)]
use streaming_host_sdk::client::{Entry, Identity};
use streaming_host_sdk::client::{GamepadMode, RateRule};
use streaming_host_sdk::{
    session::SessionHooks,
    stream::{InputEvent, ProviderResult},
};

pub(crate) struct Plan {
    #[cfg(any(test, not(target_os = "macos")))]
    pub(crate) display: DisplayMode,
    #[cfg(any(windows, test))]
    pub(crate) virtual_display: Option<bool>,
    #[cfg(any(test, not(target_os = "macos")))]
    pub(crate) virtual_refresh_millihz: Option<u32>,
    #[cfg(windows)]
    pub(crate) isolate: bool,
    #[cfg(windows)]
    pub(crate) identity: Identity,
    #[cfg(windows)]
    pub(crate) app: Entry,
    #[cfg(windows)]
    pub(crate) unnamed_device: String,
}

#[cfg(any(test, not(target_os = "macos")))]
impl Plan {
    pub(crate) fn virtual_mode(&self) -> DisplayMode {
        let mut mode = self.display;
        if let Some(rate) = self.virtual_refresh_millihz {
            mode.refresh_millihz = rate;
        }
        mode
    }
}

struct FrameObserver {
    slot: channels::Slot,
    // Only packet observers need a shared clock for send and input events.
    origin: Option<Instant>,
}

pub(crate) struct Session {
    pub(crate) rates: Vec<RateRule>,
    pub(crate) channels: Arc<channels::Channels>,
    delivery: std::sync::Mutex<Option<crate::moonlight::delivery::Report>>,
    play_nonce: [u8; 24],
    pub(crate) observe_stream: bool,
    pub(crate) tuning: tuning::Mailbox,
    frame: Option<FrameObserver>,
    pub(crate) video: std::sync::OnceLock<sdk::LiveVideo>,
    pub(crate) client: Client,
    pub(crate) parallel_display: bool,
    #[cfg(windows)]
    pub(crate) desktop:
        std::sync::OnceLock<streaming_host_sdk::application::windows::ClientDesktop>,
    pub(crate) plan: Option<Plan>,
    // Viewers borrow their exact source. Only the host can retain the
    // application or publish its display to another connection.
    pub(crate) source: Option<Weak<()>>,
    pub(crate) playback: actions::Playback,
    pub(crate) environment: Environment,
    pub(crate) input_only: bool,
    pub(crate) remote: Option<crate::moonlight::remote::Role>,
    pub(crate) client_disconnected: AtomicBool,
    pub(crate) gamepad: GamepadMode,
    #[cfg(target_os = "macos")]
    pub(crate) mac_gamepad: streaming_host_input_devices::usbip::MacGamepadOptions,
    #[cfg(windows)]
    pub(crate) windows_gamepad: crate::moonlight::WindowsGamepad,
    #[cfg(any(windows, target_os = "macos"))]
    pub(crate) disabled_desktop_inputs: u32,
    pub(crate) controller_enabled: bool,
    pub(crate) usbip_active: AtomicBool,
    pub(crate) client_commands: bool,
    pub(crate) terminate_on_pause: bool,
    pub(crate) connected: AtomicBool,
    pub(crate) cancelled: Arc<AtomicBool>,
    grants: AtomicU32,
    // Withdrawing controller input also retires observation for this PLAY.
    #[cfg(any(target_os = "linux", windows))]
    pub(crate) controller_observation_retired: AtomicBool,
    pub(crate) pointers: crate::moonlight::PointerRoute,
    warned: AtomicBool,
    reset_input: AtomicBool,
    pub(crate) state_commands: Vec<actions::StateCommand>,
    pub(crate) directory: Option<String>,
}

impl Session {
    pub(crate) fn push_delivery(&self, report: crate::moonlight::delivery::Report) {
        *self.delivery.lock().unwrap_or_else(|e| e.into_inner()) = Some(report);
    }

    pub(crate) fn take_delivery(&self) -> Option<crate::moonlight::delivery::Report> {
        self.delivery.try_lock().ok()?.take()
    }

    #[cfg(test)]
    pub(crate) fn new(client: Client, cancelled: Arc<AtomicBool>) -> Self {
        let mut nonce = [0; 24];
        aws_lc_rs::rand::fill(&mut nonce).unwrap();
        Self::for_play(client, cancelled, nonce)
    }

    pub(crate) fn for_play(
        client: Client,
        cancelled: Arc<AtomicBool>,
        play_nonce: [u8; 24],
    ) -> Self {
        let grants = client.profile.policy.grants();
        Self {
            parallel_display: false,
            #[cfg(windows)]
            desktop: Default::default(),
            channels: Default::default(),
            delivery: Default::default(),
            play_nonce,
            observe_stream: false,
            tuning: Default::default(),
            frame: client
                .profile
                .provider
                .as_ref()
                .filter(|_| client.profile.active)
                .and_then(|p| {
                    p.manifest.routes.iter().find(|r| {
                        matches!(r.source, sdk::Source::FrameSent)
                            && client.profile.allowed_routes.contains(&r.operation)
                    })
                })
                .map(|r| FrameObserver {
                    slot: channels::Slot::default(),
                    origin: matches!(r.target, sdk::Target::Datagrams).then(Instant::now),
                }),
            video: Default::default(),
            client,
            cancelled,
            plan: None,
            rates: Vec::new(),
            source: None,
            playback: Default::default(),
            environment: Environment::new(),
            input_only: false,
            remote: None,
            client_disconnected: AtomicBool::new(false),
            gamepad: GamepadMode::Inherit,
            #[cfg(target_os = "macos")]
            mac_gamepad: Default::default(),
            #[cfg(windows)]
            windows_gamepad: Default::default(),
            #[cfg(any(windows, target_os = "macos"))]
            disabled_desktop_inputs: access::UNSUPPORTED_DESKTOP_INPUTS,
            controller_enabled: true,
            usbip_active: AtomicBool::new(false),
            client_commands: false,
            terminate_on_pause: false,
            connected: AtomicBool::new(false),
            grants: AtomicU32::new(grants.0),
            #[cfg(any(target_os = "linux", windows))]
            controller_observation_retired: AtomicBool::new(false),
            pointers: Default::default(),
            warned: AtomicBool::new(false),
            reset_input: AtomicBool::new(false),
            state_commands: Vec::new(),
            directory: None,
        }
    }

    /// A shared desktop tracks held keys by member. Extra monitor windows
    /// on one pairing must release their own presses independently.
    #[cfg(any(windows, target_os = "macos"))]
    pub(crate) fn input_member(&self) -> String {
        use crate::moonlight::remote::Role;
        match self.remote {
            Some(Role::Monitor(m)) => format!("{}:monitor:{}", self.client.id, m.slot),
            Some(Role::Input) => format!("{}:input", self.client.id),
            None if self.parallel_display => format!("{}:parallel", self.client.id),
            None => self.client.id.clone(),
        }
    }

    #[cfg(windows)]
    pub(crate) fn monitor(
        &self,
    ) -> Option<streaming_host_display_engine::windows::virtual_display::MonitorIdentity> {
        let identity = self.plan.as_ref().map_or(Identity::Device, |p| p.identity);
        let (name, digest) = match identity {
            Identity::Device => (
                if self.client.name.trim().is_empty() {
                    self.plan
                        .as_ref()
                        .map_or_else(|| "Display".into(), |p| p.unnamed_device.clone())
                } else {
                    self.client.name.clone()
                },
                match self.remote_monitor().map(|m| m.slot) {
                    Some(slot) if slot > 0 => {
                        hash(&[b"remote-monitor", self.client.id.as_bytes(), &[slot]])
                    }
                    _ => hash(&[b"client-monitor-device", self.client.id.as_bytes()]),
                },
            ),
            Identity::Application | Identity::DeviceApplication => {
                let plan = self
                    .plan
                    .as_ref()
                    .expect("application identity requires a plan");
                let device = if identity == Identity::DeviceApplication {
                    self.client.id.as_bytes()
                } else {
                    &[]
                };
                (
                    plan.app.name.clone(),
                    hash(&[
                        b"client-monitor-app",
                        plan.app.uuid.to_ascii_lowercase().as_bytes(),
                        b"\0",
                        device,
                    ]),
                )
            }
        };
        // Retain the paired client and account identity. Only the display
        // lease has a separate namespace for the parallel application.
        let digest = if self.parallel_display {
            hash(&[b"parallel-monitor", self.client.id.as_bytes(), &digest])
        } else {
            digest
        };
        let id = u64::from_le_bytes(digest[..8].try_into().unwrap());
        Some(
            streaming_host_display_engine::windows::virtual_display::MonitorIdentity {
                display_id: std::num::NonZeroU64::new(id | (1 << 63)).unwrap(),
                name,
            },
        )
    }

    pub(crate) fn remote_monitor(&self) -> Option<&crate::moonlight::remote::Monitor> {
        match &self.remote {
            Some(crate::moonlight::remote::Role::Monitor(monitor)) => Some(monitor),
            _ => None,
        }
    }

    pub(crate) fn remember_pacing(&self, pairing: &Pairing) {
        // A matching precomputed rate is sufficient evidence of the selected
        // dialect. Never enter a worker or run detection again during PLAY.
        if self.client.profile.active
            || !self.client.profile.available
            || !self
                .client
                .profile
                .provider
                .as_ref()
                .is_some_and(|p| p.settings().is_ok_and(|s| s.enabled))
        {
            return;
        }
        match current_cert(pairing, &self.client.id) {
            Ok(cert) => {
                if let Some(p) = &self.client.profile.provider {
                    pairing.remember_owner(&cert, p)
                }
            }
            Err(_) => {
                let _ = pairing.protocol.logger.log_warning(
                    "Client detection could not be saved",
                    "The client's policy changed before PLAY",
                    "The negotiated frame rate applies only to this stream",
                );
            }
        }
    }

    pub(crate) fn update(&self, grants: Grants) {
        self.channels.invalidate();
        #[cfg(any(target_os = "linux", windows))]
        if !grants.allows(access::CONTROLLER) {
            self.controller_observation_retired
                .store(true, Ordering::Release);
        }
        // Withdrawing view retires this connection. A later edit can
        // restore access on a new launch, never on a retiring generation.
        let Ok(previous) = self
            .grants
            .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                Grants(old)
                    .view()
                    .then_some(if grants.view() { grants.0 } else { 0 })
            })
        else {
            return;
        };
        let previous = self.effective(Grants(previous));
        let grants = self.effective(grants);
        if previous.0
            & !grants.0
            & (access::KEYBOARD | access::MOUSE | access::CONTROLLER | access::TOUCH | access::PEN)
            != 0
            || (!previous.uses_input_provider() && grants.uses_input_provider())
        {
            self.reset_input.store(true, Ordering::Release);
        }
        self.warned.store(false, Ordering::Release);
    }

    fn effective(&self, mut grants: Grants) -> Grants {
        if self.client.profile.view_only() {
            return Grants(grants.0 & access::VIEW);
        }
        #[cfg(any(windows, target_os = "macos"))]
        {
            grants.0 &= !self.disabled_desktop_inputs;
        }
        if !self.controller_enabled {
            grants.0 &= !access::CONTROLLER;
        }
        grants
    }

    pub(crate) fn grants(&self) -> Grants {
        self.effective(Grants(self.grants.load(Ordering::Acquire)))
    }

    pub(crate) fn controller_allowed(&self) -> bool {
        self.grants().allows(access::CONTROLLER)
    }

    pub(crate) fn can_view(&self) -> bool {
        self.grants().view()
    }

    pub(crate) fn supports_pointer(&self, permission: u32) -> bool {
        // Absolute mouse positioning is a standard Moonlight packet. On
        // Windows and macOS a desktop session pins its target without extensions.
        self.client.profile.direct_pointers
            || (cfg!(any(windows, target_os = "macos"))
                && !self.input_only
                && permission == access::MOUSE)
    }

    pub(crate) fn direct_allowed(&self, permission: u32) -> bool {
        self.supports_pointer(permission) && self.live() && self.grants().allows(permission)
    }

    pub(crate) fn take_input_reset(&self) -> bool {
        self.reset_input.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn source_retired(&self) -> bool {
        self.source.as_ref().is_some_and(|s| s.strong_count() == 0)
    }

    pub(crate) fn live(&self) -> bool {
        self.connected.load(Ordering::Acquire)
            && self.can_view()
            && !self.cancelled.load(Ordering::Acquire)
            && !self.source_retired()
    }

    pub(crate) fn input(&self, event: &InputEvent, logger: &Logger) -> bool {
        if self.live() && self.grants().input(event) {
            return true;
        }
        if !self.warned.swap(true, Ordering::AcqRel) {
            let _ = logger.log_warning(
                "A paired input action is restricted",
                "The paired client lacks permission for this input device",
                "The host drops restricted input while the stream and permitted input continue",
            );
        }
        false
    }

    pub(crate) fn protocol_listener(&self) -> Option<impl SessionHooks> {
        if !self.observe_stream || !self.client.profile.active {
            return None;
        }
        Some(super::channels::Listener {
            provider: self.client.profile.provider.clone()?,
            context: self.client.profile.context.clone(),
            connection: routes::Connection::handle(self),
            channels: self.channels.clone(),
        })
    }

    pub(crate) fn listener(&self, pairing: &Arc<Pairing>) -> Option<impl SessionHooks> {
        let policy = &self.client.profile.policy;
        if !self.client_commands
            || !policy.allow_client_commands
            || policy.connect.is_empty() && policy.disconnect.is_empty()
        {
            return None;
        }
        let id = self.client.id.clone();
        let owner = Arc::downgrade(pairing);
        let cancelled = self.cancelled.clone();
        #[cfg(windows)]
        let worker = self.desktop.get().map(|d| d.worker.clone());
        Some(actions::ConnectionHooks::new(
            move |cmd: &str, env: &Environment, connecting: bool| {
                let owner = owner.upgrade().ok_or("Host retired")?;
                if connecting {
                    let cert = current_cert(&owner, &id)?;
                    let record = owner.device_record(&cert)?;
                    let current = ClientPolicy::from_saved(
                        &record,
                        owner.protocol.grants(&record),
                        &owner.protocol.logger,
                    );
                    if !owner.protocol.enabled()
                        || !current.grants().view()
                        || !current.allow_client_commands
                        || !current.connect.iter().any(|c| c.cmd == cmd)
                        || cancelled.load(Ordering::Acquire)
                    {
                        return Err("Connection action is no longer authorized".into());
                    }
                }
                owner.protocol.actions.launch(
                    vec![cmd.to_owned()],
                    env,
                    None,
                    &owner,
                    #[cfg(windows)]
                    worker.clone(),
                )
            },
            policy.connect.clone(),
            policy.disconnect.clone(),
            self.environment.clone(),
            pairing.protocol.logger.clone(),
        ))
    }

    pub(crate) fn application_listener(&self, pairing: &Arc<Pairing>) -> Option<impl SessionHooks> {
        if self.state_commands.is_empty() {
            return None;
        }
        let owner = Arc::downgrade(pairing);
        let directory = self.directory.clone();
        #[cfg(windows)]
        let worker = self.desktop.get().map(|d| d.worker.clone());
        Some(
            actions::ApplicationHooks::new(
                move |commands: Vec<String>, env: &Environment| {
                    let owner = owner.upgrade().ok_or("Host retired")?;
                    owner.protocol.actions.launch(
                        commands,
                        env,
                        directory.clone(),
                        &owner,
                        #[cfg(windows)]
                        worker.clone(),
                    )
                },
                self.state_commands.clone(),
                self.environment.clone(),
                pairing.protocol.logger.clone(),
            )
            .sharing(self.playback.clone()),
        )
    }

    pub(super) fn shortcut(&self, pairing: &Pairing, index: u16) -> ProviderResult<()> {
        // check_action already rechecked the device and the route grant.
        // Require the exact operator-defined command pinned at launch too.
        let settings = pairing.protocol.settings()?;
        let commands = settings
            .shortcuts
            .as_ref()
            .and_then(Value::as_str)
            .and_then(actions::commands);
        let index = usize::from(index);
        let Some(command) = commands.as_ref().and_then(|v| v.get(index)).filter(|c| {
            self.client.profile.commands.get(index) == Some(*c) && settings.enabled && self.live()
        }) else {
            return Err("The requested command is absent, changed or no longer allowed".into());
        };
        let mut env = self.environment.clone();
        actions::set_status(&mut env, "RUNNING");
        pairing.protocol.actions.launch(
            vec![command.cmd.clone()],
            &env,
            None,
            pairing,
            #[cfg(windows)]
            self.desktop.get().map(|d| d.worker.clone()),
        )
    }

    pub(crate) fn negotiated(&self, kind: u16, size: usize) -> Option<&sdk::Source> {
        let p = self
            .client
            .profile
            .provider
            .as_ref()
            .filter(|_| self.client.profile.active)?;
        p.manifest
            .routes
            .iter()
            .find_map(|route| match &route.source {
                sdk::Source::Negotiated {
                    kind: k,
                    channel,
                    exact_size,
                } if *k == kind
                    && exact_size.is_none_or(|n| size == n)
                    && size <= route.max_body
                    && self.channels.allows(channel) =>
                {
                    Some(&route.source)
                }
                _ => None,
            })
    }

    // Called only after control authentication. Work stays on the
    // off-thread action mailbox, never catches up and never blocks PLAY.
    pub(crate) fn poll_intervals(
        self: &Arc<Self>,
        pairing: &Pairing,
        now: u64,
        due: &mut [u64; 4],
        logger: &Logger,
    ) {
        for (index, (timer, next)) in self.channels.timers.iter().zip(due).enumerate() {
            if *next == 0 || now < *next {
                if *next == 0 {
                    *next = now.saturating_add(timer.period);
                }
                continue;
            }
            *next = now.saturating_add(timer.period);
            let epoch = self.channels.epoch();
            if timer.slot.denied_epoch.load(Ordering::Acquire) == u64::from(epoch) + 1
                || !matches!(&timer.source, sdk::Source::Interval {channel, ..} if self.channels.allows(channel))
            {
                continue;
            }
            self.enqueue_observation(
                pairing,
                &timer.slot,
                Work::Interval {
                    index,
                    epoch,
                    deadline: Instant::now() + Duration::from_millis(timer.period),
                },
                logger,
            );
        }
    }

    pub(crate) fn frame_epoch(&self) -> Option<u32> {
        let slot = &self.frame.as_ref()?.slot;
        let epoch = self.channels.epoch();
        (slot.denied_epoch.load(Ordering::Acquire) != u64::from(epoch) + 1 && self.live())
            .then_some(epoch)
    }

    pub(crate) fn observe_picture(&self, logger: &Logger) -> Option<(u32, Option<Instant>)> {
        let epoch = self.frame_epoch()?;
        let observer = self.frame.as_ref()?;
        if observer.origin.is_some() && observer.slot.pending.load(Ordering::Acquire) {
            Self::warn_busy(&observer.slot, logger);
            return None;
        }
        Some((epoch, observer.origin))
    }

    pub(crate) fn frame_sent(
        self: &Arc<Self>,
        pairing: &Pairing,
        epoch: u32,
        frame: sdk::FrameSent,
        datagrams: Vec<sdk::SentDatagram>,
        logger: &Logger,
    ) {
        if let Some(observer) = &self.frame
            && self.frame_epoch() == Some(epoch)
        {
            self.enqueue_observation(
                pairing,
                &observer.slot,
                Work::Frame {
                    epoch,
                    frame,
                    datagrams,
                },
                logger,
            );
        }
    }

    // A slow observer cannot build a backlog of stale pictures or timers.
    fn enqueue_observation(
        self: &Arc<Self>,
        pairing: &Pairing,
        slot: &channels::Slot,
        work: Work,
        logger: &Logger,
    ) {
        if !slot.pending.swap(true, Ordering::AcqRel) {
            if pairing
                .protocol
                .actions
                .sender
                .get()
                .is_some_and(|s| s.try_send((Arc::downgrade(self), work)).is_ok())
            {
                slot.warned.store(false, Ordering::Release);
                return;
            }
            slot.pending.store(false, Ordering::Release);
        }
        Self::warn_busy(slot, logger);
    }

    fn warn_busy(slot: &channels::Slot, logger: &Logger) {
        if !slot.warned.swap(true, Ordering::AcqRel) {
            let _ = logger.log_warning(
                "Client observation skipped",
                "The previous callback or the action queue is still busy",
                "The host drops this sample and continues the stream without waiting",
            );
        }
    }

    pub(crate) fn control(
        self: &Arc<Self>,
        pairing: &Pairing,
        kind: u16,
        payload: &[u8],
        logger: &Logger,
    ) {
        let action = Work::Control {
            epoch: self.channels.epoch(),
            received_ns: self
                .frame
                .as_ref()
                .and_then(|o| o.origin)
                .and_then(|origin| u64::try_from(origin.elapsed().as_nanos()).ok()),
            kind,
            body: payload.to_vec(),
        };
        if !self.live()
            || pairing
                .protocol
                .actions
                .sender
                .get()
                .is_none_or(|s| s.try_send((Arc::downgrade(self), action)).is_err())
        {
            let _ = logger.log_warning(
                "Client action was not queued",
                "There is no connected stream with an available action queue",
                "The host skips the action without delaying the stream",
            );
        }
    }
}

impl routes::Connection for Session {
    fn view_only(&self) -> bool {
        self.client.profile.view_only()
    }

    fn owner(&self) -> Option<&str> {
        self.client
            .profile
            .provider
            .as_ref()
            .filter(|_| self.client.profile.active)
            .map(|p| p.owner.as_str())
    }
    fn handle(&self) -> String {
        HEXLOWER.encode(&hash(&[
            b"client.connection\0",
            self.owner().unwrap_or_default().as_bytes(),
            self.client.id.as_bytes(),
            &self.play_nonce,
        ]))
    }
    fn tuning(&self) -> Option<sdk::Tuning> {
        self.tuning.snapshot()
    }
    fn adjust(
        &self,
        value: sdk::Adjustment,
        observed: Option<sdk::Tuning>,
        epoch: u32,
        confirm: bool,
    ) -> Result<(), routes::ActionError> {
        if !self.live() || self.channels.epoch() != epoch {
            return Err(routes::ActionError::Disabled);
        }
        self.tuning.submit(value, observed, epoch, confirm)?;
        if confirm && (!self.live() || self.channels.epoch() != epoch) {
            return Err(routes::ActionError::Unconfirmed);
        }
        Ok(())
    }
    fn epoch(&self) -> u32 {
        self.channels.epoch()
    }
    fn negotiated_numbers(&self) -> std::collections::BTreeMap<String, u32> {
        self.channels.numbers()
    }
    fn channels(&self) -> Vec<String> {
        self.channels.names()
    }
    fn emit(
        &self,
        operation: &str,
        channel: &str,
        kind: u16,
        body: Vec<u8>,
        epoch: u32,
    ) -> Option<()> {
        self.live().then_some(())?;
        self.channels.enqueue(operation, channel, kind, body, epoch)
    }
    fn device(&self) -> &str {
        &self.client.id
    }
    fn live(&self) -> bool {
        self.live()
    }
    fn shortcut_names(&self, pairing: &Pairing) -> ProviderResult<Vec<String>> {
        let settings = pairing.protocol.settings()?;
        let commands = settings
            .shortcuts
            .as_ref()
            .and_then(Value::as_str)
            .and_then(actions::commands);
        let pinned = &self.client.profile.commands;
        if !settings.enabled || !self.live() || commands.as_ref() != Some(pinned) {
            return Err("Shortcut names are unavailable or changed since launch".into());
        }
        Ok(pinned.iter().map(|c| c.name.clone()).collect())
    }
    fn shortcut(&self, pairing: &Pairing, index: u16) -> ProviderResult<()> {
        self.shortcut(pairing, index)
    }
}

pub(crate) fn current_cert(pairing: &Pairing, id: &str) -> ProviderResult<Vec<u8>> {
    let cert = pairing
        .host
        .records
        .get(&format!("devices/{id}"))?
        .ok_or("Client was removed")?;
    if !pairing.host.trusted(&cert)? {
        return Err("Client disabled".into());
    }
    Ok(cert)
}

type Request = (Weak<Session>, Work);

enum Work {
    Frame {
        epoch: u32,
        frame: sdk::FrameSent,
        datagrams: Vec<sdk::SentDatagram>,
    },
    Control {
        epoch: u32,
        received_ns: Option<u64>,
        kind: u16,
        body: Vec<u8>,
    },
    Interval {
        index: usize,
        epoch: u32,
        deadline: Instant,
    },
}

struct Sample<'a>(&'a channels::Slot, u32);

impl Drop for Sample<'_> {
    fn drop(&mut self) {
        self.0.pending.store(false, Ordering::Release);
    }
}

#[derive(Default)]
pub(crate) struct Actions {
    sender: std::sync::OnceLock<mpsc::SyncSender<Request>>,
    running: Arc<AtomicU32>,
}

impl Actions {
    // One mailbox per host. A paused application never retains a worker or
    // a pairing, and queued messages never extend the lifetime of a PLAY.
    pub(crate) fn prepare(&self, pairing: &Arc<Pairing>) {
        if self.sender.get().is_some() || !pairing.protocol.has_controls() {
            return;
        }
        let (send, recv) = mpsc::sync_channel(8);
        let owner = Arc::downgrade(pairing);
        if thread::Builder::new()
            .name("client-actions".into())
            .spawn(move || actions(owner, recv))
            .is_ok()
        {
            let _ = self.sender.set(send);
        } else {
            let _ = pairing.protocol.logger.log_warning(
                "Client actions unavailable",
                "The action worker could not start",
                "This stream continues without encrypted action shortcuts",
            );
        }
    }

    // Detached commands have independent lifetimes. Bound both the number
    // of child processes and their reapers, even if a shortcut never exits.
    fn launch(
        &self,
        commands: Vec<String>,
        env: &Environment,
        directory: Option<String>,
        pairing: &Pairing,
        #[cfg(windows)] worker: Option<streaming_host_sdk::application::windows::DesktopWorker>,
    ) -> ProviderResult<()> {
        self.running
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < 8).then_some(count + 1)
            })
            .map_err(|_| "Too many pending actions")?;
        struct Slot(Arc<AtomicU32>);
        impl Drop for Slot {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Release);
            }
        }
        let slot = Slot(self.running.clone());
        let logger = pairing.protocol.logger.clone();
        #[cfg(windows)]
        let desktop = pairing.desktop_actions(worker);
        let env = env.clone();
        thread::Builder::new()
            .name("client-command".into())
            .spawn(move || {
                let _slot = slot;
                #[cfg(windows)]
                if let Some(run_desktop) = desktop {
                    if run_desktop(&commands, &env, directory.as_deref()).is_err() {
                        let _ = logger.log_warning(
                            "Client desktop action failed",
                            "The interactive profile could not be verified or its command failed",
                            "The remaining steps are skipped. The action is not retried as the host and the stream continues",
                        );
                    }
                    return;
                }
                for command in commands {
                    if !run(&command, &env, directory.as_deref()).is_ok_and(|status| status.success()) {
                        let _ = logger.log_warning(
                            "Client action failed",
                            "A locally configured command failed to start or exited unsuccessfully",
                            "The host skips the remaining steps in this action and leaves the stream running",
                        );
                        break;
                    }
                }
            })?;
        Ok(())
    }
}

fn actions(owner: Weak<Pairing>, recv: mpsc::Receiver<Request>) {
    for (session, work) in recv {
        let Some(owner) = owner.upgrade() else { break };
        let logger = &owner.protocol.logger;
        let Some(session) = session.upgrade() else {
            let _ = logger.log_warning(
                "Client action expired",
                "The stream retired",
                "The host discards this queued action",
            );
            continue;
        };
        use routes::Queued;
        let (source, body, queued, sample) = match work {
            Work::Frame {
                epoch,
                frame: sent,
                datagrams,
            } => {
                let Some(observer) = &session.frame else {
                    continue;
                };
                let sample = Sample(&observer.slot, epoch);
                let body = if observer.origin.is_some() {
                    let Some(bytes) = sent.encode_datagrams(&datagrams) else {
                        let _ = logger.log_warning(
                            "Client observation skipped",
                            "The submitted picture has incomplete or invalid datagram timing",
                            "The host drops this sample and continues the stream",
                        );
                        continue;
                    };
                    bytes
                } else {
                    Vec::new()
                };
                (
                    sdk::Source::FrameSent,
                    body,
                    Queued::Frame { epoch, frame: sent },
                    Some(sample),
                )
            }
            Work::Control {
                epoch,
                kind,
                body,
                received_ns,
            } => (
                session
                    .negotiated(kind, body.len())
                    .cloned()
                    .unwrap_or(sdk::Source::Control(kind)),
                body,
                Queued::Control { epoch, received_ns },
                None,
            ),
            Work::Interval {
                index,
                epoch,
                deadline,
            } => {
                let timer = &session.channels.timers[index];
                let sample = Sample(&timer.slot, epoch);
                if !session.live()
                    || session.channels.epoch() != epoch
                    || Instant::now() >= deadline
                {
                    let _ = logger.log_warning(
                        "Client observation expired",
                        "The stream, grant or observation interval changed while queued",
                        "The host drops this sample without calling the provider",
                    );
                    continue;
                }
                (
                    timer.source.clone(),
                    Vec::new(),
                    Queued::Interval { epoch, deadline },
                    Some(sample),
                )
            }
        };
        let Ok(Some(cert)) = owner
            .host
            .records
            .get(&format!("devices/{}", session.client.id))
        else {
            let _ = logger.log_warning(
                "Client action refused",
                "The device no longer exists",
                "The host discards this action",
            );
            continue;
        };
        if let Err(error) = owner.action(routes::Request {
            queued: Some(queued),
            metadata: Default::default(),
            context: &hooks::RequestContext::new(),
            cert: &cert,
            source,
            fields: Fields::new(),
            body: &body,
            session: Some(session.as_ref()),
        }) {
            if let Some(Sample(timer, epoch)) = &sample
                && matches!(
                    error,
                    routes::ActionError::Denied(..) | routes::ActionError::Disabled
                )
            {
                timer
                    .denied_epoch
                    .store(u64::from(*epoch) + 1, Ordering::Release);
            }
            let title = if matches!(error, routes::ActionError::ShortcutUnavailable) {
                "Client shortcut unavailable"
            } else {
                "Client control action unavailable"
            };
            let _ = logger.log_warning(
                title,
                error.reason(),
                "The host skips this action and keeps the connection",
            );
        }
    }
}

/// As with a locally configured detached application, no network-supplied
/// string becomes an executable, argument, working directory or shell script.
fn run(
    script: &str,
    env: &Environment,
    directory: Option<&str>,
) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut command = {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(script).process_group(0);
        c
    };
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd.exe");
        c.creation_flags(0x08000000)
            .args(["/D", "/S", "/C"])
            .raw_arg(script);
        c
    };
    command
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = directory {
        command.current_dir(dir);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    crate::desktop_identity::restrict(&mut command)?;
    #[cfg(windows)]
    crate::moonlight::verify_desktop_user()?;
    command.status()
}
