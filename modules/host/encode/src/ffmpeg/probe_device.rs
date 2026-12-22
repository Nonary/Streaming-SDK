//! Match the live FFmpeg hardware frames device to its DRM render node.

use super::NativeEncoder;
use std::ffi::{c_int, c_void};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::PathBuf;
use vibeshine_sdk::encoder::{EncoderError, EncoderErrorKind, EncoderResult};

encoder_api! {
    fn vibe_encoder_probe_render_node(
        encoder: *const c_void,
        major: *mut u32,
        minor: *mut u32,
    ) -> c_int;
}

impl NativeEncoder {
    pub(in crate::ffmpeg) fn probe_render_node(&self) -> EncoderResult<PathBuf> {
        let (mut node_major, mut node_minor) = (0, 0);
        // The C shim reads the live frames context and writes the device identity.
        let status = unsafe {
            vibe_encoder_probe_render_node(self.0.as_ptr(), &mut node_major, &mut node_minor)
        };
        if status != 0 || node_minor < 128 {
            return Err(EncoderError::new(
                EncoderErrorKind::Interrupted,
                "FFmpeg could not verify the DRM render node of its hardware frames device",
            ));
        }
        let path = format!("/dev/dri/renderD{node_minor}");
        let node = crate::linux_frame::render_node(Some(&path)).map_err(|_| {
            EncoderError::new(
                EncoderErrorKind::Interrupted,
                "The FFmpeg hardware frames device is outside the worker's render-node grant",
            )
        })?;
        let expected = libc::makedev(node_major, node_minor) as u64;
        if !std::fs::metadata(&node)
            .is_ok_and(|info| info.file_type().is_char_device() && info.rdev() == expected)
        {
            return Err(EncoderError::new(
                EncoderErrorKind::Interrupted,
                "The FFmpeg hardware frames device has no matching accessible render node",
            ));
        }
        Ok(node)
    }
}
