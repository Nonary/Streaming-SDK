//! Signed package management independent of streaming, pairing and management UI.
//!
//! Construct an [`Inventory`] once at startup, then clone [`PackageUpdates`]
//! for the host's settings page and service timer. Local repositories work
//! without a transport. To use HTTPS, provide your application's network
//! implementation through [`PackageUpdates::with_https`].
//!
//! ```no_run
//! use std::{path::Path, sync::Arc};
//! use streaming_host_plugins::{
//!     Error, queue::{Action, Inventory, PackageUpdates}, updates::Package,
//! };
//! use streaming_host_plugins::sdk::state::StateStore;
//!
//! fn start(records: Arc<dyn StateStore>, config: &Path) -> Result<PackageUpdates, Error> {
//!     let mut inventory = Inventory::new();
//!     inventory.add(Package::bundle_named("my-host", config)?);
//!     let queue = PackageUpdates::new(records, inventory)?;
//!     queue.request(Action::Check, None)?;
//!     Ok(queue)
//! }
//! ```
use crate::{
    Database, Error, diagnostic_logger, read_regular_file,
    updates::{BUNDLE_ID, MAX_RELEASE, Package, PermissionRequired, Release},
};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use streaming_host_sdk::state::{StateError, StateStore, config::ConfigRecord};

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

const FIRST_CHECK: u64 = 120;
const INTERVAL: u64 = 6 * 60 * 60;

/// Automatic action after each scheduled check. Disabled by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Off,
    Check,
    Download,
    Install,
}

/// Stable is the default. Pre-Release opts in to newer preview versions as well.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Channel {
    #[default]
    Stable,
    PreRelease,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "StoredPolicy")]
struct Policy {
    mode: Mode,
    previews: std::collections::BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum StoredPolicy {
    Legacy(Mode),
    Current {
        mode: Mode,
        previews: std::collections::BTreeSet<String>,
    },
}

impl From<StoredPolicy> for Policy {
    fn from(value: StoredPolicy) -> Self {
        match value {
            StoredPolicy::Legacy(mode) => Self {
                mode,
                ..Self::default()
            },
            StoredPolicy::Current { mode, previews } => Self { mode, previews },
        }
    }
}

/// Manual download and install act on an existing offer or verified cache.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Check,
    Download,
    Install,
}

/// Current step of the running job, including download byte counts.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum Phase {
    Check,
    Download {
        received: usize,
        size: Option<usize>,
    },
    Verify,
    Install,
}

/// A scheduled install can spend most of its time checking or downloading.
/// Report the actual step and the position in this job's fixed package list.
#[derive(Clone, Debug, Serialize)]
pub struct Progress {
    #[serde(skip)]
    action: Action,
    #[serde(skip)]
    id: String,
    #[serde(flatten)]
    pub phase: Phase,
    pub position: usize,
    pub total: usize,
}

/// Compact overview for a status bar or management dashboard.
#[derive(Clone, Copy, Debug, Default)]
pub struct Notices {
    pub available: usize,
    pub failed: bool,
    pub restart: bool,
    pub busy: bool,
}

/// Current state of a single package, safe to present without its source
/// configuration, signing key or storage paths.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageStatus {
    pub channel: Channel,
    pub id: String,
    pub installed: Option<String>,
    pub available: Option<String>,
    pub checked: bool,
    pub downloaded: bool,
    pub restart_required: bool,
    pub managed: bool,
    pub error: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings_id: Option<String>,
}

/// Snapshot of the shared queue. Check times are Unix seconds. When
/// `busy` is set, `processing` identifies the package being processed.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub mode: Mode,
    pub revision: u64,
    pub packages: Vec<PackageStatus>,
    pub discovery_failed: bool,
    pub busy: Option<Action>,
    pub processing: Option<String>,
    pub progress: Option<Progress>,
    pub last_check: Option<u64>,
    pub next_check: Option<u64>,
}

/// A single HTTPS GET for signed metadata or an artifact. The host transport
/// enforces its network policy, TLS, timeout and byte limit while reading.
/// `path` includes the leading slash. Invoke `progress`, when present, with
/// bytes received and total bytes. Only return successful response bodies.
pub struct HttpsRequest<'a> {
    pub origin: &'a str,
    pub path: &'a str,
    pub limit: usize,
    pub progress: Option<&'a dyn Fn(usize, usize)>,
}

