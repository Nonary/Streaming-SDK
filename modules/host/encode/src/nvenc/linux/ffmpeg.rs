//! Convert DMA-BUF input in the CUDA context owned by the legacy encoder.

use super::{
    Allocate, CU_MEMORYTYPE_DEVICE, Conversion, Copy2d, Copy2dFn, CudaContext, CudaResult,
    DevicePtr, DmaPath, Error, Free, GetBusId, GpuFailure, GpuInput, Kind, Result,
    render_node_for_device, status,
};
use crate::linux_frame::FrameReader;
use libloading::Library;
use std::ffi::{c_int, c_void};
use std::ptr::null_mut;
use vibeshine_sdk::encoder::{BitDepth, Chroma, EncoderConfig, RtxHdrSettings};
use vibeshine_sdk::lifecycle::CleanupFailure;
use vibeshine_sdk::logging::Logger;
use vibeshine_sdk::outcome::Decision;
use vibeshine_sdk::stream::dmabuf::DmaBufFrame;

type Push = unsafe extern "C" fn(CudaContext) -> CudaResult;
type Pop = unsafe extern "C" fn(*mut CudaContext) -> CudaResult;
type CurrentDevice = unsafe extern "C" fn(*mut c_int) -> CudaResult;
type Synchronize = unsafe extern "C" fn() -> CudaResult;

pub(crate) enum FfmpegCudaFailure {
    Fallback(Error),
    Unsettled(Error),
}

type ConversionResult<T> = std::result::Result<T, FfmpegCudaFailure>;

impl From<Error> for FfmpegCudaFailure {
    fn from(error: Error) -> Self {
        Self::Fallback(error)
    }
}

impl From<GpuFailure> for FfmpegCudaFailure {
    fn from(error: GpuFailure) -> Self {
        match error {
            GpuFailure::Fallback(error) | GpuFailure::FeatureUnavailable(error) => {
                Self::Fallback(error)
            }
            GpuFailure::Unsettled(error) => Self::Unsettled(error),
        }
    }
}

#[derive(PartialEq, Eq)]
struct Layout {
    bytes: usize,
    rows: [usize; 2],
}

impl Layout {
    fn from_config(config: &EncoderConfig) -> Result<Self> {
        if config.chroma != Chroma::Yuv420
            || config.width == 0
            || config.height == 0
            || !config.width.is_multiple_of(2)
            || !config.height.is_multiple_of(2)
        {
            return Err(Error::new(
                Kind::Unsupported,
                "CUDA legacy DMA-BUF output requires even NV12 or P010 geometry",
            ));
        }
        let height = config.height as usize;
        Ok(Self {
            bytes: config.width as usize
                * if config.bit_depth == BitDepth::Ten {
                    2
                } else {
                    1
                },
            rows: [height, height / 2],
        })
    }
}

pub(crate) struct FfmpegCuda {
    context: CudaContext,
    push: Push,
    pop: Pop,
    current_device: CurrentDevice,
    get_bus_id: GetBusId,
    allocate: Allocate,
    free: Free,
    copy: Copy2dFn,
    synchronize: Synchronize,
    layout: Layout,
    pointer: DevicePtr,
    pitch: usize,
    gpu: Option<(FrameReader, GpuInput)>,
    route: Option<DmaPath>,
    library: Option<Library>,
    logger: Logger,
    unsettled: Option<Error>,
}

impl FfmpegCuda {
    pub(crate) fn update_rtx_hdr(&mut self, enabled: bool) {
        if let Some((_, gpu)) = &mut self.gpu {
            gpu.update_rtx_hdr(enabled);
        }
    }

    pub(crate) fn probe_image(
        &mut self,
        config: &EncoderConfig,
    ) -> ConversionResult<crate::dmabuf_probe::ProbeImage> {
        let guard = self.enter()?;
        let result = self.ensure_gpu().and_then(|()| {
            let (reader, _) = self.gpu.as_ref().expect("CUDA probe device initialized");
            reader
                .probe_image(
                    config.width.min(128),
                    config.height.min(128),
                    config.color,
                    config.bit_depth,
                )
                .map_err(FfmpegCudaFailure::from)
        });
        self.finish(guard, result)
    }

