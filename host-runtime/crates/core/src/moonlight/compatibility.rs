//! Translate the client's protocol projection into existing session operations.
use super::{Mode, Sessions, certificate_id, launch_requirement, library};
use crate::{
    Pairing,
    client::{Profile, access::Grants, stream::Session, validation},
    pairing::Failure,
};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    sync::{Arc, atomic::Ordering},
};
use streaming_host_network_reporting::{Condition, ReasonCode};
use streaming_host_sdk::client::SessionAction as Control;
use streaming_host_sdk::client::{DisplayMode, Entry, Tile, TileAction};
use streaming_host_sdk::logging::{FailureAction, Warning};
use streaming_host_services::{HostEvidence, Origin};

pub(super) type Fields<'a> = BTreeMap<Cow<'a, str>, Cow<'a, str>>;

#[cfg(target_os = "macos")]
pub(super) fn virtual_ready(_: &Pairing) -> bool {
    false
}

#[cfg(not(target_os = "macos"))]
pub(super) fn virtual_ready(pairing: &Pairing) -> bool {
    #[cfg(target_os = "linux")]
    {
        pairing
            .virtual_screen()
            .session_source()
            .is_ok_and(super::hdr_edid::installed)
    }
    #[cfg(windows)]
    {
        pairing.config.snapshot().is_ok_and(|s| {
            !super::windows_display::Policy::read(&s.value, None, Some(true)).unsupported_driver
        }) && crate::drivers::windows::display_ready()
    }
}

/// Real, visible entries always take priority over synthetic actions.
pub(super) fn entries(profile: &Profile, apps: &[library::App], ready: bool) -> Vec<Entry> {
    let mut entries = vec![profile.desktop()];
    entries.extend(
        apps.iter()
            .filter(|app| !app.preset || profile.catalog.include_presets)
            .map(library::App::entry),
    );
    for tile in &profile.catalog.tiles {
        if tile.action == TileAction::VirtualDesktop && !ready {
            continue;
        }
        let e = &tile.entry;
        if !apps
            .iter()
            .any(|app| app.id == e.id || app.uuid.eq_ignore_ascii_case(&e.uuid))
        {
            entries.push(e.clone());
        }
    }
    entries
}

pub(crate) struct Target {
    pub(crate) id: u32,
    pub(super) special: Option<Tile>,
    pub(super) control: Option<Control>,
}

pub(super) fn uuid<'a>(profile: &Profile, fields: &'a Fields<'_>) -> Option<&'a str> {
    fields
        .get(profile.target_key()?)
        .map(|v| v.as_ref())
        .filter(|s| !s.is_empty())
}

impl Sessions {
    pub(crate) fn connected(&self, cert: &[u8]) -> Option<Arc<Session>> {
        let owner = certificate_id(cert);
        self.channels().into_iter().find_map(|channel| {
            channel
                .lock()
                .as_ref()
                .filter(|l| l.owner == owner && l.active)
                .and_then(|l| l.extension.clone())
                .filter(|s| s.live())
        })
    }

    pub(crate) fn disconnect(&self, cert: &[u8]) -> bool {
        let owner = certificate_id(cert);
        let mut disconnected = false;
        for channel in self.channels() {
            let target = {
                let slot = channel.lock();
                let Some(l) = slot.as_ref().filter(|l| l.owner == owner) else {
                    continue;
                };
                let Some(session) = l.extension.as_ref() else {
                    continue;
                };
                // A pending reconnect must not resurrect a display just
                // released by the operator. It has no active authority yet.
                if session.remote.is_some() && l.authority.is_none() {
                    drop(slot);
                    self.update_channel_access(&channel, Some(owner), false, Grants(0));
                    disconnected = true;
                    continue;
                }
                if !l.active || (!session.live() && session.remote.is_none()) {
                    continue;
                }
                session.client_disconnected.store(true, Ordering::Release);
                l.authority.clone()
            };
            if let Some(target) = target {
                let receipt =
                    target.assess_access_withdrawal(Origin::component("Operator disconnect"));
                disconnected |= receipt.decision == streaming_host_services::Decision::Terminate;
            }
        }
        self.remote.release(owner, true) || disconnected
    }

