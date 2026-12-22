//! Bind GBM to the selected DRM descriptor.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::os::fd::AsRawFd;
use std::path::Path;

use vibeshine_sdk::encoder::{EncoderError, EncoderErrorKind, EncoderResult};

type Handle = *mut c_void;

pub(crate) struct GbmDevice {
    pub(crate) _library: libloading::Library,
    _file: std::fs::File,
    pub(crate) device: Handle,
    destroy: unsafe extern "C" fn(Handle),
}

impl GbmDevice {
    pub(crate) fn open(render_node: &Path) -> EncoderResult<Self> {
        let unavailable = |reason| EncoderError::new(EncoderErrorKind::Unavailable, reason);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(render_node)
            .map_err(|_| unavailable("The selected DRM render node cannot be opened for GBM"))?;
        // SAFETY: The fixed GBM library exports these documented C functions.
        // GBM borrows the opened descriptor for the life of its device.
        unsafe {
            let library = libloading::Library::new("libgbm.so.1")
                .map_err(|_| unavailable("The GBM loader is unavailable for DMA-BUF input"))?;
            let create: unsafe extern "C" fn(i32) -> Handle =
                *library.get(b"gbm_create_device\0").map_err(|_| {
                    unavailable("The GBM loader cannot create a selected render device")
                })?;
            let destroy: unsafe extern "C" fn(Handle) =
                *library.get(b"gbm_device_destroy\0").map_err(|_| {
                    unavailable("The GBM loader cannot release a selected render device")
                })?;
            let device = create(file.as_raw_fd());
            if device.is_null() {
                return Err(unavailable(
                    "GBM could not open the selected DRM render device",
                ));
            }
            Ok(Self {
                _library: library,
                _file: file,
                device,
                destroy,
            })
        }
    }
}

impl Drop for GbmDevice {
    fn drop(&mut self) {
        // SAFETY: The owner has released its displays or buffers first.
        // The library and the descriptor are still live.
        unsafe { (self.destroy)(self.device) }
    }
}
