//! Trusted I/O broker for the GameStream workers. Pinned connections,
//! credentials, command arguments and device handles stay in this process.
use super::provider::{HostProvider, Plan, SessionProvider};
use super::*;
#[cfg(legacy_stereo)]
use crate::audio;
use crate::control::{Endpoint, Paired, Server, SessionAction};
use crate::{Catalog, CatalogApp, Discovery, HostStatus};
use crate::{
    cli, control,
    plugins::launch,
    plugins::packaged::{Preferences, Selection},
    plugins::sdk_worker::session::Sink,
};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    os::raw::c_int,
    ptr,
    sync::atomic::AtomicI32,
};
pub(super) struct Host;
pub(super) struct Session {
    endpoint: Endpoint,
    host: Arc<Paired>,
    server: Server,
    app_id: u32,
    action: SessionAction,
    route: Option<launch::Route>,
    protocol: Arc<crate::plugins::client_protocol::Protocol>,
    hooks: Vec<Selection>,
    audio_route: AudioRoute,
    sink: Sink,
    mode: crate::video::Mode,
    profile: crate::video::Profile,
    bitrate: i32,
    pace: i32,
}
crate::plugins::builtin!(
    Host,
    "host-provider.gamestream",
    "GameStream host",
    "host-provider/1"
);
crate::plugins::builtin!(
    Session,
    "session-provider.gamestream",
    "GameStream session",
    "session-provider/1"
);
pub(crate) const HOST_MODULE: crate::plugins::Descriptor = Host::MODULE;
pub(crate) const SESSION_MODULE: crate::plugins::Descriptor = Session::MODULE;

impl HostProvider for Host {
    fn discover(&self) -> Result<Discovery> {
        Ok(Discovery::Service("_nvstream._tcp.local.".into()))
    }

    fn status(&self, address: &str) -> Result<HostStatus> {
        let ep = Endpoint::parse(address)?;
        if !Paired::configured(ep)? {
            ep.probe()?;
            return Ok(HostStatus::Candidate);
        }
        match Paired::open(ep).and_then(|host| host.server()) {
            Ok(server) if server.codecs == 0 => Ok(HostStatus::Unsupported(server.id)),
            Ok(server) => Ok(HostStatus::Paired(server.id)),
            Err(_) if ep.probe().is_ok() => Ok(HostStatus::Unverified),
            Err(e) => Err(e),
        }
    }

    fn pair_host(&self, address: &str, show_pin: &dyn Fn(&str)) -> Result<()> {
        control::pair_with_host_pin(Endpoint::parse(address)?, Some(show_pin))
    }

    fn catalog(&self, address: &str) -> Result<Catalog> {
        let (server, apps) = Paired::open(Endpoint::parse(address)?)?.library(false)?;
        let idle = server.require_idle().is_ok();
        Ok(Catalog {
            address: address.into(),
            identity: server.id,
            name: server.name,
            idle,
            apps: apps
                .into_iter()
                .map(|app| CatalogApp {
                    id: app.id.to_string(),
                    title: app.title,
                    running: server.app == app.id,
                })
                .collect(),
        })
    }

    fn cover(&self, address: &str, id: &str, identity_hex: &str) -> Result<Vec<u8>> {
        let host = Paired::open(Endpoint::parse(address)?)?;
        if hex::encode(host.server()?.id) != identity_hex {
            return Err("cover no longer belongs to the selected library".into());
        }
        host.artwork(id.parse()?)
    }

    fn quit(&self, address: &str, id: &str, identity_hex: &str) -> Result<()> {
        Paired::open(Endpoint::parse(address)?)?.quit_session(Some(identity_hex), Some(id.parse()?))
    }

