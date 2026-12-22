//! GPU conversion shared by the native and libavcodec NVIDIA encoders.
#![allow(unsafe_code)]

use libloading::Library;
use std::ffi::{c_char, c_int, c_uint, c_void};
use std::path::PathBuf;
use vibeshine_sdk::encoder::{
    BitDepth, Chroma, EncoderConfig, EncoderError as Error, EncoderErrorKind as Kind,
    EncoderResult as Result, RtxHdrSettings,
};
use vibeshine_sdk::logging::{FailureAction, Logger};
use vibeshine_sdk::outcome::Decision;
use vibeshine_sdk::stream::dmabuf::{DmaBufFrame, DmaBufPlane};

#[path = "convert/mod.rs"]
mod convert;
#[cfg(vibeshine_ffmpeg_cuda)]
mod ffmpeg;
mod interop;
mod truehdr;

#[cfg(vibeshine_ffmpeg_cuda)]
pub(super) use ffmpeg::{FfmpegCuda, FfmpegCudaFailure};
#[cfg(feature = "native-nvenc")]
pub(super) use truehdr::permits_neutral;

pub(super) type CudaContext = *mut c_void;
pub(super) type DevicePtr = u64;
pub(super) type CudaResult = c_int;

pub(super) type GetBusId = unsafe extern "C" fn(*mut c_char, c_int, c_int) -> CudaResult;
pub(super) type Allocate =
    unsafe extern "C" fn(*mut DevicePtr, *mut usize, usize, usize, c_uint) -> CudaResult;
pub(super) type Free = unsafe extern "C" fn(DevicePtr) -> CudaResult;
pub(super) type Copy2dFn = unsafe extern "C" fn(*const Copy2d) -> CudaResult;

#[cfg(feature = "native-nvenc")]
pub(super) const CU_MEMORYTYPE_HOST: c_uint = 1;
pub(super) const CU_MEMORYTYPE_DEVICE: c_uint = 2;

#[repr(C)]
pub(super) struct Copy2d {
    pub(super) src_x_in_bytes: usize,
    pub(super) src_y: usize,
    pub(super) src_type: c_uint,
    pub(super) src_host: *const c_void,
    pub(super) src_device: DevicePtr,
    pub(super) src_array: *mut c_void,
    pub(super) src_pitch: usize,
    pub(super) dst_x_in_bytes: usize,
    pub(super) dst_y: usize,
    pub(super) dst_type: c_uint,
    pub(super) dst_host: *mut c_void,
    pub(super) dst_device: DevicePtr,
    pub(super) dst_array: *mut c_void,
    pub(super) dst_pitch: usize,
    pub(super) width_in_bytes: usize,
    pub(super) height: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DmaPath {
    Direct,
    Gl,
    GlP010,
    #[cfg(feature = "native-nvenc")]
    Staged,
}

pub(super) enum GpuFailure {
    Fallback(Error),
    FeatureUnavailable(Error),
    Unsettled(Error),
}

type GpuResult<T> = std::result::Result<T, GpuFailure>;

impl From<Error> for GpuFailure {
    fn from(error: Error) -> Self {
        Self::Fallback(error)
    }
}

pub(super) struct GpuInput {
    kernel: convert::Kernel,
    interop: interop::Interop,
    gl_layout: Option<DmaLayout>,
    p010_fallback: Option<(Error, Decision)>,
    truehdr: truehdr::TrueHdr,
}

#[derive(PartialEq, Eq)]
struct DmaLayout {
    width: u32,
    height: u32,
    fourcc: u32,
    modifier: u64,
    pitch: u32,
    offset: u32,
}

#[derive(Clone, Copy)]
enum ColorMode {
    Source,
    Neutral(RtxHdrSettings),
    Synthesize(RtxHdrSettings),
}

pub(super) struct Conversion<'a> {
    pub(super) frame: &'a DmaBufFrame,
    pub(super) output: (DevicePtr, usize),
    pub(super) config: &'a EncoderConfig,
    pub(super) library: &'a Library,
    pub(super) logger: &'a Logger,
}

impl GpuInput {
    pub(super) fn load(library: &Library, logger: &Logger) -> Result<Self> {
        Ok(Self {
            kernel: convert::Kernel::load(library, logger)?,
            interop: interop::Interop::load(library, logger)?,
            gl_layout: None,
            p010_fallback: None,
            truehdr: truehdr::TrueHdr::default(),
        })
    }

    pub(super) fn update_rtx_hdr(&mut self, enabled: bool) {
        self.truehdr.settings_changed(enabled);
    }

