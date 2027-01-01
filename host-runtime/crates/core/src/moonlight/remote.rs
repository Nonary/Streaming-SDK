//! Trusted adapter for independent input and display sessions. The primary
//! slot serializes selection. Take secondary slots before the retained map, and
//! never enter a client provider while holding a reservation lock.
use super::*;
use streaming_host_sdk::{
    client::{SessionAction as Control, SessionBindings, SessionFacts, SessionMenu},
    session::screens::{MAX_SCREENS, ScreenUsage, Slot, select_slot},
};

type Owner = [u8; 32];
type Key = (Owner, u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Input,
    Monitor(Monitor),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Monitor {
    pub(crate) slot: u8,
    #[cfg(target_os = "linux")]
    pub(crate) source: crate::capture::VirtualScreenSource,
    pub(crate) policy: Policy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Policy {
    pub mute: bool,
    pub release_on_end: bool,
    pub release_on_disconnect: bool,
}

impl Policy {
    fn read(settings: &crate::config::Settings, app: &library::App) -> Self {
        let enabled = |key| {
            app.monitor_overrides
                .as_ref()
                .and_then(|v| v.get(key))
                .or_else(|| settings.option(key))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        };
        Self {
            mute: enabled("remote_monitor_mute_audio"),
            release_on_end: enabled("remote_monitor_disconnect_on_stream_end"),
            release_on_disconnect: enabled("remote_monitor_disconnect_on_client_disconnect"),
        }
    }
}

struct Retained {
    generation: Generation,
    game: shared::Game,
    watch: extensions::Watch,
    monitor: Monitor,
    display: media::DisplayHold,
    app: library::App,
    _activity: crate::activity::Lease,
}

pub(super) struct GameTile {
    id: u32,
    app: u32,
    lifetime: Weak<()>,
}

struct Confirmation {
    game: Weak<()>,
    replacement: Option<protocol::Entry>,
    until: Instant,
}

#[derive(Default)]
pub(super) struct State {
    // At most one currently resumable application per paired certificate.
    tiles: Mutex<BTreeMap<Owner, GameTile>>,
    retained: Mutex<BTreeMap<Key, Retained>>,
    confirmations: Mutex<BTreeMap<Owner, Confirmation>>,
}

impl State {
    fn retained(&self) -> MutexGuard<'_, BTreeMap<Key, Retained>> {
        self.retained.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn remember(&self, owner: Owner, tile: GameTile) {
        let mut tiles = self.tiles.lock().unwrap_or_else(|e| e.into_inner());
        tiles.retain(|_, t| t.lifetime.strong_count() != 0);
        if tile.lifetime.strong_count() != 0 {
            tiles.insert(owner, tile);
        }
    }

    pub(super) fn running_app(&self, owner: Owner, id: Option<u32>) -> Option<(u32, u32)> {
        let tiles = self.tiles.lock().unwrap_or_else(|e| e.into_inner());
        let tile = tiles.get(&owner)?;
        (id.is_none_or(|i| tile.id == i) && tile.lifetime.strong_count() > 0)
            .then_some((tile.id, tile.app))
    }

    pub(super) fn listed_game(&self, owner: Owner, game: &shared::Game) -> bool {
        let tiles = self.tiles.lock().unwrap_or_else(|e| e.into_inner());
        tiles
            .get(&owner)
            .is_some_and(|tile| tile.lifetime.ptr_eq(&Arc::downgrade(&game.lifetime)))
    }

    pub(super) fn forget(&self, owner: Owner) {
        self.tiles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&owner);
        self.clear_confirmation(owner);
    }

    pub(super) fn clear_confirmation(&self, owner: Owner) {
        self.confirmations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&owner);
    }

    pub(super) fn clear(&self) {
        let held = std::mem::take(&mut *self.retained());
        drop(held);
    }

    pub(super) fn release(&self, owner: Owner, voluntary: bool) -> bool {
        let removed: Vec<_> = self
            .retained()
            .extract_if(.., |(client, _), entry| {
                *client == owner && (!voluntary || entry.monitor.policy.release_on_disconnect)
            })
            .collect();
        !removed.is_empty()
    }

    pub(super) fn confirm(
        &self,
        owner: Owner,
        game: &Weak<()>,
        replacement: Option<&protocol::Entry>,
    ) -> bool {
        let mut prompts = self.confirmations.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        prompts.retain(|_, prompt| prompt.game.strong_count() > 0 && prompt.until > now);
        if prompts
            .remove(&owner)
            .is_some_and(|p| p.game.ptr_eq(game) && p.replacement.as_ref() == replacement)
        {
            return true;
        }
        prompts.insert(
            owner,
            Confirmation {
                game: game.clone(),
                replacement: replacement.cloned(),
                until: now + Duration::from_secs(60),
            },
        );
        false
    }

    pub(super) fn session_id(&self, launch: &Launch) -> Option<u64> {
        let m = launch.extension.as_ref()?.remote_monitor()?;
        self.retained()
            .get(&(launch.owner, m.slot))?
            .watch
            .session_id()
    }

    pub(super) fn connected(&self, launch: &Launch) {
        if let Some(m) = launch.extension.as_ref().and_then(|s| s.remote_monitor())
            && let Some(mut previous) = self.retained().remove(&(launch.owner, m.slot))
        {
            previous.watch.reattach();
        }
    }

    pub(super) fn pause(
        &self,
        launch: &Launch,
        display: media::DisplayHold,
        watch: &RefCell<extensions::Watch>,
    ) {
        let Some(session) = &launch.extension else {
            return;
        };
        let Some(&monitor) = session.remote_monitor() else {
            return;
        };
        if monitor.policy.release_on_end
            || !session.can_view()
            || monitor.policy.release_on_disconnect
                && session.client_disconnected.load(Ordering::Acquire)
        {
            return;
        }
        let mut watch = watch.take();
        watch.pause();
        self.retained().insert(
            (launch.owner, monitor.slot),
            Retained {
                _activity: launch.activity.clone(),
                generation: Arc::downgrade(&launch.cancelled),
                game: launch.game.clone(),
                watch,
                monitor,
                display,
                app: launch
                    .app
                    .clone()
                    .expect("monitor always has a catalog identity"),
            },
        );
    }
}

