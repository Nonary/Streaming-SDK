//! Bind a paired request to one application while the primary slot is
//! locked. Host policy is checked before issuing keys or reserving ports.
use super::*;
use compatibility::Fields;
use streaming_host_sdk::client::SessionAction as Control;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Launch,
    Resume,
    Join,
    RemoteInput,
    Remote(remote::Role),
}

pub(super) enum Intent<T> {
    Stream(T),
    Close(cancellation::Target),
}

pub(super) struct Reservation<'a, 'r> {
    pub pairing: &'a Pairing,
    pub peer: IpAddr,
    pub fields: &'a Fields<'r>,
    pub wire_resume: bool,
    pub owner: [u8; 32],
}

pub(super) struct Selection<'a> {
    pub(super) slot: MutexGuard<'a, Option<Launch>>,
    pub(super) role: Role,
    pub(super) monitor_resume: bool,
    pub(super) replacement: Option<cancellation::Target>,
    pub(super) tile: Option<protocol::TileAction>,
    pub(super) app: Option<library::App>,
    pub(super) game: shared::Game,
    pub(super) source: Option<Weak<()>>,
    pub(super) shared_display: Option<media::DisplayHold>,
    pub(super) limiter_backend: Arc<OnceLock<frame_limiter::Backend>>,
    pub(super) mode: Mode,
    pub(super) requested_display: Option<protocol::DisplayMode>,
    pub(super) client_virtual: Option<bool>,
    pub(super) key: Zeroizing<[u8; 16]>,
    pub(super) key_id: u32,
}

