#![doc = include_str!("../README.md")]

pub mod application;
pub mod audio;
#[cfg(feature = "interfaces")]
pub mod client;
pub mod drivers;
pub mod encoder;
pub mod frame_limiter;
pub mod hooks;
#[path = "../../launch.rs"]
pub mod launch;

pub mod library;
pub mod lifecycle;
pub mod logging;
pub mod network;
pub mod outcome;
pub mod rtsp;
pub mod session;
#[cfg(feature = "json")]
pub mod settings;
pub mod state;
pub mod stream;
pub mod trace;

#[cfg(feature = "interfaces")]
pub mod interfaces;
#[cfg(all(feature = "worker", target_os = "linux"))]
mod worker_channels;
#[cfg(feature = "worker")]
mod worker_frame;

/// Native consumer's host-provisioned state and plugin-interface capabilities.
#[cfg(feature = "worker")]
pub use state::worker::WorkerState as Worker;

/// GitHub dependencies and per-operation ownership.
#[cfg(feature = "interfaces")]
#[path = "../../plugins.rs"]
pub mod plugins;