#[derive(Default)]
pub(super) struct Inventory {
    inputs: std::collections::BTreeSet<Owner>,
    monitors: BTreeMap<Key, (Slot, Monitor, String)>,
}

impl Inventory {
    pub(super) fn any(&self) -> bool {
        !self.inputs.is_empty() || !self.monitors.is_empty()
    }

    pub(super) fn has_input(&self, owner: Owner) -> bool {
        self.inputs.contains(&owner)
    }

    pub(super) fn profile(&self, owner: Owner) -> Option<&str> {
        self.monitors
            .iter()
            .find(|((client, _), _)| *client == owner)
            .map(|(_, (_, _, uuid))| uuid.as_str())
    }

    pub(super) fn has_monitor(&self, owner: Owner) -> bool {
        self.profile(owner).is_some()
    }

    pub(super) fn can_reconnect(&self, owner: Owner, control: Control) -> bool {
        match control {
            Control::Input => self.has_input(owner),
            Control::Monitor => self
                .monitors
                .iter()
                .any(|((client, _), (slot, _, _))| *client == owner && *slot == Slot::Retained),
            _ => false,
        }
    }

    pub(super) fn monitor_id(&self, owner: Owner, buttons: &SessionBindings) -> Option<u32> {
        self.profile(owner).map(|uuid| {
            buttons
                .by_uuid(uuid)
                .and_then(|action| buttons.button(action))
                .map_or_else(
                    || crate::catalog_store::moonlight_app_id(uuid),
                    |b| b.entry.id,
                )
        })
    }

    fn separate_game(&self, desktop: Option<GameDisplay<'_>>) -> bool {
        desktop.is_some_and(|game| {
            (game.display.share_owner.is_some() || game.display.owned_virtual())
                && !game
                    .owner
                    .is_some_and(|id| self.monitors.contains_key(&(id, 0)) && game.shareable(id))
        })
    }

