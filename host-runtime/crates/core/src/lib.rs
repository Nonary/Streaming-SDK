//! Built-in Moonlight Gen 7 pairing over host-granted HTTP and HTTPS listeners.
// Pull the C symbol provider into the embedded host.
extern crate streaming_abi as _;
mod activity;
mod admin;
mod artwork;
#[cfg(target_os = "linux")]
pub mod capture;
#[cfg(target_os = "macos")]
#[path = "capture/macos.rs"]
pub mod capture;
#[cfg(all(windows, target_arch = "x86_64"))]
#[path = "capture/windows.rs"]
pub mod capture;
#[cfg(target_os = "linux")]
mod capture_plugins;
mod catalog_store;
mod client;
mod config;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod desktop_identity;
pub use config::{NetworkOptions, WebUiAccess};
#[cfg(target_os = "linux")]
pub use desktop_identity::{install_desktop_verification, serve_desktop_verification};
mod pairing_policy;
pub use pairing_policy::{HostData, install_host_data};

/// A verified deployment supplies the console for the entire host lifetime.
pub fn has_verified_host_data() -> bool {
    pairing_policy::console().is_some()
}
#[cfg(moonlight_host)]
pub mod discovery;
#[cfg(target_os = "linux")]
mod display;
pub mod drivers;
pub mod encoder;
#[cfg(moonlight_host)]
mod frame_limiter;
#[cfg(moonlight_host)]
pub mod handoff;
mod http;
mod https;
mod identity;
mod library_provider;
#[cfg(moonlight_host)]
mod moonlight;
#[cfg(moonlight_host)]
pub use moonlight::extensions::ClientFeature;
#[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
pub use moonlight::worker::{DesktopChannel, run_desktop_worker, run_desktop_worker_with_ports};
use streaming_host_module_state::logging::owner as log_owner;
pub use streaming_sdk::logs as logging;
mod pairing;
mod product;
pub use product::Product;
use product::product;
mod steam_artwork_broker;
mod tls;
mod web;
#[cfg(any(all(windows, target_arch = "x86_64"), all(test, target_os = "linux")))]
pub mod windows_providers;

pub use admin::{AdminRuntime, AdminService, CoreUpdates, PackageUpdates};
#[cfg(target_os = "linux")]
pub use capture_plugins::CapturePlugins;
pub use http::PairingService;
#[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
pub use moonlight::extensions::SessionPlugins;
pub use pairing::{ApprovalRequest, Pairing, SessionStatus};
pub use streaming_host_module_state::{Manager as PluginManager, PluginSettings};
#[cfg(all(windows, target_arch = "x86_64"))]
pub use streaming_host_windows_capture::desktop::eligible_input_desktop as eligible_media_desktop;
pub use web::{WebServerLayer, lan_netmask};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// Describe a network denial without exposing request or peer data.
pub fn network_denial_message(code: &str) -> String {
    match streaming_sdk::reporting::reason(code) {
        Ok(Some(reason)) => format!("{} ({code})", reason.summary),
        Ok(None) | Err(_) => "Network policy denied the operation".into(),
    }
}

#[cfg(test)]
mod tests;

pub use streaming_host_encode::{
    pinned_version as pinned_encoder, update_module as encoder_module,
};