type Fetcher = dyn Fn(HttpsRequest<'_>) -> Result<Vec<u8>, Error> + Send + Sync;

#[derive(Clone)]
struct Entry {
    channel: Channel,
    id: String,
    package: Option<Package>,
    installed: Option<String>,
    candidate: Option<Release>,
    downloaded: bool,
    checked: bool,
    restart_required: bool,
    process_bound: bool,
    error: Option<&'static str>,
}

impl Entry {
    fn new(id: &str, source: Result<Option<Package>, Error>) -> Self {
        let mut entry = Self {
            channel: Channel::Stable,
            id: id.to_string(),
            package: None,
            installed: None,
            candidate: None,
            downloaded: false,
            checked: false,
            restart_required: false,
            process_bound: true,
            error: None,
        };
        match source {
            Ok(Some(package)) => {
                entry.installed = package.verified_version().ok();
                if entry.installed.is_none() {
                    entry.fail("installed");
                } else {
                    match package.downloaded() {
                        Ok(candidate) => {
                            entry.downloaded = candidate.is_some();
                            entry.candidate = candidate;
                        }
                        Err(_) => entry.fail("cache"),
                    }
                }
                entry.package = Some(package);
            }
            Ok(None) => (),
            Err(_) => entry.fail("configuration"),
        }
        entry
    }

    fn channel_key(&self) -> &str {
        self.package
            .as_ref()
            .and_then(Package::settings_id)
            .unwrap_or(&self.id)
    }

    fn apply_policy(&mut self, policy: &Policy) {
        let channel = if policy.previews.contains(self.channel_key()) {
            Channel::PreRelease
        } else {
            Channel::Stable
        };
        if channel != self.channel {
            self.channel = channel;
            self.checked = false;
            if self.package.is_some() && self.installed.is_some() {
                self.error = None;
                self.candidate = self
                    .package
                    .as_ref()
                    .and_then(|p| p.downloaded().ok().flatten());
                self.downloaded = self.candidate.is_some();
            }
        }
        if channel == Channel::Stable && self.candidate.as_ref().is_some_and(Release::is_preview) {
            self.candidate = None;
            self.downloaded = false;
        }
    }

    fn fail(&mut self, code: &'static str) {
        self.error = Some(code);
        let reason = match code {
            "configuration" => "The package configuration or publisher key is invalid or ambiguous",
            "installed" => "The installed release record failed verification",
            "cache" => "The downloaded package failed verification",
            "repository" => {
                "The release metadata could not be retrieved from the configured repository"
            }
            "metadata" => {
                "The release metadata did not match the pinned publisher, module and target"
            }
            "download" => "The repository did not return the requested artifact",
            "stage" => {
                "The artifact failed verification or could not be written to the package directory"
            }
            "permissions" => "The update needs operator approval and remains staged",
            "install" => "The verified download changed or could not be selected for installation",
            _ => "The update worker stopped unexpectedly",
        };
        let operation = match &self.package {
            Some(package) => format!("Update for {} did not complete", package.id()),
            None => "Plugin update did not complete".to_string(),
        };
        let _ = diagnostic_logger("package-updates").log_warning(
            &operation,
            reason,
            "This package was skipped. Running plugins and other updates can continue.",
        );
    }

    fn run(
        &mut self,
        fetcher: Option<&Fetcher>,
        db: Option<&Database>,
        check: bool,
        action: Action,
        progress: impl Fn(Phase),
    ) -> Result<(), &'static str> {
        let package = self.package.as_ref().ok_or("configuration")?;
        self.error = None;
        self.installed = package.verified_version().ok();
        if self.installed.is_none() {
            self.candidate = None;
            self.downloaded = false;
            self.restart_required = false;
            return Err("installed");
        }
        if check {
            // An offline check may keep a verified local download, but cannot
            // install it automatically or repeat an unverified offer.
            self.candidate = package
                .downloaded()
                .ok()
                .flatten()
                .filter(|r| self.channel == Channel::PreRelease || !r.is_preview());
            self.downloaded = self.candidate.is_some();
            self.checked = false;
            // The signed version determines eligibility even if a repository
            // serves a preview under the stable filename.
            let read = |name, preview| {
                let Ok(bytes) = fetch(fetcher, package, name, MAX_RELEASE, None) else {
                    return Ok(None);
                };
                let release = package.verify_release(&bytes).map_err(|_| "metadata")?;
                if release.is_preview() != preview {
                    return Err("metadata");
                }
                Ok(Some(release))
            };
            let mut offer = read("latest.json", false)?;
            if self.channel == Channel::PreRelease
                && let Some(preview) = read("pre-release.json", true)?
                && match &offer {
                    Some(stable) => preview.newer_than(stable).map_err(|_| "metadata")?,
                    None => true,
                }
            {
                offer = Some(preview);
            }
            let release = offer.ok_or("repository")?;
            self.checked = true;
            if !package.newer(&release).map_err(|_| "installed")? {
                self.candidate = None;
                self.downloaded = false;
                return Ok(());
            }
            self.downloaded = self.candidate.as_ref() == Some(&release);
            self.candidate = Some(release);
        } else {
            self.downloaded = self.candidate.is_some()
                && package
                    .downloaded()
                    .is_ok_and(|cached| cached == self.candidate);
        }
        let Some(release) = self.candidate.as_ref() else {
            return Ok(());
        };
        if action == Action::Check {
            return Ok(());
        }
        if !self.downloaded {
            progress(Phase::Download {
                received: 0,
                size: None,
            });
            let bytes = fetch(
                fetcher,
                package,
                &release.filename(),
                package.limit(),
                Some(&|received, size| {
                    progress(Phase::Download {
                        received,
                        size: Some(size),
                    })
                }),
            )
            .map_err(|_| "download")?;
            progress(Phase::Verify);
            package.stage(release, bytes).map_err(|_| "stage")?;
            self.downloaded = true;
        }
        if action == Action::Install {
            progress(Phase::Install);
            match db {
                Some(db) => package.install_with_policy(release, db),
                None => package.install(release),
            }
            .map_err(permission_error)?;
            self.installed = Some(release.version().into());
            self.restart_required = self.process_bound;
            self.candidate = None;
            self.downloaded = false;
        } else if let Some(db) = db {
            package
                .review_download(release, db)
                .map_err(permission_error)?;
        }
        Ok(())
    }
}