    fn used(&self, desktop: Option<GameDisplay<'_>>) -> usize {
        self.monitors.len() + usize::from(self.separate_game(desktop))
    }
}

fn screen_phase(launch: &Launch) -> Slot {
    if launch.cancelled.load(Ordering::Acquire) {
        Slot::Stopping
    } else if launch.extension.as_ref().is_some_and(|s| s.live()) {
        Slot::Streaming
    } else {
        Slot::Starting
    }
}

#[derive(Clone, Copy)]
struct GameDisplay<'a> {
    owner: Option<Owner>,
    display: &'a media::DisplayHold,
    game: &'a shared::Game,
    phase: Slot,
}

impl<'a> GameDisplay<'a> {
    fn current(primary: Option<&'a Launch>, paused: Option<&'a Paused>) -> Option<Self> {
        primary
            .and_then(|l| {
                Some(Self {
                    owner: Some(l.owner),
                    display: l.display.as_ref()?,
                    game: &l.game,
                    phase: screen_phase(l),
                })
            })
            .or_else(|| {
                let p = paused?;
                Some(Self {
                    owner: p.owner,
                    display: p.display.as_ref()?,
                    game: &p.game,
                    phase: Slot::Retained,
                })
            })
    }

    fn shareable(&self, owner: Owner) -> bool {
        self.owner == Some(owner)
            && self.display.share_owner.as_ref() == Some(&data_encoding::HEXLOWER.encode(&owner))
    }
}

pub(crate) struct DisplayUsage {
    pub max: usize,
    pub used: usize,
    pub clients: BTreeMap<String, ScreenUsage>,
}

pub(super) struct MonitorPlan {
    pub monitor: Monitor,
    pub app: library::App,
    pub game: shared::Game,
    // Compare the display owner across external calls without extending a
    // game's lifetime or making the independent monitor a game viewer.
    pub origin: Option<Weak<()>>,
    pub retained: bool,
    pub display: Option<media::DisplayHold>,
}

fn limit(settings: &crate::config::Settings) -> usize {
    settings
        .option("virtual_display_max_clients")
        .and_then(|v| v.as_u64())
        .unwrap_or(4)
        .clamp(1, MAX_SCREENS.into()) as usize
}

impl Sessions {
    /// Snapshot the same reservations used for admission. Do not query an
    /// OS display provider or hold a lock while serializing the console reply.
    pub(crate) fn display_usage(&self, settings: &crate::config::Settings) -> DisplayUsage {
        let primary = self.lock();
        let paused = self.paused();
        let state = self.inventory();
        let desktop = GameDisplay::current(primary.as_ref(), paused.as_ref());
        let mut clients = BTreeMap::<String, ScreenUsage>::new();
        for (&(owner, slot), &(phase, _, _)) in &state.monitors {
            let shared = desktop.filter(|game| slot == 0 && game.shareable(owner));
            clients
                .entry(data_encoding::HEXLOWER.encode(&owner))
                .or_default()
                .observe(shared.map_or(phase, |game| phase.shared(game.phase)));
        }
        if let Some(game) = desktop
            && let Some(owner) = game.owner
            && state.separate_game(desktop)
        {
            clients
                .entry(data_encoding::HEXLOWER.encode(&owner))
                .or_default()
                .observe(game.phase);
        }
        DisplayUsage {
            max: limit(settings),
            used: state.used(desktop),
            clients,
        }
    }