    /// # Safety
    /// FFmpeg owns `context`. Keep it live and confined to the encoder worker
    /// until retirement succeeds or the retired CUDA resources are quarantined.
    pub(crate) unsafe fn new(
        context: *mut c_void,
        config: &EncoderConfig,
        logger: &Logger,
    ) -> Result<Self> {
        if context.is_null() {
            return Err(Error::new(
                Kind::Unavailable,
                "FFmpeg returned an empty CUDA context",
            ));
        }
        let layout = Layout::from_config(config)?;
        // SAFETY: Load the platform CUDA driver and keep its ABI functions live.
        let library = unsafe { Library::new("libcuda.so.1") }
            .map_err(|_| Error::new(Kind::Unavailable, "The NVIDIA CUDA driver could not load"))?;
        use super::symbol;
        Ok(Self {
            context,
            push: symbol(&library, b"cuCtxPushCurrent_v2\0")?,
            pop: symbol(&library, b"cuCtxPopCurrent_v2\0")?,
            current_device: symbol(&library, b"cuCtxGetDevice\0")?,
            get_bus_id: symbol(&library, b"cuDeviceGetPCIBusId\0")?,
            allocate: symbol(&library, b"cuMemAllocPitch_v2\0")?,
            free: symbol(&library, b"cuMemFree_v2\0")?,
            copy: symbol(&library, b"cuMemcpy2D_v2\0")?,
            synchronize: symbol(&library, b"cuCtxSynchronize\0")?,
            layout,
            pointer: 0,
            pitch: 0,
            gpu: None,
            route: None,
            library: Some(library),
            logger: logger.clone(),
            unsettled: None,
        })
    }

    /// # Safety
    /// FFmpeg must own two writable CUDA planes in this context, in NV12 or
    /// P010 format matching `config`. Keep the submitted hardware frame live
    /// through the operation, including if it returns `Unsettled`.
    pub(crate) unsafe fn convert(
        &mut self,
        frame: &DmaBufFrame,
        planes: [(DevicePtr, usize); 2],
        config: &EncoderConfig,
        hdr: Option<RtxHdrSettings>,
    ) -> ConversionResult<Option<Decision>> {
        if let Some(error) = &self.unsettled {
            return Err(FfmpegCudaFailure::Unsettled(error.clone()));
        }
        if self.layout != Layout::from_config(config)?
            || planes
                .iter()
                .any(|&(address, pitch)| address == 0 || pitch < self.layout.bytes)
        {
            return Err(Error::new(
                Kind::InvalidInput,
                "FFmpeg returned incompatible CUDA planes",
            )
            .into());
        }
        let guard = self.enter()?;
        let result = self.convert_current(frame, planes, config, hdr);
        self.finish(guard, result)
    }