fn permission_error(error: Error) -> &'static str {
    if error.is::<PermissionRequired>() {
        "permissions"
    } else {
        "install"
    }
}

fn fetch(
    fetcher: Option<&Fetcher>,
    package: &Package,
    file: &str,
    limit: usize,
    progress: Option<&dyn Fn(usize, usize)>,
) -> Result<Vec<u8>, Error> {
    let source = package.repository();
    let suffix = format!("{}/{file}", package.target());
    if Path::new(source).is_absolute() {
        return Ok(read_regular_file(&Path::new(source).join(suffix), limit)?);
    }
    let url = source
        .strip_prefix("https://")
        .ok_or("invalid repository")?
        .trim_end_matches('/');
    let (origin, base) = url.split_once('/').unwrap_or((url, ""));
    if origin.is_empty()
        || !origin
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c))
        || !base
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/._-".contains(&c))
    {
        return Err("invalid repository".into());
    }
    let path = if base.is_empty() {
        format!("/{suffix}")
    } else {
        format!("/{base}/{suffix}")
    };
    let get = fetcher.ok_or("HTTPS repository transport unavailable")?;
    let bytes = get(HttpsRequest {
        origin,
        path: &path,
        limit,
        progress,
    })?;
    if bytes.len() > limit {
        return Err("package response too large".into());
    }
    Ok(bytes)
}

/// Packages and signed worker configurations to manage together. Assemble
/// this at startup because adding a source verifies local release records.
#[derive(Default)]
pub struct Inventory {
    entries: Vec<Entry>,
    discovery_failed: bool,
}

impl Inventory {
    /// Start with no implicit host package.
    pub fn new() -> Self {
        Self::default()
    }

    /// Read an operator-selected inventory without executing any plugin.
    /// `bundles` maps host-selected IDs to local bundle configuration paths.
    /// Linux and Windows accept `sessions`. Linux also accepts `observers`.
    /// Relative paths resolve beside the inventory. Invalid package sources
    /// show up in the status and do not prevent independent updates.
    pub fn from_config(path: &Path) -> Result<Self, Error> {
        use std::{collections::BTreeMap, path::PathBuf};

        #[derive(Deserialize, Default)]
        #[serde(default, deny_unknown_fields)]
        struct Sources {
            bundles: BTreeMap<String, PathBuf>,
            #[cfg(any(target_os = "linux", windows))]
            sessions: Vec<PathBuf>,
            #[cfg(target_os = "linux")]
            observers: Vec<PathBuf>,
        }
        let config: Sources = serde_json::from_slice(&read_regular_file(path, 256 * 1024)?)?;
        let root = path.parent().unwrap_or(Path::new("."));
        let mut inventory = Self::new();
        for (id, file) in config.bundles {
            crate::module::validate_id(&id)?;
            inventory.insert(
                &id,
                Package::bundle_named(&id, &root.join(file)).map(Some),
                true,
            );
        }
        #[cfg(any(target_os = "linux", windows))]
        {
            for file in config.sessions {
                inventory.add_session(&root.join(file));
            }
            #[cfg(target_os = "linux")]
            for file in config.observers {
                inventory.add_observers(&root.join(file));
            }
        }
        Ok(inventory)
    }

