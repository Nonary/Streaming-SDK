//! Host process lifecycle. Supply application identity and deployment assets,
//! then run the SDK's host service, workers or operator commands.
use std::io::{self, BufRead};
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use streaming_host_core::{AdminRuntime, AdminService, Pairing, PairingService, Product};
pub use streaming_host_core::{Error, HostData};
use streaming_host_module_state::logging::owner as log_owner;
use streaming_host_sdk::{
    logging::{FailureAction, Logger, Warning},
    network::NetworkError,
};
use streaming_host_services::{
    MemoryAuditRecorder, NetworkHost, PluginNetworkGrants, StderrEmergencyLog,
};
use zeroize::Zeroizing;

#[cfg(all(feature = "desktop-shell", moonlight_host))]
pub mod desktop;
mod modules;
#[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
mod portable;
#[path = "../session-providers.rs"]
mod session_providers;

/// The distribution chooses installed SDK modules and resource grants.
/// The core library does not depend on either implementation.
fn configure_clients(pairing: Pairing, _host: &NetworkHost) -> Result<Pairing, Error> {
    let (pairing, desktop_replaced) = session_providers::configure(pairing, _host)?;
    #[cfg(any(target_os = "linux", windows))]
    let pairing = if let Some(path) = std::env::var_os("STREAMING_STEAM_LIBRARY_PROVIDER") {
        use streaming_host_module_state::interfaces::assigned::{Assignment, Config};
        let load = || -> Result<_, Error> {
            let (config, module) = Config::load(Path::new(&path))?;
            if !matches!(config.assignment, Assignment::Library) {
                return Err("expected a library worker".into());
            }
            let db = pairing.plugin_settings().database();
            config.review(&module, db)?;
            config.open_with_network(&module, db, Some(_host))
        };
        match load() {
            Ok(provider) => pairing.with_steam_library_source(Box::new(provider)),
            Err(_) => {
                let _ = streaming_host_module_state::diagnostic_logger(crate::log_owner::SERVICE)
                    .log_warning(
                        "Signed Steam library unavailable",
                        "The configured package, review or startup could not be confirmed",
                        "The existing Steam library provider remains selected.",
                    );
                pairing
            }
        }
    } else {
        pairing
    };
    #[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
    let pairing = match std::env::var_os("STREAMING_CPU_PROCESSORS") {
        Some(paths) => std::env::split_paths(&paths)
            .try_fold(pairing, |p, path| p.with_signed_cpu_processor(&path))?,
        None => pairing,
    };
    #[cfg(not(any(target_os = "linux", all(windows, target_arch = "x86_64"))))]
    if std::env::var_os("STREAMING_CPU_PROCESSORS").is_some()
        || std::env::var_os("STREAMING_STEAM_LIBRARY_PROVIDER").is_some()
    {
        return Err("Signed CPU and library assignments require Linux or Windows x64".into());
    }
    #[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
    let pairing = match std::env::var_os("STREAMING_LAUNCH_TARGETS") {
        Some(paths) => std::env::split_paths(&paths)
            .try_fold(pairing, |p, path| p.with_signed_launch_target(&path))?,
        None => pairing,
    };
    #[cfg(not(any(target_os = "linux", all(windows, target_arch = "x86_64"))))]
    if std::env::var_os("STREAMING_LAUNCH_TARGETS").is_some() {
        return Err("Signed launch targets require Linux or Windows x64".into());
    }
    let menu = std::env::var_os("STREAMING_SESSION_MENU");
    let protocol = std::env::var_os("STREAMING_CLIENT_PROTOCOL");
    let dialects = std::env::var_os("STREAMING_CLIENT_DIALECTS");
    let extensions = std::env::var_os("STREAMING_CLIENT_EXTENSIONS");
    let hooks = std::env::var_os("VIBESHINE_SESSION_HOOKS");
    let desktop = std::env::var_os("VIBESHINE_DESKTOP_TEXT_GRANTS");
    let pairing = match std::env::var_os("VIBESHINE_ENCODER_PROVIDER") {
        #[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
        Some(path) => pairing.with_signed_encoder(Path::new(&path), _host),
        #[cfg(not(any(target_os = "linux", all(windows, target_arch = "x86_64"))))]
        Some(_) => {
            let _ = streaming_host_module_state::diagnostic_logger(crate::log_owner::SERVICE)
                .log_warning(
                    "Signed playback encoder is unavailable",
                    "The isolated video channel requires Linux or Windows x64",
                    "The host keeps its built-in encoder routes.",
                );
            pairing
        }
        None => pairing,
    };

    #[cfg(not(any(target_os = "linux", all(windows, target_arch = "x86_64"))))]
    if dialects.is_some() || extensions.is_some() {
        return Err("Signed client dialects and extensions require Linux or Windows x64".into());
    }
    #[cfg(not(any(target_os = "linux", all(windows, target_arch = "x86_64"))))]
    if hooks.is_some() {
        return Err("Signed session hooks require Linux or Windows x64".into());
    }
    #[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
    let pairing = match hooks {
        Some(path) => pairing.with_session_workers(Path::new(&path), _host.clone()),
        None => pairing,
    };
    #[cfg(feature = "session-menu")]
    let pairing = pairing
        .protect_legacy_session_records(&streaming_host_remote_sessions::legacy_session_uuids())?;
    let pairing = match menu.as_deref() {
        Some(name) if name == "none" => pairing,
        #[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
        Some(path) => pairing.with_session_menu_workers(Path::new(path), _host.clone())?,
        #[cfg(not(any(target_os = "linux", all(windows, target_arch = "x86_64"))))]
        Some(_) => {
            return Err("Session menu workers require Linux or Windows x64".into());
        }
        #[cfg(feature = "session-menu")]
        None => pairing.with_session_menu(
            streaming_host_remote_sessions::MODULE_ID,
            streaming_host_remote_sessions::RemoteSessions,
        )?,
        #[cfg(not(feature = "session-menu"))]
        None => pairing,
    };
    let pairing = match protocol.as_deref() {
        Some(name) if name == "none" => pairing,
        #[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
        Some(path) => pairing.with_client_workers(Path::new(path), _host.clone())?,
        #[cfg(not(any(target_os = "linux", all(windows, target_arch = "x86_64"))))]
        Some(_) => return Err("Client workers require Linux or Windows x64".into()),
        #[cfg(feature = "bundled")]
        None => pairing
            .with_client_protocol(
                streaming_host_apollo::MODULE_ID,
                streaming_host_apollo::Apollo,
            )?
            .with_console_preferences(
                streaming_host_apollo::MODULE_ID,
                streaming_host_apollo::CONSOLE_PREFERENCES,
            ),
        #[cfg(not(feature = "bundled"))]
        None => pairing,
    };
    #[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
    let pairing = if let Some(paths) = dialects {
        std::env::split_paths(&paths).try_fold(pairing, |p, path| {
            p.with_client_dialect_workers(&path, _host.clone())
        })?
    } else {
        pairing
    };
    #[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
    let pairing = if let Some(paths) = extensions {
        std::env::split_paths(&paths).try_fold(pairing, |p, path| {
            p.with_client_extension_workers(&path, _host.clone())
        })?
    } else {
        pairing
    };

    let grants = desktop_grants(desktop.as_deref(), protocol.is_none() && !desktop_replaced)?;
    if !grants.is_empty() {
        #[cfg(feature = "desktop-text")]
        {
            use streaming_redirection::clipboard::{Desktop, TextService};
            return pairing.with_client_service(TextService(Desktop), grants);
        }
        #[cfg(not(feature = "desktop-text"))]
        return Err("This distribution does not include the requested desktop text service".into());
    }
    Ok(pairing)
}

