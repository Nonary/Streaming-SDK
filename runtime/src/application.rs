//! Process identity and blocking client API. The native transport and SDL
//! callback registry are process-wide. Each process owns one client.
use crate::{FixtureOptions, Stream, control, session, video};
use std::{
    path::Path,
    process::ExitCode,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

#[cfg(sdl_controllers)]
pub use crate::input::haptics::HapticsOutput;
pub use crate::{desktop::Intent as DesktopOptions, input::ControllerOptions};
pub use control::{Activity, App, Result, Server, SessionAction};
pub use stream_compat::controller::HapticsPcm;
pub use video::{DecoderPolicy, Mode, Presentation, Ullm, WindowMode};

/// Application identity. Builders borrow the caller's strings until setup
/// succeeds. The registered client then owns the complete identity.
#[derive(Clone, Copy)]
pub struct Application<S = &'static str> {
    pub(crate) version: S,
    pub(crate) name: S,
    pub(crate) id: S,
    pub(crate) usbip_env: Option<S>,
    pub(crate) haptics_probe_env: Option<S>,
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) launcher: Option<S>,
}

impl<S> Application<S> {
    fn map<'a, T>(&'a self, mut field: impl FnMut(&'a S) -> T) -> Application<T> {
        Application {
            version: field(&self.version),
            name: field(&self.name),
            id: field(&self.id),
            usbip_env: self.usbip_env.as_ref().map(&mut field),
            haptics_probe_env: self.haptics_probe_env.as_ref().map(&mut field),
            launcher: self.launcher.as_ref().map(field),
        }
    }
}

pub use streaming_plugins::{Manager as PluginManager, Paths as ApplicationPaths};

static APP: OnceLock<(Application<String>, PluginManager)> = OnceLock::new();

fn registered() -> &'static (Application<String>, PluginManager) {
    #[cfg(test)]
    if APP.get().is_none() {
        static TEST: std::sync::LazyLock<(Application<String>, PluginManager)> =
            std::sync::LazyLock::new(|| {
                let app = Application::new("Test client", "tsuki");
                (
                    app.map(|s| String::from(*s)),
                    app.plugin_manager(ApplicationPaths::default()).unwrap(),
                )
            });
        return &TEST;
    }
    APP.get().expect("initialize the streaming client first")
}

pub(crate) fn application() -> Application {
    registered().0.map(String::as_str)
}

pub(crate) fn paths() -> &'static ApplicationPaths {
    registered().1.paths()
}

pub(crate) fn manager() -> &'static PluginManager {
    &registered().1
}

impl<'a> Application<&'a str> {
    /// Use a stable, private directory name for pairing and plugin storage.
    pub const fn new(name: &'a str, id: &'a str) -> Self {
        Self {
            name,
            id,
            version: crate::RUNTIME_VERSION,
            launcher: None,
            usbip_env: None,
            haptics_probe_env: None,
        }
    }

    /// Version checked against plugin client requirements. Built-in provider
    /// versions track the SDK runtime that implements them.
    pub const fn version(mut self, version: &'a str) -> Self {
        self.version = version;
        self
    }

    /// Optional Windows GUI for interactive pairing and start commands,
    /// relative to the executable. Never looked up on PATH.
    pub const fn windows_launcher(mut self, relative: &'a str) -> Self {
        self.launcher = Some(relative);
        self
    }

    /// Allow a local user to select one USB/IP export for a paired GameStream
    /// endpoint. Set the named variable to `IPv4:port,local_port,bus_id,vid:pid`
    /// with four hexadecimal digits per ID. The first port is the GameStream
    /// HTTP port. The exporter must already be running on IPv4 loopback.
    /// Unset by default. No forwarding starts before a matching live session.
    pub const fn usbip_from_env(mut self, name: &'a str) -> Self {
        self.usbip_env = Some(name);
        self
    }

    /// Enable a local, hardware-free waveform diagnostic when the named
    /// variable equals 1. Uses a synthetic controller and prints counts only.
    /// A stream's explicit haptics output always takes precedence.
    pub const fn haptics_probe_from_env(mut self, name: &'a str) -> Self {
        self.haptics_probe_env = Some(name);
        self
    }

