//! Process identity and blocking client API. The native transport and SDL
//! callback registry are process-wide. Each process owns one client.
use crate::{control, plugins, session, timing_feed, video};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

pub use control::{App, Result, Server};
pub use video::{Mode, Presentation, Ullm, WindowMode};

#[derive(Clone, Copy)]
pub struct Application {
    pub(crate) version: &'static str,
    pub(crate) name: &'static str,
    pub(crate) id: &'static str,
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) launcher: Option<&'static str>,
}

static APP: OnceLock<Application> = OnceLock::new();

pub(crate) fn application() -> Application {
    // Internal unit tests exercise individual components without an executable.
    #[cfg(test)]
    if APP.get().is_none() {
        return Application::new("Test client", "moonlight-7");
    }
    *APP.get().expect("initialize the streaming client first")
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
        self.validate()?;
        APP.set(self)
            .map_err(|_| "a streaming client already owns this process")?;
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

/// A signed `controller/face-map/1` package for one Linux or Windows stream.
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

/// Requested settings for a blocking session. Defaults follow the CLI.
#[derive(Default)]
pub struct Stream {
    pub mode: Option<Mode>,
    pub bitrate_kbps: Option<u64>,
    pub profile: Option<String>,
    pub channels: Option<u32>,
    pub presentation: Option<Presentation>,
    pub latency: Ullm,
    pub stats: bool,
    pub layout: Option<timing_feed::StatsLayout>,
    pub timing_file: Option<PathBuf>,
    pub managed_plugins: bool,
    /// Cannot be combined with an enabled managed controller map.
    pub face_map: Option<SignedFaceMap>,
    pub resume: Option<bool>,
    /// Host identity and protocol-specific invocation from a selected library entry.
    pub library_host: Option<String>,
    pub invocation: Option<Vec<u8>>,
    pub vrr: Option<String>,
}

impl Client {
    /// Dispatch the complete backend CLI, including its private worker commands.
    pub fn main(self) -> ExitCode {
        crate::backend_main()
    }

    /// A streaming client launches its own executable for isolated audio output.
    /// If Some, exit with the returned status instead of opening a second UI.
    pub fn worker(&mut self) -> Option<ExitCode> {
        match std::env::args_os().nth(1)?.to_str()? {
            "--local-audio-worker" | "--audio-worker" => Some(crate::backend_main()),
            _ => None,
        }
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
        mode.validate()?;
        if stop.load(Ordering::Acquire) {
            return Err("playback cancelled".into());
        }
        video::fixture(
            path,
            stop,
            &video::DecodePreference::Software,
            mode,
            false,
            None,
            false,
        )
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
        let mut options = session::Options::default();
        options.pad.force = cfg!(windows);
        if let Some(mode) = request.mode {
            mode.validate()?;
        }
        options.mode = request.mode;
        options.profile_name = request.profile;
        options.bitrate_kbps = request.bitrate_kbps;
        options.channels = request.channels;
        options.presentation = request.presentation;
        options.ultra_low_latency = request.latency;
        options.stats = request.stats || request.layout.is_some();
        options.layout = request.layout.unwrap_or_default();
        options.timing_file = request.timing_file;
        options.resume_requested = request.resume;
        if request
            .invocation
            .as_ref()
            .is_some_and(|data| data.len() > 8192)
        {
            return Err("provider invocation too large".into());
        }
        options.invocation = request.invocation;
        options.library_host = request.library_host;
        options.vrr = request
            .vrr
            .as_deref()
            .map(video::VrrSettings::parse)
            .transpose()?;
        let selection =
            plugins::Selection::for_stream(request.managed_plugins, request.face_map.as_ref())?;
        configure(&mut options, selection)?;
        session::stream(address, app, stop, options)
    }
}

pub(crate) fn configure(
    options: &mut session::Options,
    selection: plugins::Selection<'_>,
) -> Result<()> {
    options.ultra_low_latency.validate(
        options.presentation.unwrap_or_default().vsync,
        options.vrr.is_some_and(|v| v.0[0] == 1),
    )?;
    let (selected, managed) = selection.resolve(plugins::stream_supports_face_maps())?;
    options.apply_plugins(selected, managed)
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