fn desktop_grants(
    configured: Option<&std::ffi::OsStr>,
    _use_default: bool,
) -> Result<Vec<streaming_host_sdk::client::ServiceGrant>, Error> {
    if let Some(value) = configured {
        let text = value.to_str().ok_or("Invalid desktop service grants")?;
        return Ok(serde_json::from_str(text)?);
    }
    #[cfg(all(feature = "bundled", feature = "desktop-text"))]
    if _use_default {
        use streaming_redirection::clipboard::{READ, WRITE};
        return Ok(vec![streaming_host_sdk::client::ServiceGrant::new(
            streaming_host_apollo::MODULE_ID,
            &[READ, WRITE],
        )]);
    }
    Ok(Vec::new())
}

/// Application-owned defaults. Settings, approval and pairing records stay
/// in the operator-selected database. Existing identities are never replaced.
#[derive(Clone, Copy, Debug)]
pub struct Application {
    /// Lowercase DNS label for discovery and console assets. Up to 30 bytes, excluding `api`.
    /// Core diagnostic records use `<id>-core` as their source.
    pub id: &'static str,
    pub name: &'static str,
    pub version: &'static str,
    pub previous_names: &'static [&'static str],
    /// One directory component under the current user's state directory.
    pub state_folder: &'static str,
    /// Console assets for the serve command. STREAMING_WEB_DIR takes precedence.
    pub web_root: &'static str,
    /// Optional trusted update channels compiled into the embedding application.
    pub channels: Option<&'static str>,
    /// Only this systemd user unit can be enabled by this distribution.
    pub user_service: Option<&'static str>,
}

impl Default for Application {
    fn default() -> Self {
        Self {
            id: Product::DEFAULT.id,
            name: Product::DEFAULT.name,
            version: Product::DEFAULT.version,
            previous_names: &[],
            state_folder: Product::DEFAULT.id,
            web_root: "web/dist",
            channels: None,
            user_service: None,
        }
    }
}

impl Application {
    /// Run this host once, on the main thread, with the process arguments.
    /// The host owns process-wide priority, signals, logging and worker lifetimes.
    pub fn run(self) -> Result<(), Error> {
        self.run_with_args(std::env::args().skip(1))
    }

    /// Run with explicit arguments excluding the executable name. Use trusted
    /// caller input only, with the same authority as the process command line.
    pub fn run_with_args(self, args: impl IntoIterator<Item = String>) -> Result<(), Error> {
        self.run_inner(args, None)
    }

    /// Run once with policy and console bytes from a verified deployment.
    /// The callback is invoked only after the granted listeners have started.
    /// Returning an error leaves the supervisor responsible for rollback.
    pub fn run_verified(
        self,
        args: impl IntoIterator<Item = String>,
        policy: &[u8],
        console: Vec<u8>,
        ready: fn(SocketAddr) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.run_verified_with_updates(args, policy, console, ready, None)
    }

    /// A distribution can include its signed host selection in the core
    /// updater. The same callback serves the authenticated console and CLI.
    /// The SDK supplies the existing updater for independent module actions.
    pub fn run_verified_with_updates(
        self,
        args: impl IntoIterator<Item = String>,
        policy: &[u8],
        console: Vec<u8>,
        ready: fn(SocketAddr) -> Result<(), Error>,
        updates: Option<DistributionUpdates>,
    ) -> Result<(), Error> {
        streaming_host_core::install_host_data(policy, console)?;
        self.run_inner(
            args,
            Some(Verified {
                ready,
                updates,
                trial: false,
                restart: None,
            }),
        )
    }

    /// Opt into idle activation. True means all listeners have been retired
    /// for a process-bound change and the distribution should relaunch.
    /// The decision callback must only inspect the latest completed report.
    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the existing public distribution callback signature source-compatible"
    )]
    pub fn run_managed(
        self,
        args: impl IntoIterator<Item = String>,
        policy: &[u8],
        console: Vec<u8>,
        ready: fn(SocketAddr) -> Result<(), Error>,
        updates: DistributionUpdates,
        restart: fn(&serde_json::Value) -> bool,
        trial: bool,
    ) -> Result<bool, Error> {
        streaming_host_core::install_host_data(policy, console)?;
        let result = self.run_inner(
            args,
            Some(Verified {
                ready,
                updates: Some(updates),
                trial,
                restart: Some(restart),
            }),
        );
        match result {
            Err(e) if e.is::<IdleRestart>() => Ok(true),
            other => other.map(|()| false),
        }
    }

    fn run_inner(
        self,
        args: impl IntoIterator<Item = String>,
        selected: Option<Verified>,
    ) -> Result<(), Error> {
        // Confine an inherited capability before any other thread can copy it.
        let elevated = streaming_host_priority::adopt()?;
        if self.state_folder.is_empty()
            || matches!(self.state_folder, "." | "..")
            || self.state_folder.contains(['/', '\\', ':'])
            || self.state_folder.chars().any(char::is_control)
        {
            return Err("expected a single host state directory name".into());
        }
        let args: Vec<_> = args.into_iter().collect();
        let portable =
            matches!(args.as_slice(), [verb, flag, ..] if verb == "serve" && flag == "--portable");
        Product {
            id: self.id,
            name: self.name,
            version: self.version,
            previous_names: self.previous_names,
            user_service: if portable { None } else { self.user_service },
        }
        .install()?;
        if matches!(args.as_slice(), [flag] if flag == "--version") {
            println!("{} {}", self.name, self.version);
            return Ok(());
        }
        #[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
        if let [command, mode, action, database, config] = args.as_slice()
            && command == "plugins"
            && mode == "media-v1"
            && action == "inspect"
        {
            let review = streaming_host_module_state::media_observers::MediaDeployment::inspect(
                self.id,
                Path::new(database),
                Path::new(config),
            )?;
            println!("{}", serde_json::to_string_pretty(&review.summary())?);
            return Ok(());
        }
        // Inspecting and running a standalone group must not open the host profile.
        #[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
        if let [command, mode, rest @ ..] = args.as_slice()
            && command == "plugins"
            && mode == "peers-v1"
        {
            let options = rest.iter().map(String::as_str).collect::<Vec<_>>();
            return streaming_plugin_groups::command(self.id, &options);
        }
        if modules::register_channels(&self).is_err() {
            let _ = streaming_host_module_state::diagnostic_logger("core-updates").log_warning(
                "Built-in update channels are unavailable",
                "The host could not register its bundled publishers or locate account state",
                "The host can still use its bundled modules.",
            );
        }
        dispatch(&self, elevated, &args, selected)
    }
}

/// Runs the configured SDK updater, including its existing consent and scheduling gates.
pub type ModuleUpdates = fn(&str, Option<&str>) -> Result<serde_json::Value, Error>;
/// Receives the SDK updater and the validated operator action and argument.
pub type DistributionUpdates =
    fn(ModuleUpdates, &str, Option<&str>) -> Result<serde_json::Value, Error>;

#[derive(Debug)]
struct IdleRestart;
impl std::fmt::Display for IdleRestart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("idle host ready for replacement")
    }
}
impl std::error::Error for IdleRestart {}

#[derive(Clone, Copy)]
struct Verified {
    ready: fn(SocketAddr) -> Result<(), Error>,
    updates: Option<DistributionUpdates>,
    restart: Option<fn(&serde_json::Value) -> bool>,
    trial: bool,
}