    fn command(&mut self, args: &[&str]) -> Result<()> {
        use crate::plugins::sdk_worker::{Builtin, host, host::Command};
        let (&verb, params) = args
            .split_first()
            .ok_or("missing GameStream host command")?;
        let arity = u8::try_from(params.len())?;
        let reply = Builtin::new(Self::MODULE.id)?
            .request(&[&[host::COMMAND, arity], verb.as_bytes()].concat(), 1)?;
        let command =
            host::resolve(verb, arity, &reply).ok_or("invalid GameStream host command")?;
        // The selected action can use only the original caller's arguments.
        // The worker never receives a host address, fingerprint or PIN.
        match (command, params) {
            (Command::Calibration, rest) => crate::calibration::command(rest)?,
            (Command::Operation, [addr, expected]) => {
                control::routes::command(addr, expected, false)?
            }
            (Command::Transfer, [addr, expected]) => {
                control::routes::command(addr, expected, true)?
            }
            (Command::Status, [addr]) => match self.status(addr)? {
                HostStatus::Candidate => println!("candidate -"),
                HostStatus::Unverified => println!("unverified -"),
                HostStatus::Unsupported(id) => println!("unsupported {}", hex::encode(id)),
                HostStatus::Paired(id) => println!("paired {}", hex::encode(id)),
            },
            (Command::Connectivity, [_endpoint]) => println!("{}", test_network()),
            (Command::Sleep, [addr, id]) => {
                let host = control::Paired::open(control::Endpoint::parse(addr)?)?;
                host.request_sleep(&String::from_utf8(hex::decode(id)?)?)?;
                println!("Host accepted the sleep request. This is not confirmation of sleep.");
            }
            (Command::Probe, [addr]) => {
                let server = control::Endpoint::parse(addr)?.probe()?;
                println!(
                    "unverified host: {:?}, ID {:?}, state {:?}, app {}, version {:?}, HTTPS port {}, paired {}",
                    server.name,
                    server.id,
                    server.state,
                    server.app,
                    server.version,
                    server.https_port,
                    server.paired
                );
            }
            (Command::PairUi, [addr]) => {
                control::pair_from_ui(control::Endpoint::parse(addr)?)?;
                println!("paired host verified and profile saved");
            }
            (Command::PairPinned, [addr, id, fingerprint]) => {
                control::pair(control::Endpoint::parse(addr)?, id, fingerprint)?;
                println!("paired host verified and profile saved");
            }
            (Command::PairPin, [addr]) if *addr != "--search" => {
                control::pair_with_host_pin(Endpoint::parse(addr)?, None)?;
                println!("paired host verified and profile saved");
            }
            (Command::Quit, [addr]) => {
                control::Paired::open(control::Endpoint::parse(addr)?)?.quit_session(None, None)?;
                println!("Host confirmed quit.");
            }
            (Command::QuitSelected, [addr, app, provider, generation, expected]) => {
                launch::quit(
                    Endpoint::parse(addr)?,
                    app.parse()?,
                    provider,
                    generation,
                    expected,
                )?;
                println!("Host confirmed worker quit.");
            }
            (Command::QuitSelected, [addr, app, expected]) => {
                self.quit(addr, app, expected)?;
                println!("Host confirmed quit.");
            }
            (Command::Apps, [addr]) => cli::list_apps(control::Endpoint::parse(addr)?)?,
            (Command::CoverSelected, [addr, id, expected]) => {
                use std::io::Write;
                std::io::stdout()
                    .lock()
                    .write_all(&self.cover(addr, id, expected)?)?;
            }
            (Command::Cover, [addr, id]) => {
                use std::io::Write;
                let host = control::Paired::open(control::Endpoint::parse(addr)?)?;
                std::io::stdout()
                    .lock()
                    .write_all(&host.artwork(id.parse()?)?)?;
            }
            (Command::Library { header, metadata }, [addr]) => {
                let endpoint = Endpoint::parse(addr)?;
                let host = Paired::open(endpoint)?;
                let context = host.launch_context();
                let (server, apps) = if metadata && context.hosted {
                    let host = host.with_status(launch::hosted_status()?);
                    let protocol = crate::plugins::client_protocol::Protocol::select(
                        &mut crate::plugins::preferences(),
                    )?;
                    let (server, mut query) = host.list_info(&protocol)?;
                    if !query.is_empty() {
                        query.push('&');
                    }
                    query.push_str("tsukiService=1");
                    (server, host.apps(&query, Some(&protocol))?)
                } else {
                    host.launch_library(metadata)?
                };
                if header {
                    println!(
                        "host {} {} {}",
                        hex::encode(&server.id),
                        hex::encode(&server.name),
                        u8::from(server.require_idle().is_ok())
                    );
                }
                if metadata {
                    println!(
                        "meta {} {} {} {} {} {} {} {} {}",
                        server.app,
                        server.https_port,
                        server.codecs,
                        u8::from(server.sleep_supported),
                        hex::encode(&server.addresses[0]),
                        hex::encode(&server.addresses[1]),
                        hex::encode(&server.addresses[2]),
                        hex::encode(&server.addresses[3]),
                        u8::from(server.paired_session_control)
                    );
                    if std::env::var_os("STREAMING_LIBRARY_FEATURES").as_deref()
                        == Some("1".as_ref())
                    {
                        launch::project(endpoint, &server, context);
                    }
                    if let Some(fields) = &server.fields {
                        println!("fields {}", hex::encode(fields));
                    }
                    if let Some(run) = &server.run {
                        println!("run {run}");
                    }
                }
                for app in control::visible_apps(apps) {
                    let extra = app
                        .details
                        .map(|data| format!(" {}", hex::encode(data)))
                        .unwrap_or_default();
                    println!(
                        "{} {} {}{extra}",
                        app.id,
                        u8::from(server.app == app.id),
                        hex::encode(app.title)
                    );
                }
            }
            (Command::List, [addr]) => {
                let host = control::Paired::open(control::Endpoint::parse(addr)?)?;
                let (server, apps) = host.library(false)?;
                println!(
                    "authenticated host: {:?}, state {:?}, current app {}",
                    server.name, server.state, server.app
                );
                for app in apps {
                    println!("{}  {:?}", app.id, app.title);
                }
            }
            (Command::ResumeStatus, [addr]) => {
                let host = control::Paired::open(control::Endpoint::parse(addr)?)?;
                let server = host.server()?;
                println!(
                    "pinned and paired host: {:?}, ID {:?}, state {:?}, current app {}",
                    server.name, server.id, server.state, server.app
                );
                match server.activity() {
                    control::Activity::Idle => {
                        println!(
                            "activity: this paired view reports free; the host may withhold a running app"
                        )
                    }
                    control::Activity::ReportedApp => println!(
                        "activity: app reported; active versus retained and session owner are unknown"
                    ),
                    control::Activity::Undetermined => println!(
                        "activity: undetermined; host state and current app do not establish a session"
                    ),
                }
                if server.paired_session_control {
                    println!(
                        "Paired devices can resume a retained session or quit the reported app."
                    );
                } else {
                    println!(
                        "Using standard GameStream resume and quit; the host decides whether to accept them."
                    );
                }
            }
            (Command::Discover, []) => println!("{{\"service\":\"_nvstream._tcp.local.\"}}"),
            _ => return Err("invalid GameStream host command".into()),
        }
        Ok(())
    }
    fn authorize(
        self: Box<Self>,
        address: &str,
        app: &str,
        options: &mut Options,
        preferences: &mut Preferences,
    ) -> Result<Box<dyn SessionProvider>> {
        use crate::plugins::sdk_worker::{Builtin, host as policy};
        let endpoint = Endpoint::parse(address)?;
        // VA-API has already resolved the profile alongside the chosen
        // device. Replacing it here would silently discard that selection.
        if let Some(name) = &options.profile_name
            && options.decoder.vaapi_device().is_none()
        {
            options.decoder = DecodePreference::explicit(name)?;
        }
        let app_id = app.parse::<u32>()?;
        if app_id == 0 {
            return Err("app ID must be nonzero".into());
        }
        let mut worker = Builtin::new(Self::MODULE.id)?;
        let mut protocol = crate::plugins::client_protocol::Protocol::select(preferences)?;
        let library = Paired::open(endpoint)?;
        if library.launch_context().hosted && options.launch_action.is_none() {
            return Err("Hosted playback requires a launch provider action".into());
        }
        let destination = options
            .launch_action
            .take()
            .map(|request| {
                request.prepare(endpoint, &library, app_id, options, preferences, &protocol)
            })
            .transpose()?;
        let (endpoint, expected) = if let Some(d) = &destination {
            if let Some(run) = &d.run {
                protocol.bind(crate::plugins::client_protocol::Invocation {
                    run: Some(run.clone()),
                    ..Default::default()
                })?;
            }
            if d.plan.foreground_only {
                options.pad.background = false;
                options.mute_inactive = true;
            }
            if d.plan.local_audio.is_some() {
                options.host_speakers = false;
                options.require_local_audio = d.plan.local_audio;
            }
            options.resume_requested = d.resume;
            (d.endpoint, Some(&d.expected))
        } else {
            (endpoint, options.library_host.as_ref())
        };
        // A foreground-only route must use a sink that can mute on focus loss.
        let speaker_mask = AudioRoute::portable_mask(options)?;
        if let Some(invocation) = options.invocation.take() {
            if options.library_host.is_none() {
                return Err("an invocation requires the selected library".into());
            }
            protocol
                .bind(serde_json::from_slice(&invocation).map_err(|_| "invalid invocation")?)?;
        }
        let host = if destination.as_ref().is_some_and(|d| {
            matches!(
                d.plan.target,
                streaming_client_launch_sdk::Target::PairedPort { .. }
            )
        }) {
            Paired::open(endpoint)?
        } else {
            library
        }
        .with_status(destination.as_ref().map_or("serverinfo", |d| d.status_path));
        let (server, list_query) = host.preflight(&mut protocol, app_id)?;
        #[cfg(windows)]
        if let Some(id) = host.hosted_game() {
            options.hosted_pointer = Some(
                hex::decode(id)?
                    .try_into()
                    .map_err(|_| "invalid launcher ID")?,
            );
        }
        if expected.is_some_and(|id| *id != server.id) {
            return Err("authenticated host no longer matches the selected library".into());
        }
        // Only anonymous facts from the authenticated response cross the pipe.
        // The broker checks that the proposal honors both the active app and
        // the caller's launch/resume intent before any further action.
        let activity = match server.activity() {
            control::Activity::Idle => policy::IDLE,
            control::Activity::ReportedApp => policy::RUNNING,
            control::Activity::Undetermined => policy::UNCLEAR,
        };
        let intent = match options.resume_requested {
            None => policy::AUTO,
            Some(true) => policy::RESUME,
            Some(false) => policy::LAUNCH,
        };
        let proposal = worker.request(
            &[
                policy::ACTION,
                activity,
                u8::from(server.app == app_id),
                u8::from(server.paired_session_control),
                intent,
            ],
            1,
        )?;
        let allowed = server.session_action(app_id, options.resume_requested)?;
        let action = match proposal.as_slice() {
            [policy::LAUNCH] => SessionAction::Launch,
            [policy::RESUME] => SessionAction::Resume,
            [policy::RESUME_PAIRED] => SessionAction::ResumePaired,
            _ => return Err("GameStream host provider declined the requested action".into()),
        };
        if action != allowed {
            return Err("GameStream host provider changed the requested action".into());
        }
        protocol.verify_selection(action.is_resume(), options.library_host.is_some())?;
        let apps = host.apps(&list_query, Some(&protocol))?;
        let mut flags = vec![policy::SELECT];
        flags.extend(apps.iter().map(|app| u8::from(app.id == app_id)));
        let index = u32::from_le_bytes(worker.request(&flags, 4)?.as_slice().try_into()?);
        match index {
            policy::ABSENT => {
                return Err("app ID is absent from the authenticated host app list".into());
            }
            policy::AMBIGUOUS => {
                return Err("app ID is ambiguous in the authenticated host app list".into());
            }
            _ => (),
        }
        let app = apps
            .get(index as usize)
            .filter(|app| app.id == app_id && flags[1..].iter().filter(|&&f| f == 1).count() == 1)
            .ok_or("GameStream host provider selected an invalid or ambiguous app")?;
        let route = if let Some(mut d) = destination {
            d.validate(&server, app)?;
            options.placement = d.plan.placement;
            Some(d.plan.route)
        } else {
            None
        };
        protocol.select_app(app.identity.clone())?;
        let hooks = preferences
            .arrange(crate::plugins::packaged::Slot::SessionHooks)?
            .plugins
            .into_iter()
            // Dedicated control hooks never observe this transport, its
            // invocation, messages, projections or connected privileges.
            .filter(|selection| selection.provider.control_peer.is_none())
            .collect();
        let protocol = Arc::new(protocol);
        let host = Arc::new(host);
        println!("selected authenticated app {}: {:?}", app.id, app.title);

        Ok(Box::new(Session {
            endpoint,
            host,
            server: server.server,
            app_id,
            action,
            route,
            protocol,
            hooks,
            sink: Sink::None,
            audio_route: AudioRoute {
                pad: options.pad,
                speaker_mask,
                portable: false,
                host_speakers: options.host_speakers,
                optimize: options.optimize,
            },
            mode: options.mode.unwrap_or_default(),
            profile: options.decoder.profile(),
            bitrate: 0,
            pace: 0,
        }))
    }
}
impl SessionProvider for Session {
    fn negotiate(&mut self, options: &mut Options) -> Result<Plan> {
        use crate::plugins::sdk_worker::session::{Offer, PROFILES};
        let Self {
            endpoint,
            server,
            app_id,
            action,
            ..
        } = self;
        let endpoint = *endpoint;
        let app_id = *app_id;
        let automatic = cfg!(windows) && matches!(options.decoder, DecodePreference::Software);
        let requested_profile = options.decoder.profile();
        let pyro = requested_profile.0 >= 0x10000;
        #[cfg(any(windows, target_os = "linux"))]
        let local_mode =
            if self.endpoint.0.ip().is_loopback() && self.route.is_some_and(|r| r.local_video) {
                crate::video::local::size(self.mode)
            } else {
                None
            };
        #[cfg(not(any(windows, target_os = "linux")))]
        let local_mode = None;
        if let Some(mode) = local_mode {
            self.mode = mode;
        }
        let eligible = if automatic {
            automatic_profiles(server.codecs, local_mode.is_some())
        } else if pyro {
            // Foundation offers PyroWave only in DESCRIBE. A codec bit
            // alone cannot select this transport.
            u8::from(extended::sunshine(&server.version))
        } else {
            u8::from(server.codecs & requested_profile.scm() != 0)
        };
        // Never turn an invalid user request into a valid one. Resolve only
        // approved rates, before the normal worker selection and broker check.
        if let Some((hooks, extra)) = crate::viewer_constraints(options.constraints.as_deref()) {
            let (step, max) = if pyro {
                (5000, 3_000_000)
            } else {
                (500, 500_000)
            };
            let rate = options.bitrate_kbps.unwrap_or(8000);
            if options.bitrate_kbps.is_none()
                || ((step..=max).contains(&rate) && rate.is_multiple_of(step))
            {
                let requested = hooks.bitrate_kbps_with(app_id, step, rate, extra);
                if requested < rate {
                    options.bitrate_kbps = Some(requested);
                }
            }
        }
        let offer = Offer {
            eligible,
            pyro,
            pace: options.pace.unwrap_or(0),
            bitrate: options.bitrate_kbps,
            mapped: self.audio_route.speaker_mask != 0,
            stereo: options.stereo,
        };
        let mut worker = crate::plugins::sdk_worker::Builtin::new(Self::MODULE.id)?;
        let selection = offer.selection(&worker.request(&offer.encode(), 7)?)?;
        if automatic {
            options.decoder = DecodePreference::Explicit(
                crate::video::Profile::parse(PROFILES[selection.index]).unwrap(),
            );
        }
        self.sink = selection.sink;

        let requested = self.mode;
        let mode = resume_mode::select(
            resume_mode::path(endpoint, self.route.and_then(|r| r.resume_key))
                .ok()
                .as_deref(),
            &server.id,
            app_id,
            action.is_resume(),
            requested,
        );
        if mode != requested {
            println!(
                "resuming at the previously accepted mode ({mode:?}); fresh launch preference remains {requested:?}"
            );
        }

        self.mode = mode;
        self.profile = options.decoder.profile();
        self.bitrate = selection.bitrate;
        self.pace = offer.pace;
        options.bitrate_kbps = Some(selection.bitrate.try_into()?);
        Ok(Plan {
            video: Some(mode),
            resume: action.is_resume(),
            #[cfg(sdl_controllers)]
            attributes: Some(crate::input::gamestream_attributes),
            stage: Some(stage),
            interrupt: Some(interrupt_transport),
        })
    }
    fn open_outputs(
        &mut self,
        options: &Options,
        viewer: Arc<crate::viewer::Viewer>,
    ) -> Option<Box<dyn provider::Outputs>> {
        let requested = self.sink == Sink::Mapped;
        let local = if requested {
            match crate::local_audio::Worker::start(self.audio_route.speaker_mask, viewer.clone()) {
                Ok(w) => Some(w),
                Err(e) => {
                    crate::incident::warn(
                        "audio.open",
                        "Local audio did not start",
                        e,
                        if let Some(reason) = options.require_local_audio {
                            reason
                        } else {
                            "Host playback requested; video continues"
                        },
                    );
                    None
                }
            }
        } else {
            None
        };
        #[cfg(legacy_stereo)]
        let stereo = if self.sink == Sink::Stereo {
            match audio::Worker::start(viewer) {
                Ok(worker) => Some(worker),
                Err(error) => {
                    crate::incident::warn(
                        "audio.worker.start",
                        "Stereo worker did not start",
                        error,
                        "Video continues without local audio",
                    );
                    None
                }
            }
        } else {
            None
        };
        let speaker_mask = if local.is_some() {
            self.audio_route.speaker_mask
        } else {
            0
        };
        #[cfg(legacy_stereo)]
        let speaker_mask = if stereo.is_some() { 3 } else { speaker_mask };
        self.audio_route = AudioRoute {
            pad: options.pad,
            speaker_mask,
            portable: local.is_some(),
            host_speakers: options.require_local_audio.is_none()
                && (speaker_mask == 0 || options.host_speakers),
            optimize: options.optimize,
        };

        Some(Box::new(Workers {
            local,
            #[cfg(legacy_stereo)]
            stereo,
            requested,
        }))
    }
    fn desktop(&self, allow_input: bool) -> crate::desktop::Link {
        crate::desktop::Link::new(
            send_desktop,
            || {
                (if extended::active() {
                    extended::flags()
                } else {
                    unsafe { LiGetHostFeatureFlags() }
                }) & 1
                    != 0
            },
            allow_input,
        )
    }
    fn run(self: Box<Self>, io: StreamIo<'_>) -> Result<()> {
        let Self {
            endpoint,
            host,
            protocol,
            hooks,
            server,
            app_id,
            action,
            route,
            mode,
            profile,
            bitrate: bitrate_kbps,
            pace,
            mut audio_route,
            sink: _,
        } = *self;
        let (host, protocol) = (&host, &protocol);
        audio_route.pad = io.pad;
        let (cancellation, progress, pads) = (io.cancellation, io.progress, io.pads);
        #[cfg(sdl_controllers)]
        let pad_feed = io.pad_feed.clone();
        NATIVE_STAGE.store(0, Ordering::Relaxed);
        NATIVE_STAGE_STATUS.store(0, Ordering::Relaxed);
        NATIVE_TERMINATION.store(NO_TERMINATION, Ordering::Release);
        // SAFETY: this library function returns a static NUL-terminated constant.
        let native_query = unsafe { CStr::from_ptr(LiGetLaunchUrlQueryParameters()) }.to_str()?;
        let ip = CString::new(endpoint.0.ip().to_string())?;
        // Resolve the worker and commit to one transport before spending a
        // launch ticket. The worker sees capability bits, never the ticket.
        let announce = protocol.announce();
        let transport = TransportPlan::prepare(
            &server.version,
            profile,
            [
                !hooks.is_empty(),
                server.paired_session_control,
                protocol.transport().requires_transport(),
                audio_route.pad.force || pads.haptics_pcm,
                std::env::var_os("MOONLIGHT_CAPTURE_TIMING").as_deref() == Some("1".as_ref()),
                std::env::var_os("STREAMING_EXTENDED_GAMESTREAM").as_deref() == Some("1".as_ref()),
                !announce.is_empty(),
            ],
            audio_route.speaker_mask != 0,
            audio_route.portable,
        )?;
        let version = CString::new(server.version)?;
        let gfe = server.gfe_version.map(CString::new).transpose()?;
        let mut session = wire::Session::start(
            hooks,
            mode,
            profile,
            protocol.clone(),
            host.clone(),
            app_id,
            server.fields.as_deref(),
            progress.viewer.clone(),
        )?;
        let mut lease = host.prepare(protocol, cancellation)?;
        if let Some(l) = lease.as_mut()
            && protocol.check_prepare()
        {
            match session.review(serde_json::to_vec(&l.reply)?)? {
                1 => (),
                0 => {
                    l.release = None;
                    return Err("provider declined preparation".into());
                }
                _ => return Err("provider aborted preparation".into()),
            }
        }
        let public_fields = host.start_fields(protocol, app_id, action, cancellation)?;
        println!("requesting video profile {profile:?}");
        println!(
            "requesting {}x{} at {} fps, {bitrate_kbps} kbps for app {app_id}",
            mode.width, mode.height, mode.fps
        );
        #[cfg(sdl_controllers)]
        let mut input = crate::input::route(audio_route.pad, pad_feed);
        let admission = route
            .filter(|_| !action.is_resume())
            .and_then(|r| r.launch_timeout)
            .filter(|limit| *limit > START_BUDGET);
        if let Some(limit) = admission {
            progress.allow_startup(Instant::now(), limit)?;
        }
        let request = host.launch(
            protocol,
            app_id,
            action,
            route,
            native_query,
            &public_fields,
            audio_route,
            pads,
            profile.1,
            mode,
            cancellation,
            #[cfg(any(windows, target_os = "linux"))]
            {
                progress.allow_local && transport.extended.is_some()
            },
        );
        let mode_file = resume_mode::path(endpoint, route.and_then(|r| r.resume_key));
        let launch = match request {
            Err(e) if action.is_resume() && crate::control::is_gamestream_not_found(&*e) => {
                if let Ok(path) = &mode_file {
                    resume_mode::forget_if_matches(path, &server.id, app_id, mode);
                }
                return Err(format!("Resume rejected (GameStream 404) at {}x{} {} FPS. Refresh the app list. If the app is still running, use its original resolution and frame rate. No quit or fresh launch was sent.", mode.width, mode.height, mode.fps).into());
            }
            Err(e) if crate::control::is_gamestream_busy(&*e) => {
                return Err(match route {
                    Some(route) => launch::Busy(route).into(),
                    None => e,
                });
            }
            result => result?,
        };
        if admission.is_some() {
            progress.allow_startup(Instant::now(), START_BUDGET)?;
        }
        // The host has accepted this mode, even if the subsequent RTSP connection fails.
        if server.paired_session_control
            && let Err(e) =
                mode_file.and_then(|path| resume_mode::save(&path, &server.id, app_id, mode))
        {
            crate::incident::warn(
                "resume.mode",
                "Could not remember stream mode",
                e,
                "Stream continues; resume may require the original mode",
            );
        }
        if cancellation.stopped() {
            return Ok(());
        }
        if let Some(fields) = &launch.fields
            && fields.len() <= 2000
        {
            println!("ui-fields {}", hex::encode(fields));
        }
        #[cfg(any(windows, target_os = "linux"))]
        {
            *progress.local.lock().unwrap() = launch.local;
        }
        let rtsp = CString::new(launch.url)?;
        let result = ConnectRequest {
            address: &ip,
            version: &version,
            gfe: gfe.as_deref(),
            url: &rtsp,
            codecs: server.codecs,
            legacy_pyrowave: server.legacy_pyrowave,
            key: launch.key,
            iv: launch.iv,
            profile,
            transport,
            surround: audio_route.surround_info(),
            bitrate: bitrate_kbps,
            width: mode.width,
            height: mode.height,
            fps: mode.fps,
            pace,
            attributes: &announce,
        }
        .connect();
        if result != 0 {
            return Err(format!(
            "native connection failed (stage {}, status {}, result {result}, implicated ports: {})",
            NATIVE_STAGE.load(Ordering::Relaxed),
            NATIVE_STAGE_STATUS.load(Ordering::Relaxed),
            ports(unsafe { LiGetPortFlagsFromStage(NATIVE_STAGE.load(Ordering::Relaxed)) })
        )
        .into());
        }
        let _connection = Connection;
        let _live = session.connected(serde_json::json!({
        "app":app_id, "resume":action.is_resume(), "values":protocol.invocation().values,
        "server":server.fields.as_deref().and_then(|b|serde_json::from_slice::<serde_json::Value>(b).ok()),
        "start":launch.fields.as_deref().and_then(|b|serde_json::from_slice::<serde_json::Value>(b).ok()),
        "prepared":lease.as_ref().map(|l|&l.reply),
    }))?;
        let _capture = io.connected()?;
        let _usbip = control::usbip::start(host, cancellation);
        while !cancellation.stopped() {
            let reason = NATIVE_TERMINATION.load(Ordering::Acquire);
            if reason != NO_TERMINATION {
                #[cfg(sdl_controllers)]
                input.stop();
                let submitted = progress.presented.load(Ordering::Acquire);
                if hosted_game_exited(reason, submitted, host.hosted_game().is_some()) {
                    println!(
                        "[session] Hosted game exited with a nonzero status after playback (0x{:08x}), returning to library",
                        reason as u32
                    );
                    return Ok(());
                }
                if host_closed_viewer(reason, submitted) {
                    println!("Host closed the stream after playback");
                    return Ok(());
                }
                return Err(format!("native connection terminated ({reason})").into());
            }
            session.drain();
            if progress.request_idr.swap(false, Ordering::AcqRel) {
                // SAFETY: this worker has successfully started the common-c
                // connection and cannot concurrently call its own stop.
                if extended::active() {
                    extended::refresh();
                } else {
                    unsafe { LiRequestIdrFrame() };
                }
                println!("[decode] active transport requested a fresh IDR");
            }
            #[cfg(sdl_controllers)]
            if input.poll() {
                println!("[input] local disconnect chord");
                break;
            }
            #[cfg(sdl_controllers)]
            if input.take_stats_toggle() {
                progress.stats_toggle.fetch_xor(true, Ordering::AcqRel);
                println!("[input] local stats chord");
            }
            thread::park_timeout(POLL);
        }
        #[cfg(sdl_controllers)]
        input.stop();
        Ok(())
    }
}
// Console discovery precedes creation of the RDP desktop. Its optional
// codecs may not be available there. Prefer baseline H.264 for the local
// BGRA8 transport, then other 8-bit offers. Explicit profiles never come here.
fn automatic_profiles(codecs: u32, local: bool) -> u8 {
    use crate::plugins::sdk_worker::session::PROFILES;
    let (mut offered, mut shared) = (0, 0);
    for (index, name) in PROFILES.iter().enumerate() {
        let profile = crate::video::Profile::parse(name).unwrap();
        if codecs & profile.scm() != 0 {
            if local && profile == crate::video::Profile::H264 {
                return 1 << index;
            }
            offered |= 1 << index;
            if !profile.ten() && !profile.full() {
                shared |= 1 << index;
            }
        }
    }
    if local && shared != 0 {
        shared
    } else {
        offered
    }
}