    fn convert_current(
        &mut self,
        frame: &DmaBufFrame,
        planes: [(DevicePtr, usize); 2],
        config: &EncoderConfig,
        hdr: Option<RtxHdrSettings>,
    ) -> ConversionResult<Option<Decision>> {
        self.ensure_gpu()?;
        let library = self
            .library
            .as_ref()
            .expect("CUDA converter owns its library");
        if self.pointer == 0 {
            // SAFETY: Validated NV12/P010 layout, with the owning CUDA context
            // current. CUDA returns its allocation and hardware pitch.
            unsafe {
                status(
                    (self.allocate)(
                        &mut self.pointer,
                        &mut self.pitch,
                        self.layout.bytes,
                        self.layout.rows.iter().sum(),
                        16,
                    ),
                    "CUDA could not allocate the legacy FFmpeg conversion surface",
                )?;
            }
        }
        if self.pointer == 0 || self.pitch < self.layout.bytes || u32::try_from(self.pitch).is_err()
        {
            return Err(Error::new(
                Kind::Failed,
                "CUDA returned an incomplete legacy conversion allocation",
            )
            .into());
        }
        let (reader, gpu) = self
            .gpu
            .as_mut()
            .expect("CUDA conversion resources initialized");
        let (path, decision) = gpu.prepare(
            reader,
            &Conversion {
                frame,
                output: (self.pointer, self.pitch),
                config,
                library,
                logger: &self.logger,
            },
            hdr,
        )?;
        if self.route != Some(path) {
            let description = match path {
                DmaPath::Direct => "FFmpeg NVENC: DMA-BUF input directly into CUDA",
                DmaPath::Gl => "FFmpeg NVENC: DMA-BUF conversion through EGL and CUDA",
                DmaPath::GlP010 => {
                    "FFmpeg NVENC: P010 color planes rendered with OpenGL"
                }
                #[cfg(feature = "native-nvenc")]
                DmaPath::Staged => unreachable!("GPU import only returns GPU paths"),
            };
            let _ = self.logger.info(description);
            self.route = Some(path);
        }

        let mut source_y = 0;
        let mut submitted = 0;
        for ((address, pitch), height) in planes.into_iter().zip(self.layout.rows) {
            let copy = Copy2d {
                src_x_in_bytes: 0,
                src_y: source_y,
                src_type: CU_MEMORYTYPE_DEVICE,
                src_host: null_mut(),
                src_device: self.pointer,
                src_array: null_mut(),
                src_pitch: self.pitch,
                dst_x_in_bytes: 0,
                dst_y: 0,
                dst_type: CU_MEMORYTYPE_DEVICE,
                dst_host: null_mut(),
                dst_device: address,
                dst_array: null_mut(),
                dst_pitch: pitch,
                width_in_bytes: self.layout.bytes,
                height,
            };
            // SAFETY: Both GPU allocations cover the copied rectangle and
            // remain live in the exact same context through synchronization.
            submitted = unsafe { (self.copy)(&copy) };
            if submitted != 0 {
                break;
            }
            source_y += height;
        }
        // Device-to-device copies can return before completing. Even an error
        // may describe previously submitted work, so confirm completion before
        // permitting either plane to be recycled by FFmpeg.
        if unsafe { (self.synchronize)() } != 0 {
            return Err(FfmpegCudaFailure::Unsettled(Error::new(
                Kind::Interrupted,
                "CUDA could not confirm that the legacy FFmpeg hardware frame copy ended",
            )));
        }
        status(
            submitted,
            "CUDA could not copy into the legacy FFmpeg hardware frame",
        )?;
        Ok(decision)
    }

    fn ensure_gpu(&mut self) -> ConversionResult<()> {
        if self.gpu.is_none() {
            let mut device = 0;
            // SAFETY: The borrowed CUDA context is current and the device
            // identifier is an initialized output slot.
            status(
                unsafe { (self.current_device)(&mut device) },
                "CUDA could not identify FFmpeg's active device",
            )?;
            let node = render_node_for_device(self.get_bus_id, device)?;
            let library = self
                .library
                .as_ref()
                .expect("CUDA converter owns its library");
            self.gpu = Some((
                FrameReader::open(&node, &self.logger)?,
                GpuInput::load(library, &self.logger)?,
            ));
        }
        Ok(())
    }

    pub(crate) fn retire(&mut self) -> ConversionResult<()> {
        if let Some(error) = &self.unsettled {
            return Err(FfmpegCudaFailure::Unsettled(error.clone()));
        }
        if self.gpu.is_none() && self.pointer == 0 {
            return Ok(());
        }
        let guard = match self.enter() {
            Ok(guard) => guard,
            Err(error) => return self.retain(error),
        };
        let result = (|| {
            let teardown = if let Some((_, gpu)) = &mut self.gpu {
                match gpu.retire_rtx_hdr() {
                    Err(GpuFailure::Unsettled(error)) => {
                        return Err(FfmpegCudaFailure::Unsettled(error));
                    }
                    other => other.map_err(FfmpegCudaFailure::from),
                }
            } else {
                Ok(())
            };
            self.gpu.take();
            let pointer = std::mem::take(&mut self.pointer);
            let freed = if pointer == 0 {
                Ok(())
            } else {
                // SAFETY: The converter owns this pointer and GPU work settled.
                status(
                    unsafe { (self.free)(pointer) },
                    "CUDA could not free the legacy conversion surface",
                )
            };
            if let Err(error) = freed {
                CleanupFailure::new(error.reason()).warn(
                    &self.logger,
                    "Could not free the legacy CUDA conversion surface",
                    "The encoder continues retiring its own resources.",
                );
            }
            teardown
        })();
        self.finish(guard, result)
    }