    fn validate(self) -> Result<()> {
        semver::Version::parse(self.version)?;
        if self.name.is_empty()
            || self.name.chars().any(char::is_control)
            || !streaming_plugins::storage::valid_id(self.id)
        {
            return Err("invalid application name or storage ID".into());
        }
        if self
            .usbip_env
            .is_some_and(|key| key.is_empty() || key.contains(['=', '\0']))
        {
            return Err("invalid USB/IP environment variable name".into());
        }
        if self
            .haptics_probe_env
            .is_some_and(|key| key.is_empty() || key.contains(['=', '\0']))
        {
            return Err("invalid haptics probe environment variable name".into());
        }
        if let Some(path) = self.launcher
            && (path.is_empty()
                || Path::new(path)
                    .components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_))))
        {
            return Err("launcher must be relative to the executable".into());
        }
        Ok(())
    }

    fn plugin_manager(self, paths: ApplicationPaths) -> Result<PluginManager> {
        self.validate()?;
        Ok(PluginManager::new(self.id, self.version, paths)?
            .with_bundled_providers_only(crate::plugins::authority::isolated())
            .with_builtins(crate::plugins::compiled()))
    }

    /// Call once on the main thread. Use Client::worker before starting
    /// an application's own UI if audio playback is enabled.
    pub fn initialize(self) -> Result<Client> {
        self.initialize_with_paths(ApplicationPaths::default())
    }

    /// Initialize once on the main thread, using app-provided directories.
    ///
    /// ```no_run
    /// use streaming_client::{Application, ApplicationPaths, Client, Result};
    /// use std::path::PathBuf;
    /// fn start(data: PathBuf, plugins: PathBuf) -> Result<Client> {
    ///     Application::new("Viewer", "org.example.viewer").initialize_with_paths(ApplicationPaths {
    ///         private_data: Some(data),
    ///         bundled_plugins: Some(plugins),
    ///     })
    /// }
    /// ```
    pub fn initialize_with_paths(self, paths: ApplicationPaths) -> Result<Client> {
        self.initialize_with_plugins(paths, |_| Ok(()))
    }

    /// Register application-owned providers before starting the player. A
    /// failed registration leaves this process available for another attempt.
    /// Repeat the same setup in any separate worker or launcher process.
    /// Player callbacks receive ordinary device requests. Use the standalone
    /// manager's `open_for` for an application-owned per-stream pointer.
    pub fn initialize_with_plugins(
        self,
        paths: ApplicationPaths,
        configure: impl FnOnce(&mut PluginManager) -> Result<()>,
    ) -> Result<Client> {
        if APP.get().is_some() {
            return Err("a streaming client already owns this process".into());
        }
        let mut plugins = self.plugin_manager(paths)?;
        configure(&mut plugins)?;
        if crate::plugins::authority::isolated() && !streaming_input::policy::prepare_bundled() {
            return Err("native input policy is already active".into());
        }
        // Publish only after validation and registration. A failed attempt
        // or a caller losing the race leaves no strings in process storage.
        APP.set((self.map(|s| String::from(*s)), plugins))
            .map_err(|_| "a streaming client already owns this process")?;
        #[cfg(target_os = "android")]
        #[allow(unsafe_code)]
        // SAFETY: registration succeeded exactly once on the application main
        // thread, before SDK calls into SDL. Native Android entry points may
        // bypass SDL_main. SDLActivity can already have marked it ready.
        unsafe {
            sdl3::sys::main::SDL_SetMainReady();
        }
        Ok(Client(std::marker::PhantomData))
    }

    /// A ready-made backend including the command line and worker entry points.
    pub fn main(self) -> ExitCode {
        match self.initialize() {
            Ok(client) => client.main(),
            Err(e) => {
                eprintln!("{}: {e}", self.name);
                ExitCode::FAILURE
            }
        }
    }
}

/// An embedding application's handle. Keep all calls on the main thread.
pub struct Client(std::marker::PhantomData<std::rc::Rc<()>>);

/// A signed `controller/face-map/1` package for one stream on a supported platform.
///
/// ```
/// use streaming_client::{SignedFaceMap, Stream};
/// let request = Stream {
///     face_map: Some(SignedFaceMap {
///         directory: "plugins/swap".into(),
///         publisher_key: "trusted/publisher.pem".into(),
///     }),
///     ..Stream::default()
/// };
/// ```
pub use streaming_plugins::SignedFaceMap;