fn dispatch(
    app: &Application,
    elevated: bool,
    args: &[String],
    selected: Option<Verified>,
) -> Result<(), Error> {
    if let [command, rest @ ..] = args
        && command == "modules"
    {
        return modules::command(rest, selected.and_then(|v| v.updates));
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    if let [command, w, h] = args
        && command == "remote-seat-check"
    {
        return streaming_host_core::capture::check_remote_seat(w.parse()?, h.parse()?);
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    if let [command, w, h, hz] = args
        && command == "remote-hdr-check"
    {
        return streaming_host_core::capture::check_remote_hdr(w.parse()?, h.parse()?, hz.parse()?);
    }
    if session_providers::command(args)? {
        return Ok(());
    }
    if matches!(args, [command, action] if command == "drivers" && action == "check") {
        let drivers = streaming_host_core::drivers::inventory();
        let ready = drivers
            .iter()
            .all(|d| d.requirement != "required" || d.state == "ready");
        println!("{}", serde_json::to_string_pretty(&drivers)?);
        return if ready {
            Ok(())
        } else {
            Err("required driver setup is incomplete".into())
        };
    }
    if let [command, database, options @ ..] = args
        && command == "encode-check"
    {
        return encode_check(Path::new(database), options);
    }
    #[cfg(target_os = "linux")]
    if let [command, database, options @ ..] = args
        && command == "capture-check"
    {
        let observers = match options {
            [] => None,
            [flag, config] if flag == "--hooks" => Some(Path::new(config)),
            _ => {
                return Err("usage: capture-check DATABASE [--hooks CONFIG]".into());
            }
        };
        let logs = init_logs(Path::new(database))?;
        let db = streaming_host_module_state::Database::open(Path::new(database))?;
        streaming_host_module_state::apply_saved_log_level(Path::new(database), &logs);
        let settings = streaming_host_module_state::PluginSettings::new(db);
        let module = streaming_host_core::capture::VirtualScreenModule::register(&settings)?;
        let frame = module.check(observers);
        streaming_host_module_state::interfaces::CaptureDiagnostics::stderr().flush();
        let _ = logs.flush();
        let frame = frame?;
        println!("{}", serde_json::to_string_pretty(&frame)?);
        return Ok(());
    }
    if let [command, database, peers @ ..] = args
        && command == "serve"
    {
        if cfg!(target_os = "linux") {
            eprintln!(
                "Streaming {}",
                if elevated {
                    "can request high CPU priority"
                } else {
                    "uses normal CPU priority because CAP_SYS_NICE is unavailable"
                }
            );
        }
        if database == "--portable" {
            let [directory, options @ ..] = peers else {
                return Err("usage: serve --portable ABSOLUTE_DIRECTORY [--init-port PORT] [--lan | PEER_IP ...]".into());
            };
            let directory = Path::new(directory);
            if !directory.is_absolute() {
                return Err("portable state needs an absolute directory".into());
            }
            #[cfg(windows)]
            std::fs::create_dir_all(directory)?;
            return serve(app, args, &directory.join("core.sqlite"), options, selected);
        }
        return serve(app, args, Path::new(database), peers, selected);
    }
    let [database, http, https, peers @ ..] = args else {
        return Err(
            "usage: serve DATABASE [--trust-root-plugin PIN]... [--isolated-media-library CONFIG RECEIPT]... [--trusted-session-library ABSOLUTE_PATH]... [--trusted-media-library SOURCES ABSOLUTE_PATH]... [--init-port PORT] [--lan | PEER_IP ...] or DATABASE HTTP_BIND HTTPS_BIND PEER_IP [PEER_IP ...]".into(),
        );
    };
    if peers.is_empty() {
        return Err("supply at least one Moonlight device IP".into());
    }
    let logs = init_logs(Path::new(database))?;
    let peers = peers
        .iter()
        .map(|p| p.parse::<IpAddr>())
        .collect::<Result<Vec<_>, _>>()?;
    let http: SocketAddr = http.parse()?;
    let https: SocketAddr = https.parse()?;
    let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(1024).unwrap()));
    let host = NetworkHost::new(audit, Arc::new(StderrEmergencyLog));
    let mut grants = PluginNetworkGrants::default();
    for bind in [http, https] {
        grants.allow_tcp_listen(bind, peers.iter().copied());
    }
    let network = host.plugin_network(crate::log_owner::core(), grants);
    let pairing = Pairing::open(Path::new(database), |request| {
        eprintln!(
            "Pairing request {} from {}. Enter its ticket and the four digits shown by Moonlight.",
            request.ticket, request.peer
        );
    })?;
    let pairing = Arc::new(configure_clients(pairing, &host)?);
    pairing.apply_log_settings(&logs)?;
    let server = PairingService::bind(pairing.clone(), host, &network, http, https)?.start()?;
    eprintln!(
        "Moonlight HTTP {} and HTTPS {}",
        server.http_addr(),
        server.https_addr()
    );
    let mut input = io::stdin().lock();
    loop {
        let mut line = Zeroizing::new(String::new());
        if input.read_line(&mut line)? == 0 {
            break;
        }
        let mut words = line.split_whitespace();
        let ticket = words.next().and_then(|w| w.parse().ok());
        let pin = words.next();
        if let (Some(ticket), Some(pin), None) = (ticket, pin, words.next())
            && pairing.submit_pin(ticket, pin)
        {
            eprintln!("PIN submitted for request {ticket}.");
        } else {
            eprintln!("Use an outstanding ticket followed by the four-digit PIN.");
        }
    }
    let _ = logs.flush();
    Ok(())
}

fn init_logs(database: &Path) -> Result<Arc<streaming_host_core::logging::LogStore>, Error> {
    let logs = Arc::new(streaming_host_core::logging::LogStore::for_database(
        database,
    )?);
    logs.install_factory()?;
    Ok(logs)
}

