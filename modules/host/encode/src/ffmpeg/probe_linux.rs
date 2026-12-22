//! Qualify DMA-BUF against the device owned by the opened FFmpeg encoder.

use super::EncoderFrame;
use super::{
    Backend, EncoderError, EncoderErrorKind, EncoderResult, ProviderContext, Session, unsupported,
};

impl Session {
    pub(super) fn probe_linux_dmabuf(&mut self, context: &ProviderContext) -> EncoderResult<()> {
        if context.cancellation().is_cancelled() {
            return Err(EncoderError::new(
                EncoderErrorKind::Interrupted,
                "DMA-BUF qualification was cancelled before allocating a sample",
            ));
        }
        // Direct hardware support is a compile-time fact. A format or device
        // the producer cannot demonstrate stays inconclusive at runtime.
        match self.backend {
            #[cfg(vibeshine_ffmpeg_cuda)]
            Backend::Nvenc => {
                let image = self.probe_legacy_cuda_image()?;
                self.probe_input_frames(context, |sequence| {
                    image.frame(sequence, sequence).map(EncoderFrame::DmaBuf)
                })
            }
            #[cfg(vibeshine_ffmpeg_vaapi_dma)]
            Backend::Vaapi => self.probe_drm_dmabuf(context),
            #[cfg(vibeshine_ffmpeg_vulkan_dma)]
            Backend::Vulkan => self.probe_drm_dmabuf(context),
            Backend::Software => self.probe_software_dmabuf(context),
            _ => Err(unsupported(
                "The selected Linux FFmpeg hardware encoder has no direct DMA-BUF input route",
            )),
        }
    }

    fn probe_software_dmabuf(&mut self, context: &ProviderContext) -> EncoderResult<()> {
        use crate::dmabuf_probe::ProbeImage;
        use crate::linux_frame::{FrameReader, render_node};

        // Match the node selection used by software frame readback. A failure
        // to create a representative lease does not establish that all real
        // capture leases would fail, so keep the inventory incomplete.
        let selected = self
            .config
            .adapter
            .as_deref()
            .filter(|adapter| !adapter.bytes().all(|byte| byte.is_ascii_digit()));
        let node = render_node(selected)
            .map_err(|error| EncoderError::new(EncoderErrorKind::Interrupted, error.reason()))?;
        let (width, height) = (self.config.width.min(128), self.config.height.min(128));
        let image = ProbeImage::new(
            &node,
            width,
            height,
            self.config.color,
            self.config.bit_depth,
        )
        .or_else(|gbm_error| {
            FrameReader::open(&node, &self.logger)
                .and_then(|reader| {
                    reader.probe_image(width, height, self.config.color, self.config.bit_depth)
                })
                .map_err(|_| gbm_error)
        })?;
        self.probe_input_frames(context, |sequence| {
            image.frame(sequence, sequence).map(EncoderFrame::DmaBuf)
        })
        .map_err(|error| {
            // A failed representative export is not a complete inventory of
            // possible producer formats and modifiers.
            EncoderError::new(EncoderErrorKind::Interrupted, error.reason())
        })
    }

    #[cfg(vibeshine_ffmpeg_dma)]
    fn probe_drm_dmabuf(&mut self, context: &ProviderContext) -> EncoderResult<()> {
        use crate::dmabuf_probe::ProbeImage;
        use crate::linux_frame::FrameReader;

        let node = self.native()?.probe_render_node()?;
        let config = &self.config;
        let (width, height) = (config.width.min(128), config.height.min(128));
        let image = ProbeImage::new(&node, width, height, config.color, config.bit_depth).or_else(
            |gbm_error| {
                FrameReader::open(&node, &self.logger)
                    .and_then(|reader| {
                        reader.probe_image(width, height, config.color, config.bit_depth)
                    })
                    .map_err(|_| gbm_error)
            },
        )?;
        self.probe_input_frames(context, |sequence| {
            image.frame(sequence, sequence).map(EncoderFrame::DmaBuf)
        })
    }
}