    /// Include the standard [`BUNDLE_ID`] distribution. Without a configured
    /// source, show the supplied build version as an unmanaged package.
    pub fn distribution(config: Option<&Path>, version: &str) -> Self {
        let mut entry = Entry::new(BUNDLE_ID, config.map(Package::bundle).transpose());
        if entry.package.is_none() {
            entry.installed = Some(version.into());
        }
        Self {
            entries: vec![entry],
            discovery_failed: false,
        }
    }

    /// Add a pinned source, for example from [`Package::bundle_named`].
    /// Identical sources are counted once. Ambiguous IDs disable updates
    /// for that package and remain visible in the status.
    pub fn add(&mut self, package: Package) {
        let id = package.id().to_owned();
        self.insert(&id, Ok(Some(package)), true);
    }

    fn insert(&mut self, id: &str, package: Result<Option<Package>, Error>, process_bound: bool) {
        if let Some(existing) = self.entries.iter_mut().find(|entry| entry.id == id) {
            existing.process_bound |= process_bound;
            if package.as_ref().ok() != Some(&existing.package) {
                // An ID alone cannot disambiguate two publishers or deployments.
                existing.package = None;
                existing.candidate = None;
                existing.downloaded = false;
                existing.fail("configuration");
            }
        } else {
            let mut entry = Entry::new(id, package);
            entry.process_bound = process_bound;
            self.entries.push(entry);
        }
    }

    /// Discover worker packages from a session provider configuration.
    #[cfg(any(target_os = "linux", windows))]
    pub fn add_session(&mut self, path: &Path) {
        self.discover(path, crate::session_config::packages(path), true);
    }

    /// Include the pinned worker used for signed playback encoding.
    #[cfg(any(target_os = "linux", windows))]
    pub fn add_encoder(&mut self, path: &Path) {
        self.discover(
            path,
            crate::interfaces::SignedEncoderProvider::configured_package(path)
                .map(|package| vec![package]),
            true,
        );
    }

    /// Discover worker packages from a capture observer configuration.
    #[cfg(target_os = "linux")]
    pub fn add_observers(&mut self, path: &Path) {
        // An observer is reopened on every capture. A shared session or
        // encoder registration still pins this same ID until process exit.
        self.discover(path, crate::observers::packages(path), false);
    }

    #[cfg(any(target_os = "linux", windows))]
    fn discover(
        &mut self,
        path: &Path,
        result: Result<Vec<crate::ConfiguredPackage>, Error>,
        process_bound: bool,
    ) {
        let Ok(packages) = result else {
            self.discovery_failed = true;
            let _ = diagnostic_logger("package-updates").log_warning(
                "Plugin inventory is incomplete",
                "The host could not read a worker configuration",
                "Plugins in that configuration are unavailable for updates.",
            );
            return;
        };
        for config in packages {
            let package = config.update_package(path.parent().unwrap_or(Path::new(".")));
            self.insert(&config.id, package, process_bound);
        }
    }
}

struct State {
    entries: Vec<Entry>,
    discovery_failed: bool,
    progress: Option<Progress>,
    last_check: Option<u64>,
    next_check: u64,
}

impl State {
    fn enabled(&self) -> bool {
        self.entries.iter().any(|entry| entry.package.is_some())
    }
}

/// Share one queue across the host's management listeners and service timer.
/// Requests run on a background worker and never replace running code.
/// An install selects a verified release for the next launch.
#[derive(Clone)]
pub struct PackageUpdates {
    fetcher: Option<Arc<Fetcher>>,
    db: Option<Database>,
    policy: Arc<ConfigRecord<Policy>>,
    state: Arc<Mutex<State>>,
}

