//! Virtual Screen is a session-scoped capture provider for Vibeshine DRM outputs.

pub mod settings;

#[cfg(target_os = "linux")]
mod broker;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod provider;
#[cfg(target_os = "linux")]
mod snapshot;

#[cfg(target_os = "linux")]
pub use broker::{CaptureDenial, serve_capture_broker};
#[cfg(target_os = "linux")]
use linux::LinuxDeviceCapture;
#[cfg(target_os = "linux")]
pub use provider::VirtualScreenCapture;
#[cfg(target_os = "linux")]
pub use vibeshine_sdk::stream::dmabuf::{
    DmaBufFrame as VirtualFrame, DmaBufPlane as FramePlane, FrameColor,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VirtualScreenSource {
    /// DRM primary-node number. With no number, use the broker's authorized card.
    pub card: Option<u32>,
    /// The nonzero number in the authorized DRM connector's `Virtual-N` name.
    pub connector: u32,
}