fn encode_check(database: &Path, mut options: &[String]) -> Result<(), Error> {
    use std::{fs::OpenOptions, io::Write};
    use streaming_host_core::encoder::{EncoderModule, register_builtin};
    use streaming_host_sdk::encoder::Codec;
    use streaming_host_services::encoder::EncoderRegistry;

    const USAGE: &str = "usage: encode-check DATABASE [--synthetic | --hooks CONFIG] [--provider CONFIG] [--codec h264|hevc|av1|pyrowave] [--output FILE]";
    let mut synthetic = false;
    let mut hooks = None;
    let mut output = None;
    let mut provider = None;
    let mut codec = None;
    while let [flag, rest @ ..] = options {
        options = match (flag.as_str(), rest) {
            ("--synthetic", next) if !synthetic => {
                synthetic = true;
                next
            }
            ("--hooks", [path, next @ ..]) if hooks.is_none() => {
                hooks = Some(Path::new(path));
                next
            }
            ("--output", [path, next @ ..]) if output.is_none() => {
                output = Some(Path::new(path));
                next
            }
            ("--provider", [path, next @ ..]) if provider.is_none() => {
                provider = Some(Path::new(path));
                next
            }
            ("--codec", [name, next @ ..]) if codec.is_none() => {
                codec = Some(match name.as_str() {
                    "h264" => Codec::H264,
                    "hevc" => Codec::Hevc,
                    "av1" => Codec::Av1,
                    "pyrowave" => Codec::PyroWave,
                    _ => return Err(USAGE.into()),
                });
                next
            }
            _ => return Err(USAGE.into()),
        };
    }
    if synthetic && hooks.is_some() {
        return Err(USAGE.into());
    }
    if provider.is_some()
        && !cfg!(any(
            target_os = "linux",
            all(windows, target_arch = "x86_64")
        ))
    {
        return Err("--provider requires the Linux or Windows x64 signed-worker launcher".into());
    }
    if cfg!(windows) && provider.is_some() && !synthetic {
        return Err("Windows --provider diagnostics require --synthetic input".into());
    }
    if hooks.is_some() && !cfg!(target_os = "linux") {
        return Err("--hooks requires the Linux signed capture observer launcher".into());
    }
    if !synthetic
        && !cfg!(any(
            target_os = "linux",
            target_os = "macos",
            all(windows, target_arch = "x86_64")
        ))
    {
        return Err("use --synthetic when desktop capture is unavailable on this platform".into());
    }
    let logs = init_logs(database)?;
    let db = streaming_host_module_state::Database::open(database)?;
    streaming_host_module_state::apply_saved_log_level(database, &logs);
    let module = EncoderModule::open(&db)?;
    let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(64).unwrap()));
    let authority = NetworkHost::new(audit, Arc::new(StderrEmergencyLog));
    let mut registry = EncoderRegistry::default();
    #[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
    if let Some(provider) = provider {
        let _ = streaming_host_core::encoder::register_signed(
            &mut registry,
            streaming_host_module_state::PluginSettings::new(db.clone()),
            &authority,
            provider,
        );
    }
    register_builtin(&mut registry);
    let codec = codec.unwrap_or(Codec::H264);
    let result = if synthetic {
        module.check_synthetic(&registry, &authority, codec)
    } else {
        #[cfg(target_os = "linux")]
        {
            let settings = streaming_host_module_state::PluginSettings::new(db);
            let screen = streaming_host_core::capture::VirtualScreenModule::register(&settings)?;
            let result = module.check_virtual_screen(&screen, hooks, &registry, &authority, codec);
            streaming_host_module_state::interfaces::CaptureDiagnostics::stderr().flush();
            result
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            module.check_windows_desktop(&registry, &authority, codec)
        }
        #[cfg(target_os = "macos")]
        {
            use streaming_host_core::capture::{CaptureOutput, CaptureRequest, DesktopCapture};
            let output = CaptureOutput::select(None)?;
            let request = CaptureRequest::new(output, output.width & !1, output.height & !1, 60);
            module.check_macos_desktop(
                &DesktopCapture::default(),
                request,
                &registry,
                &authority,
                codec,
            )
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "macos",
            all(windows, target_arch = "x86_64")
        )))]
        unreachable!()
    };
    let _ = logs.flush();
    let result = result?;
    if let Some(path) = output {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(path)?;
        for unit in &result.units {
            file.write_all(&unit.bytes)?;
        }
        file.flush()?;
    }
    let metadata = serde_json::json!({
        "backend": result.backend,
        "captureBackend": result.capture_backend,
        "codec": result.codec,
        "width": result.width,
        "height": result.height,
        "accessUnits": result.units.iter().map(|unit| serde_json::json!({
            "bytes": unit.bytes.len(),
            "keyframe": unit.keyframe,
            "sequence": unit.sequence,
            "timestampNs": unit.timestamp_ns,
            "pyrowave": unit.pyrowave.map(|metadata| serde_json::json!({
                "criticalBytes": metadata.critical_bytes,
                "detailFecPercentage": metadata.detail_fec_percentage,
                "frameWireBudget": metadata.frame_wire_budget,
            })),
        })).collect::<Vec<_>>(),
    });
    println!("{}", serde_json::to_string_pretty(&metadata)?);
    Ok(())
}