impl PackageUpdates {
    /// Manage local repositories and cached releases. The supplied host
    /// namespace stores the revisioned policy at `packages/automatic-v1`.
    pub fn new(records: Arc<dyn StateStore>, inventory: Inventory) -> Result<Self, StateError> {
        let policy = ConfigRecord::<Policy>::new(records, "packages/automatic-v1")?;
        let mut entries = inventory.entries;
        let saved = policy.snapshot()?.value;
        for entry in &mut entries {
            entry.apply_policy(&saved);
        }
        let state = State {
            entries,
            discovery_failed: inventory.discovery_failed,
            progress: None,
            last_check: None,
            next_check: now() + FIRST_CHECK,
        };
        Ok(Self {
            fetcher: None,
            db: None,
            policy: Arc::new(policy),
            state: Arc::new(Mutex::new(state)),
        })
    }

    /// Use the host's approval store for both scheduled and manual updates.
    pub fn with_permissions(mut self, db: Database) -> Self {
        self.db = Some(db);
        self
    }

    /// Also accept configured HTTPS repositories via a host-supplied GET.
    /// The callback runs on the queue worker, outside the status mutex.
    /// All responses follow the same package verification as local files.
    pub fn with_https(
        records: Arc<dyn StateStore>,
        inventory: Inventory,
        get: impl Fn(HttpsRequest<'_>) -> Result<Vec<u8>, Error> + Send + Sync + 'static,
    ) -> Result<Self, StateError> {
        let mut queue = Self::new(records, inventory)?;
        queue.fetcher = Some(Arc::new(get));
        Ok(queue)
    }

    /// Read a brief summary without consulting storage.
    pub fn notices(&self) -> Notices {
        self.state
            .lock()
            .map(|state| Notices {
                busy: state.progress.is_some(),
                available: state
                    .entries
                    .iter()
                    .filter(|e| e.candidate.is_some())
                    .count(),
                failed: state.discovery_failed || state.entries.iter().any(|e| e.error.is_some()),
                restart: state.entries.iter().any(|e| e.restart_required),
            })
            .unwrap_or(Notices {
                busy: true,
                failed: true,
                ..Default::default()
            })
    }

    /// Read the current automatic policy, package versions and progress.
    pub fn status(&self) -> Result<Status, StateError> {
        let state = self.state.lock().map_err(|_| StateError::Unavailable)?;
        self.snapshot(&state)
    }

    fn snapshot(&self, state: &State) -> Result<Status, StateError> {
        let policy = self.policy.snapshot()?;
        let packages = state
            .entries
            .iter()
            .map(|entry| PackageStatus {
                channel: entry.channel,
                id: entry.id.clone(),
                installed: entry.installed.clone(),
                available: entry
                    .candidate
                    .as_ref()
                    .map(|release| release.version().to_owned()),
                checked: entry.checked,
                downloaded: entry.downloaded,
                restart_required: entry.restart_required,
                managed: entry.package.is_some(),
                error: entry.error,
                settings_id: entry
                    .package
                    .as_ref()
                    .and_then(Package::settings_id)
                    .map(str::to_owned),
            })
            .collect();
        Ok(Status {
            mode: policy.value.mode,
            revision: policy.revision,
            packages,
            discovery_failed: state.discovery_failed,
            busy: state.progress.as_ref().map(|job| job.action),
            processing: state.progress.as_ref().map(|job| job.id.clone()),
            progress: state.progress.clone(),
            last_check: state.last_check,
            next_check: (state.enabled() && policy.value.mode != Mode::Off)
                .then_some(state.next_check),
        })
    }

    /// Commit an automatic policy using the revision from [`Self::status`].
    /// An active job or stale revision returns [`StateError::Conflict`].
    pub fn save(&self, revision: u64, mode: Mode) -> Result<Status, StateError> {
        let mut state = self.state.lock().map_err(|_| StateError::Unavailable)?;
        if state.progress.is_some() {
            return Err(StateError::Conflict);
        }
        if mode != Mode::Off && !state.enabled() {
            return Err(StateError::InvalidValue);
        }
        self.policy
            .update(Some(revision), |p| Ok(Policy { mode, ..p.clone() }))?;
        state.next_check = now() + FIRST_CHECK;
        self.snapshot(&state)
    }

    /// Change only this trusted package. Drop any offer from its old channel.
    pub fn save_channel(
        &self,
        revision: u64,
        id: &str,
        channel: Channel,
    ) -> Result<Status, StateError> {
        let mut state = self.state.lock().map_err(|_| StateError::Unavailable)?;
        if state.progress.is_some() {
            return Err(StateError::Conflict);
        }
        let entry = state
            .entries
            .iter_mut()
            .find(|e| e.id == id && e.package.is_some())
            .ok_or(StateError::InvalidValue)?;
        let saved = self.policy.update(Some(revision), |p| {
            let mut next = p.clone();
            match channel {
                Channel::Stable => {
                    next.previews.remove(entry.channel_key());
                }
                Channel::PreRelease => {
                    next.previews.insert(entry.channel_key().to_owned());
                }
            }
            Ok(next)
        })?;
        entry.apply_policy(&saved.value);
        state.next_check = now() + FIRST_CHECK;
        self.snapshot(&state)
    }

    /// Start one job for the specified package or all eligible packages.
    /// A check discovers offers. Download and install use a prior offer or
    /// verified cache. An active job or no eligible package returns
    /// [`StateError::Conflict`]. Poll [`Self::status`] for completion.
    pub fn request(&self, action: Action, id: Option<&str>) -> Result<Status, StateError> {
        let mut state = self.state.lock().map_err(|_| StateError::Unavailable)?;
        self.start(&mut state, Some((action, id)), now())?;
        // Acknowledge this job even when it runs entirely from the local cache.
        self.snapshot(&state)
    }

    /// Call from the host's service timer, e.g. once per minute. The first
    /// check is due after two minutes, subsequent ones every six hours.
    pub fn tick(&self) {
        self.tick_at(now());
    }

    /// Run a service tick at the supplied Unix time in seconds.
    pub fn tick_at(&self, time: u64) {
        let scheduled = self
            .state
            .lock()
            .map_err(|_| StateError::Unavailable)
            .and_then(|mut state| self.start(&mut state, None, time));
        if scheduled.is_err() {
            let _ = diagnostic_logger("package-updates").log_warning(
                "Could not schedule automatic updates",
                "The update policy or task queue is unavailable",
                "The host will retry at a later service tick.",
            );
        }
    }

    fn start(
        &self,
        state: &mut State,
        manual: Option<(Action, Option<&str>)>,
        time: u64,
    ) -> Result<(), StateError> {
        let policy = self.policy.snapshot()?.value;
        for entry in &mut state.entries {
            entry.apply_policy(&policy);
        }
        let (action, id, check) = if let Some((action, id)) = manual {
            if state.progress.is_some() {
                return Err(StateError::Conflict);
            }
            (action, id, action == Action::Check)
        } else {
            if state.progress.is_some() || !state.enabled() || time < state.next_check {
                return Ok(());
            }
            let action = match policy.mode {
                Mode::Off => return Ok(()),
                Mode::Check => Action::Check,
                Mode::Download => Action::Download,
                Mode::Install => Action::Install,
            };
            (action, None, true)
        };
        let jobs: Vec<_> = state
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                entry.package.is_some()
                    && id.is_none_or(|id| id == entry.id)
                    && (check || entry.candidate.is_some())
            })
            .map(|(index, entry)| (index, entry.clone()))
            .collect();
        if jobs.is_empty() {
            return Err(StateError::Conflict);
        }
        let initial_phase = if check { Phase::Check } else { Phase::Verify };
        state.progress = Some(Progress {
            action,
            id: jobs[0].1.id.clone(),
            phase: initial_phase,
            position: 1,
            total: jobs.len(),
        });
        let check_all = check && id.is_none();
        let queue = self.clone();
        std::thread::Builder::new()
            .name("package-updates".into())
            .spawn(move || {
                let mut jobs = jobs.into_iter().peekable();
                while let Some((index, mut entry)) = jobs.next() {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        entry.run(
                            queue.fetcher.as_deref(),
                            queue.db.as_ref(),
                            check,
                            action,
                            |phase| {
                                if let Ok(mut state) = queue.state.lock()
                                    && let Some(progress) = &mut state.progress
                                {
                                    progress.phase = phase;
                                }
                            },
                        )
                    }))
                    .unwrap_or(Err("worker"));
                    if let Err(code) = result {
                        entry.fail(code);
                    }
                    if let Ok(mut state) = queue.state.lock() {
                        state.entries[index] = entry;
                        if let (Some((_, next)), Some(progress)) =
                            (jobs.peek(), &mut state.progress)
                        {
                            progress.position += 1;
                            progress.id.clone_from(&next.id);
                            progress.phase = initial_phase;
                        }
                    }
                }
                if let Ok(mut state) = queue.state.lock() {
                    state.progress = None;
                    if check_all {
                        let finished = now();
                        state.last_check = Some(finished);
                        state.next_check = finished + INTERVAL;
                    }
                }
            })
            .map_err(|_| {
                state.progress = None;
                StateError::Unavailable
            })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