#[test]
fn automatic_local_playback_prefers_shared_texture_compatible_profiles() {
    use crate::plugins::sdk_worker::session::PROFILES;
    let mask = |name| 1u8 << PROFILES.iter().position(|&p| p == name).unwrap();
    let supported = |name| crate::video::Profile::parse(name).unwrap().scm();
    let both = supported("av110") | supported("av1") | supported("h264");
    assert_eq!(automatic_profiles(both, true), mask("h264"));
    assert_eq!(
        automatic_profiles(both & !supported("h264"), true),
        mask("av1")
    );
    assert_eq!(
        automatic_profiles(both, false),
        mask("av110") | mask("av1") | mask("h264")
    );
    assert_eq!(
        automatic_profiles(supported("hevc10"), true),
        mask("hevc10")
    );
    assert_eq!(automatic_profiles(0, true), 0);
}

fn stage(last: &mut i32) {
    let stage = NATIVE_STAGE.load(Ordering::Relaxed);
    if stage != *last && (1..12).contains(&stage) {
        *last = stage;
        let label = unsafe { CStr::from_ptr(LiGetStageName(stage)) };
        println!("ui-stage {}", label.to_string_lossy());
    }
}
const NO_TERMINATION: i32 = i32::MIN;

// common-c normalizes NVST_DISCONN_SERVER_TERMINATED_CLOSED to zero.
// The extended control channel delivers the original GameStream wire code.
// A close before the renderer accepted any video is still a startup failure.
fn host_closed_viewer(reason: i32, submitted: u64) -> bool {
    submitted > 0 && matches!(reason as u32, 0 | 0x8003_0023)
}

