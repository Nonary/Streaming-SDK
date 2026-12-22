use super::bindings::*;
use super::{Error, Kind, Result};
use libloading::Library;
use std::ffi::{CString, c_char, c_int, c_uint, c_void};
use std::path::Path;
use std::ptr::null_mut;
use vibeshine_sdk::encoder::{
    BitDepth, ColorSpace, CpuFrame, EncoderConfig, FrameKind, PixelFormat, RtxHdrSettings,
};
use vibeshine_sdk::logging::{FailureAction, Logger};
use vibeshine_sdk::outcome::Decision;
use vibeshine_sdk::stream::dmabuf::{DmaBufFrame, FrameColor};

use crate::linux_cuda::{
    Allocate, CU_MEMORYTYPE_DEVICE, CU_MEMORYTYPE_HOST, Conversion, Copy2d, Copy2dFn, CudaContext,
    CudaResult, DevicePtr, DmaPath, Free, GetBusId, GpuFailure, GpuInput, bus_id, permits_neutral,
    render_node_for_device, status,
};

#[cfg(test)]
#[path = "linux/qualification.rs"]
mod qualification;

type Init = unsafe extern "C" fn(c_uint) -> CudaResult;
type GetDevice = unsafe extern "C" fn(*mut c_int, c_int) -> CudaResult;
type GetDeviceByBusId = unsafe extern "C" fn(*mut c_int, *const c_char) -> CudaResult;
type CreateContext = unsafe extern "C" fn(*mut CudaContext, c_uint, c_int) -> CudaResult;
type DestroyContext = unsafe extern "C" fn(CudaContext) -> CudaResult;

pub(crate) struct Device {
    library: Option<Library>,
    context: CudaContext,
    destroy_context: DestroyContext,
    allocate: Allocate,
    free: Free,
    copy: Copy2dFn,
    pointer: DevicePtr,
    pitch: usize,
    reader: Option<crate::linux_frame::FrameReader>,
    gpu: Option<std::result::Result<GpuInput, Error>>,
    route: Option<DmaPath>,
    staging: Option<StagingFallback>,
    poisoned: bool,
    logger: Logger,
}

struct StagingFallback {
    cause: Error,
    neutral: bool,
    decision: Decision,
}

fn layout(pixel: PixelFormat, height: usize) -> ([usize; 3], usize) {
    let sample_bytes = if matches!(pixel, PixelFormat::P010 | PixelFormat::I444P10) {
        2
    } else {
        1
    };
    let rows = if matches!(pixel, PixelFormat::I444 | PixelFormat::I444P10) {
        [height, height, height]
    } else {
        [height, height / 2, 0]
    };
    (rows, sample_bytes)
}

fn sysfs_bus_id(render: &Path) -> Option<String> {
    let node = render.file_name()?.to_str()?;
    let index = node.strip_prefix("renderD")?;
    if render.parent() != Some(Path::new("/dev/dri"))
        || index.is_empty()
        || !index.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let device = Path::new("/sys/class/drm")
        .join(node)
        .join("device")
        .canonicalize()
        .ok()?;
    let name = device.file_name()?.to_str()?;
    bus_id(name).then(|| name.to_owned())
}

fn selected_bus(configured: &str) -> Option<String> {
    if let Some(pci) = configured.strip_prefix("pci:") {
        return bus_id(pci).then(|| pci.to_owned());
    }
    sysfs_bus_id(Path::new(configured))
}

impl Device {
    #[cfg(test)]
    pub(crate) fn driver_for_test(&self) -> &Library {
        self.library.as_ref().expect("live CUDA test device")
    }

