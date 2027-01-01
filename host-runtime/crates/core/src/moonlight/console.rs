//! Authenticated local launch from the management console. Reserve the
//! application without a fake pairing, RTSP negotiation or capture session.
//! First PLAY attaches to the existing application through normal resume.
use super::*;
use streaming_host_sdk::application::LaunchRequest;

pub(crate) enum StartError {
    Missing,
    Invalid,
    Busy,
    Unavailable,
}

struct Start<'a> {
    sessions: &'a Sessions,
    cancelled: Arc<AtomicBool>,
}

impl Drop for Start<'_> {
    fn drop(&mut self) {
        let mut slot = self.sessions.console_slot();
        if slot
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(s, &self.cancelled))
        {
            *slot = None;
        }
    }
}

impl Sessions {
    fn console_slot(&self) -> MutexGuard<'_, Option<Arc<AtomicBool>>> {
        self.console_start.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn console_busy(&self) -> bool {
        self.console_slot().is_some()
    }

    pub(super) fn cancel_console_start(&self) {
        if let Some(flag) = self.console_slot().as_ref() {
            flag.store(true, Ordering::Release);
        }
    }

    fn claim_console(&self) -> Result<Start<'_>, StartError> {
        self.reap_paused_application();
        let slot = self.lock();
        if slot.is_some()
            || self.paused().is_some()
            || self.console_busy()
            || !self.additional().is_empty()
            || self.stopping.load(Ordering::Acquire)
        {
            return Err(StartError::Busy);
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        *self.console_slot() = Some(cancelled.clone());
        Ok(Start {
            sessions: self,
            cancelled,
        })
    }

    pub(crate) fn observe_status(&self, status: &mut crate::SessionStatus) {
        let name = |app: &Option<library::App>| {
            app.as_ref()
                .map_or_else(|| "Desktop".to_owned(), |a| a.name.clone())
        };
        for channel in self.channels() {
            // Reading a tray snapshot must not expire an RTSP reservation or
            // reap a game. Only PLAY activation counts, never negotiation.
            let slot = channel.slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot
                .as_ref()
                .filter(|l| l.active && !l.cancelled.load(Ordering::Acquire))
            {
                if status.active_sessions == 0 {
                    status.application = Some(name(&active.app));
                }
                status.active_sessions += 1;
            } else if status.application.is_none() && Arc::ptr_eq(&channel, &self.primary) {
                status.application = self.paused().as_ref().map(|p| name(&p.app));
            }
        }
    }

    pub(crate) fn current_uuid(&self) -> Option<String> {
        let slot = self.lock();
        let paused = self.paused();
        paused
            .as_ref()
            .map(|p| (&p.app, &p.game))
            .or_else(|| {
                slot.as_ref()
                    .filter(|s| s.active && !s.cancelled.load(Ordering::Acquire))
                    .map(|s| (&s.app, &s.game))
            })
            .map(|(app, game)| {
                app.as_ref()
                    .map_or_else(|| game.desktop_uuid.clone(), |a| a.uuid.clone())
            })
            .or_else(|| self.input_entry().map(|e| e.uuid))
    }