    /// Called under the primary reservation, after host policy has selected
    /// a managed game output. Only the first owned screen can be shared.
    #[cfg(not(target_os = "macos"))]
    pub(super) fn game_display(
        &self,
        owner: Owner,
        settings: &crate::config::Settings,
        device: bool,
    ) -> Result<Option<media::DisplayHold>, Failure> {
        let state = self.inventory();
        if device && let Some((phase, _, _)) = state.monitors.get(&(owner, 0)) {
            let display = match phase {
                Slot::Streaming => self.additional().iter().find_map(|c| {
                    let slot = c.lock();
                    let l = slot.as_ref().filter(|l| l.owner == owner)?;
                    let session = l.extension.as_ref()?;
                    if session.live() && session.remote_monitor()?.slot == 0 {
                        l.display.clone()
                    } else {
                        None
                    }
                }),
                Slot::Retained => self
                    .remote
                    .retained()
                    .get(&(owner, 0))
                    .map(|h| h.display.clone()),
                _ => None,
            };
            let id = data_encoding::HEXLOWER.encode(&owner);
            return display
                .filter(|d| d.share_owner.as_ref() == Some(&id))
                .map(|d| Some(d.for_other_role()))
                .ok_or(Failure::StreamCapacity(
                    "The private display is not ready for sharing",
                ));
        }
        if state.monitors.len() >= limit(settings) {
            return Err(Failure::StreamCapacity(
                "The managed virtual display limit has been reached",
            ));
        }
        Ok(None)
    }

