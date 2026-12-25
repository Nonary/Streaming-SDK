//! Process identity and blocking client API. The native transport and SDL
//! callback registry are process-wide. Each process owns one client.
use crate::{FixtureOptions, Stream, control, session, video};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

pub use crate::{desktop::Intent as DesktopOptions, input::ControllerOptions};
pub use control::{Activity, App, Result, Server, SessionAction};
pub use video::{DecoderPolicy, Mode, Presentation, Ullm, WindowMode};

#[derive(Clone, Copy)]
pub struct Application {
    pub(crate) version: &'static str,
    pub(crate) name: &'static str,
    pub(crate) id: &'static str,
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) launcher: Option<&'static str>,
}

/// Optional, application-supplied directories for an embedded client.
///
/// Pass existing absolute directories owned by the application or system.
/// Each omitted path keeps its platform default. No environment changes are
/// needed. The application must supply the same paths to any worker process.
#[derive(Clone, Debug, Default)]
pub struct ApplicationPaths {
    /// Private base for pairing and managed settings. The SDK creates a
    /// private subdirectory named after the application ID. This takes
    /// precedence over desktop profile paths and the portable marker.
    pub private_data: Option<PathBuf>,
    /// Trusted package directory containing the bindings and their libraries,
    /// equivalent to the desktop package's `core-plugins` directory. Native
    /// code runs with your app's privileges. Never use downloaded user data.
    pub bundled_plugins: Option<PathBuf>,
}

static APP: OnceLock<(Application, ApplicationPaths)> = OnceLock::new();

fn registered() -> &'static (Application, ApplicationPaths) {
    // Internal unit tests exercise individual components without an executable.
    #[cfg(test)]
    if APP.get().is_none() {
        static TEST: std::sync::LazyLock<(Application, ApplicationPaths)> =
            std::sync::LazyLock::new(|| {
                (
                    Application::new("Test client", "moonlight-7"),
                    ApplicationPaths::default(),
                )
            });
        return &TEST;
    }
    APP.get().expect("initialize the streaming client first")
}

pub(crate) fn application() -> Application {
    registered().0
}

pub(crate) fn paths() -> &'static ApplicationPaths {
    &registered().1
}

impl Application {
    /// Use a stable, private directory name for pairing and plugin storage.
    pub const fn new(name: &'static str, id: &'static str) -> Self {
        Self {
            name,
            id,
            version: crate::RUNTIME_VERSION,
            launcher: None,
        }
    }

    /// Version checked against plugin client requirements. Built-in provider
    /// versions track the SDK runtime that implements them.
    pub const fn version(mut self, version: &'static str) -> Self {
        self.version = version;
        self
    }

    /// Optional Windows GUI for interactive pairing and start commands,
    /// relative to the executable. Never looked up on PATH.
    pub const fn windows_launcher(mut self, relative: &'static str) -> Self {
        self.launcher = Some(relative);
        self
    }

    fn validate(self) -> Result<()> {
        semver::Version::parse(self.version)?;
        if self.name.is_empty()
            || self.name.chars().any(char::is_control)
            || self.id.len() > 64
            || !self.id.starts_with(|c: char| c.is_ascii_alphanumeric())
            || self.id.ends_with('.')
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err("invalid application name or storage ID".into());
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
    pub fn initialize_with_paths(self, mut paths: ApplicationPaths) -> Result<Client> {
        self.validate()?;
        crate::storage::prepare_paths(&mut paths, self.id)?;
        APP.set((self, paths))
            .map_err(|_| "a streaming client already owns this process")?;
        #[cfg(target_os = "android")]
        #[allow(unsafe_code)]
        // SAFETY: registration succeeded exactly once on the application main
        // thread, before SDK calls into SDL. Native Android entry points may
        // bypass SDL_main. SDLActivity can already have marked it ready.
        unsafe {
            sdl2::sys::SDL_SetMainReady();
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
pub struct SignedFaceMap {
    /// Directory containing module.m7 and module.sig.
    pub directory: PathBuf,
    /// Independently trusted Ed25519 publisher public key in PEM format.
    pub publisher_key: PathBuf,
}

impl Client {
    /// Dispatch the complete backend CLI, including its private worker commands.
    pub fn main(self) -> ExitCode {
        crate::backend_main()
    }

    /// Desktop playback launches its own executable for isolated audio output.
    /// Android audio uses an in-process worker and needs no CLI dispatch.
    /// If Some, exit with the returned status instead of opening a second UI.
    pub fn worker(&mut self) -> Option<ExitCode> {
        match std::env::args_os().nth(1)?.to_str()? {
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
