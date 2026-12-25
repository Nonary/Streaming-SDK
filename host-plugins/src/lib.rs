#![doc = include_str!("../README.md")]

mod database;
pub mod extensions;
#[cfg(target_os = "linux")]
pub mod interfaces;
#[cfg(all(target_os = "macos", feature = "macos-keychain"))]
pub mod keychain;
pub mod logging;
mod module;
#[cfg(target_os = "linux")]
pub mod observers;
pub mod operation;
/// Amaterasu's built-in host credentials and platform provisioning.
#[cfg(feature = "amaterasu-protected-state")]
pub mod protected;
pub mod queue;
#[cfg(target_os = "linux")]
pub mod session_config;
mod settings;
pub mod stage;
pub mod updates;
pub use database::{Database, DriverClaim};
#[cfg(target_os = "linux")]
pub use module::{ConfiguredPackage, WorkerLaunch, WorkerOperationFailure};
pub use module::{
    MAX_MANIFEST_BYTES, VerifiedModule, package_worker, read_regular_file, signing_message,
};
pub use settings::{CatalogEntry, Manager, Manager as PluginSettings, SettingsUpdate};
/// Host-only services. Give plugins scoped capabilities from these services.
pub use vibeshine as services;
/// The provider interfaces used by the host and its plugins.
pub use vibeshine_sdk as sdk;

use std::sync::OnceLock;
use vibeshine_sdk::logging::Logger;

type DiagnosticFactory = dyn Fn(&str) -> Logger + Send + Sync;
static DIAGNOSTIC_FACTORY: OnceLock<Box<DiagnosticFactory>> = OnceLock::new();

/// Install the host's process-wide sink before launching plugins.
pub fn set_diagnostic_factory(
    factory: impl Fn(&str) -> Logger + Send + Sync + 'static,
) -> Result<(), &'static str> {
    DIAGNOSTIC_FACTORY
        .set(Box::new(factory))
        .map_err(|_| "plugin diagnostic factory is already installed")
}

/// Bind a diagnostic logger to an identity selected by the host.
pub fn diagnostic_logger(owner: &str) -> Logger {
    match DIAGNOSTIC_FACTORY.get() {
        Some(factory) => factory(owner),
        None => Logger::stderr(owner),
    }
}

/// Decode a saved log threshold, accepting the conventional names and UI values.
pub fn parse_log_level(value: &serde_json::Value) -> Option<u8> {
    if let Some(level) = value.as_u64().and_then(|level| u8::try_from(level).ok()) {
        return (level <= 6).then_some(level);
    }
    let text = value.as_str()?;
    let level = match text.to_ascii_lowercase().as_str() {
        "trace" | "verbose" => 0,
        "debug" => 1,
        "info" => 2,
        "warn" | "warning" => 3,
        "error" => 4,
        "fatal" => 5,
        "off" | "none" => 6,
        _ => text.parse::<u8>().ok()?,
    };
    (level <= 6).then_some(level)
}

/// Directory used for logs associated with this database.
pub fn log_directory(database: &std::path::Path) -> std::path::PathBuf {
    let mut name = database.as_os_str().to_os_string();
    name.push(".logs");
    name.into()
}

pub type Error = Box<dyn std::error::Error + Send + Sync>;

#[cfg(test)]
mod logging_path_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn database_filenames_keep_distinct_log_directories() {
        assert_eq!(
            log_directory(Path::new("/tmp/a.logs")),
            Path::new("/tmp/a.logs.logs")
        );
        assert_ne!(
            log_directory(Path::new("/tmp/a.sqlite")),
            log_directory(Path::new("/tmp/a.db"))
        );
    }
}