    pub(super) fn inventory(&self) -> Inventory {
        let mut inventory = Inventory::default();
        for channel in self.additional() {
            let slot = channel.lock();
            let Some(l) = slot.as_ref() else { continue };
            let Some(role) = l.extension.as_ref().and_then(|s| s.remote) else {
                continue;
            };
            match role {
                Role::Input => {
                    inventory.inputs.insert(l.owner);
                }
                Role::Monitor(m) => {
                    let phase = screen_phase(l);
                    let app = l.app.as_ref().expect("monitor catalog identity");
                    inventory
                        .monitors
                        .insert((l.owner, m.slot), (phase, m, app.uuid.clone()));
                }
            }
        }
        for (&key, held) in self.remote.retained().iter() {
            inventory
                .monitors
                .entry(key)
                .or_insert_with(|| (Slot::Retained, held.monitor, held.app.uuid.clone()));
        }
        inventory
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn first_monitor_source(
        &self,
        cert: &[u8],
    ) -> Option<(Slot, crate::capture::VirtualScreenSource)> {
        let owner = certificate_id(cert);
        self.inventory()
            .monitors
            .get(&(owner, 0))
            .map(|(slot, m, _)| (*slot, m.source))
    }

    pub(super) fn session_facts(
        &self,
        cert: &[u8],
        profile: &client::Profile,
        buttons: &SessionBindings,
        can_resume: bool,
    ) -> (SessionFacts, Option<Weak<()>>) {
        let grants = profile.policy.grants();
        let owner = certificate_id(cert);
        let slot = self.lock();
        let paused = self.paused();
        let current = paused
            .as_ref()
            .map(|p| (p.owner, &p.game, &p.app))
            .or_else(|| {
                slot.as_ref()
                    .filter(|l| l.active && !l.cancelled.load(Ordering::Acquire))
                    .map(|l| (Some(l.owner), &l.game, &l.app))
            });
        let state = self.inventory();
        let mut catalog = SessionFacts {
            hidden: Vec::new(),
            input: state.has_input(owner),
            monitor: state.has_monitor(owner),
            custom_monitor: state
                .profile(owner)
                .is_some_and(|id| buttons.by_uuid(id).is_none()),
            game: current.is_some(),
            owner: current.is_some_and(|(id, _, _)| id == Some(owner)),
            launch: grants.allows(access::LAUNCH),
            view: grants.view(),
            terminate: grants.allows(access::LAUNCH),
            running: None,
        };
        let lifetime = current
            .filter(|_| {
                can_resume
                    && catalog.view
                    && !catalog.owner
                    && !catalog.monitor
                    && buttons.button(Control::RunningGame).is_some()
            })
            .map(|(_, game, app)| {
                catalog.running = Some(
                    app.as_ref()
                        .map_or_else(|| profile.desktop(), library::App::entry),
                );
                Arc::downgrade(&game.lifetime)
            });
        (catalog, lifetime)
    }

    /// Called after releasing the session locks. Bind the optional join tile
    /// only after the complete page has also passed projection validation.
    pub(super) fn session_controls(
        &self,
        pairing: &Pairing,
        facts: &SessionFacts,
        lifetime: Option<Weak<()>>,
        profile: &client::Profile,
        apps: &[library::App],
        permits: impl Fn(&str) -> bool,
    ) -> (SessionMenu, Option<GameTile>) {
        let Some(provider) = pairing.protocol.session_menu() else {
            return Default::default();
        };
        let buttons = &pairing.protocol.buttons;
        let proposed = provider.call(protocol::MENU, facts).and_then(|menu| {
            if menu.leading > menu.entries.len() || menu.entries.len() > buttons.buttons.len() {
                return None;
            }
            let mut seen = std::collections::BTreeSet::new();
            let mut output = SessionMenu::default();
            let mut copy = None;
            let occupied = |id| {
                apps.iter().any(|a| a.id == id)
                    || profile.catalog.tiles.iter().any(|t| t.entry.id == id)
            };
            for (index, mut entry) in menu.entries.into_iter().enumerate() {
                let action = buttons.by_uuid(&entry.uuid)?;
                if !seen.insert(action)
                    || entry.name.trim().is_empty()
                    || entry.name.len() > 1024
                    || entry.name.chars().any(char::is_control)
                    || !(2..=i32::MAX as u32).contains(&entry.id)
                    || (action != Control::RunningGame && buttons.by_id(entry.id) != Some(action))
                {
                    return None;
                }
                let allowed = match action {
                    Control::DisconnectInput => {
                        facts.input && facts.terminate && permits(protocol::operations::CANCEL)
                    }
                    Control::DisconnectMonitor => {
                        facts.monitor && facts.terminate && permits(protocol::operations::CANCEL)
                    }
                    Control::Terminate => {
                        facts.game && facts.terminate && permits(protocol::operations::CANCEL)
                    }
                    Control::Resume => {
                        (facts.monitor || facts.game)
                            && facts.view
                            && permits(protocol::operations::RESUME)
                    }
                    Control::RunningGame => {
                        facts.running.is_some() && permits(protocol::operations::RESUME)
                    }
                    Control::Input => {
                        facts.view
                            && facts.launch
                            && (facts.input || !facts.hidden.contains(&action))
                            && permits(protocol::operations::INPUT)
                    }
                    Control::Monitor => {
                        facts.view
                            && facts.launch
                            && !facts.hidden.contains(&action)
                            && permits(protocol::operations::LAUNCH)
                    }
                };
                if !allowed
                    || apps
                        .iter()
                        .any(|app| app.uuid.eq_ignore_ascii_case(&entry.uuid))
                    || profile
                        .catalog
                        .tiles
                        .iter()
                        .any(|tile| tile.entry.uuid.eq_ignore_ascii_case(&entry.uuid))
                {
                    continue;
                }
                if action == Control::RunningGame {
                    let app = facts.running.as_ref()?.id;
                    // The provider can propose its preferred seed. It cannot
                    // make an alias overshadow an application or a control.
                    let mut taken: std::collections::BTreeSet<_> = apps
                        .iter()
                        .map(|a| a.id)
                        .chain(profile.catalog.tiles.iter().map(|t| t.entry.id))
                        .collect();
                    taken.insert(app);
                    while entry.id < 2
                        || taken.contains(&entry.id)
                        || buttons.by_id(entry.id).is_some()
                    {
                        entry.id = (entry.id + 1) & 0x7fff_ffff;
                    }
                    copy = Some(GameTile {
                        id: entry.id,
                        app,
                        lifetime: lifetime.clone()?,
                    });
                } else if occupied(entry.id) {
                    continue;
                }
                output.leading += usize::from(index < menu.leading);
                output.entries.push(entry);
            }
            Some((output, copy))
        });
        proposed.unwrap_or_else(|| {
            let _ = self.logger.log_warning(
                "Session menu omitted",
                "The provider did not return a valid list of declared actions",
                "The paired client can still use the ordinary application catalog",
            );
            Default::default()
        })
    }

    // The caller holds the primary and paused locks for the same snapshot.
    pub(super) fn expose_game(
        &self,
        cert: &[u8],
        slot: Option<&Launch>,
        paused: Option<&Paused>,
    ) -> bool {
        let owner = certificate_id(cert);
        let state = self.inventory();
        !state.any()
            || (!state.has_input(owner)
                && !state.has_monitor(owner)
                && paused
                    .as_ref()
                    .map(|p| p.owner)
                    .unwrap_or_else(|| slot.as_ref().map(|l| l.owner))
                    == Some(owner))
    }

    pub(super) fn select_monitor(
        &self,
        pairing: &Pairing,
        owner: Owner,
        state: &Inventory,
        requested: Option<library::App>,
        primary: Option<&Launch>,
    ) -> Result<MonitorPlan, Failure> {
        if state.has_input(owner) {
            return Err(Failure::StreamCapacity(
                "Disconnect Remote Input before starting a monitor",
            ));
        }
        if let (Some(previous), Some(app)) = (state.profile(owner), &requested)
            && !previous.eq_ignore_ascii_case(&app.uuid)
        {
            return Err(Failure::StreamCapacity(
                "Disconnect Monitor before selecting a different monitor profile",
            ));
        }
        let mut slots = [Slot::Empty; MAX_SCREENS as usize];
        for (&(client, slot), (phase, _, _)) in &state.monitors {
            if client == owner {
                slots[slot as usize] = *phase;
            }
        }
        let create = requested.is_some()
            && state
                .profile(owner)
                .is_none_or(|id| pairing.protocol.buttons.by_uuid(id) == Some(Control::Monitor));
        let index = select_slot(&slots, create).ok_or(Failure::StreamCapacity(
            "No Remote Monitor screen is available to start or resume",
        ))?;
        let settings = launch_requirement(
            &self.logger,
            "Remote Monitor policy",
            "The host could not verify the saved Remote Monitor settings",
            || pairing.config.snapshot(),
        )?;
        if slots[index as usize] == Slot::Retained {
            let retained = self.remote.retained();
            let held = retained
                .get(&(owner, index))
                .ok_or(Failure::StreamTargetUnavailable(
                    "The retained monitor was released before resume",
                ))?;
            return Ok(MonitorPlan {
                monitor: Monitor {
                    policy: Policy::read(&settings.value, &held.app),
                    ..held.monitor
                },
                app: held.app.clone(),
                game: held.game.clone(),
                origin: Some(Arc::downgrade(&held.game.lifetime)),
                retained: true,
                display: Some(held.display.clone()),
            });
        }
        let app = requested.ok_or(Failure::StreamTargetUnavailable(
            "No retained Remote Monitor",
        ))?;
        let limit = limit(&settings.value);
        let paused = self.paused();
        let desktop = GameDisplay::current(primary, paused.as_ref());
        let same_screen = desktop.filter(|game| index == 0 && game.shareable(owner));
        let shared = same_screen.map(|game| game.display.for_other_role());
        if shared.is_none() && state.used(desktop) >= limit {
            return Err(Failure::StreamCapacity(
                "The managed virtual display limit has been reached",
            ));
        }
        #[cfg(target_os = "linux")]
        let source = if let Some(display) = &shared {
            display.source
        } else {
            let configured = launch_requirement(
                &self.logger,
                "Remote Monitor output",
                "The managed Virtual Screen card selection could not be read",
                || pairing.virtual_screen().session_source(),
            )?;
            // Leave the ordinary application connector available whenever the
            // managed pool has another output. The broker is authoritative.
            let free = |n| {
                !state
                    .monitors
                    .values()
                    .any(|(_, m, _)| m.source.connector == n)
                    && desktop.is_none_or(|game| game.display.source.connector != n)
            };
            choose_connector(configured, free, hdr_edid::vacant).ok_or(Failure::StreamCapacity(
                "All managed virtual connectors are reserved",
            ))?
        };
        Ok(MonitorPlan {
            monitor: Monitor {
                slot: index,
                #[cfg(target_os = "linux")]
                source,
                policy: Policy::read(&settings.value, &app),
            },
            app,
            game: shared::Game::default(),
            origin: same_screen.map(|held| Arc::downgrade(&held.game.lifetime)),
            retained: false,
            display: shared,
        })
    }
}

#[cfg(target_os = "linux")]
fn choose_connector(
    configured: crate::capture::VirtualScreenSource,
    free: impl Fn(u32) -> bool,
    vacant: impl Fn(crate::capture::VirtualScreenSource) -> Option<bool>,
) -> Option<crate::capture::VirtualScreenSource> {
    let mut installed = false;
    let mut unverified = None;
    for connector in (1..=u32::from(MAX_SCREENS))
        .filter(|n| *n != configured.connector)
        .chain([configured.connector])
    {
        let candidate = crate::capture::VirtualScreenSource {
            connector,
            ..configured
        };
        if let Some(available) = vacant(candidate) {
            installed = true;
            if available && free(connector) {
                return Some(candidate);
            }
        } else if unverified.is_none() && free(connector) {
            unverified = Some(candidate);
        }
    }
    // The desktop broker may only be available at PLAY. Never extend a
    // visible pool by inventing extra connectors when all its slots are used.
    if installed { None } else { unverified }
}

pub(super) fn application(entry: protocol::Entry) -> library::App {
    let mut app = library::desktop();
    app.id = entry.id;
    app.uuid = entry.uuid;
    app.name = entry.name;
    app.exclude_global = true;
    app
}

// A paused transport keeps the same token, while reattaching creates
// a new generation. Weak references never keep a retired session alive.
pub(super) type Generation = Weak<AtomicBool>;

impl Sessions {
    // Caller holds the primary reservation. An old callback may retire only
    // the generation it assessed, including during an input-only retry.
    pub(super) fn stop_remote(&self, owner: Owner, control: Control) {
        for channel in self.additional() {
            let selected = channel.lock().as_ref().is_some_and(|l| {
                l.owner == owner
                    && matches!(
                        (control, l.extension.as_ref().and_then(|s| s.remote)),
                        (Control::DisconnectInput, Some(Role::Input))
                            | (Control::DisconnectMonitor, Some(Role::Monitor(_)))
                    )
            });
            if selected {
                self.update_channel_access(&channel, Some(owner), false, access::Grants(0));
            }
        }
        if control == Control::DisconnectMonitor {
            self.remote.release(owner, false);
        }
    }