/// The original executable remains the service entry point. A repository
/// cannot request activation, change the arguments, or redirect the launcher.
fn start_installed_bundle(config: &Path, args: &[String]) -> Result<(), Error> {
    let Some(path) = modules::installed_bundle(config)? else {
        return Ok(());
    };
    let original = std::env::current_exe()?.canonicalize()?;
    if original == path {
        return Ok(());
    }
    let mut child = std::process::Command::new(path);
    child.args(args);
    // Keep the deployment's native companions when the executable moves
    // into its package store. Respect explicitly configured libraries.
    #[cfg(target_os = "linux")]
    if std::env::var_os("STREAMING_PYROWAVE_LIBRARY").is_none_or(|value| value.is_empty()) {
        child.env(
            "STREAMING_PYROWAVE_LIBRARY",
            original
                .with_file_name("pyrowave")
                .join("libpyrowave-shared.so.1.0.0"),
        );
    }
    #[cfg(windows)]
    if std::env::var_os("STREAMING_TRUEHDR_LIBRARY").is_none() {
        child.env(
            "STREAMING_TRUEHDR_LIBRARY",
            original.with_file_name("vibeshine_truehdr.dll"),
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(child.exec().into())
    }
    #[cfg(not(unix))]
    {
        let status = child.status()?;
        std::process::exit(status.code().unwrap_or(1))
    }
}

#[cfg(moonlight_host)]
fn monitor_console(
    mut pipe: impl io::Read,
    handoff: &streaming_host_core::handoff::ConsoleHandoff,
) {
    // Fixed records, inherited anonymous pipe only. An incomplete record,
    // unexpected command or parent exit must never promote a desktop.
    let mut command = [0; 1];
    while pipe.read_exact(&mut command).is_ok() {
        match command[0] {
            b'P' if handoff.suspend() => (),
            b'D' => {
                let mut generation = [0; 32];
                if pipe.read_exact(&mut generation).is_err() || !handoff.approve(generation) {
                    break;
                }
            }
            _ => break,
        }
    }
}

fn monitor_supervisor(
    mut input: impl io::Read,
    stopping: &std::sync::atomic::AtomicBool,
    wake: &std::sync::mpsc::SyncSender<()>,
) {
    // EOF or loss of the launcher pipe requests normal shutdown. The queue
    // can already contain a restart, so never block trying to wake the owner.
    let _ = io::copy(&mut input, &mut io::sink());
    stopping.store(true, std::sync::atomic::Ordering::Release);
    let _ = wake.try_send(());
}

fn serve(
    app: &Application,
    args: &[String],
    database: &Path,
    devices: &[String],
    selected: Option<Verified>,
) -> Result<(), Error> {
    serve_with_operator(
        app,
        args,
        database,
        devices,
        |request| {
            eprintln!(
                "Moonlight pairing request {} from {}. Approve it in the web console.",
                request.ticket, request.peer
            )
        },
        |_, address| selected.map_or(Ok(()), |v| (v.ready)(address)),
        selected,
    )
}

// A desktop operator window can share the regular service's lifecycle,
// resource grants and pairing state. Only the local approval UI changes.
fn serve_with_operator(
    app: &Application,
    args: &[String],
    database: &Path,
    devices: &[String],
    notify: impl Fn(streaming_host_core::ApprovalRequest) + Send + Sync + 'static,
    ready: impl Fn(&Arc<Pairing>, SocketAddr) -> Result<(), Error>,
    verified: Option<Verified>,
) -> Result<(), Error> {
    let selected = verified.is_some();
    use std::net::Ipv4Addr;
    use std::sync::atomic::{AtomicBool, Ordering};
    #[cfg(moonlight_host)]
    use streaming_host_core::discovery::Advertisement;
    #[cfg(any(target_os = "linux", windows))]
    let (root_trust, devices) =
        streaming_host_module_state::permissions::RootTrust::parse_prefix(devices)?;
    #[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
    let (libraries, devices) = portable::parse_prefix(devices)?;
    // A signed generation must never hand control to an alternate host executable.
    let bundle = if selected {
        None
    } else {
        std::env::var_os("VIBESHINE_BUNDLE_UPDATES").map(PathBuf::from)
    };
    if let Some(config) = &bundle
        && start_installed_bundle(config, args).is_err()
    {
        let _ = streaming_host_module_state::diagnostic_logger("package-updates").log_warning(
            "Could not start the installed host bundle",
            "The pinned release failed verification or the operating system could not launch it",
            "The original built-in plugins will run instead.",
        );
    }
    // Validate the whole profile before any log or database is created.
    #[cfg(target_os = "linux")]
    let portable_store = if args.get(1).is_some_and(|flag| flag == "--portable") {
        Some(streaming_host_module_state::protected::portable_core_store(
            database
                .parent()
                .ok_or("missing portable state directory")?,
        )?)
    } else {
        None
    };
    let logs = init_logs(database)?;
    if let Err(error) = logs.start_diagnostics() {
        let _ = streaming_host_module_state::diagnostic_logger(crate::log_owner::core()).log_warning(
            "Plugin diagnostics unavailable",
            &error.message,
            "The console cannot show live plugin timings. Streaming and ordinary logs remain available.",
        );
    }
    let assets = std::env::var_os("STREAMING_WEB_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(app.web_root));
    if !selected && !assets.join("index.html").is_file() {
        return Err(
            "web assets missing; set STREAMING_WEB_DIR to the directory containing index.html"
                .into(),
        );
    }
    // Explicit arguments make older host selections reject supervised startup
    // rather than silently running an unrestricted process in a service.
    let (supervised, background, devices) = match devices {
        [flag, rest @ ..] if matches!(flag.as_str(), "--supervised" | "--discovery-only") => {
            if !cfg!(feature = "host-service") || args.get(1).is_some_and(|arg| arg == "--portable")
            {
                return Err(
                    "service supervision requires a service-enabled, installed host".into(),
                );
            }
            (true, flag == "--discovery-only", rest)
        }
        _ => (false, false, devices),
    };
    #[cfg(all(feature = "host-service", moonlight_host))]
    let (greeter, devices) = match devices {
        [flag, pin, rest @ ..] if flag == "--greeter-client" => {
            if args.get(1).is_some_and(|arg| arg == "--portable") {
                return Err("a portable host cannot serve a login screen".into());
            }
            if background || (pin != "paired" && pin.len() != 64) {
                return Err(
                    "expected paired or a greeter certificate fingerprint and a desktop session"
                        .into(),
                );
            }
            (Some(pin.as_str()), rest)
        }
        _ => (None, devices),
    };
    #[cfg(not(all(feature = "host-service", moonlight_host)))]
    let greeter: Option<&str> = None;
    #[cfg(target_os = "linux")]
    let (desktop, devices) = match devices {
        [flag, value, rest @ ..] if flag == "--desktop-source" => (Some(value), rest),
        _ => (None, devices),
    };
    #[cfg(moonlight_host)]
    let (handoff, devices) = match devices {
        [flag, rest @ ..] if flag == "--console-handoff" => {
            if !supervised || greeter.is_none() || !cfg!(any(windows, target_os = "linux")) {
                return Err("console handoff requires a supervised sign-in host".into());
            }
            #[cfg(target_os = "linux")]
            if desktop.is_some() || std::env::var_os("STREAMING_PLASMA_LOGIN").is_none() {
                return Err("console handoff requires Plasma Login".into());
            }
            (true, rest)
        }
        _ => (false, devices),
    };
    let (init_port, devices) = match devices {
        [flag, port, rest @ ..] if flag == "--init-port" => (Some(port.parse::<u16>()?), rest),
        _ => (None, devices),
    };
    // Installed Windows hosts supply a profile-derived peer list. An explicit
    // operator allowlist must remain exact even with remote settings saved.
    let (managed, devices) = match devices {
        [flag, rest @ ..] if flag == "--managed-network" && !rest.is_empty() => (true, rest),
        _ => (false, devices),
    };
    let lan = matches!(devices, [flag] if flag == "--lan");
    let mut peers = if lan {
        Vec::new()
    } else {
        devices
            .iter()
            .map(|ip| ip.parse::<IpAddr>())
            .collect::<Result<Vec<_>, _>>()?
    };
    let loopback = Ipv4Addr::LOCALHOST;
    let bind = if !lan && peers.is_empty() {
        loopback
    } else {
        Ipv4Addr::UNSPECIFIED
    };
    if peers.iter().any(IpAddr::is_ipv6) {
        return Err("serve expects IPv4 Moonlight peers".into());
    }
    peers.push(loopback.into());
    #[cfg(not(target_os = "linux"))]
    let portable_store = None;
    let protected = match portable_store {
        Some(store) => store,
        None => streaming_host_module_state::protected::core_store()?,
    };
    let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(1024).unwrap()));
    let host = NetworkHost::new(audit.clone(), Arc::new(StderrEmergencyLog));
    let pairing = Pairing::open_with_protected(database, protected.as_ref(), notify)?
        .with_steam_artwork_network(host.clone());
    #[cfg(any(target_os = "linux", windows))]
    let pairing = pairing.with_root_trust(root_trust);
    let pairing = configure_clients(pairing, &host)?;
    #[cfg(target_os = "linux")]
    let pairing = match desktop {
        Some(value) if value.starts_with("greeter:") && greeter.is_none() => {
            return Err("a display-manager source requires an enrolled greeter client".into());
        }
        Some(value) => pairing.with_desktop_source(value)?,
        None => pairing,
    };
    #[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
    let pairing = portable::attach(pairing, libraries, app.id, database);
    #[cfg(all(feature = "host-service", moonlight_host))]
    let pairing = match greeter {
        Some("paired") => pairing.for_paired_greeter(),
        Some(pin) => pairing.for_greeter(
            data_encoding::HEXLOWER
                .decode(pin.to_ascii_lowercase().as_bytes())?
                .try_into()
                .map_err(|_| "expected one SHA-256 certificate fingerprint")?,
        ),
        None => pairing,
    };
    let stopping = Arc::new(AtomicBool::new(false));
    let (restart, wait) = std::sync::mpsc::sync_channel(1);
    #[cfg(all(feature = "desktop-shell", moonlight_host))]
    let mut wait = wait;
    #[cfg(moonlight_host)]
    let handoff = handoff.then(|| {
        let stopping = stopping.clone();
        let wake = restart.clone();
        Arc::new(streaming_host_core::handoff::ConsoleHandoff::new(
            move || {
                stopping.store(true, Ordering::Release);
                let _ = wake.try_send(());
            },
        ))
    });
    #[cfg(moonlight_host)]
    let pairing = match &handoff {
        Some(h) => pairing.with_console_handoff(h.clone()),
        None => pairing,
    };
    let pairing = Arc::new(if background {
        pairing.for_discovery()
    } else {
        pairing
    });
    let mut trial = verified.is_some_and(|v| v.trial);
    if trial {
        pairing.start_trial()?;
    }
    pairing.apply_log_settings(&logs)?;
    let mut sessions = Vec::new();
    if let Some(path) = std::env::var_os("VIBESHINE_SESSION_HOOKS") {
        sessions.push(PathBuf::from(path));
    }
    if let Some(path) = std::env::var_os("STREAMING_CLIENT_PROTOCOL").filter(|p| p != "none") {
        sessions.push(PathBuf::from(path));
    }
    if let Some(path) = std::env::var_os("STREAMING_SESSION_MENU").filter(|p| p != "none") {
        sessions.push(PathBuf::from(path));
    }
    if let Some(paths) = std::env::var_os("STREAMING_CLIENT_DIALECTS") {
        sessions.extend(std::env::split_paths(&paths));
    }
    if let Some(paths) = std::env::var_os("STREAMING_CLIENT_EXTENSIONS") {
        sessions.extend(std::env::split_paths(&paths));
    }
    let capture = std::env::var_os("VIBESHINE_CAPTURE_HOOKS").map(PathBuf::from);
    let updates = streaming_host_core::PackageUpdates::new(
        &pairing,
        host.clone(),
        bundle.as_deref(),
        &sessions,
        capture.as_deref(),
    )?;
    if let Some(port) = init_port {
        pairing.initialize_port(port)?;
    }
    let provider = verified.and_then(|v| v.updates);
    let activation = Arc::new(std::sync::Mutex::new(modules::Activation::default()));
    let staged = activation.clone();
    let core_updates = streaming_host_core::CoreUpdates::new(move |action, argument| {
        let mut report = modules::run_updates(provider, action, argument)?;
        staged
            .lock()
            .map_err(|_| "activation unavailable")?
            .prepare(&mut report);
        Ok(report)
    });
    let port_logger = streaming_host_module_state::diagnostic_logger(crate::log_owner::core());
    #[cfg(moonlight_host)]
    let discovery_logger = streaming_host_module_state::diagnostic_logger("moonlight-discovery");

    #[cfg(moonlight_host)]
    if let Err(error) = ctrlc::try_set_handler({
        let stopping = stopping.clone();
        let wake = restart.clone();
        move || {
            stopping.store(true, Ordering::Release);
            let _ = wake.try_send(());
        }
    }) {
        let _ = port_logger.log_warning(
            "Could not register Moonlight shutdown handling",
            &error.to_string(),
            "The console could not install its graceful interrupt handler",
        );
    }
    if session_providers::supervised() || supervised {
        // Only the launcher's anonymous stdin pipe keeps this instance alive.
        // Losing the supervisor follows the same shutdown route as Ctrl+C.
        let stopping = stopping.clone();
        let wake = restart.clone();
        std::thread::Builder::new()
            .name("supervisor-lifetime".into())
            .spawn(move || {
                #[cfg(moonlight_host)]
                if let Some(h) = handoff {
                    monitor_console(io::stdin().lock(), &h);
                    stopping.store(true, Ordering::Release);
                    let _ = wake.try_send(());
                    return;
                }
                monitor_supervisor(io::stdin().lock(), &stopping, &wake)
            })?;
    }
    let replacing = AtomicBool::new(false);
    let mut previous_console: Option<std::sync::mpsc::SyncSender<u16>> = None;
    while !stopping.load(Ordering::Acquire) {
        let (bound, next) = std::sync::mpsc::sync_channel(1);
        let next_console = Arc::new(std::sync::Mutex::new(Some(next)));
        let preferred = pairing.configured_port()?;
        let options = pairing.network_options()?;
        let remote_requested = options.remote_streaming;
        let upnp_requested = options.upnp;
        let phone_enabled = options.phone_pairing;
        let internet_admin = options.web_ui == streaming_host_core::WebUiAccess::Internet;
        let admin_requested = options.web_ui != streaming_host_core::WebUiAccess::Local;
        let remote_admin = admin_requested
            && (lan || managed)
            && !background
            && greeter.is_none()
            && (!internet_admin || AdminService::internet_ready(&pairing, protected.clone())?);
        if internet_admin && !remote_admin && !background && greeter.is_none() {
            let _ = port_logger.log_warning("Remote Web UI unavailable",
                "Internet administration requires a managed network, verified HTTPS domain and locally enrolled passkey",
                "Use the local console to finish setup, then restart with a managed network or --lan.");
        }
        let remote = (lan || managed)
            && !background
            && greeter.is_none()
            && (remote_requested || upnp_requested);
        if !remote && (remote_requested || upnp_requested) && !background && greeter.is_none() {
            let _ = port_logger.log_warning(
                "Remote streaming unavailable",
                "Local-only startup or explicit peer list",
                "Use a managed private network or --lan to enable remote streaming.",
            );
        }
        let (moonlight, console, media) =
            select_service_ports(preferred, &port_logger, |port, streaming| {
                let http = SocketAddr::from((bind, port));
                let https = SocketAddr::from((bind, port - 5));
                let admin =
                    SocketAddr::from((if remote_admin { bind } else { loopback }, port + 1));
                let mut grants = PluginNetworkGrants::default();
                for addr in [http, https] {
                    grants.allow_tcp_listen(addr, peers.iter().copied());
                    if remote {
                        grants.allow_remote_streaming(addr);
                    } else if lan {
                        grants.allow_tcp_lan(addr, streaming_host_core::lan_netmask, None);
                    }
                }
                grants.allow_tcp_listen(admin, [loopback.into()]);
                if remote_admin {
                    if internet_admin {
                        grants.allow_remote_management(admin);
                    } else {
                        grants.allow_tcp_lan(
                            admin,
                            streaming_host_core::lan_netmask,
                            managed.then_some(peers.as_slice()),
                        );
                    }
                }
                let phone = port
                    .checked_add(2)
                    .filter(|_| phone_enabled)
                    .filter(|_| {
                        lan || peers
                            .iter()
                            .any(|ip| matches!(ip, IpAddr::V4(v4) if v4.is_private()))
                    })
                    .map(|p| SocketAddr::from((bind, p)));
                if let Some(addr) = phone {
                    grants.allow_tcp_lan(
                        addr,
                        streaming_host_core::lan_netmask,
                        (!lan).then_some(peers.as_slice()),
                    );
                }
                let rtsp = (cfg!(moonlight_host) && streaming && !background)
                    .then(|| SocketAddr::from((bind, port + 21)));
                #[cfg(moonlight_host)]
                let extra = rtsp
                    .filter(|_| pairing.has_parallel_target())
                    .and_then(|addr| {
                        addr.port()
                            .checked_add(100)
                            .map(|n| SocketAddr::from((bind, n)))
                    });
                #[cfg(moonlight_host)]
                for addr in rtsp.into_iter().chain(extra) {
                    grants.allow_rtsp(addr, peers.iter().copied());
                    if remote {
                        grants.allow_remote_streaming(addr);
                    } else if lan {
                        grants.allow_rtsp_lan(addr, streaming_host_core::lan_netmask);
                    }
                }
                let network = host.plugin_network(crate::log_owner::core(), grants);
                let mut moonlight =
                    PairingService::bind(pairing.clone(), host.clone(), &network, http, https)?;
                if background {
                    // The unattended listener has neither a management console
                    // nor an application/RTSP endpoint in Session 0.
                    return Ok(((moonlight, None, false), None));
                }
                #[cfg(moonlight_host)]
                if greeter.is_some() {
                    // Keep the greeter independent of management, phone pairing,
                    // library synchronization and secondary streaming targets.
                    let rtsp = rtsp.ok_or("a sign-in display requires streaming ports")?;
                    moonlight.enable_desktop_streaming(&network, rtsp)?;
                    return Ok(((moonlight, None, true), None));
                }
                let mut console = AdminService::start_managed(
                    pairing.clone(),
                    protected.clone(),
                    &network,
                    admin,
                    &assets,
                    preferred,
                    AdminRuntime {
                        web_ui_access: remote_admin.then_some(options.web_ui),
                        moonlight_http_port: Some(moonlight.http_addr().port()),
                        audit: Some(audit.clone()),
                        updates: Some(updates.clone()),
                        core_updates: Some(core_updates.clone()),
                        restart: Some(restart.clone()),
                        next_console: Some(next_console.clone()),
                        logs: Some(logs.clone()),
                    },
                )?;
                if let Some(addr) = phone
                    && let Err(error) = console.start_phone_pairing(&mut moonlight, &network, addr)
                {
                    if streaming && is_port_conflict(&error) {
                        return Ok(((moonlight, Some(console), false), Some(error)));
                    }
                    let _ = port_logger.log_warning(
                        "Phone approval unavailable",
                        &error.to_string(),
                        "Enter the PIN in the local web console to pair.",
                    );
                }
                #[cfg(moonlight_host)]
                let (moonlight, stream_error) = {
                    let mut service = moonlight;
                    let error = rtsp
                        .and_then(|rtsp| service.enable_desktop_streaming(&network, rtsp).err());
                    if error.is_none() && streaming && pairing.has_parallel_target() {
                        let result = extra
                            .ok_or_else(|| Error::from("Parallel media port out of range"))
                            .and_then(|addr| service.enable_parallel_streaming(&network, addr));
                        if let Err(cause) = result {
                            let _ = port_logger.log_warning(
                                "Parallel stream unavailable",
                                &cause.to_string(),
                                "Console playback remains available without a parallel target",
                            );
                        }
                    }
                    (service, error)
                };
                #[cfg(not(moonlight_host))]
                let stream_error = None;
                let media = cfg!(moonlight_host) && streaming && stream_error.is_none();
                Ok(((moonlight, Some(console), media), stream_error))
            })?;
        if trial && !background && cfg!(moonlight_host) && !media {
            return Err("candidate could not start streaming listeners".into());
        }
        let moonlight = moonlight.start()?;
        ready(&pairing, moonlight.http_addr())?;
        if trial {
            pairing.confirm_trial();
            trial = false;
        }
        if let Some(admin) = &console
            && let Some(previous) = previous_console.replace(bound)
        {
            let _ = previous.try_send(admin.local_addr().port());
        }
        let actual = moonlight.http_addr().port();
        if actual != preferred {
            let _ = port_logger.info(format!("Selected Moonlight base port {actual} instead of {preferred}. Connect using host:{actual}."));
        }
        let _mappings = if remote && upnp_requested && media {
            let forward_admin =
                remote_admin && options.web_ui == streaming_host_core::WebUiAccess::Internet;
            console.as_ref().and_then(|admin| {
                upnp::Mappings::start(
                    actual,
                    forward_admin,
                    port_logger.clone(),
                    admin.mapping_policy(),
                )
            })
        } else {
            None
        };
        #[cfg(moonlight_host)]
        let (mut discovery, mut discovery_failed): (Option<Advertisement>, _) = (None, false);
        if let Some(console) = &console {
            eprint!("Web console https://{}/  |  ", console.local_addr());
        }
        eprintln!(
            "Moonlight HTTP {} and HTTPS {}",
            moonlight.http_addr(),
            moonlight.https_addr(),
        );
        let mut maintain = || {
            #[cfg(moonlight_host)]
            if !bind.is_loopback() {
                let port = moonlight.http_addr().port();
                let result = match &mut discovery {
                    Some(advertisement) => advertisement.refresh(&pairing, port),
                    None => Advertisement::start(&pairing, port).map(|value| {
                        discovery = Some(value);
                    }),
                };
                if let Err(error) = &result
                    && !discovery_failed
                {
                    let _ = discovery_logger.log_warning(
                        "Moonlight LAN discovery did not complete",
                        &error.to_string(),
                        "Clients can still add the host by address and HTTP port",
                    );
                }
                discovery_failed = result.is_err();
            }
            if let Some(console) = &console {
                updates.tick();
                core_updates.tick();
                if let Err(error) = console.sync_game_libraries() {
                    eprintln!("Could not read game integration settings: {error}");
                }
            }
        };
        maintain();
        let managed_console = console.is_some();
        let activate = || {
            if stopping.load(Ordering::Acquire) || !managed_console {
                return false;
            }
            let policy = verified.and_then(|v| v.restart);
            let Ok(mut pending) = activation.try_lock() else {
                return false;
            };
            let native = pending.restart;
            let retire = updates.activate(|packages| {
                core_updates.activate(
                    &pairing,
                    |report| policy.is_some_and(|ask| native || packages || ask(report)),
                    || pending.publish(),
                )
            });
            if retire {
                replacing.store(true, Ordering::Release);
                stopping.store(true, Ordering::Release);
            }
            retire
        };
        #[cfg(all(feature = "desktop-shell", moonlight_host))]
        if let Some(console) = &console {
            let desktop = desktop::Host {
                app,
                console: console.local_addr(),
                pairing: &pairing,
                updates: &core_updates,
                stopping: &stopping,
                supervised: supervised || session_providers::supervised(),
            };
            if desktop.run(&mut wait, &mut maintain, &activate) {
                continue;
            }
        }
        let mut tick = std::time::Instant::now();
        while !stopping.load(Ordering::Acquire) {
            match wait.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(()) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if activate() {
                        break;
                    }
                    if tick.elapsed() >= std::time::Duration::from_secs(60) {
                        maintain();
                        tick = std::time::Instant::now();
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    let _ = logs.flush();
    if replacing.load(Ordering::Acquire) {
        return Err(IdleRestart.into());
    }
    Ok(())
}

mod upnp;

fn is_port_conflict(error: &Error) -> bool {
    let io = match error.downcast_ref::<NetworkError>() {
        Some(NetworkError::Io { source, .. }) => Some(source),
        _ => error.downcast_ref::<io::Error>(),
    };
    io.is_some_and(|error| {
        error.kind() == io::ErrorKind::AddrInUse
        // Winsock reports an exclusive bind or reserved range as WSAEACCES.
        || (cfg!(windows) && error.raw_os_error() == Some(10013))
    })
}

fn network_audit_id(error: &Error) -> Option<u64> {
    match error.downcast_ref::<NetworkError>()? {
        NetworkError::Denied { audit_id, .. } | NetworkError::Io { audit_id, .. } => {
            Some(*audit_id)
        }
    }
}

fn streaming_warning(error: &Error, exhausted: bool) -> Warning {
    let reason = match error.downcast_ref::<NetworkError>() {
        Some(NetworkError::Denied { reason, .. }) => {
            streaming_host_core::network_denial_message(reason)
        }
        Some(NetworkError::Io { source, .. }) => {
            format!("RTSP listener bind failed ({})", source.kind())
        }
        None => error.to_string(),
    };
    let reason = if exhausted {
        format!("No complete port group was available. Last streaming error: {reason}")
    } else {
        reason
    };
    let mut warning = Warning::new(
        "Could not enable Virtual Screen streaming",
        &reason,
        "Pairing and management remain available",
    )
    .for_operation("moonlight.streaming.start", FailureAction::Degrade);
    warning.audit_id = network_audit_id(error);
    warning
}

fn select_service_ports<T>(
    preferred: u16,
    logger: &Logger,
    mut bind: impl FnMut(u16, bool) -> Result<(T, Option<Error>), Error>,
) -> Result<T, Error> {
    const PAIRING_MAX: u16 = u16::MAX - 1;
    let maximum = if cfg!(moonlight_host) {
        u16::MAX - 21
    } else {
        PAIRING_MAX
    };
    let mut fallback = None;
    let result = select_port(preferred, maximum, logger, |port| {
        let (services, stream_error) = bind(port, true)?;
        if let Some(error) = stream_error {
            if is_port_conflict(&error) {
                fallback = Some(streaming_warning(&error, true));
                return Err(error);
            }
            let _ = logger.record_warning(streaming_warning(&error, false));
        }
        Ok(services)
    });
    if let Err(error) = &result
        && is_port_conflict(error)
        && let Some(warning) = fallback
    {
        // The OS owns the bind claims. Reacquire independent pairing and
        // management listeners without asking for the unavailable media ports.
        let services = select_port(preferred, PAIRING_MAX, logger, |port| {
            bind(port, false).map(|(services, _)| services)
        })?;
        let _ = logger.record_warning(warning);
        return Ok(services);
    }
    result
}

fn select_port<T>(
    preferred: u16,
    maximum: u16,
    logger: &Logger,
    mut bind: impl FnMut(u16) -> Result<T, Error>,
) -> Result<T, Error> {
    let first = preferred.min(maximum);
    // Try disjoint groups first. Adjacent candidates often share the
    // occupied UDP triplet or fall inside one Windows reserved range.
    let mut candidates = std::iter::once(first)
        .chain(
            (1..=8)
                .flat_map(|step| {
                    [
                        first.checked_add(step * 1000),
                        first.checked_sub(step * 1000),
                    ]
                })
                .flatten()
                .filter(|port| (1029..=maximum).contains(port)),
        )
        .chain((first + 1..=maximum).take(31))
        .chain((1029..first).rev())
        .take(32)
        .peekable();
    while let Some(port) = candidates.next() {
        match bind(port) {
            Ok(value) => return Ok(value),
            Err(error) if is_port_conflict(&error) && candidates.peek().is_some() => {
                let mut warning = Warning::new(
                    "Could not claim the Moonlight port group",
                    &format!("A socket for base port {port} is already in use"),
                    "The host tries another port group before advertising",
                );
                warning.audit_id = network_audit_id(&error);
                let _ = logger.record_warning(warning);
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("the configured base port always yields a candidate")
}

#[cfg(test)]
mod tests {
    use super::*;
    use streaming_host_sdk::{logging::Diagnostic, network::Purpose};

    #[cfg(any(
        all(windows, target_arch = "x86_64", feature = "multiuser"),
        all(
            target_os = "linux",
            not(any(feature = "bundled", feature = "desktop-text"))
        )
    ))]
    pub(super) mod storage {
        use std::{collections::BTreeMap, sync::Mutex};
        use streaming_host_sdk::state::{ProtectedStateStore, StateError, StateResult};
        #[derive(Default)]
        pub(crate) struct Memory(Mutex<BTreeMap<String, Vec<u8>>>);
        impl ProtectedStateStore for Memory {
            fn get_secret(&self, key: &str) -> StateResult<Option<Vec<u8>>> {
                Ok(self.0.lock().unwrap().get(key).cloned())
            }
            fn compare_exchange_secret(
                &self,
                key: &str,
                expected: Option<&[u8]>,
                value: Option<&[u8]>,
            ) -> StateResult<()> {
                let mut data = self.0.lock().unwrap();
                if data.get(key).map(Vec::as_slice) != expected {
                    return Err(StateError::Conflict);
                }
                if let Some(value) = value {
                    data.insert(key.into(), value.to_vec());
                } else {
                    data.remove(key);
                }
                Ok(())
            }
        }
    }

    /// Exercise the distribution's real environment selection and HTTP
    /// listener. Only protected storage is replaced, for a disposable identity.
    #[cfg(all(
        target_os = "linux",
        not(any(feature = "bundled", feature = "desktop-text"))
    ))]
    #[test]
    #[ignore = "run by scripts/check_client_sdk.py with two independently signed graphs"]
    fn configured_client_discovery() -> Result<(), Error> {
        use std::{
            io::{Read, Write},
            net::{Ipv4Addr, TcpStream},
        };
        let database = PathBuf::from(std::env::var_os("VIBESHINE_TEST_DATABASE").unwrap());
        let pairing = Pairing::open_with_protected(&database, &storage::Memory::default(), |_| {})?;
        let host = NetworkHost::new(
            Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(32).unwrap())),
            Arc::new(StderrEmergencyLog),
        );
        let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let mut grants = PluginNetworkGrants::default();
        grants.allow_tcp_listen(bind, [Ipv4Addr::LOCALHOST.into()]);
        let network = host.plugin_network(crate::log_owner::core(), grants);
        let pairing = Arc::new(configure_clients(pairing, &host)?);
        let server = PairingService::bind(pairing, host, &network, bind, bind)?;
        let mut stream = TcpStream::connect(server.http_addr())?;
        let path = std::env::var("VIBESHINE_TEST_DISCOVERY")?;
        write!(
            &mut stream,
            "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"
        )?;
        server.serve_http()?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply)?;
        assert!(reply.starts_with("HTTP/1.1 200"));
        println!("{}", reply.split_once("\r\n\r\n").unwrap().1);
        Ok(())
    }

    #[test]
    fn losing_one_launcher_pipe_only_stops_its_own_host() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        use std::time::Duration;
        let spawn = |pending_restart: bool| {
            let (reader, writer) = io::pipe().unwrap();
            let (wake, wait) = mpsc::sync_channel(1);
            if pending_restart {
                wake.try_send(()).unwrap();
            }
            let stopping = Arc::new(AtomicBool::new(false));
            let seen = stopping.clone();
            let thread = std::thread::spawn(move || monitor_supervisor(reader, &seen, &wake));
            (writer, stopping, wait, thread)
        };
        let (a, first, one, t1) = spawn(false);
        let (b, second, two, t2) = spawn(true);
        drop(a);
        one.recv_timeout(Duration::from_secs(2)).unwrap();
        t1.join().unwrap();
        assert!(first.load(Ordering::Acquire));
        assert!(!second.load(Ordering::Acquire));
        drop(b);
        t2.join().unwrap();
        assert!(second.load(Ordering::Acquire));
        assert_eq!(two.try_iter().count(), 1);
    }

    #[test]
    fn desktop_grants_require_an_explicit_choice_for_replacements() {
        use std::ffi::OsStr;
        let default = desktop_grants(None, true).unwrap();
        assert_eq!(
            default.len(),
            usize::from(cfg!(all(feature = "bundled", feature = "desktop-text")))
        );
        assert!(desktop_grants(None, false).unwrap().is_empty());
        assert!(
            desktop_grants(Some(OsStr::new("[]")), true)
                .unwrap()
                .is_empty()
        );
        let selection = OsStr::new(
            r#"[{"owner":"example.a","operations":["read"]},{"owner":"example.b","operations":["write"]}]"#,
        );
        let explicit = desktop_grants(Some(selection), true).unwrap();
        assert_eq!(explicit.len(), 2);
        assert_eq!(explicit[0].operations, ["read"]);
        assert_eq!(explicit[1].operations, ["write"]);
        assert!(
            desktop_grants(
                Some(OsStr::new(r#"[{"owner":"a","permissions":["write"]}]"#)),
                true
            )
            .is_err()
        );
    }

    #[test]
    fn conflict_moves_entire_group_past_reserved_range() {
        let logger = Logger::new(|_| Ok(()));
        for preferred in [1029u16, 47989, 65514] {
            let selected = select_service_ports(preferred, &logger, |port, _| {
                if port.abs_diff(preferred) < 100 {
                    Err(io::Error::from(io::ErrorKind::AddrInUse).into())
                } else {
                    Ok((port, None))
                }
            })
            .unwrap();
            assert!(selected.abs_diff(preferred) >= 1000);
            assert!((1029..=65514).contains(&selected));
        }
    }

    #[test]
    fn exhausted_streaming_ports_keep_pairing_and_console() {
        let (warnings, received) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            if let Diagnostic::Warning(warning) = event {
                warnings.send(warning.clone()).unwrap();
            }
            Ok(())
        });
        let preferred = 47989;
        let mut attempts = 0;
        let service = select_service_ports(preferred, &logger, |port, streaming| {
            if !streaming {
                return Ok((port, None));
            }
            attempts += 1;
            let error = NetworkError::Io {
                source: io::ErrorKind::AddrInUse.into(),
                audit_id: attempts,
            };
            Ok((port, Some(error.into())))
        })
        .unwrap();
        assert_eq!(attempts, 32);
        assert_eq!(service, preferred);
        let warning = received.try_iter().last().unwrap();
        assert_eq!(warning.action, FailureAction::Degrade);
        assert_eq!(warning.audit_id, Some(attempts));
        assert_eq!(warning.outcome, "Pairing and management remain available");
    }

    #[test]
    fn streaming_fallback_warning_matches_the_governed_bind_audit() {
        let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(8).unwrap()));
        let host = NetworkHost::new(audit.clone(), Arc::new(StderrEmergencyLog));
        let network = host.plugin_network("fixture", PluginNetworkGrants::default());
        let (warnings, received) = std::sync::mpsc::channel();
        let logger = Logger::new(move |event| {
            warnings.send(event.clone()).unwrap();
            Err(io::ErrorKind::BrokenPipe.into())
        });
        let service = select_service_ports(47989, &logger, |port, streaming| {
            assert!(streaming);
            let error = network
                .serve_governed_rtsp(
                    ([127, 0, 0, 1], port).into(),
                    &Purpose::new("Streaming startup fixture").unwrap(),
                )
                .err()
                .expect("RTSP bind has no grant");
            Ok((port, Some(error.into())))
        })
        .unwrap();
        assert_eq!(service, 47989);
        let warning = received.try_recv().unwrap();
        assert_eq!(warning.action, FailureAction::Degrade);
        let events = audit.snapshot().unwrap();
        assert!(events.iter().any(|event| {
            warning.audit_id == Some(event.id.get())
                && event.condition.reason.as_str() == "AUTHORIZATION_DENIED"
        }));
    }
}
