//! Direct Vulkan import of an immutable DXGI presentation. Layouts match the
//! Vulkan core declarations and the PyroWave 1.0 C API shipped by Canary.
#![allow(unsafe_code)]

use super::native::{Encoder, Handle};
use libloading::Library;
use std::{
    cell::{Cell, RefCell},
    ffi::{c_char, c_void},
    os::windows::io::AsRawHandle,
    ptr,
    sync::Arc,
    time::{Duration, Instant},
};
use vibeshine_sdk::encoder::{
    BitDepth, Chroma, ColorRange, ColorSpace, EncoderConfig, EncoderError, EncoderErrorKind,
    FrameKind, NativeFormat, NativeFrame, NativeSync, PixelFormat,
};

mod capture;
mod color;
mod conversion;
mod d3d12;
pub(super) mod preflight;

use crate::windows_adapter::Adapter;
use conversion::Transfer;
use vibeshine_sdk::logging::{FailureAction, Logger, Warning};

const D3D11_TEXTURE: u32 = 8;
const D3D12_FENCE: u32 = 8;
const R8_UNORM: u32 = 9;
const R16_UNORM: u32 = 70;
const SAMPLED: u32 = 4;
const TRANSFER_SRC: u32 = 1;
const IMAGE_2D: u32 = 1;
const RGBA16_FLOAT: u32 = 97;
const EXTENDED_SRGB_LINEAR: u32 = 1_000_104_002;
const HDR10_ST2084: u32 = 1_000_104_008;
const QUEUE_FAMILY_EXTERNAL: u32 = u32::MAX - 1;
const WAIT_NS: u64 = 100_000_000;
const DEVICE_LOST: i32 = -4;

type Result<T> = std::result::Result<T, &'static str>;
type VoidFn = unsafe extern "system" fn();

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> Handle;
    fn GetProcAddress(module: Handle, symbol: *const c_char) -> Option<VoidFn>;
    fn GetCurrentProcess() -> Handle;
    fn DuplicateHandle(
        source_process: Handle,
        source: Handle,
        target_process: Handle,
        target: *mut Handle,
        access: u32,
        inherit: i32,
        options: u32,
    ) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
}

#[repr(C)]
struct ImageFormatQuery {
    ty: u32,
    next: *const ExternalFormatQuery,
    format: u32,
    image_type: u32,
    tiling: u32,
    usage: u32,
    flags: u32,
}

#[repr(C)]
struct ExternalFormatQuery {
    ty: u32,
    next: *const c_void,
    handle_type: u32,
}

#[repr(C)]
struct ImageFormatProperties {
    ty: u32,
    next: *mut ExternalFormatProperties,
    max_extent: [u32; 3],
    max_mip_levels: u32,
    max_array_layers: u32,
    sample_counts: u32,
    max_resource_size: u64,
}

#[repr(C)]
struct ExternalFormatProperties {
    ty: u32,
    next: *mut c_void,
    features: u32,
    export_from_imported: u32,
    compatible: u32,
}

#[repr(C)]
struct DeviceIdentity {
    ty: u32,
    next: *mut c_void,
    device_uuid: [u8; 16],
    driver_uuid: [u8; 16],
    luid: [u8; 8],
    node_mask: u32,
    luid_valid: u32,
}

#[repr(C)]
struct DeviceProperties {
    ty: u32,
    next: *mut DeviceIdentity,
    // VkPhysicalDeviceProperties has eight-byte alignment and is 824 bytes.
    // Only the chained Vulkan identity struct is used.
    properties: [u64; 103],
}

#[repr(C)]
struct ImageInfo {
    ty: u32,
    next: *const c_void,
    flags: u32,
    image_type: u32,
    format: u32,
    extent: [u32; 3],
    mip_levels: u32,
    array_layers: u32,
    samples: u32,
    tiling: u32,
    usage: u32,
    sharing_mode: u32,
    queue_family_index_count: u32,
    queue_family_indices: *const u32,
    initial_layout: u32,
}

#[repr(C)]
struct ImportImageInfo {
    device: Handle,
    handle: usize,
    handle_type: u32,
    info: *const ImageInfo,
}