// Amaterasu reserves E_FAIL on its control channel for an unsuccessful
// application exit. Some games return -1 from their Quit menu. Preserve the
// host's process diagnosis without calling it a connection failure. Other
// servers can use E_FAIL for anything, including a genuine media failure.
fn hosted_game_exited(reason: i32, submitted: u64, hosted: bool) -> bool {
    hosted && submitted > 0 && reason as u32 == 0x8000_4005
}

#[test]
fn only_an_established_hosted_game_can_return_on_application_exit() {
    let exit = 0x8000_4005_u32 as i32;
    assert!(hosted_game_exited(exit, 1, true));
    assert!(!hosted_game_exited(exit, 0, true));
    assert!(!hosted_game_exited(exit, 1, false));
    for status in [-1, NO_TERMINATION, 0x800e_9403_u32 as i32] {
        assert!(!hosted_game_exited(status, 1, true));
    }
}

#[test]
fn host_close_requires_video_and_a_graceful_status() {
    for status in [0, 0x8003_0023_u32 as i32] {
        assert!(host_closed_viewer(status, 1));
        assert!(!host_closed_viewer(status, 0));
    }
    for status in [
        -1,
        NO_TERMINATION,
        0x8000_4005_u32 as i32,
        0x800e_9403_u32 as i32,
    ] {
        assert!(!host_closed_viewer(status, 1));
    }
}

