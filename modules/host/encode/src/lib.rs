//! Built-in encoder providers. Host policy and session ownership live outside
//! this crate. Each provider implements the same SDK contract as a plugin.

#[cfg(target_os = "windows")]
pub mod amf;
#[cfg(feature = "pyrowave")]
pub use vibeshine_encode_pyrowave as pyrowave;
#[cfg(target_os = "windows")]
mod amf_gate;
#[cfg(any(
    vibeshine_ffmpeg,
    all(
        feature = "native-nvenc",
        target_pointer_width = "64",
        any(target_os = "linux", target_os = "windows")
    )
))]
mod annex_b;
mod bitstream;
pub use bitstream::av1_access_unit_is_framed;
#[cfg(target_os = "windows")]
mod d3d11;
#[cfg(any(target_os = "windows", test))]
mod d3d11_color;
#[cfg(any(target_os = "windows", test))]
mod d3d11_sync;
#[cfg(any(
    all(
        target_os = "linux",
        any(
            vibeshine_ffmpeg,
            vibeshine_ffmpeg_cuda,
            vibeshine_ffmpeg_vaapi_dma,
            vibeshine_ffmpeg_vulkan_dma,
            all(feature = "native-nvenc", target_pointer_width = "64")
        )
    ),
    all(target_os = "freebsd", vibeshine_ffmpeg_dma)
))]
mod dmabuf_probe;
#[cfg(any(
    all(
        target_os = "linux",
        any(
            vibeshine_ffmpeg,
            all(feature = "native-nvenc", target_pointer_width = "64")
        )
    ),
    all(target_os = "freebsd", vibeshine_ffmpeg_dma)
))]
mod gbm_device;
#[cfg(all(
    target_os = "linux",
    any(
        vibeshine_ffmpeg_cuda,
        all(feature = "native-nvenc", target_pointer_width = "64")
    )
))]
#[path = "nvenc/linux/shared.rs"]
mod linux_cuda;
#[cfg(all(
    target_os = "linux",
    any(
        vibeshine_ffmpeg,
        all(feature = "native-nvenc", target_pointer_width = "64")
    )
))]
mod linux_frame;
#[cfg(all(
    feature = "native-nvenc",
    target_pointer_width = "64",
    any(target_os = "linux", target_os = "windows")
))]
mod nvenc;
#[cfg(any(windows, test))]
pub mod windows_adapter;
#[cfg(all(
    feature = "native-nvenc",
    target_pointer_width = "64",
    any(target_os = "linux", target_os = "windows")
))]
pub use nvenc::NvencProvider;

#[cfg(vibeshine_ffmpeg)]
mod ffmpeg;
#[cfg(any(
    vibeshine_ffmpeg,
    all(
        feature = "native-nvenc",
        target_pointer_width = "64",
        any(target_os = "linux", target_os = "windows")
    )
))]
mod hdr_bitstream;
#[cfg(any(target_os = "windows", test))]
mod rgb;
#[cfg(any(
    test,
    all(target_os = "linux", vibeshine_ffmpeg_cuda),
    all(target_os = "windows", vibeshine_ffmpeg),
    all(
        feature = "native-nvenc",
        target_pointer_width = "64",
        any(target_os = "linux", target_os = "windows")
    )
))]
mod rtx_hdr_metadata;
#[cfg(all(
    test,
    any(target_os = "windows", all(target_os = "macos", vibeshine_ffmpeg))
))]
mod test_decode;
#[cfg(all(test, target_os = "windows"))]
mod windows_qualification;

/// The built-in libavcodec routes in Canary preference order.
#[derive(Default)]
pub struct FfmpegProvider {
    backends: Option<&'static [&'static str]>,
}

impl FfmpegProvider {
    /// Select the backend families owned by one provider registration.
    pub fn for_backends(backends: &'static [&'static str]) -> Self {
        Self {
            backends: Some(backends),
        }
    }

    fn includes(&self, id: &str) -> bool {
        self.backends.is_none_or(|backends| backends.contains(&id))
    }
}

#[cfg(not(vibeshine_ffmpeg))]
impl vibeshine_sdk::encoder::EncoderProvider for FfmpegProvider {
    fn enumerate(
        &self,
    ) -> vibeshine_sdk::encoder::EncoderResult<Vec<vibeshine_sdk::encoder::EncoderCandidate>> {
        Ok(Vec::new())
    }

    fn probe(
        &self,
        candidate: &str,
        _config: &vibeshine_sdk::encoder::EncoderConfig,
        context: &vibeshine_sdk::lifecycle::ProviderContext,
    ) -> vibeshine_sdk::encoder::EncoderResult<()> {
        use vibeshine_sdk::encoder::{EncoderError, EncoderErrorKind};
        let reason = if self.includes(candidate) {
            "The FFmpeg encoder libraries are unavailable in this build"
        } else {
            "The provider does not register this encoder"
        };
        let error = EncoderError::new(EncoderErrorKind::Unavailable, reason);
        error.warn(
            context.logger(),
            "encoder.probe",
            "FFmpeg encoder is unavailable",
            "The host can assess other compatible encoders.",
        );
        Err(error)
    }

    fn open(
        &self,
        candidate: &str,
        config: &vibeshine_sdk::encoder::EncoderConfig,
        context: &vibeshine_sdk::lifecycle::ProviderContext,
    ) -> vibeshine_sdk::encoder::EncoderResult<Box<dyn vibeshine_sdk::encoder::EncoderSession>>
    {
        self.probe(candidate, config, context)?;
        unreachable!("unavailable FFmpeg always refuses the operation")
    }
}

#[cfg(all(feature = "updates", target_os = "linux", vibeshine_ffmpeg))]
pub const MODULE: streaming_updates::Module = streaming_updates::Module {
    id: "host.encode",
    contract: "vibe-ffmpeg/1",
    target: streaming_updates::TARGET,
    bundled: env!("CARGO_PKG_VERSION"),
    limit: 32 << 20,
    validate: streaming_updates::library_format,
};

#[cfg(feature = "updates")]
pub fn update_module() -> Option<streaming_updates::Module<'static>> {
    #[cfg(all(target_os = "linux", vibeshine_ffmpeg))]
    {
        Some(MODULE)
    }
    #[cfg(not(all(target_os = "linux", vibeshine_ffmpeg)))]
    {
        None
    }
}