    pub(crate) fn launch_from_console(
        &self,
        pairing: &Arc<Pairing>,
        uuid: &str,
        fields: &BTreeMap<String, String>,
    ) -> Result<(), StartError> {
        let activity = pairing.activity.enter().ok_or(StartError::Busy)?;
        let client = pairing
            .request_with_signal(
                None,
                "/launch",
                |k| fields.get(k).map(String::as_str),
                protocol::Signal::Exclusive,
            )
            .map_err(|_| StartError::Unavailable)?;
        let profile = &client.profile;
        if !profile.active
            || !profile
                .provider
                .as_ref()
                .is_some_and(|p| p.manifest.console.launch)
        {
            return Err(StartError::Unavailable);
        }
        let start = self.claim_console()?;
        let mut app = library::catalog(pairing)
            .map_err(|_| StartError::Unavailable)?
            .into_iter()
            .find(|app| {
                !app.hosted_viewer
                    && app.monitor_overrides.is_none()
                    && app.uuid.eq_ignore_ascii_case(uuid)
            })
            .ok_or(StartError::Missing)?;
        let requested = if fields.contains_key("mode") {
            profile.selection.display
        } else {
            profile.selection.default_display
        }
        .ok_or(StartError::Invalid)?;
        let mode = compatibility::wire_mode(requested).ok_or(StartError::Invalid)?;
        let facts = protocol::Launch {
            app: app.entry(),
            tile: None,
            preferences: app.compatibility.preferences(),
            attributes: profile
                .provider
                .as_ref()
                .map(|p| p.application_values(Some(&app.client_values)))
                .unwrap_or_default(),
            device: Default::default(),
            requested,
            virtual_display: None,
            hdr: fields.get("hdrMode").is_some_and(|s| s == "1"),
            local_audio: true,
            active: true,
            fields: client.fields.clone(),
            context: profile.context.clone(),
        };
        let plan = client_plan::propose(profile, &facts, &self.logger);
        let public = fields
            .iter()
            .map(|(k, v)| (k.as_str().into(), v.as_str().into()))
            .collect();
        app.environment = client_plan::environment(
            &plan,
            &facts,
            client_plan::EnvironmentFacts {
                id: &pairing.host.id,
                name: "",
                hdr: facts.hdr,
                local_audio: true,
            },
            &public,
        );
        let snapshot = pairing
            .config
            .snapshot()
            .map_err(|_| StartError::Unavailable)?;
        #[cfg(target_os = "macos")]
        display_request::macos_output(
            &snapshot.value,
            Some(&app.display),
            display_request::needs_virtual(&facts, &plan),
        )
        .map_err(|_| {
            let _ = self.logger.log_warning(
                "Console launch has no usable macOS display",
                "The application requests a virtual display or an invalid physical output",
                "The host keeps the application stopped so it can be retried with a valid physical display",
            );
            StartError::Unavailable
        })?;
        let prep = if app.exclude_global {
            Vec::new()
        } else {
            library::global_prep(snapshot.value.options.get("global_prep_cmd"))
                .map_err(|_| StartError::Invalid)?
        };
        let limiter = frame_limiter::Policy::read(&snapshot.value, app.limiter_overrides.as_ref());
        let limiter_backend = Arc::default();
        let game = shared::Game::default();
        // The application worker retains this reservation until its provider
        // has actually released it. Never retry a command once started.
        let mut hooks = extensions::Bindings::default();
        hooks.activity = Some(activity.clone());
        let running = application::launch_for_play_with_hooks(
            || {
                let provider =
                    library::Provider::new(app.clone(), prep.clone(), self.logger.clone(), None)
                        .with_limiter(limiter.clone(), mode.fps, Arc::clone(&limiter_backend));
                #[cfg(not(target_os = "macos"))]
                let provider = provider.with_pairing(pairing.clone());
                #[cfg(windows)]
                let provider = provider.with_activity(game.activity.clone());
                provider
            },
            LaunchRequest::new(app.id, start.cancelled.clone())
                .with_stopping(self.stopping.clone()),
            self.logger.clone(),
            library::resource(&app),
            Instant::now() + PLAY_PREPARATION,
            hooks,
        )
        .map_err(|_| StartError::Unavailable)?;
        let _slot = self.lock();
        if start.cancelled.load(Ordering::Acquire) || self.stopping.load(Ordering::Acquire) {
            return Err(StartError::Busy);
        }
        *self.paused() = Some(Paused {
            _activity: activity,
            game,
            owner: None,
            watch: extensions::Watch::default(),
            running: Some(running),
            app: Some(app),
            display: None,
            mode,
            player_one: None,
            limiter_backend,
        });
        Ok(())
    }
}