unsafe extern "C" {
    fn ml_stock_connect(
        address: *const c_char,
        version: *const c_char,
        gfe_version: *const c_char,
        rtsp_url: *const c_char,
        codecs: c_int,
        key: *const u8,
        iv: *const u8,
        audio_mode: c_int,
        surround: u32,
        format: c_int,
        hdr: c_int,
        bitrate_kbps: c_int,
        width: u32,
        height: u32,
        fps: i32,
    ) -> c_int;
    fn ml_copy_unit(
        unit: *const c_void,
        out: *mut u8,
        len: usize,
        packets: *mut crate::video::PyroPacket,
        count: usize,
    ) -> c_int;
    fn LiTestClientConnectivity(server: *const c_char, port: u16, flags: u32) -> u32;
    fn LiStringifyPortFlags(flags: u32, separator: *const c_char, out: *mut c_char, size: c_int);
    fn LiGetStageName(stage: c_int) -> *const c_char;
    fn LiGetPortFlagsFromStage(stage: c_int) -> u32;
    fn LiGetLaunchUrlQueryParameters() -> *const c_char;
    fn LiInterruptConnection();
    fn LiRequestIdrFrame();
    fn LiStopConnection();
}

pub(super) fn interrupt_transport() {
    if extended::active() {
        extended::interrupt();
    } else {
        unsafe { LiInterruptConnection() }
    }
}

