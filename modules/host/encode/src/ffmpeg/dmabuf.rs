//! Native DMA-BUF frame transfer. The C bridge duplicates the descriptors before
//! queuing GPU work and retains the allocation through verified completion.
#![allow(unsafe_code)]

use super::{NativeEncoder, NativeHdr, State, color_triplet, default_source, status};
use crate::ffmpeg::backend::unsupported;
use crate::ffmpeg::input::wait_fences;
use std::ffi::{c_int, c_void};
use std::os::fd::AsRawFd;
use std::ptr;
use std::time::Duration;
use vibeshine_sdk::encoder::{ColorInfo, ColorRange, ColorSpace, EncoderResult, HdrMetadata};
use vibeshine_sdk::lifecycle::{CleanupFailure, CleanupResult};
use vibeshine_sdk::logging::Logger;
use vibeshine_sdk::stream::dmabuf::DmaBufFrame;

const NATIVE_INCOMPATIBLE: c_int = 3;
const NATIVE_PENDING_RETIREMENT: c_int = 4;

#[repr(C)]
#[derive(Clone, Copy)]
struct NativePlane {
    fd: c_int,
    pitch: u32,
    offset: u32,
}

impl NativePlane {
    const EMPTY: Self = Self {
        fd: -1,
        pitch: 0,
        offset: 0,
    };
}

#[cfg(all(target_os = "linux", vibeshine_ffmpeg_vaapi_dma))]
#[repr(C)]
#[derive(Clone, Copy)]
struct NativeVaapiPlane {
    fourcc: u32,
    width: u32,
    height: u32,
    planes: u32,
    modifier: u64,
    plane: [NativePlane; 4],
}

#[cfg(all(target_os = "linux", vibeshine_ffmpeg_vaapi_dma))]
pub(in crate::ffmpeg) struct VaapiOutput(pub [DmaBufFrame; 2]);

#[repr(C)]
struct NativeInput {
    width: u32,
    height: u32,
    fourcc: u32,
    planes: u32,
    modifier: u64,
    plane: [NativePlane; 4],
    matrix: c_int,
    primaries: c_int,
    transfer: c_int,
    full: c_int,
}

encoder_api! {
    fn vibe_encoder_submit_dma(
        encoder: *mut c_void,
        input: *const NativeInput,
        pts: i64,
        force_key: c_int,
        hdr: *const NativeHdr,
        cleanup_status: *mut c_int,
    ) -> c_int;
    fn vibe_encoder_stop_dma(encoder: *mut c_void) -> c_int;
    #[cfg(all(target_os = "linux", vibeshine_ffmpeg_vaapi_dma))]
    fn vibe_encoder_prepare_vaapi_lut(encoder: *mut c_void, planes: *mut NativeVaapiPlane)
    -> c_int;
    #[cfg(all(target_os = "linux", vibeshine_ffmpeg_vaapi_dma))]
    fn vibe_submit_gpu(
        encoder: *mut c_void,
        pts: i64,
        force_key: c_int,
        hdr: *const NativeHdr,
    ) -> c_int;
}

pub(in crate::ffmpeg) enum DmaSubmission {
    Converted(State<()>),
    Incompatible,
}

pub(in crate::ffmpeg) struct DmaMetadata {
    pub source: Option<ColorInfo>,
    pub output: ColorInfo,
    pub pts: i64,
    pub keyframe: bool,
    pub hdr: Option<HdrMetadata>,
}

impl NativeEncoder {
    #[cfg(all(target_os = "linux", vibeshine_ffmpeg_vaapi_dma))]
    pub(in crate::ffmpeg) fn prepare_vaapi_lut(&mut self) -> EncoderResult<Option<VaapiOutput>> {
        use std::os::fd::{FromRawFd, OwnedFd};
        use vibeshine_sdk::stream::dmabuf::{DmaBufPlane, FrameColor};

        let mut targets = [NativeVaapiPlane {
            fourcc: 0,
            width: 0,
            height: 0,
            planes: 0,
            modifier: 0,
            plane: [NativePlane::EMPTY; 4],
        }; 2];
        // The bridge transfers fresh duplicated plane descriptors on success
        // and retires all partial duplicates before returning any error.
        match unsafe { vibe_encoder_prepare_vaapi_lut(self.0.as_ptr(), targets.as_mut_ptr()) } {
            NATIVE_INCOMPATIBLE => Ok(None),
            0 => Ok(Some(VaapiOutput(targets.map(|target| {
                DmaBufFrame {
                    width: target.width,
                    height: target.height,
                    fourcc: target.fourcc,
                    modifier: target.modifier,
                    sequence: 0,
                    timestamp_ns: 0,
                    color: FrameColor::Unknown,
                    gamma_lut: None,
                    planes: target
                        .plane
                        .iter()
                        .take(target.planes as usize)
                        .map(|plane| DmaBufPlane {
                            dma_buf: unsafe { OwnedFd::from_raw_fd(plane.fd) },
                            acquire_fence: None,
                            pitch: plane.pitch,
                            offset: plane.offset,
                        })
                        .collect(),
                }
            })))),
            code => Err(super::codec_error(
                vibeshine_sdk::encoder::EncoderErrorKind::Failed,
                "VA-API LUT target export",
                code,
            )),
        }
    }