    pub(crate) fn open(
        config: &EncoderConfig,
        logger: &vibeshine_sdk::logging::Logger,
    ) -> Result<Self> {
        let hdr = RtxHdrSettings::from_tuning(&config.tuning)?;
        if hdr.enabled && !supports_rtx_hdr(config) {
            let _ = incompatible_rtx_hdr(logger);
        }
        // SAFETY: the driver is loaded from the platform's NVIDIA SONAME.
        let library = unsafe { Library::new("libcuda.so.1") }
            .map_err(|_| Error::new(Kind::Unavailable, "The NVIDIA CUDA driver could not load"))?;
        let init: Init = super::symbol(&library, b"cuInit\0")?;
        let get_device: GetDevice = super::symbol(&library, b"cuDeviceGet\0")?;
        let get_device_by_bus_id: GetDeviceByBusId =
            super::symbol(&library, b"cuDeviceGetByPCIBusId\0")?;
        let get_bus_id: GetBusId = super::symbol(&library, b"cuDeviceGetPCIBusId\0")?;
        let create_context: CreateContext = super::symbol(&library, b"cuCtxCreate_v2\0")?;
        let destroy_context: DestroyContext = super::symbol(&library, b"cuCtxDestroy_v2\0")?;
        let allocate = super::symbol(&library, b"cuMemAllocPitch_v2\0")?;
        let free = super::symbol(&library, b"cuMemFree_v2\0")?;
        let copy = super::symbol(&library, b"cuMemcpy2D_v2\0")?;
        // SAFETY: all function signatures match the CUDA Driver API. Pointer arguments
        // address initialized values that live through their respective calls.
        unsafe { status(init(0), "CUDA could not initialize on this account")? };
        let mut selected = 0;
        let granted = std::env::var("VIBESHINE_RENDER_NODE").ok();
        let chosen = config.adapter.as_deref().or(granted.as_deref());
        if let Some(chosen) = chosen {
            let bus = selected_bus(chosen).ok_or_else(|| {
                Error::new(
                    Kind::Unsupported,
                    "The requested adapter is not a recognized PCI or DRM render device",
                )
            })?;
            if let Some(granted) = granted
                && !selected_bus(&granted).is_some_and(|allowed| allowed.eq_ignore_ascii_case(&bus))
            {
                return Err(Error::new(
                    Kind::Unavailable,
                    "The requested GPU differs from the worker's granted render device",
                ));
            }
            let bus = CString::new(bus).expect("validated PCI address has no NUL");
            unsafe {
                status(
                    get_device_by_bus_id(&mut selected, bus.as_ptr()),
                    "CUDA could not open the requested PCI adapter",
                )?;
            }
        } else {
            unsafe {
                status(
                    get_device(&mut selected, 0),
                    "CUDA found no available NVIDIA adapter",
                )?
            };
        }
        let reader = if config.input == FrameKind::DmaBuf {
            let node = render_node_for_device(get_bus_id, selected)?;
            Some(crate::linux_frame::FrameReader::open(&node, logger)?)
        } else {
            None
        };

        let mut context = null_mut();
        unsafe {
            status(
                create_context(&mut context, 0, selected),
                "CUDA could not create an encoder context",
            )?;
        }
        if context.is_null() {
            return Err(Error::new(
                Kind::Unavailable,
                "CUDA returned an empty encoder context",
            ));
        }
        Ok(Self {
            library: Some(library),
            context,
            destroy_context,
            allocate,
            free,
            copy,
            pointer: 0,
            pitch: 0,
            reader,
            gpu: None,
            route: None,
            staging: None,
            poisoned: false,
            logger: logger.clone(),
        })
    }

    pub(super) fn handle(&self) -> (*mut c_void, _NV_ENC_DEVICE_TYPE) {
        (self.context, _NV_ENC_DEVICE_TYPE_NV_ENC_DEVICE_TYPE_CUDA)
    }

    pub(super) fn update_rtx_hdr(&mut self, enabled: bool) {
        if let Some(Ok(gpu)) = &mut self.gpu {
            gpu.update_rtx_hdr(enabled);
        }
    }

    pub(super) fn probe_dmabuf(&self, config: &EncoderConfig) -> Result<DmaBufFrame> {
        let reader = self.reader.as_ref().ok_or_else(|| {
            crate::dmabuf_probe::inconclusive(
                "Native NVENC has no offscreen DMA-BUF producer for the selected device.",
            )
        })?;
        // The codec still qualifies at the requested output dimensions. A
        // bounded source image exercises import and conversion without capture.
        reader
            .probe_image(
                config.width.min(128),
                config.height.min(128),
                config.color,
                config.bit_depth,
            )?
            .frame(1, 1)
    }