    pub(super) fn remote_generations(&self, owner: Owner, control: Control) -> Vec<Generation> {
        let mut generations = Vec::new();
        for channel in self.additional() {
            let slot = channel.lock();
            if let Some(l) = slot.as_ref().filter(|l| l.owner == owner)
                && matches!(
                    (control, l.extension.as_ref().and_then(|s| s.remote)),
                    (Control::DisconnectInput, Some(Role::Input))
                        | (Control::DisconnectMonitor, Some(Role::Monitor(_)))
                )
            {
                generations.push(Arc::downgrade(&l.cancelled));
            }
        }
        if control == Control::DisconnectMonitor {
            for ((client, _), held) in self.remote.retained().iter() {
                if *client == owner {
                    generations.push(held.generation.clone());
                }
            }
        }
        generations
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn allocation_respects_the_managed_pool_and_external_ownership() {
    use crate::capture::VirtualScreenSource;
    let configured = VirtualScreenSource {
        card: Some(2),
        connector: 1,
    };
    let vacant = |s: VirtualScreenSource| {
        assert_eq!(s.card, Some(2));
        match s.connector {
            1 | 3 => Some(true),
            2 | 4 => Some(false),
            _ => None,
        }
    };
    assert_eq!(
        choose_connector(configured, |_| true, vacant)
            .unwrap()
            .connector,
        3
    );
    assert_eq!(
        choose_connector(configured, |n| n != 3, vacant),
        Some(configured)
    );
    assert_eq!(
        choose_connector(configured, |n| n != 1 && n != 3, vacant),
        None
    );
}