    pub(crate) fn update_access(&self, cert: &[u8], enabled: bool, grants: Grants) {
        let owner = certificate_id(cert);
        for channel in self.channels() {
            self.update_channel_access(&channel, Some(owner), enabled, grants);
        }
        if !enabled || !grants.view() {
            self.remote.forget(owner);
            self.remote.release(owner, false);
        }
    }

    /// Called with Pairing's stream registration lock. No new application
    /// can enter between revoking these individual connections and releasing
    /// a game that is already paused.
    pub(crate) fn close_application(&self) {
        {
            let _slot = self.lock();
            self.cancel_console_start();
        }
        // Invalidate viewers before the primary checks whether it must
        // retain the application for another device.
        for channel in self.channels().into_iter().rev() {
            if !channel
                .lock()
                .as_ref()
                .is_some_and(|l| l.extension.as_ref().is_some_and(|s| s.remote.is_some()))
            {
                self.update_channel_access(&channel, None, false, Grants(0));
            }
        }
        let game = self.paused().take();
        drop(game);
    }

    pub(super) fn update_channel_access(
        &self,
        channel: &super::Channel,
        owner: Option<[u8; 32]>,
        enabled: bool,
        grants: Grants,
    ) {
        let (generation, active) = {
            let slot = channel.lock();
            let Some(launch) = slot
                .as_ref()
                .filter(|l| owner.is_none_or(|id| id == l.owner))
            else {
                return;
            };
            if let Some(session) = &launch.extension {
                session.update(if enabled { grants } else { Grants(0) });
            }
            if enabled && grants.view() {
                return;
            }
            (launch.cancelled.clone(), launch.authority.clone())
        };
        // After PLAY use the session's actual enforcement callback. Pending
        // launches only own a reservation, cancelled by generation below.
        if let Some(target) = active {
            target.assess_access_withdrawal(Origin::component("Moonlight paired access"));
            return;
        }
        let stop = generation.clone();
        let mut target = self
            .host
            .manage_session(move |_| stop.store(true, Ordering::Release));
        let receipt = target.assess(
            Origin::component("Moonlight paired access"),
            Condition::new(ReasonCode::AuthorizationDenied)
                .with_error("The operator removed access for this connection"),
            HostEvidence::VerifiedSecurityViolation,
        );
        if generation.load(Ordering::Acquire) {
            let mut warning = Warning::new(
                "Moonlight access revoked",
                "The operator has withdrawn access to this session",
                "The host stops this client's connection",
            )
            .for_operation("moonlight.access", FailureAction::FailOperation);
            warning.audit_id = Some(receipt.audit_id.get());
            let _ = self.logger.record_warning(warning);
            let mut slot = channel.lock();
            if slot
                .as_ref()
                .is_some_and(|l| l.pending() && Arc::ptr_eq(&l.cancelled, &generation))
            {
                *slot = None;
            }
        }
    }