impl Sessions {
    pub(super) fn select(
        &self,
        pairing: &Pairing,
        profile: &client::Profile,
        fields: &Fields<'_>,
        owner: [u8; 32],
        wire_resume: bool,
        exclusive: bool,
    ) -> Result<Intent<Selection<'_>>, Failure> {
        if profile.participation == client::Participation::Invalid {
            return Err(Failure::InvalidLaunch(
                "The requested viewer role is invalid",
            ));
        }
        let buttons = &pairing.protocol.buttons;
        let entry = |action| {
            buttons
                .button(action)
                .map(|b| b.entry.clone())
                .ok_or(Failure::StreamTargetUnavailable(
                    "The requested session operation is not installed",
                ))
        };
        let grants = profile.policy.grants();
        let slot = self.lock();
        if self.console_busy() {
            return Err(Failure::StreamCapacity(
                "The host is starting a Library application",
            ));
        }
        let state = self.inventory();
        let resume_profile = if wire_resume && state.can_reconnect(owner, Control::Monitor) {
            state.profile(owner)
        } else {
            None
        };
        let (target, same_app, current, owns_paused) = {
            let paused = self.paused();
            let retained = paused
                .as_ref()
                .map(|p| p.app.as_ref())
                .or_else(|| slot.as_ref().filter(|l| l.active).map(|l| l.app.as_ref()))
                .map(|app| app.map_or_else(|| profile.desktop(), library::App::entry));
            let target = self
                .resolve_target(
                    pairing,
                    profile,
                    fields,
                    owner,
                    retained.as_ref(),
                    resume_profile,
                )?
                .filter(|t| !wire_resume || !profile.active || t.id != 0);
            if pairing.greeter_client.is_some() {
                // No control tiles, viewers or replacement launches on the greeter.
                // Resume can omit appid, but must have a paused selection.
                let ordinary = target.as_ref().map_or(wire_resume, |t| {
                    t.special.is_none()
                        && t.control.is_none()
                        && (t.id == 1
                            || (t.id > 1 && pairing.deferred_library() && grants.catalog()))
                });
                if exclusive || self.parallel || !ordinary || !grants.allows(access::LAUNCH) {
                    return Err(Failure::Forbidden("Unavailable on the sign-in display"));
                }
                if wire_resume != paused.is_some() {
                    return Err(Failure::StreamTargetUnavailable(
                        "The sign-in session does not match this operation",
                    ));
                }
            }
            if target
                .as_ref()
                .is_some_and(|t| t.control == Some(Control::RunningGame))
                && !paused
                    .as_ref()
                    .map(|p| &p.game)
                    .or_else(|| slot.as_ref().map(|l| &l.game))
                    .is_some_and(|game| self.remote.listed_game(owner, game))
            {
                return Err(Failure::StreamTargetUnavailable(
                    "The game shown in the client's earlier list has ended",
                ));
            }
            let same = retained
                .as_ref()
                .zip(target.as_ref())
                .is_some_and(|(current, t)| {
                    current.id == t.id
                        && (!profile.active
                            || compatibility::uuid(profile, fields).is_none_or(|uuid| {
                                uuid.is_empty() || uuid.eq_ignore_ascii_case(&current.uuid)
                            }))
                });
            (
                target,
                same,
                retained.map(|app| app.id),
                paused.as_ref().is_some_and(|p| p.owner == Some(owner)),
            )
        };
        let control = target.as_ref().and_then(|t| t.control);
        let managed = if !wire_resume
            && !same_app
            && let Some(t) = target.as_ref()
            && t.special.is_none()
            && t.control.is_none()
            && t.id > 1
        {
            launch_requirement(
                &self.logger,
                "Selected Library application",
                "The host could not resolve the requested application from its local catalog",
                || library::find_app(pairing, t.id),
            )?
            .filter(|app| !app.hosted_viewer || (!self.parallel && grants.catalog()))
        } else {
            None
        };
        if let Some(app) = &managed
            && compatibility::uuid(profile, fields)
                .is_some_and(|uuid| !uuid.eq_ignore_ascii_case(&app.uuid))
        {
            return Err(Failure::StreamTargetUnavailable(
                "The selected application changed during launch",
            ));
        }
        if pairing.greeter_client.is_some()
            && managed
                .as_ref()
                .is_some_and(|app| !app.sign_in_eligible(pairing))
        {
            return Err(Failure::Forbidden("This entry cannot launch after sign-in"));
        }
        let monitor_profile = managed
            .as_ref()
            .is_some_and(|app| app.monitor_overrides.is_some());
        let resume_tile = matches!(control, Some(Control::Resume | Control::RunningGame));
        let resume_monitor = state.monitor_id(owner, buttons).is_some_and(|id| {
            control == Some(Control::Resume)
                || wire_resume
                    && target.as_ref().is_none_or(|t| {
                        t.id == 0
                            || t.id == id
                            || (t.control == Some(Control::Monitor)
                                && buttons.by_id(id) == Some(Control::Monitor))
                    })
                    && fields
                        .get("pairedSessionApp")
                        .is_none_or(|expected| expected.parse::<u32>().ok() == Some(id))
        });
        let monitor = monitor_profile || control == Some(Control::Monitor) || resume_monitor;
        let independent_input = control == Some(Control::Input);
        if let Some(action @ (Control::Input | Control::Monitor)) = control
            && !state.can_reconnect(owner, action)
            && crate::catalog_store::hidden_controls(pairing.host.records.as_ref(), buttons)?
                .contains(&action)
        {
            return Err(Failure::StreamTargetUnavailable(
                "The operator removed this system application from the library",
            ));
        }
        // Checked under the slot lock, both before hooks and at commit.
        // No joins, control tiles, replacements or other owners' paused games.
        if exclusive {
            if !grants.catalog() || !grants.view() || !grants.allows(access::LAUNCH) {
                return Err(Failure::Forbidden(
                    "The device lacks exclusive launch access",
                ));
            }
            if monitor
                || control.is_some()
                || profile.view_only()
                || target
                    .as_ref()
                    .is_none_or(|t| t.special.is_some() || t.id == 0)
            {
                return Err(Failure::StreamTargetUnavailable(
                    "This target cannot serve an exclusive application launch",
                ));
            }
            if slot.is_some()
                || state.any()
                || if wire_resume {
                    !owns_paused || !same_app
                } else {
                    current.is_some()
                }
            {
                return Err(Failure::StreamCapacity(
                    "The selected target is occupied or no longer resumable by this device",
                ));
            }
        }
        let disconnect = matches!(
            control,
            Some(Control::DisconnectInput | Control::DisconnectMonitor)
        );
        use protocol::TileAction;
        let input = profile.tile(TileAction::InputOnly);
        let remote = if current.is_none() && input.is_some() {
            self.input_source()
        } else {
            None
        };
        let special = if !monitor && wire_resume && target.is_none() && remote.is_some() {
            input
        } else {
            target.as_ref().and_then(|t| t.special.as_ref())
        };
        let tile = special.map(|t| t.action);
        let input_only = tile == Some(TileAction::InputOnly);
        let terminate =
            tile == Some(TileAction::CloseApplication) || control == Some(Control::Terminate);
        // Stock Moonlight may select either copy of the running game.
        // Honor the selected protocol's explicit policy when one is active.
        // The built-in Desktop has no catalog identity in v2. Preserve the
        // existing owner's explicit /resume contract for that paused slot.
        let matching_launch = same_app
            && !wire_resume
            && if profile.active {
                profile.selection.resume_matching
            } else {
                !owns_paused || current != Some(1)
            };
        let resume = !monitor
            && !independent_input
            && !input_only
            && (wire_resume || resume_tile || matching_launch);
        // Stock Moonlight sends /resume for a running app even on a
        // second device. It joins the same way as selecting the app tile.
        let joining = resume
            && slot.is_some()
            && (!profile.active || profile.selection.allow_viewers || resume_tile);
        // A requested spectator must resolve to this live target before
        // cancellation, replacement, monitor or launch work can begin.
        if profile.view_only()
            && (!joining || disconnect || terminate || !slot.as_ref().is_some_and(|l| l.active))
        {
            return Err(Failure::StreamTargetUnavailable(
                "A view-only request requires a matching active stream",
            ));
        }
        let permitted = if independent_input || monitor {
            grants.view() && (resume_monitor || grants.allows(access::LAUNCH))
        } else if disconnect {
            grants.allows(access::LAUNCH)
        } else if (resume || input_only && (wire_resume || current.is_some() || remote.is_some()))
            && !terminate
        {
            grants.view()
        } else {
            grants.allows(access::LAUNCH) && (terminate || grants.view())
        };
        if !permitted {
            return Err(Failure::Forbidden(
                "The paired client lacks permission for this stream operation",
            ));
        }
        #[cfg(target_os = "macos")]
        if monitor {
            return Err(Failure::StreamTargetUnavailable(
                "Remote Monitor requires a private virtual display",
            ));
        }
        if wire_resume
            && input_only
            && (remote.is_none()
                || fields
                    .get("pairedSessionApp")
                    .is_some_and(|app| app.parse::<u32>().ok() != special.map(|t| t.entry.id)))
        {
            return Err(Failure::StreamTargetUnavailable(
                "The requested Remote Input session is no longer running",
            ));
        }
        let get = |field| {
            fields
                .get(field)
                .map(|value| value.as_ref())
                .ok_or(Failure::InvalidLaunch(
                    "A required launch parameter is missing",
                ))
        };
        let session_key = || -> Result<_, Failure> {
            let mut key = Zeroizing::new([0; 16]);
            let hex = get("rikey")?;
            if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(Failure::InvalidLaunch(
                    "The encrypted session key is malformed",
                ));
            }
            for (i, byte) in key.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).map_err(|_| {
                    Failure::InvalidLaunch("The encrypted session key is malformed")
                })?;
            }
            let key_id = get("rikeyid")?
                .parse::<i32>()
                .map_err(|_| Failure::InvalidLaunch("The session key identifier is malformed"))?
                as u32;
            Ok((key, key_id))
        };
        let mut preferences = pairing
            .protocol
            .display_keys(profile)
            .filter_map(|key| fields.get(key).map(|v| v.as_ref()));
        let preferred = preferences.next();
        let agreed = if preferences.any(|v| Some(v) != preferred) {
            Some("")
        } else {
            preferred
        };
        let client_virtual = match agreed {
            None => None,
            Some("0") => Some(false),
            Some("1") => Some(true),
            Some(_) if cfg!(target_os = "linux") => {
                let _ = self.logger.log_warning(
                    "Client display preference ignored",
                    "The virtual display flag is invalid",
                    "The host keeps its configured display selection",
                );
                None
            }
            Some(_) => {
                return Err(Failure::InvalidLaunch(
                    "The required desktop selection is invalid",
                ));
            }
        };
        if disconnect || terminate {
            if (control == Some(Control::DisconnectInput) && state.has_monitor(owner))
                || (control == Some(Control::DisconnectMonitor) && state.has_input(owner))
            {
                return Err(Failure::StreamTargetUnavailable(
                    "This client owns a different remote session",
                ));
            }
            if wire_resume {
                return Err(Failure::InvalidLaunch(
                    "A close action cannot resume a stream",
                ));
            }
            session_key()?;
            if !matches!(get("localAudioPlayMode")?, "0" | "1") {
                return Err(Failure::InvalidLaunch(
                    "The close request fields are invalid",
                ));
            }
            let paused = self.paused();
            let mut target = cancellation::Target::capture(self, slot.as_ref(), paused.as_ref());
            if let Some(action) = control {
                target.bind_control(
                    self,
                    owner,
                    buttons
                        .button(action)
                        .ok_or(Failure::StreamTargetUnavailable(
                            "The requested session control is no longer installed",
                        ))?,
                    current,
                )?;
            }
            return Ok(Intent::Close(target));
        }
        if independent_input && (state.has_monitor(owner) || wire_resume) {
            return Err(Failure::StreamCapacity(
                "Remote Input requires a fresh launch without a retained monitor",
            ));
        }
        let extra = input_only || joining || monitor || independent_input;
        // A different real app can replace a verified game only after the
        // cancellation hooks and the caller's confirmation. Never displace a
        // pending negotiation or infer consent while a remote role is active.
        let replacing = !extra
            && !resume
            && !same_app
            && current.is_some()
            && !state.any()
            && tile.is_none()
            && (managed.is_some() || target.as_ref().is_some_and(|t| t.id == 1));
        if slot.as_ref().is_some_and(|l| {
            !replacing && (!extra || l.owner == owner && !monitor && !independent_input)
                || !l.active
                || l.cancelled.load(Ordering::Acquire)
                || !l.extension.as_ref().is_some_and(|s| s.live())
        }) {
            return Err(Failure::StreamCapacity(
                "The desktop is already reserved or the device is already connected",
            ));
        }
        if resume
            && (target.is_some() && !same_app && !resume_tile
                || fields.get("pairedSessionApp").is_some_and(|expected| {
                    expected
                        .parse::<u32>()
                        .ok()
                        .is_none_or(|id| Some(id) != current)
                }))
        {
            return Err(Failure::StreamTargetUnavailable(
                "The requested application is no longer available for this connection",
            ));
        }
        let mut game = shared::Game::default();
        let mut source = None;
        let mut shared_display = None;
        let mut selected_monitor = None;
        let mut monitor_resume = false;
        let (app, paused_mode, limiter_backend) = if monitor {
            let requested = if resume_monitor {
                None
            } else if monitor_profile {
                managed
            } else {
                Some(remote::application(entry(Control::Monitor)?))
            };
            let plan = self.select_monitor(pairing, owner, &state, requested, slot.as_ref())?;
            if wire_resume && !plan.retained
                || fields
                    .get("pairedSessionApp")
                    .is_some_and(|expected| expected.parse::<u32>().ok() != Some(plan.app.id))
            {
                return Err(Failure::StreamTargetUnavailable(
                    "The requested Remote Monitor is not retained",
                ));
            }
            selected_monitor = Some(plan.monitor);
            monitor_resume = plan.retained;
            source = plan.origin;
            game = plan.game;
            shared_display = plan.display;
            (
                Some(plan.app),
                shared_display.as_ref().map(|d| d.mode),
                Arc::default(),
            )
        } else if independent_input {
            (
                Some(remote::application(entry(Control::Input)?)),
                None,
                Arc::default(),
            )
        } else if joining {
            let primary = slot.as_ref().expect("joining an active desktop");
            let display = primary
                .display
                .as_ref()
                .ok_or(Failure::StreamTargetUnavailable(
                    "The desktop has not published its capture output yet",
                ))?;
            shared_display = Some(display.for_other_role());
            source = Some(Arc::downgrade(&primary.game.lifetime));
            game.playback = primary.game.playback.clone();
            (
                primary.app.clone(),
                Some(display.mode),
                primary.limiter_backend.clone(),
            )
        } else if resume {
            let paused = self.paused();
            let retained = paused.as_ref().ok_or(Failure::StreamTargetUnavailable(
                "No retained stream supports resume",
            ))?;
            game = retained.game.clone();
            let requested = pairing.extensions.receipt(fields);
            match (&game.target, requested) {
                (None, None) => {}
                (Some(previous), Some(next))
                    if previous.matches(&next) && retained.owner == Some(owner) => {}
                _ => {
                    return Err(Failure::StreamTargetUnavailable(
                        "The paused application belongs to another launch target",
                    ));
                }
            }
            #[cfg(windows)]
            if (game.match_display_on_resume || !profile.selection.resize_stream)
                && client_virtual.is_some_and(|virtual_display| {
                    retained
                        .display
                        .as_ref()
                        .is_some_and(|display| virtual_display != display.is_virtual_selection())
                })
                && !self.viewing(&game)
            {
                let _ = self.logger.log_warning(
                    "The resume request selected a different display type",
                    "The paused application owns its original Windows desktop selection",
                    "The host preserves the paused session and the client can resume on its original output",
                );
                return Err(Failure::StreamTargetUnavailable(
                    "Resume must use the paused application's display",
                ));
            }
            (
                retained.app.clone(),
                Some(retained.mode),
                retained.limiter_backend.clone(),
            )
        } else if !input_only && !replacing && self.paused().is_some() {
            return Err(Failure::StreamCapacity(
                "A paused session already owns the Desktop slot",
            ));
        } else if let Some(protocol::Tile { entry, .. }) = special {
            if input_only && !grants.allows(access::LAUNCH) {
                source = slot
                    .as_ref()
                    .map(|l| Arc::downgrade(&l.game.lifetime))
                    .or_else(|| {
                        self.paused()
                            .as_ref()
                            .map(|p| Arc::downgrade(&p.game.lifetime))
                    })
                    .or(remote);
                if source.is_none() {
                    return Err(Failure::Forbidden(
                        "This pairing requires a running application for Remote Input",
                    ));
                }
            }
            let mut selected = library::desktop();
            selected.id = entry.id;
            selected.uuid.clone_from(&entry.uuid);
            selected.name.clone_from(&entry.name);
            selected.exclude_global = true;
            (Some(selected), None, Arc::default())
        } else if target.as_ref().is_some_and(|t| t.id == 1) {
            (None, None, Arc::default())
        } else {
            if target.is_none() {
                return Err(Failure::InvalidLaunch(
                    "A required launch parameter is missing",
                ));
            }
            let app = managed
                .filter(|app| profile.catalog.include_presets || !app.preset)
                .ok_or(Failure::StreamTargetUnavailable(
                    "The requested Moonlight application is unavailable",
                ))?;
            (Some(app), None, Arc::default())
        };
        #[cfg(windows)]
        if !extra && !resume {
            // A display preference can itself trigger protocol detection.
            // Pin ordinary Moonlight semantics before any later resume.
            game.match_display_on_resume = !profile.selection.resize_stream;
        }
        if !extra && !resume {
            game.target = pairing.extensions.receipt(fields);
        }
        let requested_display = if fields.contains_key("mode") {
            profile.selection.display
        } else if !resume {
            profile.selection.default_display
        } else {
            None
        };
        let mode = if let Some(display) = requested_display {
            compatibility::wire_mode(display)
        } else if let Some(value) = fields.get("mode") {
            Mode::parse(value)
        } else {
            paused_mode
        }
        .ok_or(Failure::InvalidLaunch(
            "The stream mode is missing, malformed or cannot be represented",
        ))?;
        // A shared capture retains its own original mode and display.
        if !monitor
            && (!joining || profile.active)
            && !resume_tile
            && !matching_launch
            && !profile.selection.resize_stream
            && paused_mode.is_some_and(|paused| paused != mode)
        {
            return Err(Failure::StreamTargetUnavailable(
                "Resume requires the paused session's resolution and frame rate",
            ));
        }
        // Ordinary Moonlight checks for a resume target before supplying
        // any keys. A missing target must still yield its usual 404 response.
        let (key, key_id) = session_key()?;
        let role = if let Some(m) = selected_monitor {
            Role::Remote(remote::Role::Monitor(m))
        } else if independent_input {
            Role::Remote(remote::Role::Input)
        } else if input_only {
            Role::RemoteInput
        } else if joining {
            Role::Join
        } else if resume {
            Role::Resume
        } else {
            Role::Launch
        };
        let replacement = replacing.then(|| {
            let entry = app
                .as_ref()
                .map_or_else(|| profile.desktop(), library::App::entry);
            cancellation::Target::capture(self, slot.as_ref(), self.paused().as_ref())
                .replacing(entry)
        });
        Ok(Intent::Stream(Selection {
            replacement,
            slot,
            role,
            monitor_resume,
            tile,
            app,
            game,
            source,
            shared_display,
            limiter_backend,
            mode,
            requested_display,
            client_virtual,
            key,
            key_id,
        }))
    }
}