    pub(super) fn retire_rtx_hdr(&mut self) -> GpuResult<()> {
        self.truehdr.retire()
    }

    pub(super) fn prepare(
        &mut self,
        reader: &mut crate::linux_frame::FrameReader,
        conversion: &Conversion<'_>,
        hdr: Option<RtxHdrSettings>,
    ) -> GpuResult<(DmaPath, Option<Decision>)> {
        let Some(settings) = hdr else {
            return self.convert(reader, conversion, ColorMode::Source);
        };
        if settings.enabled && !self.truehdr.waiting_to_retry() {
            match self.convert(reader, conversion, ColorMode::Synthesize(settings)) {
                Ok(output) => {
                    self.truehdr.clear_warning();
                    return Ok(output);
                }
                Err(GpuFailure::Fallback(error) | GpuFailure::FeatureUnavailable(error)) => {
                    self.truehdr.fallback(error);
                }
                Err(error @ GpuFailure::Unsettled(_)) => return Err(error),
            }
        }
        let (path, mut decision) =
            self.convert(reader, conversion, ColorMode::Neutral(settings))?;
        if settings.enabled
            && let Some(neutral) = self.truehdr.neutral_selected(conversion.logger)
        {
            decision = Some(neutral);
        }
        Ok((path, decision))
    }

    fn convert(
        &mut self,
        reader: &mut crate::linux_frame::FrameReader,
        conversion: &Conversion<'_>,
        mode: ColorMode,
    ) -> GpuResult<(DmaPath, Option<Decision>)> {
        let Conversion {
            frame,
            output,
            config,
            library,
            logger,
        } = conversion;
        let [plane] = frame.planes.as_slice() else {
            return Err(Error::new(
                Kind::Unsupported,
                "CUDA RGB conversion requires one DMA-BUF plane",
            )
            .into());
        };
        let layout = DmaLayout {
            width: frame.width,
            height: frame.height,
            fourcc: frame.fourcc,
            modifier: frame.modifier,
            pitch: plane.pitch,
            offset: plane.offset,
        };
        let synthesizing = matches!(mode, ColorMode::Synthesize(_));
        let prefer_gl = self.gl_layout.as_ref() == Some(&layout);

        // An inability to prove completion must keep ownership independently
        // of the caller's frame. Every settled path releases these duplicates.
        let lease = duplicate_frame(frame)?;
        let mut image = reader.import_gpu_image(&lease)?;
        let mut p010_failure = None;
        if config.chroma == Chroma::Yuv420 && config.bit_depth == BitDepth::Ten {
            match self.convert_p010(&mut image, conversion, mode, &mut p010_failure) {
                Ok(path) => {
                    let decision = self.selected_p010_fallback(p010_failure, logger);
                    return Ok((path, decision));
                }
                Err(GpuFailure::Fallback(error)) => {
                    p010_failure = Some(error);
                }
                Err(error) => {
                    if matches!(error, GpuFailure::Unsettled(_)) {
                        std::mem::forget(image);
                        std::mem::forget(lease);
                    }
                    return Err(error);
                }
            }
        }
        let mut apply = |input: interop::Array| {
            let array = convert::Input {
                array: input.handle,
                swizzle_bgr: input.swizzle_bgr,
                width: frame.width,
                height: frame.height,
            };
            let output = convert::Output {
                pointer: output.0,
                pitch: output.1,
            };
            let result = match mode {
                ColorMode::Source => {
                    self.kernel
                        .launch_with_gamma(array, output, config, frame.gamma_lut.as_ref())
                }
                ColorMode::Neutral(settings) => self.kernel.launch_neutral_sdr_to_pq_with_gamma(
                    array,
                    output,
                    config,
                    settings.sdr_brightness,
                    frame.gamma_lut.as_ref(),
                ),
                ColorMode::Synthesize(settings) => {
                    let packed = self
                        .truehdr
                        .apply(library, input, frame, settings, logger)?;
                    self.kernel.launch_packed_pq(packed, output, config)
                }
            };
            result.map_err(|error| match error {
                convert::LaunchFailure::Unavailable(error) if synthesizing => {
                    GpuFailure::FeatureUnavailable(error)
                }
                convert::LaunchFailure::Unavailable(error) => GpuFailure::Fallback(error),
                convert::LaunchFailure::Unsettled(error) => GpuFailure::Unsettled(error),
            })
        };

        let direct = |image: &crate::linux_frame::GpuImage<'_, '_>,
                      apply: &mut dyn FnMut(interop::Array) -> GpuResult<()>| {
            // SAFETY: the image borrows its retained source. Its CUDA read
            // stays in the current context until completion or quarantine.
            unsafe {
                self.interop
                    .with_image(image.image(), frame.width, frame.height, apply)
            }
            .map(|()| DmaPath::Direct)
        };
        let gl = |image: &mut crate::linux_frame::GpuImage<'_, '_>,
                  apply: &mut dyn FnMut(interop::Array) -> GpuResult<()>| {
            let texture = if synthesizing {
                image.materialize_rgba8()?
            } else {
                image.materialize()?
            };
            // SAFETY: the draw settles its source reads and this guard owns
            // the texture and current EGL context throughout CUDA access.
            let result = unsafe {
                self.interop
                    .with_gl_texture(texture, frame.width, frame.height, &mut *apply)
            };
            let result = try_alternative(result, || {
                let texture_image = image.texture_image()?;
                // SAFETY: the owned GL texture backs this EGL view through
                // the entire CUDA mapping.
                unsafe {
                    self.interop
                        .with_image(texture_image, frame.width, frame.height, apply)
                }
            });
            result.map(|()| DmaPath::Gl)
        };
        let result = if synthesizing {
            // NvVFX consumes calibrated RGBA8. Other paths grade the input
            // explicitly in CUDA and can use either GPU import.
            gl(&mut image, &mut apply)
        } else if prefer_gl {
            let first = gl(&mut image, &mut apply);
            try_alternative(first, || direct(&image, &mut apply))
        } else {
            let first = direct(&image, &mut apply);
            try_alternative(first, || gl(&mut image, &mut apply))
        };
        match &result {
            Ok(DmaPath::Gl) if !synthesizing => self.gl_layout = Some(layout),
            Ok(DmaPath::Direct) => self.gl_layout = None,
            _ => (),
        }
        if matches!(result, Err(GpuFailure::Unsettled(_))) {
            // The enclosing Device keeps the EGL reader and CUDA context.
            // Keep the specific imported frame and its descriptors with them.
            std::mem::forget(image);
            std::mem::forget(lease);
        }
        result.map(|path| {
            let decision = self.selected_p010_fallback(p010_failure, logger);
            (path, decision)
        })
    }

