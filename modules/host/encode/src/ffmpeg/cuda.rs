//! FFmpeg-owned CUDA frames and the scoped conversion into their plane addresses.

use super::{NativeEncoder, NativeHdr, State, codec_error, status};
use crate::linux_cuda::{FfmpegCuda, FfmpegCudaFailure};
use std::ffi::{c_int, c_void};
use std::ptr;
use vibeshine_sdk::encoder::{
    EncoderConfig, EncoderError, EncoderErrorKind, HdrMetadata, RtxHdrSettings,
};
use vibeshine_sdk::logging::Logger;
use vibeshine_sdk::outcome::Decision;
use vibeshine_sdk::stream::dmabuf::DmaBufFrame;

#[repr(C)]
#[derive(Default)]
struct Output {
    context: *mut c_void,
    planes: [u64; 2],
    pitches: [usize; 2],
}

encoder_api! {
    fn vibe_encoder_prepare_cuda(encoder: *mut c_void, output: *mut Output) -> c_int;
    fn vibe_submit_gpu(
        encoder: *mut c_void,
        pts: i64,
        force_key: c_int,
        hdr: *const NativeHdr,
    ) -> c_int;
}

pub(in crate::ffmpeg) struct CudaConvert<'a> {
    pub config: &'a EncoderConfig,
    pub logger: &'a Logger,
    pub pts: i64,
    pub force_key: bool,
    pub hdr: Option<HdrMetadata>,
    pub conversion_hdr: Option<RtxHdrSettings>,
}

pub(in crate::ffmpeg) enum CudaFailure {
    Staged(EncoderError),
    Unsettled(EncoderError),
    Submission(EncoderError),
}

impl From<FfmpegCudaFailure> for CudaFailure {
    fn from(value: FfmpegCudaFailure) -> Self {
        match value {
            FfmpegCudaFailure::Fallback(error) => Self::Staged(error),
            FfmpegCudaFailure::Unsettled(error) => Self::Unsettled(error),
        }
    }
}

impl NativeEncoder {
    pub(in crate::ffmpeg) fn submit_cuda(
        &mut self,
        converter: &mut Option<FfmpegCuda>,
        frame: &DmaBufFrame,
        conversion: CudaConvert<'_>,
        decision: &mut Decision,
    ) -> Result<State<()>, CudaFailure> {
        let output = self.prepare_cuda(converter, conversion.config, conversion.logger)?;
        let planes = std::array::from_fn(|plane| (output.planes[plane], output.pitches[plane]));
        // SAFETY: prepare just allocated these two writable device planes in
        // the same CUDA context. Conversion settles its writes before success.
        let fallback = unsafe {
            converter.as_mut().expect("converter initialized").convert(
                frame,
                planes,
                conversion.config,
                conversion.conversion_hdr,
            )
        }?;
        let hdr = conversion.hdr.map(NativeHdr::from);
        // SAFETY: this submits the converted AVFrame while it is still owned
        // by this encoder. FFmpeg retains its own reference as needed.
        let code = unsafe {
            vibe_submit_gpu(
                self.0.as_ptr(),
                conversion.pts,
                i32::from(conversion.force_key),
                hdr.as_ref().map_or(ptr::null(), ptr::from_ref),
            )
        };
        let state =
            status(code, "CUDA hardware frame submission").map_err(CudaFailure::Submission)?;
        if matches!(state, State::Ready(()))
            && let Some(fallback) = fallback
        {
            *decision = fallback;
        }
        Ok(state)
    }

    pub(in crate::ffmpeg) fn probe_cuda_image(
        &mut self,
        converter: &mut Option<FfmpegCuda>,
        config: &EncoderConfig,
        logger: &Logger,
    ) -> Result<crate::dmabuf_probe::ProbeImage, CudaFailure> {
        self.prepare_cuda(converter, config, logger)?;
        converter
            .as_mut()
            .expect("converter initialized")
            .probe_image(config)
            .map_err(CudaFailure::from)
    }

    fn prepare_cuda(
        &mut self,
        converter: &mut Option<FfmpegCuda>,
        config: &EncoderConfig,
        logger: &Logger,
    ) -> Result<Output, CudaFailure> {
        let mut output = Output::default();
        // SAFETY: the encoder owns its device and frame pool on this worker.
        let code = unsafe { vibe_encoder_prepare_cuda(self.0.as_ptr(), &mut output) };
        if code != 0 {
            return Err(CudaFailure::Staged(codec_error(
                EncoderErrorKind::Unavailable,
                "CUDA input frame allocation",
                code,
            )));
        }
        if converter.is_none() {
            // SAFETY: FFmpeg owns the live CUDA context. The session retires
            // the converter before releasing the encoder on every exit path.
            *converter = Some(
                unsafe { FfmpegCuda::new(output.context, config, logger) }
                    .map_err(CudaFailure::Staged)?,
            );
        }
        Ok(output)
    }
}