    pub(crate) fn resolve_target(
        &self,
        pairing: &Pairing,
        profile: &Profile,
        fields: &Fields<'_>,
        owner: [u8; 32],
        retained: Option<&Entry>,
        resume_profile: Option<&str>,
    ) -> Result<Option<Target>, Failure> {
        let buttons = &pairing.protocol.buttons;
        let system_key = pairing.protocol.system_identifier();
        let raw_uuid = system_key
            .and_then(|key| fields.get(key))
            .map(|v| v.as_ref())
            .filter(|v| !v.is_empty());
        let by_uuid = raw_uuid.and_then(|uuid| buttons.by_uuid(uuid));
        let selected_uuid = uuid(profile, fields).or(raw_uuid);
        if fields.iter().any(|(key, value)| {
            !value.is_empty()
                && pairing.protocol.required_identifier(key)
                && selected_uuid.is_none_or(|id| !value.eq_ignore_ascii_case(id))
        }) {
            return Err(Failure::InvalidLaunch(
                "The selected application identifiers disagree",
            ));
        }
        // Resume belongs to the verified owner of the retained display.
        // Editing or removing its Library entry must not strand the lease.
        if let Some(held) =
            resume_profile.filter(|id| crate::catalog_store::valid_monitor_uuid(id, buttons))
            && uuid(profile, fields)
                .or(raw_uuid)
                .is_some_and(|id| held.eq_ignore_ascii_case(id))
        {
            let id = crate::catalog_store::moonlight_app_id(held);
            if fields.get("appid").is_some_and(|value| {
                !matches!(value.as_ref(), "0" | "-1") && value.parse::<u32>().ok() != Some(id)
            }) {
                return Err(Failure::InvalidLaunch(
                    "The retained monitor identifiers disagree",
                ));
            }
            return Ok(Some(Target {
                id,
                control: None,
                special: None,
            }));
        }
        if !profile.active && by_uuid.is_none() {
            // Core monitor profiles have their own public UUIDs even when
            // the paired client has no optional protocol selected.
            if let Some(uuid) =
                raw_uuid.filter(|id| crate::catalog_store::valid_monitor_uuid(id, buttons))
                && let Some(app) = library::catalog(pairing)?
                    .into_iter()
                    .find(|a| a.monitor_overrides.is_some() && a.uuid.eq_ignore_ascii_case(uuid))
            {
                if fields.get("appid").is_some_and(|id| {
                    !matches!(id.as_ref(), "0" | "-1") && id.parse::<u32>().ok() != Some(app.id)
                }) {
                    return Err(Failure::InvalidLaunch(
                        "The monitor profile identifiers disagree",
                    ));
                }
                return Ok(Some(Target {
                    id: app.id,
                    control: None,
                    special: None,
                }));
            }
            if fields
                .iter()
                .any(|(key, value)| !value.is_empty() && pairing.protocol.protocol_identifier(key))
            {
                return Err(Failure::StreamTargetUnavailable(
                    "The selected application identifier could not be verified",
                ));
            }
        }
        // A system identifier also addresses entries without a default protocol.
        // A stale UUID must never silently select the accompanying numeric
        // target or turn a targeted cancel into a general cancellation.
        let uuid = selected_uuid;
        let numeric = fields
            .get("appid")
            .filter(|s| {
                !(Some(s.as_ref()) == profile.selection.missing_id.as_deref()
                    && uuid.is_some_and(validation::uuid)
                    || by_uuid.is_some() && s.as_ref() == "-1")
            })
            .map(|s| {
                s.parse::<u32>()
                    .map_err(|_| Failure::InvalidLaunch("The application ID is invalid"))
            })
            .transpose()?;
        let by_number = numeric.and_then(|id| buttons.by_id(id));
        let occupied = |id| -> Result<bool, Failure> {
            Ok(profile.catalog.tiles.iter().any(|tile| tile.entry.id == id)
                || library::find_app(pairing, id)?.is_some())
        };
        let id_for = |action| {
            buttons
                .button(action)
                .map(|b| b.entry.id)
                .ok_or(Failure::StreamTargetUnavailable(
                    "This session action is not installed",
                ))
        };
        let copy = by_number.or(by_uuid) == Some(Control::RunningGame);
        if (copy || numeric.is_some_and(|id| id > 1 && by_number.is_none()))
            && uuid.is_none_or(|_| by_uuid == Some(Control::RunningGame))
            && let Some((id, app)) = self.remote.running_app(
                owner,
                numeric.filter(|&n| n != 0 && buttons.by_id(n) != Some(Control::RunningGame)),
            )
        {
            // A catalog edit may have occupied the cached tile. Numeric-only
            // requests then select the configured app, never its old meaning.
            if !occupied(id)?
                && (by_number != Some(Control::RunningGame)
                    || !occupied(id_for(Control::RunningGame)?)?)
            {
                return Ok(Some(Target {
                    id: app,
                    control: Some(Control::RunningGame),
                    special: None,
                }));
            }
        }
        if let Some(control) = by_number.or(by_uuid) {
            if numeric.is_some_and(|id| id != 0 && by_number != Some(control))
                || raw_uuid
                    .or(uuid)
                    .is_some_and(|id| buttons.by_uuid(id) != Some(control))
            {
                return Err(Failure::InvalidLaunch(
                    "The remote control identifiers disagree",
                ));
            }
            let id = numeric.filter(|n| *n != 0).unwrap_or(id_for(control)?);
            // An installed entry owns a conflicting ID. Never interpret a
            // configured app as a synthetic close or disconnect operation.
            let collision = occupied(id)?;
            if !collision && control == Control::RunningGame {
                return Err(Failure::StreamTargetUnavailable(
                    "The client has no current copy of this running application",
                ));
            }
            if !collision {
                return Ok(Some(Target {
                    id,
                    control: Some(control),
                    special: None,
                }));
            }
            if by_uuid.is_some() {
                return Err(Failure::StreamTargetUnavailable(
                    "The remote control identity conflicts with a configured application",
                ));
            }
        }
        if numeric.is_none() && uuid.is_none() {
            return Ok(None);
        }
        if let Some(app) = retained
            && numeric.is_none_or(|id| id == 0 || id == app.id)
            && uuid.map_or(numeric == Some(app.id), |u| {
                app.uuid.eq_ignore_ascii_case(u)
            })
        {
            return Ok(Some(Target {
                id: app.id,
                control: None,
                special: None,
            }));
        }
        if uuid.is_none()
            && !profile
                .catalog
                .tiles
                .iter()
                .any(|tile| Some(tile.entry.id) == numeric)
        {
            return Ok(numeric.map(|id| Target {
                id,
                special: None,
                control: None,
            }));
        }
        let apps = launch_requirement(
            &self.logger,
            "Selected application identity",
            "The host could not verify the requested application UUID",
            || library::catalog(pairing),
        )?;
        let catalog = entries(profile, &apps, virtual_ready(pairing));
        let mut matches = catalog
            .iter()
            .filter(|a| uuid.map_or(Some(a.id) == numeric, |u| a.uuid.eq_ignore_ascii_case(u)));
        // A stale numeric ID is acceptable only when it does not select a
        // different entry. Never resolve an ambiguous UUID by list order.
        let Some(entry) = matches.next().filter(|e| {
            matches.next().is_none()
                && numeric
                    .is_none_or(|id| id == 0 || id == e.id || !catalog.iter().any(|a| a.id == id))
        }) else {
            return Err(Failure::StreamTargetUnavailable(
                "The application identifiers do not select one available target",
            ));
        };
        let special = profile
            .catalog
            .tiles
            .iter()
            .find(|tile| &tile.entry == entry && !apps.iter().any(|app| app.id == entry.id))
            .cloned();
        Ok(Some(Target {
            id: entry.id,
            control: None,
            special,
        }))
    }
}