pub(super) struct TransportPlan {
    // The stock common-c broker needs no subsequent offer callback.
    pub(super) extended: Option<crate::plugins::sdk_worker::Builtin>,
    audio: i32,
}
impl TransportPlan {
    pub(super) fn prepare(
        version: &str,
        profile: crate::video::Profile,
        extensions: [bool; 7],
        audio: bool,
        mapped: bool,
    ) -> Result<Self> {
        use crate::plugins::sdk_worker::{Builtin, transport::Capabilities};
        let capabilities = Capabilities {
            sunshine: extended::sunshine(version),
            pyro: profile.0 >= 0x10000,
            extensions,
            audio,
            mapped,
        };
        let mut worker = Builtin::new(TRANSPORT_MODULE.id)?;
        let reply = worker.request(&capabilities.encode(), 2)?;
        let (extended, audio) = capabilities
            .plan(&reply)
            .ok_or("invalid GameStream transport plan")?;
        Ok(Self {
            extended: extended.then_some(worker),
            audio,
        })
    }
}

// Callers hold TRANSPORT. Both providers share the exact same launch and media
// choices. Only the stock boundary needs C strings and raw pointers.
pub(super) struct ConnectRequest<'a> {
    pub address: &'a CStr,
    pub version: &'a CStr,
    pub gfe: Option<&'a CStr>,
    pub url: &'a CStr,
    pub codecs: u32,
    pub legacy_pyrowave: bool,
    pub key: [u8; 16],
    pub iv: [u8; 16],
    pub profile: crate::video::Profile,
    pub transport: TransportPlan,
    pub surround: u32,
    pub bitrate: i32,
    pub width: u32,
    pub height: u32,
    pub fps: i32,
    pub pace: i32,
    pub attributes: &'a [crate::plugins::client_protocol::Attribute],
}
impl ConnectRequest<'_> {
    pub(super) fn connect(mut self) -> i32 {
        let Some(mut worker) = self.transport.extended.take() else {
            // SAFETY: all references outlive synchronous startup. The stock
            // connection copies its configuration before returning.
            return unsafe {
                ml_stock_connect(
                    self.address.as_ptr(),
                    self.version.as_ptr(),
                    self.gfe.map_or(ptr::null(), CStr::as_ptr),
                    self.url.as_ptr(),
                    self.codecs as i32,
                    self.key.as_ptr(),
                    self.iv.as_ptr(),
                    self.transport.audio,
                    self.surround,
                    self.profile.0,
                    self.profile.1.into(),
                    self.bitrate,
                    self.width,
                    self.height,
                    self.fps,
                )
            };
        };
        match self.start_extended(&mut worker) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("extended session startup failed: {e}");
                let code = e
                    .to_string()
                    .strip_prefix("RTSP status ")
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(-1);
                NATIVE_STAGE_STATUS.store(code, Ordering::Relaxed);
                code
            }
        }
    }

    fn start_extended(&self, worker: &mut crate::plugins::sdk_worker::Builtin) -> Result<()> {
        let (scheme, rest) = self
            .url
            .to_str()?
            .split_once("://")
            .ok_or("invalid RTSP URL")?;
        let peer: std::net::SocketAddr = rest.split('/').next().unwrap_or_default().parse()?;
        if !matches!(scheme, "rtsp" | "rtspenc")
            || peer.ip() != self.address.to_str()?.parse::<std::net::IpAddr>()?
        {
            return Err("invalid RTSP peer".into());
        }
        let start = extended::Start {
            peer,
            sealed: scheme == "rtspenc",
            codecs: self.codecs,
            profile: self.profile,
            audio: self.transport.audio,
            surround: self.surround,
            width: self.width,
            height: self.height,
            fps: self.fps.try_into()?,
            bitrate: self.bitrate.try_into()?,
            pace: self.pace.try_into()?,
            link: std::env::var("STREAMING_LINK_MBPS")
                .ok()
                .map(|v| v.parse())
                .transpose()?
                .unwrap_or(0),
            legacy_offer: self.legacy_pyrowave,
            legacy: std::env::var_os("STREAMING_PYROWAVE_LEGACY").as_deref() == Some("1".as_ref()),
            key: self.key,
            iv: self.iv,
            attributes: self.attributes,
        };
        extended::start(worker, start)
    }
}

