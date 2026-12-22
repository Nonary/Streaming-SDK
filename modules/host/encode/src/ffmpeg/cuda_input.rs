//! Linux DMA-BUF conversion for the explicit FFmpeg NVENC encoder.

use super::{
    EncoderConfig, EncoderError, EncoderErrorKind, EncoderResult, PictureHdr, Session, State, ffi,
};
use crate::linux_cuda::{FfmpegCuda, FfmpegCudaFailure};
use std::time::Instant;
use vibeshine_sdk::encoder::{ColorInfo, ColorSpace, RtxHdrSettings, TuningValue};
use vibeshine_sdk::lifecycle::CleanupFailure;
use vibeshine_sdk::outcome::Decision;
use vibeshine_sdk::stream::dmabuf::DmaBufFrame;

pub(super) struct LegacyCuda {
    converter: Option<FfmpegCuda>,
    settings: RtxHdrSettings,
    accepts_sdr_in_hdr: bool,
}

impl LegacyCuda {
    pub(super) fn new(config: &EncoderConfig, settings: RtxHdrSettings) -> Self {
        Self {
            converter: None,
            settings,
            accepts_sdr_in_hdr: settings.enabled
                || config.tuning.get("rtx_hdr") == Some(&TuningValue::Bool(true)),
        }
    }
}

impl Session {
    pub(super) fn probe_legacy_cuda_image(
        &mut self,
    ) -> EncoderResult<crate::dmabuf_probe::ProbeImage> {
        let encoder = self.native.as_mut().ok_or_else(|| {
            EncoderError::new(EncoderErrorKind::Interrupted, "The encoder was closed")
        })?;
        let legacy = self
            .legacy_cuda
            .as_mut()
            .expect("legacy CUDA route selected");
        match encoder.probe_cuda_image(&mut legacy.converter, &self.config, &self.logger) {
            Ok(image) => Ok(image),
            Err(ffi::CudaFailure::Unsettled(error)) => {
                self.quarantine_legacy_cuda(&error);
                Err(error)
            }
            Err(ffi::CudaFailure::Staged(error) | ffi::CudaFailure::Submission(error)) => {
                Err(crate::dmabuf_probe::inconclusive(error.reason()))
            }
        }
    }

    pub(super) fn submit_legacy_cuda(
        &mut self,
        frame: &DmaBufFrame,
        source: Option<ColorInfo>,
        require_hardware_input: bool,
        decision: &mut Decision,
    ) -> EncoderResult<(State<()>, PictureHdr)> {
        let source_color = source.unwrap_or_else(ffi::default_source);
        let legacy = self
            .legacy_cuda
            .as_ref()
            .expect("legacy CUDA route selected");
        let conversion_hdr = (legacy.accepts_sdr_in_hdr
            && source.is_some_and(|color| color.space == ColorSpace::Srgb)
            && self.config.color.space == ColorSpace::Bt2020Pq)
            .then_some(legacy.settings);
        if conversion_hdr.is_none() {
            self.check_color(source_color)?;
        }
        let picture = self.picture_hdr(source_color.hdr, conversion_hdr.is_some());
        let force_key = self.request_picture_keyframe(picture);
        let conversion = ffi::CudaConvert {
            config: &self.config,
            logger: &self.logger,
            pts: self.next_pts,
            force_key,
            hdr: picture.metadata,
            conversion_hdr,
        };
        let encoder = self.native.as_mut().ok_or_else(|| {
            EncoderError::new(EncoderErrorKind::Interrupted, "The encoder was closed")
        })?;
        let legacy = self
            .legacy_cuda
            .as_mut()
            .expect("legacy CUDA route selected");
        let state = match encoder.submit_cuda(&mut legacy.converter, frame, conversion, decision) {
            Ok(state) => {
                self.dma_fallback = None;
                Ok(state)
            }
            Err(ffi::CudaFailure::Submission(error)) => Err(error),
            Err(ffi::CudaFailure::Unsettled(error)) => {
                self.quarantine_legacy_cuda(&error);
                Err(error)
            }
            Err(ffi::CudaFailure::Staged(error)) if require_hardware_input => Err(error
                .with_requirement("Submit the DMA-BUF through the selected CUDA hardware route")),
            Err(ffi::CudaFailure::Staged(error)) => {
                self.warn_dma_fallback(&error, decision);
                let frame = if let Some(settings) = conversion_hdr {
                    self.ensure_dmabuf_reader()?;
                    let white = 100.0 + f32::from(settings.sdr_brightness);
                    self.importer
                        .as_mut()
                        .expect("reader opened above")
                        .read_for_nvenc(frame, &self.config, Some(white))?
                } else {
                    self.read_dma_buf(frame, source, decision)?
                };
                self.submit_cpu_with_hdr(&frame, force_key, picture.metadata)
            }
        }?;
        Ok((state, picture))
    }

    pub(super) fn apply_legacy_cuda_rtx_hdr(
        &mut self,
        settings: RtxHdrSettings,
    ) -> EncoderResult<bool> {
        let Some(legacy) = &mut self.legacy_cuda else {
            return Ok(false);
        };
        if settings.enabled && self.config.color.space != ColorSpace::Bt2020Pq {
            return Ok(false);
        }
        settings.validate()?;
        legacy.settings = settings;
        legacy.accepts_sdr_in_hdr |= settings.enabled;
        if let Some(converter) = &mut legacy.converter {
            converter.update_rtx_hdr(settings.enabled);
        }
        self.synthesized_hdr.update(settings, Instant::now());
        self.rtx_hdr_requested = settings.enabled;
        self.rtx_hdr_warning_seen = false;
        Ok(true)
    }

    pub(super) fn retire_legacy_cuda(&mut self) {
        let Some(mut legacy) = self.legacy_cuda.take() else {
            return;
        };
        if let Some(converter) = &mut legacy.converter {
            match converter.retire() {
                Ok(()) => (),
                Err(FfmpegCudaFailure::Fallback(error)) => {
                    CleanupFailure::new(error.reason()).warn(
                        &self.logger,
                        "FFmpeg CUDA converter cleanup failed",
                        "Independent encoder cleanup continues.",
                    );
                }
                Err(FfmpegCudaFailure::Unsettled(error)) => {
                    self.legacy_cuda = Some(legacy);
                    self.quarantine_legacy_cuda(&error);
                }
            }
        }
    }

    fn quarantine_legacy_cuda(&mut self, error: &EncoderError) {
        let mut failure = CleanupFailure::new(error.reason());
        if let Some(audit) = error.audit_id() {
            failure = failure.with_audit_id(audit);
        }
        failure.warn(
            &self.logger,
            "FFmpeg CUDA resource retirement could not be verified",
            "The retiring encoder keeps its GPU buffers alive. The host can start a replacement.",
        );
        // The converter holds uncertain capture imports. The AVFrame may
        // still be a transfer destination and owns the CUDA context.
        std::mem::forget(self.legacy_cuda.take());
        std::mem::forget(self.native.take());
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.retire_legacy_cuda();
    }
}