    fn convert_p010(
        &mut self,
        image: &mut crate::linux_frame::GpuImage<'_, '_>,
        conversion: &Conversion<'_>,
        mode: ColorMode,
        p010_failure: &mut Option<Error>,
    ) -> GpuResult<DmaPath> {
        let config = conversion.config;
        let frame = conversion.frame;
        let output = convert::Output {
            pointer: conversion.output.0,
            pitch: conversion.output.1,
        };
        if let ColorMode::Synthesize(settings) = mode {
            let (calibrated, upload) = image
                .prepare_nvenc_p010_effect(config)
                .map_err(gl_failure)?;
            // SAFETY: The GL owner retains the settled calibrated input until
            // NvVFX finishes reading it or the retiring device is quarantined.
            let packed = unsafe {
                self.interop
                    .with_gl_texture(calibrated, frame.width, frame.height, |array| {
                        self.truehdr.apply(
                            conversion.library,
                            array,
                            frame,
                            settings,
                            conversion.logger,
                        )
                    })
            }?;
            let rendered = (|| {
                // SAFETY: NvVFX owns the complete packed source. GL owns the
                // PBO until this mapped copy has finished and unmapped.
                unsafe { self.interop.copy_pq_to_gl_buffer(upload, &packed) }?;
                let textures = image.render_nvenc_p010_effect(config).map_err(gl_failure)?;
                self.transfer_p010(textures, output, config)
            })();
            return match rendered {
                Ok(()) => Ok(DmaPath::GlP010),
                Err(GpuFailure::Fallback(error)) => {
                    self.kernel
                        .launch_packed_pq(
                            packed,
                            convert::Output {
                                pointer: conversion.output.0,
                                pitch: conversion.output.1,
                            },
                            config,
                        )
                        .map_err(cuda_failure)?;
                    *p010_failure = Some(error);
                    Ok(DmaPath::Gl)
                }
                Err(error) => Err(error),
            };
        }
        let neutral_white_nits = match mode {
            ColorMode::Neutral(settings) => Some(100.0 + f32::from(settings.sdr_brightness)),
            _ => None,
        };
        let textures = image
            .render_nvenc_p010(config, neutral_white_nits)
            .map_err(gl_failure)?;
        self.transfer_p010(textures, output, config)?;
        Ok(DmaPath::GlP010)
    }