impl Client {
    /// The same plugin manager used by playback and the backend CLI.
    pub fn plugins(&self) -> &'static PluginManager {
        manager()
    }

    /// Dispatch the complete backend CLI, including its private worker commands.
    pub fn main(self) -> ExitCode {
        crate::backend_main()
    }

    /// Desktop playback launches its own executable for isolated audio output.
    /// Android audio uses an in-process worker and needs no CLI dispatch.
    /// If Some, exit with the returned status instead of opening a second UI.
    pub fn worker(&mut self) -> Option<ExitCode> {
        match std::env::args_os().nth(1)?.to_str()? {
            #[cfg(target_os = "linux")]
            "--native-filter-worker" => Some(crate::backend_main()),
            "--local-audio-worker" | "--audio-worker" => Some(crate::backend_main()),
            _ => None,
        }
    }

    /// Install a process-wide Ctrl+C handler for a command-line application.
    /// Call once, then pass the returned flag to playback. Applications that
    /// handle cancellation themselves should supply their own flag instead.
    pub fn interrupt_flag(&self) -> Result<Arc<AtomicBool>> {
        crate::interrupt()
    }

    /// Read an unverified GameStream advertisement. This never approves a host identity.
    pub fn probe(&self, address: &str) -> Result<Server> {
        control::Endpoint::parse(address)?.probe()
    }

    /// Pair a GameStream host with an independently checked ID and fingerprint.
    /// Show the temporary PIN in your UI when called, then clear it when this
    /// method returns. The callback runs synchronously and must return promptly.
    pub fn pair(
        &mut self,
        address: &str,
        host_id: &str,
        fingerprint: &str,
        show_pin: impl Fn(&str),
    ) -> Result<()> {
        control::pair_with_prompt(
            control::Endpoint::parse(address)?,
            host_id,
            fingerprint,
            Some(&show_pin),
        )
    }

    /// Reopen the pinned GameStream host and fetch its authenticated library.
    pub fn library(&mut self, address: &str) -> Result<(Server, Vec<App>)> {
        control::Paired::open(control::Endpoint::parse(address)?)?.library(true)
    }

    /// Decode and present a local length-prefixed H.264 clip using installed
    /// providers. This uses the same output pipeline as a live session.
    pub fn play_fixture(&mut self, path: &Path, mode: Mode, stop: &Arc<AtomicBool>) -> Result<()> {
        self.play_fixture_with_options(
            path,
            FixtureOptions {
                mode: Some(mode),
                ..Default::default()
            },
            stop,
        )
    }

    /// Play a length-prefixed clip with the same decoder policy and plugin
    /// validation as the SDK’s `video-fixture` command.
    pub fn play_fixture_with_options(
        &mut self,
        path: &Path,
        options: FixtureOptions,
        stop: &Arc<AtomicBool>,
    ) -> Result<()> {
        let _scope = crate::plugins::authority::playback(false, options.managed_plugins)?;
        options.play(path, stop, None)
    }

    /// Run one session, including provider selection and normal host checks.
    /// Set stop from another thread to disconnect locally without quitting the app.
    pub fn stream(
        &mut self,
        address: &str,
        app: &str,
        request: Stream,
        stop: &Arc<AtomicBool>,
    ) -> Result<()> {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let _scope = crate::plugins::authority::playback(true, request.managed_plugins)?;
        session::stream(address, app, stop, request.into_options()?)
    }
}

#[test]
fn application_paths_stay_inside_their_root() {
    for bad in ["", ".", "..", "/test", "a/b", "a\\b", "x:", "x."] {
        assert!(Application::new("test", bad).validate().is_err());
    }
    let app = Application::new("Example", "org.example.client");
    assert!(app.windows_launcher("UI/App.exe").validate().is_ok());
    assert!(app.windows_launcher("../App.exe").validate().is_err());
    assert!(
        Mode {
            width: u32::MAX,
            height: 10,
            fps: 0
        }
        .validate()
        .is_err()
    );
}

#[test]
fn usbip_requires_a_valid_opt_in() {
    let app = Application::new("Example", "org.example.client");
    assert!(app.usbip_env.is_none());
    assert!(
        app.usbip_from_env("EXAMPLE_USBIP_DEVICE")
            .validate()
            .is_ok()
    );
    for key in ["", "FOO=1", "FOO\0"] {
        assert!(app.usbip_from_env(key).validate().is_err());
    }
}

#[test]
fn haptics_probe_requires_a_valid_opt_in() {
    let app = Application::new("Example", "org.example.client");
    assert!(app.haptics_probe_env.is_none());
    assert!(
        app.haptics_probe_from_env("EXAMPLE_HAPTICS")
            .validate()
            .is_ok()
    );
    for key in ["", "FOO=1", "FOO\0"] {
        assert!(app.haptics_probe_from_env(key).validate().is_err());
    }
}
