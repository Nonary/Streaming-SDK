//! No transport, SDK, device or common-c dependencies. See include/stream_compat.h.
pub mod controller;
pub mod fec;
mod ffi;
pub mod foundation;
mod helios;
pub mod offer;
pub mod video;
pub use ffi::{FrameView, Video};