    fn enter(&self) -> Result<CurrentContext> {
        // SAFETY: FFmpeg's worker keeps the borrowed CUDA context alive.
        status(
            unsafe { (self.push)(self.context) },
            "CUDA could not activate FFmpeg's context",
        )?;
        Ok(CurrentContext {
            expected: self.context,
            pop: self.pop,
            logger: self.logger.clone(),
        })
    }

    fn finish<T>(
        &mut self,
        mut guard: CurrentContext,
        result: ConversionResult<T>,
    ) -> ConversionResult<T> {
        let restored = guard.restore();
        match (result, restored) {
            (Err(FfmpegCudaFailure::Unsettled(error)), _)
            | (Err(FfmpegCudaFailure::Fallback(error)), Err(_))
            | (Ok(_), Err(error)) => self.retain(error),
            (result, Ok(())) => result,
        }
    }

    fn retain<T>(&mut self, error: Error) -> ConversionResult<T> {
        let mut unsettled = Error::new(Kind::Interrupted, error.reason());
        if let Some(requirement) = error.requirement() {
            unsettled = unsettled.with_requirement(requirement);
        }
        if let Some(audit_id) = error.audit_id() {
            unsettled = unsettled.with_audit_id(audit_id);
        }
        self.unsettled = Some(unsettled.clone());
        Err(FfmpegCudaFailure::Unsettled(unsettled))
    }
}

impl Drop for FfmpegCuda {
    fn drop(&mut self) {
        match self.retire() {
            Ok(()) => {}
            Err(FfmpegCudaFailure::Fallback(error)) => CleanupFailure::new(error.reason()).warn(
                &self.logger,
                "Could not retire a legacy CUDA conversion resource",
                "The encoder continues retiring its own resources.",
            ),
            Err(FfmpegCudaFailure::Unsettled(error)) => {
                // FFmpeg retains the owning context. Keep our unresolved CUDA
                // and EGL resources and their libraries alive as well.
                std::mem::forget(self.gpu.take());
                std::mem::forget(self.library.take());
                CleanupFailure::new(error.reason()).warn(
                    &self.logger,
                    "Could not confirm retirement of legacy CUDA conversion",
                    "The retiring encoder keeps GPU resources alive.",
                );
            }
        }
    }
}

struct CurrentContext {
    expected: CudaContext,
    pop: Pop,
    logger: Logger,
}

impl CurrentContext {
    fn restore(&mut self) -> Result<()> {
        let expected = std::mem::replace(&mut self.expected, null_mut());
        if expected.is_null() {
            return Ok(());
        }
        let mut popped = null_mut();
        // SAFETY: This guard owns a single push on the encoder thread.
        if unsafe { (self.pop)(&mut popped) } == 0 && popped == expected {
            Ok(())
        } else {
            let error = Error::new(
                Kind::Interrupted,
                "CUDA could not restore the encoder thread's previous context",
            );
            CleanupFailure::new(error.reason()).warn(
                &self.logger,
                "Could not restore the CUDA context after legacy conversion",
                "The retiring encoder keeps its GPU resources alive.",
            );
            Err(error)
        }
    }
}

impl Drop for CurrentContext {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::ptr::without_provenance_mut;

    thread_local! {
        static CONTEXT_STACK: Cell<usize> = const { Cell::new(0) };
    }

    unsafe extern "C" fn pop_mock(context: *mut CudaContext) -> CudaResult {
        let popped = CONTEXT_STACK.take();
        // SAFETY: The guard passes an initialized slot for exactly one result.
        unsafe { context.write(without_provenance_mut(popped)) };
        i32::from(popped == 0)
    }

    #[test]
    fn context_guard_restores_once_across_success_and_unwinding() {
        let guard = || CurrentContext {
            expected: without_provenance_mut(1),
            pop: pop_mock,
            logger: Logger::stderr("vibeshine.legacy-cuda-test"),
        };
        CONTEXT_STACK.set(1);
        let mut current = guard();
        assert!(current.restore().is_ok());
        CONTEXT_STACK.set(2);
        drop(current);
        assert_eq!(CONTEXT_STACK.get(), 2);

        CONTEXT_STACK.set(1);
        let failed = std::panic::catch_unwind(|| {
            let _current = guard();
            panic!("color conversion interrupted");
        });
        assert!(failed.is_err());
        assert_eq!(CONTEXT_STACK.get(), 0);
    }
}