    #[cfg(all(target_os = "linux", vibeshine_ffmpeg_vaapi_dma))]
    pub(in crate::ffmpeg) fn submit_vaapi_lut(
        &mut self,
        metadata: DmaMetadata,
    ) -> EncoderResult<State<()>> {
        let hdr = metadata.hdr.map(NativeHdr::from);
        // The caller finished the GPU draw against this prepared FFmpeg
        // frame before submitting it to libavcodec.
        status(
            unsafe {
                vibe_submit_gpu(
                    self.0.as_ptr(),
                    metadata.pts,
                    i32::from(metadata.keyframe),
                    hdr.as_ref().map_or(ptr::null(), ptr::from_ref),
                )
            },
            "calibrated VA-API submission",
        )
    }

    pub(in crate::ffmpeg) fn submit_dmabuf(
        &mut self,
        frame: &DmaBufFrame,
        metadata: DmaMetadata,
        logger: &Logger,
    ) -> EncoderResult<DmaSubmission> {
        let rgb = !matches!(&frame.fourcc.to_le_bytes(), b"NV12" | b"P010");
        let color = metadata.source.unwrap_or_else(|| {
            if rgb {
                default_source()
            } else {
                metadata.output
            }
        });
        if (color.space == ColorSpace::Bt2020Pq) != (metadata.output.space == ColorSpace::Bt2020Pq)
        {
            return Err(unsupported(
                "The DMA-BUF transfer function needs conversion before encoding",
            )
            .with_requirement("Preserve the negotiated output transfer function"));
        }
        if frame.planes.len() > 4 {
            return Ok(DmaSubmission::Incompatible);
        }
        wait_fences(frame)?;
        let (matrix, primaries, transfer) = color_triplet(color.space);
        let mut input = NativeInput {
            width: frame.width,
            height: frame.height,
            fourcc: frame.fourcc,
            planes: frame.planes.len() as u32,
            modifier: frame.modifier,
            plane: [NativePlane::EMPTY; 4],
            matrix: if rgb { 0 } else { matrix }, // ISO H.273 identity for packed RGB.
            primaries,
            transfer,
            full: i32::from(rgb || color.range == ColorRange::Full),
        };
        for (target, plane) in input.plane.iter_mut().zip(&frame.planes) {
            *target = NativePlane {
                fd: plane.dma_buf.as_raw_fd(),
                pitch: plane.pitch,
                offset: plane.offset,
            };
        }
        let hdr = metadata.hdr.map(NativeHdr::from);
        let mut cleanup_status = 0;
        // The original descriptors stay open through FFI; any work that
        // outlives the call owns duplicates through the native frame.
        let code = unsafe {
            vibe_encoder_submit_dma(
                self.0.as_ptr(),
                &input,
                metadata.pts,
                i32::from(metadata.keyframe),
                hdr.as_ref().map_or(ptr::null(), ptr::from_ref),
                &mut cleanup_status,
            )
        };
        if cleanup_status != 0 {
            CleanupFailure::new("The VA-API driver could not destroy an intermediate resource")
                .warn(
                    logger,
                    "DMA-BUF resource release failed",
                    "The encoder preserves the submission result and continues independent cleanup.",
                );
        }
        match code {
            NATIVE_INCOMPATIBLE => Ok(DmaSubmission::Incompatible),
            code => status(code, "GPU DMA-BUF submission").map(DmaSubmission::Converted),
        }
    }

    pub(in crate::ffmpeg) fn stop_dmabuf(&mut self, logger: &Logger) -> CleanupResult {
        let mut code = unsafe { vibe_encoder_stop_dma(self.0.as_ptr()) };
        if code == NATIVE_PENDING_RETIREMENT {
            CleanupFailure::new("The GPU has not confirmed completion of its source read").warn(
                logger,
                "DMA-BUF retirement is waiting for the driver",
                "The retiring encoder retains its capture lease while the host continues teardown.",
            );
            while code == NATIVE_PENDING_RETIREMENT {
                std::thread::sleep(Duration::from_millis(20));
                code = unsafe { vibe_encoder_stop_dma(self.0.as_ptr()) };
            }
        }
        if code == 0 {
            Ok(())
        } else {
            Err(CleanupFailure::new(
                "The GPU driver reported a video-processing resource release failure",
            ))
        }
    }
}