fn ports(flags: u32) -> String {
    let mut buffer = [0 as c_char; 256];
    // common-c writes a terminated list into the provided bounded buffer.
    unsafe {
        LiStringifyPortFlags(flags, c", ".as_ptr(), buffer.as_mut_ptr(), 256);
        CStr::from_ptr(buffer.as_ptr())
            .to_string_lossy()
            .into_owned()
    }
}
pub fn test_network() -> String {
    // Fixed Moonlight connectivity service, never a discovered or user-supplied test target.
    match unsafe {
        LiTestClientConnectivity(c"qt.conntest.moonlight-stream.org".as_ptr(), 443, u32::MAX)
    } {
        u32::MAX => "Test infrastructure unreachable; the result is inconclusive.".into(),
        0 => "Streaming ports do not appear blocked. This test does not verify the host firewall."
            .into(),
        blocked => format!(
            "Apparently blocked: {}. Check your network policy and try another network.",
            ports(blocked)
        ),
    }
}
static NATIVE_STAGE: AtomicI32 = AtomicI32::new(0);
static NATIVE_STAGE_STATUS: AtomicI32 = AtomicI32::new(0);
static NATIVE_TERMINATION: AtomicI32 = AtomicI32::new(NO_TERMINATION);

// Called only by the process-global connection while the session is active.
#[unsafe(no_mangle)]
extern "C" fn ml_unit(
    source: *const c_void,
    len: c_int,
    sequence: c_int,
    idr: c_int,
    rtp: u32,
    source_us: u64,
    receive_us: u64,
    reassembled_us: u64,
    capture_host_us: u64,
    modeled_lead_us: u32,
    hdr: c_int,
    packet_count: usize,
    critical_packets: u32,
) -> c_int {
    let arrived = Instant::now();
    let len = usize::try_from(len).unwrap_or(0);
    let idr = idr != 0;
    let accepted = StreamIo::ingest(len, idr, packet_count, || {
        if source.is_null() {
            return None;
        }
        let mut data = vec![0; len];
        let mut pyro_packets = vec![crate::video::PyroPacket::default(); packet_count];
        // SAFETY: the C caller retains the unit and its chain until this callback
        // returns. Native submit bounded packet_count; both slices are writable
        // for their stated lengths and the adapter checks each fragment.
        if unsafe {
            ml_copy_unit(
                source,
                data.as_mut_ptr(),
                data.len(),
                pyro_packets.as_mut_ptr(),
                pyro_packets.len(),
            )
        } != 0
        {
            return None;
        }
        Some(AccessUnit {
        data,
        pyro_packets,
        critical_packets,
        idr,
        sequence: sequence as u32,
        rtp,
        source_us, receive_us, reassembled_us, capture_host_us, modeled_lead_us,
        hdr: hdr != 0,
        full_range: false,
        #[cfg(linux_pyrowave)]
        // Only the live callback guarantees the host metadata lock still exists.
        mastering: if hdr != 0 && packet_count != 0 {
            unsafe { crate::video::Mastering::from_host() }
        } else {
            None
        },
        arrived,
    })
    });
    if accepted { 0 } else { -1 }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn ml_stage(stage: c_int, status: c_int) {
    NATIVE_STAGE.store(stage, Ordering::Relaxed);
    NATIVE_STAGE_STATUS.store(status, Ordering::Relaxed);
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn ml_terminated(error: c_int) {
    NATIVE_TERMINATION.store(error, Ordering::Release);
}

pub(crate) const TRANSPORT_MODULE: crate::plugins::Descriptor = Connection::MODULE;
struct Connection;
crate::plugins::builtin!(
    Connection,
    "common-c",
    "GameStream transport",
    "transport/1"
);

impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: only this worker calls the non-thread-safe stop after a
        // successful start. The connection joins its producer before returning.
        if extended::active() {
            extended::stop();
        } else {
            unsafe { LiStopConnection() }
        }
    }
}