    pub(super) fn prepare_dmabuf(
        &mut self,
        frame: &DmaBufFrame,
        config: &EncoderConfig,
        pixel: PixelFormat,
        format: _NV_ENC_BUFFER_FORMAT,
        decision: &mut Decision,
    ) -> Result<(NV_ENC_REGISTER_RESOURCE, bool)> {
        if self.poisoned {
            return Err(Error::new(
                Kind::Interrupted,
                "This CUDA instance is retiring with unsettled GPU work",
            ));
        }
        let hdr_settings = RtxHdrSettings::from_tuning(&config.tuning)?;
        let hdr = match (frame.color, config.color.space == ColorSpace::Bt2020Pq) {
            (FrameColor::Bt2020Pq(_), true) | (FrameColor::Srgb | FrameColor::Unknown, false) => {
                None
            }
            (FrameColor::Srgb, true)
                if supports_rtx_hdr(config) && permits_neutral(config, hdr_settings) =>
            {
                Some(hdr_settings)
            }
            _ => {
                return Err(Error::new(
                    Kind::Unsupported,
                    "The DMA-BUF transfer function differs from the requested NVENC output",
                ));
            }
        };
        let resource = self.output_resource(config.width, config.height, pixel, format)?;
        let output = (self.pointer, self.pitch);
        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| Error::new(Kind::Unsupported, "This session has no DMA-BUF importer"))?;
        let library = self
            .library
            .as_ref()
            .expect("CUDA context owns its library");
        let gpu = self
            .gpu
            .get_or_insert_with(|| GpuInput::load(library, &self.logger));
        let conversion = Conversion {
            frame,
            config,
            output,
            library,
            logger: &self.logger,
        };
        let result = match gpu {
            Ok(gpu) => gpu.prepare(reader, &conversion, hdr),
            Err(error) => Err(GpuFailure::Fallback(error.clone())),
        };
        match result {
            Ok((path, selected)) => {
                if self.route != Some(path) {
                    let description = match path {
                        DmaPath::Direct => {
                            "Native NVENC: DMA-BUF input directly into CUDA"
                        }
                        DmaPath::Gl => {
                            "Native NVENC: DMA-BUF conversion through EGL and CUDA"
                        }
                        DmaPath::GlP010 => {
                            "Native NVENC: P010 color planes rendered with OpenGL"
                        }
                        DmaPath::Staged => unreachable!("GPU import only returns GPU paths"),
                    };
                    let _ = self.logger.info(description);
                }
                self.route = Some(path);
                self.staging = None;
                if let Some(selected) = selected {
                    *decision = selected;
                }
                Ok((resource, hdr.is_some()))
            }
            Err(GpuFailure::Fallback(error) | GpuFailure::FeatureUnavailable(error)) => {
                let white_nits = hdr.map(|settings| 100.0 + f32::from(settings.sdr_brightness));
                let frame = reader.read_for_nvenc(frame, config, white_nits)?;
                let resource = self.upload(&frame, format)?;
                let neutral = hdr.is_some();
                let selected = if let Some(staging) = &self.staging
                    && staging.cause == error
                    && staging.neutral == neutral
                {
                    staging.decision.clone()
                } else {
                    let outcome = if neutral {
                        "The encoder uses neutral SDR-to-PQ conversion through EGL readback and CPU staging."
                    } else {
                        "The encoder uses EGL readback and CPU staging for this frame."
                    };
                    let decision = Decision::explained(
                        &self.logger,
                        error.warning(
                            "encoder.nvenc.dma_buf",
                            FailureAction::UseFallback,
                            "Native NVENC could not use direct GPU input",
                            outcome,
                        ),
                    );
                    self.staging = Some(StagingFallback {
                        cause: error,
                        neutral,
                        decision: decision.clone(),
                    });
                    decision
                };
                self.route = Some(DmaPath::Staged);
                *decision = selected;
                Ok((resource, neutral))
            }
            Err(GpuFailure::Unsettled(error)) => {
                self.poisoned = true;
                error.warn(
                    &self.logger,
                    "encoder.nvenc.dma_buf",
                    "Could not verify completion of the GPU read",
                    "The old instance retains its resources. The host can assess a replacement encoder.",
                );
                let mut unsettled = Error::new(Kind::Interrupted, error.reason());
                if let Some(requirement) = error.requirement() {
                    unsettled = unsettled.with_requirement(requirement);
                }
                if let Some(audit) = error.audit_id() {
                    unsettled = unsettled.with_audit_id(audit);
                }
                Err(unsettled)
            }
        }
    }

    fn output_resource(
        &mut self,
        width: u32,
        height: u32,
        pixel: PixelFormat,
        format: _NV_ENC_BUFFER_FORMAT,
    ) -> Result<NV_ENC_REGISTER_RESOURCE> {
        let (rows, sample_bytes) = layout(pixel, height as usize);
        let row_bytes = width as usize * sample_bytes;
        if self.pointer == 0 {
            // SAFETY: The current CUDA context owns the allocation. The output
            // otherwise remains unchanged for the lifetime of this session.
            unsafe {
                status(
                    (self.allocate)(
                        &mut self.pointer,
                        &mut self.pitch,
                        row_bytes,
                        rows.into_iter().sum(),
                        16,
                    ),
                    "CUDA could not allocate the NVENC input surface",
                )?;
            }
        }
        let pitch = u32::try_from(self.pitch).map_err(|_| {
            Error::new(
                Kind::InvalidInput,
                "NVENC input pitch does not fit the driver ABI",
            )
        })?;
        if self.pointer == 0 || self.pitch < row_bytes {
            return Err(Error::new(
                Kind::Failed,
                "CUDA returned an incomplete NVENC input allocation",
            ));
        }
        Ok(NV_ENC_REGISTER_RESOURCE {
            resourceType: _NV_ENC_INPUT_RESOURCE_TYPE_NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR,
            width,
            height,
            pitch,
            resourceToRegister: self.pointer as usize as *mut c_void,
            bufferFormat: format,
            bufferUsage: _NV_ENC_BUFFER_USAGE_NV_ENC_INPUT_IMAGE,
            ..Default::default()
        })
    }

    pub(super) fn upload(
        &mut self,
        frame: &CpuFrame,
        format: _NV_ENC_BUFFER_FORMAT,
    ) -> Result<NV_ENC_REGISTER_RESOURCE> {
        let resource = self.output_resource(frame.width, frame.height, frame.format, format)?;
        let (rows, sample_bytes) = layout(frame.format, frame.height as usize);
        let rows = &rows[..if rows[2] == 0 { 2 } else { 3 }];
        let width_in_bytes = frame.width as usize * sample_bytes;
        if frame.planes.len() != rows.len() {
            return Err(Error::new(
                Kind::InvalidInput,
                "NVENC input has the wrong number of planes or pitch",
            ));
        }
        let mut dst_y = 0;
        for (plane, &height) in frame.planes.iter().zip(rows) {
            let plane_bytes = height
                .checked_sub(1)
                .and_then(|last| last.checked_mul(plane.stride))
                .and_then(|last| last.checked_add(width_in_bytes));
            let source = plane_bytes
                .filter(|_| plane.stride >= width_in_bytes)
                .and_then(|length| plane.offset.checked_add(length))
                .and_then(|end| frame.bytes.get(plane.offset..end))
                .ok_or_else(|| {
                    Error::new(
                        Kind::InvalidInput,
                        "NVENC input plane exceeds the owned pixel buffer",
                    )
                })?;
            // NVENC expects each planar 10-bit sample in the high bits,
            // while the SDK's I444P10 keeps its samples in the low bits.
            let packed;
            let (source, stride) = if frame.format == PixelFormat::I444P10 {
                packed = pack_i444p10(source, plane.stride, width_in_bytes, height);
                (packed.as_slice(), width_in_bytes)
            } else {
                (source, plane.stride)
            };
            let upload = Copy2d {
                src_x_in_bytes: 0,
                src_y: 0,
                src_type: CU_MEMORYTYPE_HOST,
                src_host: source.as_ptr().cast(),
                src_device: 0,
                src_array: null_mut(),
                src_pitch: stride,
                dst_x_in_bytes: 0,
                dst_y,
                dst_type: CU_MEMORYTYPE_DEVICE,
                dst_host: null_mut(),
                dst_device: self.pointer,
                dst_array: null_mut(),
                dst_pitch: self.pitch,
                width_in_bytes,
                height,
            };
            // SAFETY: the checked source plane and live CUDA allocation cover precisely
            // the copied rectangle. This call copies synchronously.
            unsafe {
                status(
                    (self.copy)(&upload),
                    "CUDA could not transfer the source plane to NVENC",
                )?;
            }
            dst_y += height;
        }
        Ok(resource)
    }

    pub(super) fn cleanup(&mut self) -> Result<()> {
        let hdr_error = if !self.poisoned
            && let Some(Ok(gpu)) = &mut self.gpu
        {
            match gpu.retire_rtx_hdr() {
                Ok(()) => None,
                Err(GpuFailure::Unsettled(error)) => {
                    self.poisoned = true;
                    Some(error)
                }
                Err(GpuFailure::Fallback(error) | GpuFailure::FeatureUnavailable(error)) => {
                    Some(error)
                }
            }
        } else {
            None
        };
        if self.poisoned {
            self.poisoned = false;
            self.context = null_mut();
            self.pointer = 0;
            // The Device is private to this encoder. Neither vendor library
            // nor any GPU resource may be unloaded while it could still be used.
            std::mem::forget(self.gpu.take());
            std::mem::forget(self.reader.take());
            std::mem::forget(self.library.take());
            return Err(hdr_error.unwrap_or_else(|| {
                Error::new(
                    Kind::Interrupted,
                    "This CUDA instance retains resources after unconfirmed GPU completion",
                )
            }));
        }
        self.gpu.take();
        self.reader.take();
        let memory = std::mem::take(&mut self.pointer);
        let context = std::mem::replace(&mut self.context, null_mut());
        // SAFETY: the encoder is already destroyed and these CUDA handles are owned.
        let free = if memory == 0 {
            Ok(())
        } else {
            unsafe {
                status(
                    (self.free)(memory),
                    "CUDA could not free the NVENC input surface",
                )
            }
        };
        let destroy = if context.is_null() {
            Ok(())
        } else {
            unsafe {
                status(
                    (self.destroy_context)(context),
                    "CUDA could not release the NVENC context",
                )
            }
        };
        if let Some(error) = hdr_error {
            vibeshine_sdk::lifecycle::CleanupFailure::new(error.reason()).warn(
                &self.logger,
                "Could not fully release the NVIDIA RTX HDR processor",
                "The host continues teardown and may start another encoder.",
            );
        }
        free.and(destroy)
    }
}