#[repr(C)]
struct ImportSyncInfo {
    device: Handle,
    handle: usize,
    handle_type: u32,
    semaphore_type: u32,
    import_flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ImageView {
    image: u64,
    width: u32,
    height: u32,
    image_format: u32,
    view_format: u32,
    mip_level: u32,
    layer: u32,
    aspect: u32,
    swizzle: u32,
    layout: u32,
}

#[repr(C)]
struct ImageReference {
    image: Handle,
    queue_family: u32,
}

#[repr(C)]
struct SyncOperation {
    images: *const ImageReference,
    image_count: usize,
    semaphore: u64,
    value: u64,
}

#[repr(C)]
struct ScalingInfo {
    view: ImageView,
    input_color_space: u32,
    output_color_space: u32,
    intermediate_plane_format: u32,
    chroma_midpoint: f32,
    force_linear_filtering: bool,
    skip_dither: bool,
    crop_rect: *const c_void,
    ycbcr_range: u32,
    ycbcr_range_bit_depth: u32,
}

#[repr(C)]
struct RateControl {
    maximum_bitstream_size: usize,
}

// Checked against Canary's pinned PyroWave header and Vulkan C headers.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<DeviceProperties>() == 840);
    assert!(std::mem::size_of::<DeviceIdentity>() == 64);
    assert!(std::mem::size_of::<ImageFormatQuery>() == 40);
    assert!(std::mem::offset_of!(ImageFormatProperties, max_resource_size) == 40);
    assert!(std::mem::size_of::<ImageInfo>() == 88);
    assert!(std::mem::size_of::<ImportImageInfo>() == 32);
    assert!(std::mem::size_of::<ImportSyncInfo>() == 32);
    assert!(std::mem::size_of::<ImageView>() == 48);
    assert!(std::mem::size_of::<GpuBuffers>() == 144);
    assert!(std::mem::offset_of!(SyncOperation, semaphore) == 16);
    assert!(std::mem::size_of::<ScalingInfo>() == 88);
    assert!(std::mem::offset_of!(ScalingInfo, crop_rect) == 72);
    assert!(std::mem::offset_of!(ScalingInfo, ycbcr_range) == 80);
};

type Destroy = unsafe extern "C" fn(Handle);
type VkGetProc = unsafe extern "system" fn(Handle, *const c_char) -> Option<VoidFn>;
type VkWaitIdle = unsafe extern "system" fn(Handle) -> i32;
type VkFormatProperties =
    unsafe extern "system" fn(Handle, *const ImageFormatQuery, *mut ImageFormatProperties) -> i32;
type VkDeviceProperties = unsafe extern "system" fn(Handle, *mut DeviceProperties);

struct Duplicate(Handle);

impl Duplicate {
    fn from_handle(handle: usize) -> Result<Self> {
        // SAFETY: duplicate the trusted capture handle without taking its ownership.
        unsafe {
            let process = GetCurrentProcess();
            let mut duplicate = ptr::null_mut();
            if DuplicateHandle(process, handle as Handle, process, &mut duplicate, 0, 0, 2) == 0 {
                return Err("The platform could not duplicate the shared capture handle");
            }
            Ok(Self(duplicate))
        }
    }

    fn transferred(mut self) {
        self.0 = ptr::null_mut();
    }
}

impl Drop for Duplicate {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: an unsuccessful native import leaves this duplicate owned here.
            unsafe { CloseHandle(self.0) };
        }
    }
}

struct Imported {
    handle: Handle,
    destroy: Destroy,
}

impl Drop for Imported {
    fn drop(&mut self) {
        // SAFETY: the hardware operation has retired or never ran.
        unsafe { (self.destroy)(self.handle) };
    }
}

struct Presentation {
    _image: Imported,
    _fence: Option<Imported>,
    _frame: NativeFrame,
}

#[repr(C)]
struct GpuBuffers {
    planes: [ImageView; 3],
}

type EncodePlanes = unsafe extern "C" fn(
    Handle,
    *const SyncOperation,
    *const SyncOperation,
    *const GpuBuffers,
    *const RateControl,
) -> i32;

pub(super) struct D3dInput {
    adapter: Arc<Adapter>,
    interruption: Cell<Option<&'static str>>,
    logger: Logger,
    d3d12: Option<Box<d3d12::Converter>>,
    arbitrate: bool,
    color: Option<Box<color::D3d11Color>>,
    encode_planes: EncodePlanes,
    raw_compatible: bool,
    device: Handle,
    vk_device: Handle,
    vk_wait_idle: VkWaitIdle,
    capture_device: capture::Device,
    snapshot: Option<([u32; 2], capture::Snapshot)>,
    format: u32,
    import_image: unsafe extern "C" fn(*const ImportImageInfo, *mut Handle) -> i32,
    image_view: unsafe extern "C" fn(Handle, u32, u32, *mut ImageView) -> i32,
    destroy_image: Destroy,
    import_sync: unsafe extern "C" fn(*const ImportSyncInfo, *mut Handle) -> i32,
    sync_wait: unsafe extern "C" fn(Handle, u64, u64) -> i32,
    sync_semaphore: unsafe extern "C" fn(Handle) -> u64,
    destroy_sync: Destroy,
    encode_scaled: unsafe extern "C" fn(
        Handle,
        *const SyncOperation,
        *const SyncOperation,
        *const ScalingInfo,
        *const RateControl,
    ) -> i32,
    in_flight: Option<Presentation>,
}