unsafe extern "C" {
    fn LiSendKeyboardEvent(key: i16, action: i8, mods: i8) -> i32;
    fn LiSendMouseMoveEvent(x: i16, y: i16) -> i32;
    fn LiSendMousePositionEvent(x: i16, y: i16, w: i16, h: i16) -> i32;
    fn LiSendMouseButtonEvent(action: i8, button: i32) -> i32;
    fn LiSendScrollEvent(clicks: i8) -> i32;
    fn LiSendHScrollEvent(clicks: i8) -> i32;
    fn LiSendUtf8TextEvent(p: *const u8, len: u32) -> i32;
}
unsafe extern "C" {
    fn LiGetHostFeatureFlags() -> u32;
    fn LiSendTouchEvent(phase: u8, id: u32, x: f32, y: f32, p: f32, a: f32, b: f32, r: u16) -> i32;
    fn LiSendPenEvent(
        phase: u8,
        tool: u8,
        buttons: u8,
        x: f32,
        y: f32,
        p: f32,
        a: f32,
        b: f32,
        r: u16,
        tilt: u8,
    ) -> i32;
}

fn send_desktop(message: crate::desktop::Message<'_>) -> bool {
    if extended::active() {
        return extended::desktop(message);
    }
    use crate::desktop::Message::*;
    // SAFETY: capture is live only between successful start and connection stop.
    unsafe {
        (match message {
            Key {
                code,
                down,
                modifiers,
            } => LiSendKeyboardEvent(
                (0x8000 | u16::from(code)) as i16,
                if down { 3 } else { 4 },
                modifiers,
            ),
            Button { button, down } => {
                LiSendMouseButtonEvent(if down { 7 } else { 8 }, button.into())
            }
            Move { x, y } => LiSendMouseMoveEvent(x, y),
            Position {
                x,
                y,
                width,
                height,
            } => LiSendMousePositionEvent(x, y, width, height),
            Scroll { x, y } => {
                LiSendScrollEvent(y);
                LiSendHScrollEvent(x)
            }
            Text { text } => LiSendUtf8TextEvent(text.as_ptr(), text.len() as u32),
            Contact {
                pen,
                phase,
                id,
                x,
                y,
                pressure,
                major,
                minor,
                rotation,
                tool,
                buttons,
                tilt,
            } => {
                if pen {
                    LiSendPenEvent(
                        phase, tool, buttons, x, y, pressure, major, minor, rotation, tilt,
                    )
                } else {
                    LiSendTouchEvent(phase, id, x, y, pressure, major, minor, rotation)
                }
            }
        }) == 0
    }
}

#[derive(Clone, Copy)]
pub struct AudioRoute {
    pub pad: crate::input::Intent,
    pub speaker_mask: u16,
    pub host_speakers: bool,
    pub portable: bool,
    pub optimize: bool,
}
impl AudioRoute {
    // The portable worker can mute on focus changes and is the only local
    // output on Windows and Android. A zero mask leaves the route undecided
    // until the desktop stereo worker (if requested) has started.
    fn portable_mask(options: &Options) -> Result<u16> {
        if let Some(mask) = &options.channel_layout {
            return crate::local_audio::layout(mask);
        }
        if let Some(channels) = options.channels {
            return crate::local_audio::preset(channels.try_into()?);
        }
        if options.stereo && (!cfg!(legacy_stereo) || options.mute_inactive) {
            return crate::local_audio::preset(2);
        }
        Ok(0)
    }

    // Both GameStream requests must describe the exact same speaker layout.
    pub fn surround_info(self) -> u32 {
        let mask = if self.speaker_mask == 0 {
            3
        } else {
            self.speaker_mask
        };
        (u32::from(mask) << 16) | mask.count_ones()
    }
}

struct Workers {
    local: Option<crate::local_audio::Worker>,
    #[cfg(legacy_stereo)]
    stereo: Option<audio::Worker>,
    requested: bool,
}
impl provider::Outputs for Workers {
    fn host_fallback(&self) -> bool {
        self.requested && self.local.is_none()
    }
    fn update(&mut self, muted: bool, elapsed: Option<Duration>) {
        if let Some(sink) = self.local.as_mut() {
            sink.mute(muted);
            if let Some(t) = elapsed {
                sink.check_startup(t)
            }
        }
    }
}
#[cfg(legacy_stereo)]
impl Drop for Workers {
    fn drop(&mut self) {
        if let Some(worker) = self.stereo.as_mut() {
            worker.stop();
        }
    }
}

#[test]
fn stereo_uses_a_capable_worker_before_transport_negotiation() {
    let mut request = Options::default();
    assert_eq!(AudioRoute::portable_mask(&request).unwrap(), 0);
    request.stereo = true;
    assert_eq!(
        AudioRoute::portable_mask(&request).unwrap(),
        if cfg!(legacy_stereo) { 0 } else { 3 }
    );
    request.mute_inactive = true;
    assert_eq!(AudioRoute::portable_mask(&request).unwrap(), 3);
    request.stereo = false;
    request.channels = Some(6);
    assert_eq!(AudioRoute::portable_mask(&request).unwrap(), 0x3f);
}
