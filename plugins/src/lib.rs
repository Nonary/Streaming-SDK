//! An application-scoped plugin manager. No window, input or stream is created.
//! Discover and configure plugins with [Manager]. Start a fresh session when
//! adopting new settings. Running providers keep their original libraries.
//!
//! A viewer can call `filter` directly after its own decoder yields a frame.
//!
//! ```no_run
//! use streaming_plugins::{Manager, Paths, Result, Slot, native::{DeviceOpen, FrameMeta, Open}};
//! # fn main() -> Result<()> {
//! let manager = Manager::new("org.example.viewer", "1.0.0", Paths::default())?;
//! let catalog = manager.state()?;
//! let info = Open { width: 1280, height: 720, fps: 60, format: 1, ..Open::default() };
//! // SAFETY: the application controls its trusted core-plugins package.
//! let mut filters = unsafe {
//!     manager.open(Slot::VideoFilter, DeviceOpen { base: info, ..DeviceOpen::default() })?
//! };
//! // Inside the frame loop, for each tightly packed I420 frame.
//! # let mut decoded = vec![0u8; 1280 * 720 * 3 / 2];
//! filters.filter(&mut decoded, &FrameMeta::default())?;
//! # Ok(())
//! # }
//! ```
#![deny(unsafe_op_in_unsafe_fn)]

mod companion;
pub mod incident;
pub mod native;
pub mod negotiation;
pub mod pacing;
mod plugins;
pub mod routes;
pub mod storage;

pub use manifest::Config;
pub use packaged::{Preferences, Slot};
pub use plugins::*;
pub use protocol::Problem;
pub use storage::Paths;
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Clones use the same storage and package identity. Other applications can
/// create independent managers in the same process.
#[derive(Clone)]
pub struct Manager {
    id: String,
    version: String,
    paths: Paths,
    builtins: std::sync::Arc<[Descriptor]>,
    linked_defaults: std::sync::Arc<Vec<packaged::Provider>>,
}

impl Manager {
    /// The version is checked against signed plugin requirements. Pass existing
    /// absolute directories or leave either path unset for the desktop defaults.
    pub fn new(id: &str, version: &str, mut paths: Paths) -> Result<Self> {
        semver::Version::parse(version)?;
        storage::prepare_paths(&mut paths, id)?;
        Ok(Self {
            id: id.into(),
            version: version.into(),
            paths,
            builtins: Default::default(),
            linked_defaults: Default::default(),
        })
    }

    /// Add the player's descriptor-only defaults to the catalog. To expose
    /// executable media callbacks, use [`Self::register_media`] instead.
    /// A standalone manager advertises no player components by default.
    pub fn with_builtins(mut self, providers: impl IntoIterator<Item = Descriptor>) -> Self {
        self.builtins = providers.into_iter().collect();
        self
    }

    /// Storage identity, including the application subdirectory under private_data.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Application version used when checking catalog requirements.
    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    /// Resolve one settings and claim snapshot across the stages in a session.
    pub fn preferences(&self) -> Preferences {
        Preferences::new(self.clone())
    }

    /// Same operations as the player's plugins manage command, without a
    /// subprocess or progress output. Returns a JSON document.
    pub fn request(&self, args: &[&str]) -> Result<Vec<u8>> {
        protocol::request(self, args)
    }

    fn reply(&self, args: &[&str], key: &str) -> Result<serde_json::Value> {
        let mut reply: serde_json::Value = serde_json::from_slice(&self.request(args)?)?;
        Ok(reply
            .get_mut(key)
            .ok_or("incomplete plugin manager reply")?
            .take())
    }

    /// Installed, available and built-in providers, settings and claim choices.
    /// Each mutation also returns this snapshot after applying the change.
    pub fn state(&self) -> Result<serde_json::Value> {
        self.reply(&["state"], "state")
    }

    /// Fetch a catalog preview without trusting or persisting its publisher.
    pub fn preview_repository(&self, address: &str) -> Result<serde_json::Value> {
        self.reply(&["preview", address], "preview")
    }

    /// Use the publisher fingerprint the user approved after review.
    pub fn trust_repository(&self, address: &str, fingerprint: &str) -> Result<serde_json::Value> {
        self.reply(&["trust", address, fingerprint], "state")
    }

    pub fn refresh_repository(&self, address: &str) -> Result<serde_json::Value> {
        self.reply(&["refresh", address], "state")
    }

    pub fn remove_repository(&self, address: &str) -> Result<serde_json::Value> {
        self.reply(&["remove-repo", address], "state")
    }

    /// Verify and install a managed data-only operation. Enable it separately.
    pub fn install(&self, repository: &str, id: &str) -> Result<serde_json::Value> {
        self.reply(&["install", repository, id], "state")
    }

    pub fn update(&self, id: &str) -> Result<serde_json::Value> {
        self.reply(&["update", id], "state")
    }

    pub fn uninstall(&self, id: &str) -> Result<serde_json::Value> {
        self.reply(&["uninstall", id], "state")
    }

    /// Toggle an installed data-only operation. For native settings use save_settings.
    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<serde_json::Value> {
        self.reply(&[if enabled { "enable" } else { "disable" }, id], "state")
    }

    /// Save the fields on one settings page using the revision that was displayed.
    /// Reload the state on Problem::StaleSettings and ask the user to review edits.
    pub fn save_settings(
        &self,
        owner: &str,
        revision: &str,
        config: &Config,
    ) -> Result<serde_json::Value> {
        self.reply(
            &[
                "save-settings",
                owner,
                revision,
                &serde_json::to_string(config)?,
            ],
            "state",
        )
    }

    /// Resolve a claim using the provider ID from a choice in the current catalog.
    pub fn choose(&self, claim: &str, provider: &str) -> Result<serde_json::Value> {
        self.reply(&["choose", claim, provider], "state")
    }

    /// Signed, data-only operations admitted for a new stream. No native plugin
    /// code is executed. Allow face maps only when providing controller input.
    pub fn managed(&self, allow_pad: bool) -> Result<(Selected, Vec<ActivePlugin>)> {
        Selected::default().with_state(&store::read(self)?, allow_pad)
    }
}