impl From<Mode> for DisplayMode {
    fn from(mode: Mode) -> Self {
        Self {
            width: mode.width,
            height: mode.height,
            refresh_millihz: mode.fps * 1000,
        }
    }
}

pub(super) fn wire_mode(mode: DisplayMode) -> Option<Mode> {
    Mode::parse(&format!("{}x{}x{}", mode.width, mode.height, mode.fps()))
}

#[cfg(not(target_os = "macos"))]
pub(super) fn display_mode(
    mode: Mode,
    requested: Option<DisplayMode>,
) -> streaming_host_display_engine::Mode {
    let mut display = streaming_host_display_engine::Mode {
        width: mode.width,
        height: mode.height,
        refresh_millihz: mode.fps * 1000,
    };
    if let Some(requested) = requested {
        display.width = requested.width;
        display.height = requested.height;
        display.refresh_millihz = requested.refresh_millihz;
    }
    display
}

#[cfg(test)]
pub(crate) struct ConnectedFixture {
    claim: super::PlayClaim,
    running: Option<super::application::Running>,
    display: super::media::DisplayHold,
    pub(crate) reused_display: bool,
}

#[cfg(test)]
impl ConnectedFixture {
    #[cfg(target_os = "linux")]
    pub(crate) fn local_viewer(&self) -> std::io::Result<std::sync::Arc<super::local::Source>> {
        self.claim
            .local_viewer(super::local::Source::new(640, 480)?)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn video_encoder(
        &self,
    ) -> Result<streaming_host_services::encoder::EncoderVideo, crate::Error> {
        use streaming_host_sdk::encoder::{Codec, EncoderConfig, FrameKind, FrameRate};
        let host = &self.claim.runtime.host;
        let mut registry = streaming_host_services::encoder::EncoderRegistry::default();
        crate::encoder::register_builtin(&mut registry);
        let config = EncoderConfig::new(
            Codec::H264,
            640,
            480,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            5_000_000,
            FrameKind::DmaBuf,
        );
        let encoder = registry.start(config, host.manage_request(|_| {}))?;
        encoder.activate(host.manage_session(|_| {}))?;
        Ok(encoder)
    }

    pub(crate) fn launcher_grant(&self, pairing: &crate::Pairing) -> std::io::Result<String> {
        Ok(self.claim.launcher_grant(pairing)?.value().to_owned())
    }

    /// The precise connection exercised by this fixture, even when this
    /// caller also has a primary game or another monitor.
    pub(crate) fn session(&self) -> Arc<Session> {
        self.claim
            .channel
            .lock()
            .as_ref()
            .unwrap()
            .extension
            .clone()
            .unwrap()
    }

    pub(crate) fn has_application(&self) -> bool {
        self.running.is_some()
    }

    pub(crate) fn pause(mut self) {
        self.claim
            .retain_game(&mut self.running, self.display, None);
    }
}

#[cfg(test)]
impl Sessions {
    pub(crate) fn has_pending_reservation(&self) -> bool {
        self.lock().as_ref().is_some_and(|l| l.pending())
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn has_paused_target(&self) -> bool {
        self.lock().is_none()
            && self
                .paused()
                .as_ref()
                .is_some_and(|p| p.game.target.is_some())
    }

    pub(crate) fn has_pending_target(&self) -> bool {
        let pending = self
            .lock()
            .as_ref()
            .filter(|l| l.pending())
            .and_then(|l| l.game.target.clone());
        pending.is_some_and(|receipt| receipt.current())
    }

    // The HTTP tests exercise the same pending -> active -> connected transitions
    // as PLAY, without opening a desktop on the machine running the test.
    pub(crate) fn connect_fixture(self: &Arc<Self>) -> ConnectedFixture {
        let channel = self
            .pending_channel(std::net::Ipv4Addr::LOCALHOST.into())
            .unwrap();
        let claim = super::PlayClaim::take(self, &channel, channel.lock().as_mut().unwrap());
        assert!(claim.activate());
        let session = channel.lock().as_ref().unwrap().extension.clone().unwrap();
        let target = self
            .host
            .manage_session(move |_| session.connected.store(false, Ordering::Release));
        claim.bind_authority(Arc::new(target.shared_session().unwrap()));
        let mode = Mode::parse("1280x720x60").unwrap();
        // Match PLAY while holding the same channel -> paused lock order.
        // A retained desktop can supply the original lease on resume.
        let prior = {
            let slot = channel.lock();
            let launch = slot.as_ref().unwrap();
            let paused = launch.resume.then(|| self.paused());
            paused
                .as_deref()
                .and_then(Option::as_ref)
                .and_then(|game| game.display.clone())
                .or_else(|| launch.display.clone())
        };
        let reused_display = prior.is_some();
        let mut display =
            prior.unwrap_or_else(|| super::media::DisplayHold::fixture(mode, self.logger.clone()));
        let session = channel.lock().as_ref().unwrap().extension.clone().unwrap();
        if let Some(monitor) = session.remote_monitor() {
            display.share_owner = Some(session.client.id.clone());
            #[cfg(target_os = "linux")]
            {
                display.source = monitor.source;
            }
            #[cfg(any(windows, target_os = "macos"))]
            let _ = monitor;
        }
        let running = claim.resume_application(Some(&display));
        ConnectedFixture {
            reused_display,
            claim,
            display,
            running,
        }
    }

    pub(crate) fn pause_fixture(self: &Arc<Self>, remote_input: bool) {
        let channel = self
            .pending_channel(std::net::Ipv4Addr::LOCALHOST.into())
            .unwrap();
        let claim = {
            let mut slot = channel.lock();
            let launch = slot.as_mut().unwrap();
            if remote_input {
                assert!(launch.extension.as_ref().unwrap().input_only);
                assert!(!launch.stream_settings.audio);
                assert!(launch.global_prep.is_empty());
                assert!(launch.limiter.is_none());
            }
            super::PlayClaim::take(self, &channel, launch)
        };
        assert!(claim.activate());
        assert!(claim.resume_application(None).is_none());
        let mode = Mode::parse("1280x720x60").unwrap();
        claim.retain_game(
            &mut None,
            super::media::DisplayHold::fixture(mode, self.logger.clone()),
            None,
        );
    }
}