pub(super) fn supports_rtx_hdr(config: &EncoderConfig) -> bool {
    config.input == FrameKind::DmaBuf
        && config.color.space == ColorSpace::Bt2020Pq
        && config.bit_depth == BitDepth::Ten
}

pub(super) fn incompatible_rtx_hdr(logger: &Logger) -> Decision {
    Decision::explained(
        logger,
        Error::new(
            Kind::Unsupported,
            "Linux NVIDIA RTX HDR requires DMA-BUF input and negotiated 10-bit BT.2020 PQ output",
        )
        .warning(
            "encoder.nvenc.rtx_hdr",
            FailureAction::Degrade,
            "NVENC could not enable RTX HDR processing",
            "The encoder retains the negotiated color processing for this session.",
        ),
    )
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

fn pack_i444p10(source: &[u8], stride: usize, width_in_bytes: usize, height: usize) -> Vec<u8> {
    let mut packed = Vec::with_capacity(width_in_bytes * height);
    for row in 0..height {
        let row = &source[row * stride..row * stride + width_in_bytes];
        for sample in row.as_chunks::<2>().0 {
            packed.extend_from_slice(&(u16::from_le_bytes(*sample) << 6).to_le_bytes());
        }
    }
    packed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn i444p10_shifts_the_active_rows_to_the_vendor_layout() {
        let src = [1, 0, 0xff, 0x03, 0xcc, 0xcc, 0, 2, 0, 1];
        assert_eq!(
            pack_i444p10(&src, 6, 4, 2),
            [64, 0, 0xc0, 0xff, 0, 0x80, 0, 0x40]
        );
    }
}