    fn transfer_p010(
        &self,
        textures: [u32; 2],
        output: convert::Output,
        config: &EncoderConfig,
    ) -> GpuResult<()> {
        let extent = [config.width, config.height];
        // SAFETY: The source guard retains both settled GL planes and their
        // current context. transfer_p010 settles CUDA reads before unmapping.
        unsafe {
            self.interop.with_gl_p010(textures, extent, |planes| {
                self.kernel
                    .transfer_p010(planes, output, extent)
                    .map_err(cuda_failure)
            })
        }
    }

    fn selected_p010_fallback(
        &mut self,
        error: Option<Error>,
        logger: &Logger,
    ) -> Option<Decision> {
        let Some(error) = error else {
            self.p010_fallback = None;
            return None;
        };
        if let Some((cause, decision)) = &self.p010_fallback
            && *cause == error
        {
            return Some(decision.clone());
        }
        let decision = Decision::explained(
            logger,
            error.warning(
                "encoder.nvenc.p010",
                FailureAction::UseFallback,
                "OpenGL P010 color conversion is unavailable",
                "CUDA color conversion retains the negotiated P010 format.",
            ),
        );
        self.p010_fallback = Some((error, decision.clone()));
        Some(decision)
    }
}

fn gl_failure(error: Error) -> GpuFailure {
    if error.kind() == Kind::Interrupted {
        GpuFailure::Unsettled(error)
    } else {
        GpuFailure::Fallback(error)
    }
}

fn cuda_failure(error: convert::LaunchFailure) -> GpuFailure {
    match error {
        convert::LaunchFailure::Unavailable(error) => GpuFailure::Fallback(error),
        convert::LaunchFailure::Unsettled(error) => GpuFailure::Unsettled(error),
    }
}

fn try_alternative<T>(result: GpuResult<T>, next: impl FnOnce() -> GpuResult<T>) -> GpuResult<T> {
    match result {
        Err(GpuFailure::Fallback(_)) => next(),
        result => result,
    }
}

fn duplicate_frame(frame: &DmaBufFrame) -> Result<DmaBufFrame> {
    let planes = frame
        .planes
        .iter()
        .map(|plane| {
            Ok(DmaBufPlane {
                dma_buf: plane.dma_buf.try_clone()?,
                acquire_fence: plane
                    .acquire_fence
                    .as_ref()
                    .map(|fence| fence.try_clone())
                    .transpose()?,
                pitch: plane.pitch,
                offset: plane.offset,
            })
        })
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|_| {
            Error::new(
                Kind::Unavailable,
                "Could not retain the DMA-BUF descriptors through CUDA conversion",
            )
        })?;
    Ok(DmaBufFrame {
        width: frame.width,
        height: frame.height,
        fourcc: frame.fourcc,
        modifier: frame.modifier,
        sequence: frame.sequence,
        timestamp_ns: frame.timestamp_ns,
        color: frame.color,
        gamma_lut: frame.gamma_lut.clone(),
        planes,
    })
}

pub(super) fn status(code: CudaResult, reason: &'static str) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(Error::new(Kind::Unavailable, reason))
    }
}

pub(super) fn bus_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 12
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            4 | 7 => *byte == b':',
            10 => *byte == b'.',
            _ => byte.is_ascii_hexdigit(),
        })
}

pub(super) fn render_node_for_device(get_bus_id: GetBusId, device: c_int) -> Result<PathBuf> {
    let mut address = [0u8; 16];
    // SAFETY: The loaded CUDA function writes within this bounded buffer.
    unsafe {
        status(
            get_bus_id(address.as_mut_ptr().cast(), address.len() as c_int, device),
            "CUDA could not identify the selected PCI adapter",
        )?;
    }
    let address = address.split(|byte| *byte == 0).next().unwrap_or_default();
    let pci = std::str::from_utf8(address)
        .ok()
        .filter(|value| bus_id(value))
        .ok_or_else(|| {
            Error::new(
                Kind::Unavailable,
                "CUDA did not report a recognizable PCI address for the selected adapter",
            )
        })?;
    crate::linux_frame::render_node(Some(&format!("pci:{pci}")))
}

fn symbol<T: Copy>(library: &Library, name: &[u8]) -> Result<T> {
    // SAFETY: Each caller requests the CUDA driver ABI for the named symbol.
    unsafe { library.get::<T>(name) }
        .map(|value| *value)
        .map_err(|_| {
            Error::new(
                Kind::Unavailable,
                "The NVIDIA driver is missing a required CUDA entry point",
            )
        })
}