impl D3dInput {
    /// Keep the encoder and its owning PyroWave library alive until this input
    /// and all its imports have retired on the provider thread.
    pub(super) fn load(
        library: &Library,
        device: Handle,
        config: &EncoderConfig,
        logger: &Logger,
    ) -> Result<Self> {
        color::verify_tuning(config, logger)?;
        let FrameKind::Native(NativeFormat::D3d11Texture(input_format)) = config.input else {
            return Err("This route requires a shared D3D11 texture");
        };
        let format = texture_format(input_format, config.color.space)?;
        macro_rules! load {
            ($name:literal) => {{
                // SAFETY: native.rs verified the matching 1.0 library ABI.
                unsafe {
                    *library
                        .get(concat!($name, "\0").as_bytes())
                        .map_err(|_| "The PyroWave library lacks Windows interop entry points")?
                }
            }};
        }
        let get_handles: unsafe extern "C" fn(Handle, *mut Handle, *mut Handle, *mut Handle) =
            load!("pyrowave_device_get_vk_device_handles");
        let (mut instance, mut physical, mut vk_device) =
            (ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
        // SAFETY: the provider owns a live PyroWave device and these output pointers.
        unsafe { get_handles(device, &mut instance, &mut physical, &mut vk_device) };
        if instance.is_null() || physical.is_null() || vk_device.is_null() {
            return Err("The encoder did not expose a usable Vulkan device");
        }
        // Use the Vulkan loader already opened by PyroWave. Avoid searching for
        // a second executable library or using a loader from another instance.
        let name = "vulkan-1.dll\0".encode_utf16().collect::<Vec<_>>();
        // SAFETY: the loaded PyroWave device keeps its Vulkan loader alive.
        let get_instance: VkGetProc = unsafe {
            let module = GetModuleHandleW(name.as_ptr());
            if module.is_null() {
                return Err("The encoder's Vulkan loader is unavailable");
            }
            let symbol = GetProcAddress(module, c"vkGetInstanceProcAddr".as_ptr())
                .ok_or("The Vulkan loader cannot resolve its entry points")?;
            std::mem::transmute::<VoidFn, VkGetProc>(symbol)
        };
        // SAFETY: Vulkan defines these exact signatures and the handles above
        // are live for this entire session.
        let (format_properties, device_properties, vk_wait_idle) = unsafe {
            let format_properties = get_instance(
                instance,
                c"vkGetPhysicalDeviceImageFormatProperties2".as_ptr(),
            )
            .ok_or("The Vulkan driver cannot query D3D11 texture imports")?;
            let device_properties =
                get_instance(instance, c"vkGetPhysicalDeviceProperties2".as_ptr())
                    .ok_or("The Vulkan driver cannot identify the D3D11 adapter")?;
            let get_device = get_instance(instance, c"vkGetDeviceProcAddr".as_ptr())
                .ok_or("The Vulkan device cannot resolve its synchronization operations")?;
            let get_device = std::mem::transmute::<VoidFn, VkGetProc>(get_device);
            let wait_idle = get_device(vk_device, c"vkDeviceWaitIdle".as_ptr())
                .ok_or("The Vulkan device cannot synchronize external image reads")?;
            (
                std::mem::transmute::<VoidFn, VkFormatProperties>(format_properties),
                std::mem::transmute::<VoidFn, VkDeviceProperties>(device_properties),
                std::mem::transmute::<VoidFn, VkWaitIdle>(wait_idle),
            )
        };
        let raw_compatible = supports_import(format_properties, physical, format, SAMPLED, config)
            && matches!(config.color.space, ColorSpace::Bt709 | ColorSpace::Bt2020Pq);
        let mut identity = DeviceIdentity {
            ty: 1_000_071_004,
            next: ptr::null_mut(),
            device_uuid: [0; 16],
            driver_uuid: [0; 16],
            luid: [0; 8],
            node_mask: 0,
            luid_valid: 0,
        };
        let mut properties = DeviceProperties {
            ty: 1_000_059_001,
            next: &mut identity,
            properties: [0; 103],
        };
        // SAFETY: these Vulkan output structs stay live through the query.
        unsafe { device_properties(physical, &mut properties) };
        if identity.luid_valid == 0 {
            return Err("The Vulkan device did not report a DXGI adapter identity");
        }
        let legacy_d3d11 = std::env::var_os("VIBESHINE_PYROWAVE_CONVERSION")
            .is_some_and(|value| value.eq_ignore_ascii_case("d3d11"));
        let arbitrate = !legacy_d3d11 && !color::requested(config);
        let mut input = Self {
            device,
            vk_device,
            vk_wait_idle,
            capture_device: capture::Device::new(identity.luid)?,
            adapter: Adapter::for_luid(identity.luid),
            interruption: Cell::new(None),
            logger: logger.clone(),
            d3d12: None,
            arbitrate,
            color: None,
            raw_compatible,
            encode_planes: load!("pyrowave_encoder_encode_gpu"),
            snapshot: None,
            format,
            import_image: load!("pyrowave_image_create"),
            image_view: load!("pyrowave_image_get_image_view"),
            destroy_image: load!("pyrowave_image_destroy"),
            import_sync: load!("pyrowave_sync_object_create"),
            sync_wait: load!("pyrowave_sync_object_cpu_wait"),
            sync_semaphore: load!("pyrowave_sync_object_get_semaphore"),
            destroy_sync: load!("pyrowave_sync_object_destroy"),
            encode_scaled: load!("pyrowave_encoder_encode_gpu_scaled"),
            in_flight: None,
        };
        if input.arbitrate {
            match d3d12::Converter::new(&input, config, logger) {
                Ok(converter) => input.d3d12 = Some(Box::new(converter)),
                Err(reason) => input.warn_d3d12(reason),
            }
        }
        if input.d3d12.is_none() {
            input.enable_d3d11(config)?;
        }
        Ok(input)
    }

    fn warn_d3d12(&self, reason: &'static str) {
        let _ = self.logger.record_warning(
            Warning::new(
                "PyroWave could not use the D3D12 conversion route",
                reason,
                "The encoder can try an independently qualified D3D11 conversion.",
            )
            .for_operation("pyrowave.d3d12", FailureAction::Degrade),
        );
    }

    fn enable_d3d11(&mut self, config: &EncoderConfig) -> Result<()> {
        match color::D3d11Color::new(self, config, &self.logger) {
            Ok(color) => self.color = Some(Box::new(color)),
            Err(reason) if self.raw_compatible && !color::required(config) => {
                let _ = self.logger.record_warning(
                    Warning::new(
                        "PyroWave could not use the three-plane D3D11 conversion",
                        reason,
                        "The encoder will try the Vulkan scaler for the negotiated color format.",
                    )
                    .for_operation("pyrowave.d3d11", FailureAction::Degrade),
                );
            }
            Err(reason) => return Err(reason),
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn test_source(&self, config: &EncoderConfig) -> Result<NativeFrame> {
        capture::probe_presentation(&self.capture_device, config)
    }

    #[cfg(test)]
    pub(super) fn force_d3d11_for_test(&mut self, config: &EncoderConfig) -> Result<()> {
        self.d3d12 = None;
        self.arbitrate = false;
        self.enable_d3d11(config)?;
        self.color
            .as_ref()
            .map(|_| ())
            .ok_or("The D3D11 plane conversion is unavailable")
    }

    #[cfg(test)]
    pub(super) fn test_rtx_active(&self) -> bool {
        self.color
            .as_ref()
            .is_some_and(|color| color.test_rtx_active())
    }

    #[cfg(test)]
    pub(super) fn selected_high_priority_d3d12(&self) -> bool {
        self.d3d12
            .as_ref()
            .is_some_and(|converter| converter.is_high_priority())
    }

    // An interrupted instance must retire before its own resources can be reused.
    // Classify the observation at its source, independently of the diagnostic text.
    fn interrupt(&self, reason: &'static str) -> &'static str {
        self.interruption.set(Some(reason));
        reason
    }

    pub(super) fn operation_error(
        &self,
        default: EncoderErrorKind,
        reason: &'static str,
    ) -> EncoderError {
        let kind = if self.interruption.get().is_some() {
            EncoderErrorKind::Interrupted
        } else {
            default
        };
        EncoderError::new(kind, reason)
    }

    pub(super) fn probe(
        &mut self,
        encoder: &mut Encoder,
        budget: usize,
        config: &EncoderConfig,
    ) -> Result<()> {
        let mut frame = capture::probe_presentation(&self.capture_device, config)?;
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            let Some(pending) =
                self.encode(encoder, frame, budget, config, &mut Default::default())?
            else {
                return Ok(());
            };
            if Instant::now() >= deadline {
                return Err(
                    self.interrupt("The Windows probe presentation did not become available")
                );
            }
            frame = pending;
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub(super) fn encode(
        &mut self,
        encoder: &mut Encoder,
        frame: NativeFrame,
        budget: usize,
        config: &EncoderConfig,
        decision: &mut vibeshine_sdk::outcome::Decision,
    ) -> Result<Option<NativeFrame>> {
        if let Some(reason) = self.interruption.get() {
            return Err(reason);
        }
        if self.in_flight.is_some() || encoder.handle.is_null() {
            return Err("A failed D3D11 presentation is awaiting encoder retirement");
        }
        let _permit = if self.arbitrate {
            let Some(permit) = self
                .adapter
                .enter()
                .map_err(|reason| self.interrupt(reason))?
            else {
                return Ok(Some(frame));
            };
            Some(permit)
        } else {
            self.adapter
                .check_available()
                .map_err(|reason| self.interrupt(reason))?;
            None
        };
        if frame.subresource_index != 0 {
            return Err("The PyroWave conversion route requires the first DXGI subresource");
        }
        conversion_transfer(&frame, config)?;
        let mut frame = frame;
        if let Some(mut converter) = self.d3d12.take() {
            frame = match self.prepare_source(frame, config)? {
                capture::SnapshotResult::Ready(frame) => frame,
                capture::SnapshotResult::Busy(frame) => {
                    self.d3d12 = Some(converter);
                    return Ok(Some(frame));
                }
            };
            match converter.encode(self, encoder, frame, budget, config) {
                Ok(d3d12::Outcome::Encoded) => {
                    self.d3d12 = Some(converter);
                    return Ok(None);
                }
                Ok(d3d12::Outcome::Busy(source)) => {
                    self.d3d12 = Some(converter);
                    return Ok(Some(source));
                }
                Ok(d3d12::Outcome::BeforeSubmit(source, reason)) => {
                    drop(converter);
                    self.warn_d3d12(reason);
                    self.enable_d3d11(config)?;
                    frame = source;
                }
                Err(reason) => {
                    // Converter retirement retains the source lease if its
                    // queue could have executed before the call failed.
                    drop(converter);
                    return Err(reason);
                }
            }
        }
        if let Some(mut color) = self.color.take() {
            let result = color.encode(self, encoder, frame, budget, config, decision);
            self.color = Some(color);
            return result;
        }
        self.encode_scaled(encoder, frame, budget, config)
    }

    fn prepare_source(
        &mut self,
        frame: NativeFrame,
        config: &EncoderConfig,
    ) -> Result<capture::SnapshotResult> {
        let mut source = config.clone();
        source.width = frame.width;
        source.height = frame.height;
        match frame.resource.synchronization() {
            NativeSync::WindowsKeyedMutex {
                acquire_key,
                release_key,
            } => {
                let shape = [frame.width, frame.height];
                if !self
                    .snapshot
                    .as_ref()
                    .is_some_and(|(size, _)| *size == shape)
                {
                    self.snapshot = Some((
                        shape,
                        capture::Snapshot::new(&self.capture_device, &source)?,
                    ));
                }
                let (_, snapshot) = self
                    .snapshot
                    .as_mut()
                    .expect("the source snapshot was installed");
                let result = snapshot.copy(
                    &self.capture_device,
                    frame,
                    &source,
                    acquire_key,
                    release_key,
                );
                if snapshot.uncertain() {
                    self.adapter.poison();
                    if let Err(reason) = &result {
                        self.interrupt(reason);
                    }
                }
                result
            }
            _ => {
                self.capture_device.open(&frame, &source, false)?;
                Ok(capture::SnapshotResult::Ready(frame))
            }
        }
    }

    fn encode_scaled(
        &mut self,
        encoder: &mut Encoder,
        frame: NativeFrame,
        budget: usize,
        config: &EncoderConfig,
    ) -> Result<Option<NativeFrame>> {
        if !self.raw_compatible || frame.width != config.width || frame.height != config.height {
            return Err("The Vulkan scaler cannot import this DXGI format and dimensions");
        }
        let transfer = conversion_transfer(&frame, config)?;
        if !matches!(transfer, Transfer::Unorm | Transfer::Pq) {
            return Err("The Vulkan scaler cannot supply the requested transfer conversion");
        }
        let format = self.format;
        let frame = match self.prepare_source(frame, config)? {
            capture::SnapshotResult::Ready(frame) => frame,
            capture::SnapshotResult::Busy(frame) => return Ok(Some(frame)),
        };
        let (fence, semaphore, value) = self.acquire_fence(frame.resource.synchronization())?;
        let image = self.import(&frame, format)?;
        let mut view = ImageView::default();
        // SAFETY: this query refers to our live image, with VkImageAspect COLOR
        // and sampled usage matching the import.
        if unsafe { (self.image_view)(image.handle, 1, SAMPLED, &mut view) } != 0 {
            return Err("The Vulkan device could not sample the imported D3D11 image");
        }
        let hdr = config.color.space == ColorSpace::Bt2020Pq;
        let ten_bit = config.bit_depth == BitDepth::Ten;
        let output_color_space = if hdr { HDR10_ST2084 } else { 0 };
        let input_color_space = if format == RGBA16_FLOAT {
            EXTENDED_SRGB_LINEAR
        } else {
            output_color_space
        };
        let scaling = ScalingInfo {
            view,
            input_color_space,
            output_color_space,
            intermediate_plane_format: if ten_bit { 70 } else { 9 },
            chroma_midpoint: if ten_bit {
                512.0 / 1023.0
            } else {
                128.0 / 255.0
            },
            force_linear_filtering: false,
            skip_dither: true,
            crop_rect: ptr::null(),
            ycbcr_range: u32::from(config.color.range == ColorRange::Limited),
            ycbcr_range_bit_depth: if ten_bit { 10 } else { 8 },
        };
        let reference = ImageReference {
            image: image.handle,
            queue_family: QUEUE_FAMILY_EXTERNAL,
        };
        let acquire = SyncOperation {
            images: &reference,
            image_count: 1,
            semaphore,
            value,
        };
        let release = SyncOperation {
            semaphore: 0,
            value: 0,
            ..acquire
        };
        let rate = RateControl {
            maximum_bitstream_size: budget,
        };
        self.in_flight = Some(Presentation {
            _image: image,
            _fence: fence,
            _frame: frame,
        });
        // SAFETY: the import and producer lease remain pinned through the queue
        // work, any later native failure, and the external ownership release.
        let submitted =
            unsafe { (self.encode_scaled)(encoder.handle, &acquire, &release, &scaling, &rate) }
                == 0;
        if !submitted {
            // Scaled conversion can have queued work before a failed encode.
            // Destroying the encoder advances the native frame context and
            // submits that work before we wait for the Vulkan queues.
            encoder.retire_handle();
        }
        if let Err(error) = self.retire() {
            if let Some(presentation) = self.in_flight.take() {
                // Without proof of retirement, preserve both the producer lease
                // and the device performing the read until process exit.
                std::mem::forget(presentation);
                self.adapter.poison();
                encoder.abandon();
            }
            return Err(error);
        }
        if !submitted {
            return Err("The GPU could not convert and encode the imported D3D11 presentation");
        }
        Ok(None)
    }

    fn acquire_fence(&self, sync: NativeSync) -> Result<(Option<Imported>, u64, u64)> {
        let (handle, value) = match sync {
            NativeSync::Ready => return Ok((None, 0, 0)),
            NativeSync::WindowsFence {
                shared_handle,
                value,
            } => (shared_handle.get(), value),
            _ => {
                return Err(
                    "Direct Vulkan import requires a ready texture or a shared Windows fence",
                );
            }
        };
        let (fence, semaphore) = self.import_fence(handle)?;
        // SAFETY: the live imported timeline stays owned through completion.
        if unsafe { (self.sync_wait)(fence.handle, value, WAIT_NS) } != 0 {
            return Err(
                self.interrupt("The presentation's Windows fence did not signal within 100 ms")
            );
        }
        Ok((Some(fence), semaphore, value))
    }

    fn import_fence(&self, handle: usize) -> Result<(Imported, u64)> {
        let duplicate = Duplicate::from_handle(handle)?;
        let info = ImportSyncInfo {
            device: self.device,
            handle: duplicate.0 as usize,
            handle_type: D3D12_FENCE,
            semaphore_type: 1,
            import_flags: 0,
        };
        let mut native = ptr::null_mut();
        // SAFETY: the import uses a private duplicate, which it takes on success.
        if unsafe { (self.import_sync)(&info, &mut native) } != 0 {
            return Err("The Vulkan driver could not import the shared Windows fence");
        }
        duplicate.transferred();
        let fence = Imported {
            handle: native,
            destroy: self.destroy_sync,
        };
        // SAFETY: this imported timeline remains owned.
        let semaphore = unsafe { (self.sync_semaphore)(native) };
        if semaphore == 0 {
            return Err("Vulkan did not return the shared fence's timeline semaphore");
        }
        Ok((fence, semaphore))
    }

    fn import(&self, frame: &NativeFrame, format: u32) -> Result<Imported> {
        self.import_texture(
            frame.resource.handle().get(),
            [frame.width, frame.height],
            format,
            SAMPLED,
        )
    }

    fn import_texture(
        &self,
        handle: usize,
        size: [u32; 2],
        format: u32,
        usage: u32,
    ) -> Result<Imported> {
        let resource = Duplicate::from_handle(handle)?;
        let info = ImageInfo {
            ty: 14,
            next: ptr::null(),
            flags: 0,
            image_type: IMAGE_2D,
            format,
            extent: [size[0], size[1], 1],
            mip_levels: 1,
            array_layers: 1,
            samples: 1,
            tiling: 0,
            usage,
            sharing_mode: 0,
            queue_family_index_count: 0,
            queue_family_indices: ptr::null(),
            initial_layout: 0,
        };
        let info = ImportImageInfo {
            device: self.device,
            handle: resource.0 as usize,
            handle_type: D3D11_TEXTURE,
            info: &info,
        };
        let mut handle = ptr::null_mut();
        // SAFETY: the native library receives a private duplicate and validated
        // metadata. The producer lease and its original handle remain live.
        if unsafe { (self.import_image)(&info, &mut handle) } != 0 {
            return Err("The selected Vulkan device could not import the shared D3D11 texture");
        }
        resource.transferred();
        Ok(Imported {
            handle,
            destroy: self.destroy_image,
        })
    }

    fn retire(&mut self) -> Result<()> {
        // SAFETY: the Vulkan device is still live, and the native library has
        // submitted the read or advanced its frame context after a failure.
        match unsafe { (self.vk_wait_idle)(self.vk_device) } {
            0 => {
                self.in_flight.take();
                Ok(())
            }
            DEVICE_LOST => Err("The Vulkan device was lost during the D3D11 read"),
            _ => Err("The Vulkan driver could not establish that the D3D11 read has completed"),
        }
    }
}

pub(super) struct PlaneEncoder {
    images: RefCell<Option<[Imported; 3]>>,
    buffers: GpuBuffers,
    release_fence: RefCell<Option<(Imported, u64)>>,
    released: Cell<u64>,
}

impl PlaneEncoder {
    pub(super) fn new(
        input: &D3dInput,
        config: &EncoderConfig,
        handles: [usize; 3],
    ) -> Result<Self> {
        let format = if config.bit_depth == BitDepth::Ten {
            R16_UNORM
        } else {
            R8_UNORM
        };
        let mut views = [ImageView::default(); 3];
        let mut planes = Vec::with_capacity(3);
        for (index, handle) in handles.into_iter().enumerate() {
            let divisor = if index == 0 || config.chroma == Chroma::Yuv444 {
                1
            } else {
                2
            };
            let image = input.import_texture(
                handle,
                [config.width / divisor, config.height / divisor],
                format,
                SAMPLED | TRANSFER_SRC,
            )?;
            // SAFETY: an imported single-plane sampled image owns this view.
            if unsafe { (input.image_view)(image.handle, 1, SAMPLED, &mut views[index]) } != 0 {
                return Err("Vulkan could not sample the shared D3D conversion plane");
            }
            planes.push(image);
        }
        let platform_fence = input.capture_device.export_conversion_fence()?;
        let release_fence = input.import_fence(platform_fence.as_raw_handle() as usize)?;
        Ok(Self {
            images: RefCell::new(Some(
                planes
                    .try_into()
                    .map_err(|_| "PyroWave requires three conversion planes")?,
            )),
            buffers: GpuBuffers { planes: views },
            release_fence: RefCell::new(Some(release_fence)),
            released: Cell::new(0),
        })
    }

    pub(super) fn encode(
        &self,
        input: &D3dInput,
        encoder: &mut Encoder,
        sync: NativeSync,
        budget: usize,
    ) -> Result<()> {
        let (fence, semaphore, value) = input.acquire_fence(sync)?;
        let references = self
            .images
            .borrow()
            .as_ref()
            .ok_or("The Vulkan plane imports are retired")?
            .each_ref()
            .map(|image| ImageReference {
                image: image.handle,
                queue_family: QUEUE_FAMILY_EXTERNAL,
            });
        let acquire = SyncOperation {
            images: references.as_ptr(),
            image_count: 3,
            semaphore,
            value,
        };
        let (release_handle, release_semaphore) = self
            .release_fence
            .borrow()
            .as_ref()
            .map(|(fence, semaphore)| (fence.handle, *semaphore))
            .ok_or("The converted-plane release fence is retired")?;
        let ticket = self
            .released
            .get()
            .checked_add(1)
            .filter(|value| *value != u64::MAX)
            .ok_or("The converted-plane release fence reached its limit")?;
        let release = SyncOperation {
            semaphore: release_semaphore,
            value: ticket,
            ..acquire
        };
        let rate = RateControl {
            maximum_bitstream_size: budget,
        };
        // SAFETY: owned plane images and fences remain alive until the native
        // encode queue signals after releasing all three images to D3D.
        let submitted = unsafe {
            (input.encode_planes)(encoder.handle, &acquire, &release, &self.buffers, &rate)
        } == 0;
        // SAFETY: the imported timeline belongs to this encoder. This ticket
        // covers both the read and the external queue-family release barrier.
        let released =
            submitted && unsafe { (input.sync_wait)(release_handle, ticket, WAIT_NS) } == 0;
        if !released {
            if !submitted {
                encoder.retire_handle();
            }
            // A native failure may have queued work without its release
            // signal. Before reusing or destroying these imported images,
            // require a separate observation of complete device retirement.
            // SAFETY: encoder owns the still-live Vulkan device.
            if unsafe { (input.vk_wait_idle)(input.vk_device) } != 0 {
                let images = self.images.borrow_mut().take();
                let release_fence = self.release_fence.borrow_mut().take();
                std::mem::forget((images, fence, release_fence));
                input.adapter.poison();
                encoder.abandon();
                return Err(
                    "Vulkan could not verify that the converted PyroWave planes have retired",
                );
            }
        }
        self.released.set(ticket);
        if !submitted {
            return Err("The GPU could not encode the converted PyroWave planes");
        }
        Ok(())
    }
}

fn texture_format(format: PixelFormat, _space: ColorSpace) -> Result<u32> {
    match format {
        PixelFormat::Rgba8 => Ok(37),
        PixelFormat::Bgra8 => Ok(44),
        PixelFormat::Rgb10a2 => Ok(64),
        PixelFormat::Rgba16Float => Ok(RGBA16_FLOAT),
        _ => Err("This DXGI pixel format cannot supply the negotiated color conversion"),
    }
}

fn conversion_transfer(frame: &NativeFrame, config: &EncoderConfig) -> Result<Transfer> {
    if FrameKind::Native(frame.format) != config.input {
        return Err("The DXGI frame format changed after qualification");
    }
    let NativeFormat::D3d11Texture(format) = frame.format else {
        return Err("This route requires a shared D3D11 texture");
    };
    let color = frame
        .color
        .ok_or("The DXGI source does not identify its color space")?;
    use crate::color_policy::{self, RgbTransfer};
    Ok(
        match color_policy::transfer(format, color, config.color.space)? {
            RgbTransfer::Unorm => Transfer::Unorm,
            RgbTransfer::Pq => Transfer::Pq,
            RgbTransfer::LinearSdr => Transfer::LinearSdr,
            RgbTransfer::SdrToPq => Transfer::SdrToPq,
        },
    )
}

const SDR_WHITE_NITS: f32 = 100.0;

fn supports_import(
    properties: VkFormatProperties,
    physical: Handle,
    format: u32,
    usage: u32,
    config: &EncoderConfig,
) -> bool {
    let external = ExternalFormatQuery {
        ty: 1_000_071_000,
        next: ptr::null(),
        handle_type: D3D11_TEXTURE,
    };
    let query = ImageFormatQuery {
        ty: 1_000_059_004,
        next: &external,
        format,
        image_type: IMAGE_2D,
        tiling: 0,
        usage,
        flags: 0,
    };
    let mut external_properties = ExternalFormatProperties {
        ty: 1_000_071_001,
        next: ptr::null_mut(),
        features: 0,
        export_from_imported: 0,
        compatible: 0,
    };
    let mut limits = ImageFormatProperties {
        ty: 1_000_059_003,
        next: &mut external_properties,
        max_extent: [0; 3],
        max_mip_levels: 0,
        max_array_layers: 0,
        sample_counts: 0,
        max_resource_size: 0,
    };
    // SAFETY: this call initializes the output structures for the live device.
    (unsafe { properties(physical, &query, &mut limits) }) == 0
        && external_properties.features & 4 != 0
        && limits.max_extent[0] >= config.width
        && limits.max_extent[1] >= config.height
}
