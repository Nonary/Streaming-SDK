//! Direct Vulkan import of leased Linux capture frames into PyroWave.
//!
//! The native PyroWave 1.0 extension supplies descriptor ownership semantics and
//! a fence for the last submission. This module owns the frame layouts and lease
//! lifetime. Vulkan handles and pointers remain on the encoder thread.

#![allow(unsafe_code)]

mod truehdr;

use libloading::Library;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{FileType, fstat, major, minor, stat};
use rustix::io::Errno;
use rustix::ioctl::{Updater, ioctl, opcode};
use std::ffi::{c_char, c_void};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::ptr;
use std::time::{Duration, Instant};
use vibeshine_sdk::encoder::{
    BitDepth, ColorInfo, ColorRange, ColorSpace, EncoderConfig, EncoderError, EncoderErrorKind,
    RtxHdrSettings,
};
use vibeshine_sdk::stream::dmabuf::{DmaBufFrame, FrameColor};
use vibeshine_sdk::{
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
};

use super::{input::color_coefficients, native::Encoder};

const IMAGE_2D: u32 = 1;
const IMAGE_SAMPLED: u32 = 4;
const DRM_TILING: u32 = 1_000_158_000;
const DMA_BUF_MEMORY: u32 = 0x200;
const EXTERNAL_IMPORTABLE: u32 = 4;
const ERROR_DEVICE_LOST: i32 = -4;
const FOREIGN_QUEUE: u32 = u32::MAX - 2;
const COLOR_ASPECT: u32 = 1;
const HDR10_ST2084: u32 = 1_000_104_008;
const MAX_PLANES: usize = 4;
const MAX_MODIFIERS: u32 = 4096;
const VULKAN_SUBMISSION_UNCONFIRMED: i32 = -1001;
const ACQUIRE_WAIT: Duration = Duration::from_millis(5);

type Handle = *mut c_void;

#[repr(C)]
struct PhysicalDeviceProperties {
    s_type: u32,
    next: *mut c_void,
    // Vulkan 1.0 VkPhysicalDeviceProperties is 824 bytes, aligned to eight
    // on the 64-bit targets supported here. No fields are read from this body.
    properties: [u64; 103],
}

#[repr(C)]
#[derive(Default)]
struct DrmProperties {
    s_type: u32,
    next: *mut c_void,
    has_primary: u32,
    has_render: u32,
    primary_major: i64,
    primary_minor: i64,
    render_major: i64,
    render_minor: i64,
}

#[repr(C)]
struct DeviceIdProperties {
    s_type: u32,
    next: *mut DrmProperties,
    device_uuid: [u8; 16],
    driver_uuid: [u8; 16],
    device_luid: [u8; 8],
    device_node_mask: u32,
    device_luid_valid: u32,
}

#[repr(C)]
struct ApplicationInfo {
    s_type: u32,
    next: *const c_void,
    application_name: *const c_char,
    application_version: u32,
    engine_name: *const c_char,
    engine_version: u32,
    api_version: u32,
}

#[repr(C)]
struct InstanceCreateInfo {
    s_type: u32,
    next: *const c_void,
    flags: u32,
    application: *const ApplicationInfo,
    layer_count: u32,
    layers: *const *const c_char,
    extension_count: u32,
    extensions: *const *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ModifierProperties {
    modifier: u64,
    planes: u32,
    tiling_features: u32,
}

#[repr(C)]
struct ModifierList {
    s_type: u32,
    next: *mut c_void,
    count: u32,
    entries: *mut ModifierProperties,
}

#[repr(C)]
struct FormatProperties {
    s_type: u32,
    next: *mut c_void,
    features: [u32; 3],
}

#[repr(C)]
struct ExternalImageInfo {
    s_type: u32,
    next: *const c_void,
    handle_type: u32,
}

#[repr(C)]
struct ImageModifierInfo {
    s_type: u32,
    next: *const ExternalImageInfo,
    modifier: u64,
    sharing_mode: u32,
    family_count: u32,
    families: *const u32,
}

#[repr(C)]
struct PhysicalImageInfo {
    s_type: u32,
    next: *const ImageModifierInfo,
    format: u32,
    image_type: u32,
    tiling: u32,
    usage: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Default)]
struct ExternalImageProperties {
    s_type: u32,
    next: *mut c_void,
    features: u32,
    export_handles: u32,
    compatible_handles: u32,
}

#[repr(C)]
struct ImageFormatLimits {
    s_type: u32,
    next: *mut ExternalImageProperties,
    max_extent: [u32; 3],
    max_levels: u32,
    max_layers: u32,
    sample_counts: u32,
    max_resource_size: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SubresourceLayout {
    offset: u64,
    size: u64,
    row_pitch: u64,
    array_pitch: u64,
    depth_pitch: u64,
}

#[repr(C)]
struct ExplicitModifier {
    s_type: u32,
    next: *const c_void,
    modifier: u64,
    plane_count: u32,
    layouts: *const SubresourceLayout,
}

#[repr(C)]
struct ImageCreateInfo {
    s_type: u32,
    next: *const ExplicitModifier,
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
    family_count: u32,
    families: *const u32,
    initial_layout: u32,
}

#[repr(C)]
struct ImportInfo {
    device: Handle,
    external_handle: usize,
    handle_type: u32,
    image: *const ImageCreateInfo,
}

#[repr(C)]
#[derive(Default)]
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
struct ScaleInfo {
    view: ImageView,
    input_space: u32,
    output_space: u32,
    intermediate_format: u32,
    chroma_midpoint: f32,
    force_linear: bool,
    skip_dither: bool,
    crop: *const c_void,
    range: u32,
    range_depth: u32,
}

#[repr(C)]
struct ImageReference {
    image: Handle,
    queue_family: u32,
}

#[repr(C)]
struct GpuSync {
    references: *const ImageReference,
    count: usize,
    semaphore: u64,
    value: u64,
}

#[repr(C)]
struct RateControl {
    max_bytes: usize,
}

#[repr(C)]
struct BufferExport {
    fd: i32,
    reserved: u32,
    allocation_size: u64,
}

type NeutralHdr = unsafe extern "C" fn(
    Handle,
    *const GpuSync,
    *const GpuSync,
    *const ScaleInfo,
    *const RateControl,
    *const f32,
    f32,
) -> i32;

#[derive(Clone, Copy)]
struct GammaApi {
    encode: unsafe extern "C" fn(
        Handle,
        *const GpuSync,
        *const GpuSync,
        *const ScaleInfo,
        *const RateControl,
        *const f32,
        *const u16,
        usize,
    ) -> i32,
    neutral_hdr: unsafe extern "C" fn(
        Handle,
        *const GpuSync,
        *const GpuSync,
        *const ScaleInfo,
        *const RateControl,
        *const f32,
        f32,
        *const u16,
        usize,
    ) -> i32,
    prepare:
        unsafe extern "C" fn(Handle, *const GpuSync, *const ScaleInfo, *const u16, usize) -> i32,
    prepare_async: Option<
        unsafe extern "C" fn(
            Handle,
            *const GpuSync,
            *const ScaleInfo,
            *mut u64,
            *const u16,
            usize,
        ) -> i32,
    >,
}

impl GammaApi {
    fn load(library: &Library) -> Option<Self> {
        macro_rules! symbol {
            ($name:literal) => {
                unsafe { library.get(concat!("pyrowave_vibeshine_", $name, "_v1\0").as_bytes()) }
                    .ok()
                    .map(|function| *function)
            };
        }
        Some(Self {
            encode: symbol!("encode_gamma")?,
            neutral_hdr: symbol!("encode_neutral_hdr_gamma")?,
            prepare: symbol!("truehdr_prepare_gamma")?,
            prepare_async: symbol!("truehdr_prepare_async_gamma"),
        })
    }
}

#[derive(Clone, Copy)]
struct FrameGamma<'a> {
    api: GammaApi,
    entries: &'a [[u16; 3]],
}

impl FrameGamma<'_> {
    fn values(self) -> *const u16 {
        self.entries.as_ptr().cast()
    }

    fn len(self) -> usize {
        self.entries.len()
    }
}

#[derive(Clone, Copy)]
struct HdrBridgeApi {
    create: unsafe extern "C" fn(Handle, *mut Handle) -> i32,
    destroy: unsafe extern "C" fn(Handle),
    export: unsafe extern "C" fn(Handle, *mut BufferExport) -> i32,
    prepare: unsafe extern "C" fn(Handle, *const GpuSync, *const ScaleInfo) -> i32,
    finish: unsafe extern "C" fn(Handle, *const ScaleInfo, *const RateControl, *const f32) -> i32,
    cancel: unsafe extern "C" fn(Handle) -> i32,
    timeline: Option<HdrTimelineApi>,
}

#[derive(Clone, Copy)]
struct HdrTimelineApi {
    export: unsafe extern "C" fn(Handle, *mut i32) -> i32,
    prepare: unsafe extern "C" fn(Handle, *const GpuSync, *const ScaleInfo, *mut u64) -> i32,
    finish: unsafe extern "C" fn(Handle, *const ScaleInfo, *const RateControl, *const f32) -> i32,
}

impl HdrBridgeApi {
    fn load(library: &Library) -> Option<Self> {
        macro_rules! symbol {
            ($name:literal) => {
                *unsafe {
                    library.get(concat!("pyrowave_vibeshine_truehdr_", $name, "_v1\0").as_bytes())
                }
                .ok()?
            };
        }
        // SAFETY: the pinned extension names each versioned Linux ABI.
        Some(Self {
            create: symbol!("create"),
            destroy: symbol!("destroy"),
            export: symbol!("export"),
            prepare: symbol!("prepare"),
            finish: symbol!("finish"),
            cancel: symbol!("cancel"),
            timeline: (|| {
                Some(HdrTimelineApi {
                    export: symbol!("export_timeline"),
                    prepare: symbol!("prepare_async"),
                    finish: symbol!("finish_async"),
                })
            })(),
        })
    }
}

struct HdrBridge {
    handle: Handle,
    api: HdrBridgeApi,
}

impl HdrBridge {
    fn new(api: HdrBridgeApi, encoder: Handle) -> Result<Self, &'static str> {
        let mut handle = ptr::null_mut();
        // SAFETY: the encoder uses the same pinned native API.
        if unsafe { (api.create)(encoder, &mut handle) } != 0 || handle.is_null() {
            return Err("Vulkan could not create the RTX HDR shared buffers");
        }
        Ok(Self { handle, api })
    }

    fn buffers(&self) -> Result<[(OwnedFd, u64); 2], &'static str> {
        let mut descriptors = [const {
            BufferExport {
                fd: -1,
                allocation_size: 0,
                reserved: 0,
            }
        }; 2];
        // SAFETY: the native export function writes each of the two array elements.
        let result = unsafe { (self.api.export)(self.handle, descriptors.as_mut_ptr()) };
        let duplicate = descriptors[0].fd >= 0 && descriptors[0].fd == descriptors[1].fd;
        if duplicate {
            // A faulty library can return the same descriptor twice. Take
            // ownership exactly once so the close cannot affect another fd.
            descriptors[1].fd = -1;
        }
        let [input, output] = descriptors.map(|export| {
            if export.fd < 0 {
                None
            } else {
                // Close every transferred fd even on a partial native error.
                Some((
                    unsafe { OwnedFd::from_raw_fd(export.fd) },
                    export.allocation_size,
                ))
            }
        });
        if duplicate {
            return Err("The RTX HDR native bridge returned duplicate buffer descriptors");
        }
        if let (0, Some(input), Some(output)) = (result, input, output) {
            Ok([input, output])
        } else {
            Err("Vulkan could not export both RTX HDR buffer descriptors")
        }
    }

    fn timeline(&self) -> Option<OwnedFd> {
        let api = self.api.timeline?;
        let mut fd = -1;
        // SAFETY: native bridge exports an independently owned descriptor.
        let result = unsafe { (api.export)(self.handle, &mut fd) };
        if fd < 0 {
            return None;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        (result == 0).then_some(fd)
    }
}

impl Drop for HdrBridge {
    fn drop(&mut self) {
        // SAFETY: the renderer settles every Vulkan and CUDA use before drop.
        unsafe { (self.api.destroy)(self.handle) };
    }
}

struct ActiveHdr {
    renderer: truehdr::TrueHdr,
    bridge: HdrBridge,
}

struct HdrFrame<'a> {
    sync: &'a GpuSync,
    scaling: &'a ScaleInfo,
    rate: &'a RateControl,
    transform: &'a [[f32; 4]; 3],
    output_size: (u32, u32),
    settings: RtxHdrSettings,
    gamma: Option<FrameGamma<'a>>,
}

#[repr(C)]
#[derive(Default)]
struct SyncFileInfo {
    name: [u8; 32],
    status: i32,
    flags: u32,
    count: u32,
    padding: u32,
    fences: u64,
}

type GetProc =
    unsafe extern "system" fn(Handle, *const c_char) -> Option<unsafe extern "system" fn()>;
type GetPhysicalProperties = unsafe extern "system" fn(Handle, *mut PhysicalDeviceProperties);
type CreateInstance =
    unsafe extern "system" fn(*const InstanceCreateInfo, *const c_void, *mut Handle) -> i32;
type DestroyInstance = unsafe extern "system" fn(Handle, *const c_void);
type EnumerateDevices = unsafe extern "system" fn(Handle, *mut u32, *mut Handle) -> i32;
type GetFormats = unsafe extern "system" fn(Handle, u32, *mut FormatProperties);
type GetImageProperties =
    unsafe extern "system" fn(Handle, *const PhysicalImageInfo, *mut ImageFormatLimits) -> i32;
type DeviceWaitIdle = unsafe extern "system" fn(Handle) -> i32;
type ImportImage = unsafe extern "C" fn(*const ImportInfo, *mut Handle) -> i32;
type GetView = unsafe extern "C" fn(Handle, u32, u32, *mut ImageView) -> i32;
type DestroyImage = unsafe extern "C" fn(Handle);
type ScaleEncode = unsafe extern "C" fn(
    Handle,
    *const GpuSync,
    *const GpuSync,
    *const ScaleInfo,
    *const RateControl,
    *const f32,
) -> i32;
type NativeProbe = unsafe extern "C" fn(Handle, bool, bool, usize, *const f32) -> i32;
type Flush = unsafe extern "C" fn(Handle);
type FenceSignaled = unsafe extern "C" fn(Handle) -> u32;

macro_rules! proc {
    ($get:expr, $handle:expr, $name:expr, $type:ty) => {{
        // SAFETY: the handle belongs to the named Vulkan loader and the
        // exact Vulkan command ABI determines the function pointer type.
        let function = unsafe { $get($handle, $name.as_ptr()) }
            .ok_or("The Vulkan device does not expose the required import commands")?;
        unsafe { std::mem::transmute::<unsafe extern "system" fn(), $type>(function) }
    }};
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ImportLayout {
    format: u32,
    modifier: u64,
    plane_count: usize,
    extent: (u32, u32),
}

/// Owned by one submit call. This image has never been used by a GPU
/// command, so a rejected fence or budget retry can release it immediately.
pub(super) struct PreparedImage<'a> {
    _owner: &'a Encoder,
    image: Handle,
    destroy: DestroyImage,
}

impl PreparedImage<'_> {
    fn into_submission(self) -> Handle {
        std::mem::ManuallyDrop::new(self).image
    }
}

impl Drop for PreparedImage<'_> {
    fn drop(&mut self) {
        // SAFETY: the submit call keeps this image's library and device live.
        unsafe { (self.destroy)(self.image) };
    }
}

pub(super) struct DmaBufInput {
    _legacy_vulkan: Option<Library>,
    device: Handle,
    physical: Handle,
    vk_device: Handle,
    device_uuid: [u8; 16],
    formats: GetFormats,
    image_properties: GetImageProperties,
    checked_layout: Option<ImportLayout>,
    wait_idle: DeviceWaitIdle,
    import_image: ImportImage,
    image_view: GetView,
    destroy: DestroyImage,
    scale_encode: ScaleEncode,
    gamma: Option<GammaApi>,
    neutral_hdr: Option<NeutralHdr>,
    hdr_api: Option<HdrBridgeApi>,
    hdr: Option<Result<ActiveHdr, &'static str>>,
    hdr_retry_at: Option<Instant>,
    hdr_startup_unsettled: bool,
    hdr_outcome: crate::hdr_outcome::HdrOutcome,
    logger: Logger,
    native_probe: NativeProbe,
    flush: Flush,
    fence_signaled: FenceSignaled,
    lost: bool,
}

impl DmaBufInput {
    /// The caller keeps the loaded PyroWave library and device alive until this
    /// adapter and its encoder have retired on the same thread.
    pub(super) unsafe fn load(
        library: &Library,
        device: Handle,
        adapter: Option<&str>,
        logger: Logger,
    ) -> Result<Self, &'static str> {
        if cfg!(not(target_pointer_width = "64")) {
            return Err("Direct PyroWave DMA-BUF import requires a 64-bit Vulkan ABI");
        }
        macro_rules! symbol {
            ($library:expr, $name:literal, $type:ty) => {
                *unsafe { $library.get::<$type>(concat!($name, "\0").as_bytes()) }
                    .map_err(|_| "The PyroWave native DMA-BUF or Vulkan ABI is unavailable")?
            };
        }
        let ownership = symbol!(
            library,
            "pyrowave_amaterasu_import_fd_contract_v1",
            unsafe extern "C" fn() -> u32
        );
        // SAFETY: the feature marker's stable ABI has no arguments.
        if unsafe { ownership() } != 1 {
            return Err("The PyroWave library did not confirm DMA-BUF descriptor ownership");
        }
        let get_handles = symbol!(
            library,
            "pyrowave_device_get_vk_device_handles",
            unsafe extern "C" fn(Handle, *mut Handle, *mut Handle, *mut Handle)
        );
        let (mut instance, mut physical, mut vk_device) =
            (ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
        // SAFETY: device belongs to this loaded library and the outputs are writable.
        unsafe { get_handles(device, &mut instance, &mut physical, &mut vk_device) };
        if instance.is_null() || physical.is_null() || vk_device.is_null() {
            return Err("PyroWave did not return a live Vulkan device");
        }
        type GetNativeLoader = unsafe extern "C" fn() -> Option<GetProc>;
        // SAFETY: the private ABI returns the Vulkan loader used to create the
        // native handles. Its lifetime is backed by the live PyroWave library.
        let native_loader = unsafe {
            library.get::<GetNativeLoader>(b"pyrowave_vibeshine_get_vk_instance_proc_addr_v1\0")
        };
        let (legacy_vulkan, get_instance_proc) = if let Ok(get_loader) = native_loader {
            let get_proc = unsafe { get_loader() }
                .ok_or("The PyroWave library did not identify its Vulkan loader")?;
            (None, get_proc)
        } else {
            if std::env::var_os("GRANITE_VULKAN_LIBRARY").is_some_and(|path| !path.is_empty()) {
                return Err(
                    "The installed PyroWave library cannot verify its configured Vulkan loader",
                );
            }
            // SAFETY: the legacy system loader stays alive with the import adapter.
            let vulkan = unsafe { Library::new("libvulkan.so.1") }
                .map_err(|_| "The Vulkan loader could not be opened")?;
            let get_proc = symbol!(vulkan, "vkGetInstanceProcAddr", GetProc);
            (Some(vulkan), get_proc)
        };
        let properties = proc!(
            get_instance_proc,
            instance,
            c"vkGetPhysicalDeviceProperties2",
            GetPhysicalProperties
        );
        let formats = proc!(
            get_instance_proc,
            instance,
            c"vkGetPhysicalDeviceFormatProperties2",
            GetFormats
        );
        let image_properties = proc!(
            get_instance_proc,
            instance,
            c"vkGetPhysicalDeviceImageFormatProperties2",
            GetImageProperties
        );
        let get_device_proc = proc!(get_instance_proc, instance, c"vkGetDeviceProcAddr", GetProc);
        let wait_idle = proc!(
            get_device_proc,
            vk_device,
            c"vkDeviceWaitIdle",
            DeviceWaitIdle
        );
        let device_uuid = verify_render_node(properties, physical, adapter)?;
        Ok(Self {
            _legacy_vulkan: legacy_vulkan,
            device,
            physical,
            vk_device,
            device_uuid,
            formats,
            image_properties,
            checked_layout: None,
            wait_idle,
            import_image: symbol!(library, "pyrowave_image_create", ImportImage),
            image_view: symbol!(library, "pyrowave_image_get_image_view", GetView),
            destroy: symbol!(library, "pyrowave_image_destroy", DestroyImage),
            scale_encode: symbol!(
                library,
                "pyrowave_amaterasu_encode_scaled_color_v1",
                ScaleEncode
            ),
            gamma: GammaApi::load(library),
            neutral_hdr: unsafe {
                library.get::<NeutralHdr>(b"pyrowave_vibeshine_encode_neutral_hdr_v1\0")
            }
            .ok()
            .map(|function| *function),
            hdr_api: HdrBridgeApi::load(library),
            hdr: None,
            hdr_retry_at: None,
            hdr_startup_unsettled: false,
            hdr_outcome: Default::default(),
            logger,
            native_probe: symbol!(library, "pyrowave_amaterasu_probe_color_v1", NativeProbe),
            flush: symbol!(library, "pyrowave_amaterasu_wait_idle_v1", Flush),
            fence_signaled: symbol!(
                library,
                "pyrowave_amaterasu_frame_fence_signaled_v1",
                FenceSignaled
            ),
            lost: false,
        })
    }

    fn check_format(&mut self, frame: &DmaBufFrame, format: u32) -> Result<(), &'static str> {
        // These queries describe a device capability, not an individual buffer.
        // The backing, plane descriptors, fences and Vulkan import itself are
        // still verified on every frame, including buffers with this layout.
        let layout = ImportLayout {
            format,
            modifier: frame.modifier,
            plane_count: frame.planes.len(),
            extent: (frame.width, frame.height),
        };
        if self.checked_layout == Some(layout) {
            return Ok(());
        }
        let mut list = ModifierList {
            s_type: 1_000_158_000,
            next: ptr::null_mut(),
            count: 0,
            entries: ptr::null_mut(),
        };
        let mut props = FormatProperties {
            s_type: 1_000_059_002,
            next: ptr::from_mut(&mut list).cast(),
            features: [0; 3],
        };
        // SAFETY: linked Vulkan out structs and their output arrays live through
        // the two queries. Vulkan's second query is bounded by list.count.
        unsafe { (self.formats)(self.physical, format, &mut props) };
        if !(1..=MAX_MODIFIERS).contains(&list.count) {
            return Err("The selected Vulkan device exposes no bounded DRM modifier list");
        }
        let mut entries = vec![ModifierProperties::default(); list.count as usize];
        list.entries = entries.as_mut_ptr();
        unsafe { (self.formats)(self.physical, format, &mut props) };
        let format_sampled = 1;
        if !entries.iter().take(list.count as usize).any(|entry| {
            entry.modifier == frame.modifier
                && entry.tiling_features & format_sampled != 0
                && entry.planes as usize == frame.planes.len()
        }) {
            return Err("The exact DMA-BUF format, modifier and plane layout cannot be sampled");
        }
        let external = ExternalImageInfo {
            s_type: 1_000_071_000,
            next: ptr::null(),
            handle_type: DMA_BUF_MEMORY,
        };
        let modifier = ImageModifierInfo {
            s_type: 1_000_158_002,
            next: &external,
            modifier: frame.modifier,
            sharing_mode: 0,
            family_count: 0,
            families: ptr::null(),
        };
        let info = PhysicalImageInfo {
            s_type: 1_000_059_004,
            next: &modifier,
            format,
            image_type: IMAGE_2D,
            tiling: DRM_TILING,
            usage: IMAGE_SAMPLED,
            flags: 0,
        };
        let mut external_limits = ExternalImageProperties {
            s_type: 1_000_071_001,
            ..Default::default()
        };
        let mut limits = ImageFormatLimits {
            s_type: 1_000_059_003,
            next: &mut external_limits,
            max_extent: [0; 3],
            max_levels: 0,
            max_layers: 0,
            sample_counts: 0,
            max_resource_size: 0,
        };
        // SAFETY: all linked Vulkan structures remain live through the call.
        if unsafe { (self.image_properties)(self.physical, &info, &mut limits) } != 0
            || external_limits.features & EXTERNAL_IMPORTABLE == 0
            || external_limits.compatible_handles & DMA_BUF_MEMORY == 0
            || frame.width > limits.max_extent[0]
            || frame.height > limits.max_extent[1]
        {
            return Err("The selected Vulkan device cannot import this DMA-BUF extent");
        }
        self.checked_layout = Some(layout);
        Ok(())
    }

    /// Exercise device conversion on synthetic GPU pixels. The caller reads and
    /// validates the actual bitstream. The first real frame still verifies the
    /// producer's exact layout and acquire fences.
    pub(super) unsafe fn probe(
        &mut self,
        encoder: Handle,
        max_bytes: usize,
        color: &ColorInfo,
        bit_depth: BitDepth,
    ) -> Result<(), &'static str> {
        let pq = color.space == ColorSpace::Bt2020Pq;
        let ten_bit = bit_depth == BitDepth::Ten;
        let transform = color_coefficients(color, ten_bit);
        // SAFETY: the caller owns the live encoder on this PyroWave device.
        if unsafe {
            (self.native_probe)(encoder, pq, ten_bit, max_bytes, transform.as_ptr().cast())
        } != 0
        {
            return Err("PyroWave did not encode the exact GPU probe configuration");
        }
        Ok(())
    }

    /// The caller must retain the native device and library if a failed wait
    /// prevented proving retirement of its imported image.
    pub(super) fn is_lost(&self) -> bool {
        self.lost
    }

    /// Bind external memory only. No image access, layout transition or
    /// queue submission is allowed until ALL acquire fences have succeeded.
    pub(super) fn prepare_import<'a>(
        &mut self,
        encoder: &'a Encoder,
        frame: &DmaBufFrame,
    ) -> Result<PreparedImage<'a>, &'static str> {
        if self.lost {
            return Err("The PyroWave Vulkan device lost its previous frame completion");
        }
        let (format, _) = pixel_format(frame.fourcc)
            .ok_or("The DMA-BUF fourcc is unsupported for PyroWave GPU conversion")?;
        let backing = presentation_backing(frame)?;
        self.check_format(frame, format)?;
        Ok(PreparedImage {
            _owner: encoder,
            image: self.import(frame, backing, format)?,
            destroy: self.destroy,
        })
    }

    #[cfg(test)]
    pub(super) fn uses_truehdr_timeline_for_test(&self) -> bool {
        matches!(&self.hdr, Some(Ok(active)) if active.renderer.uses_timeline())
    }

    /// Submit one frame without CPU mapping. The native image retires and the
    /// source lease is released only after the submitted GPU read and ownership
    /// transfer are known complete.
    pub(super) unsafe fn encode(
        &mut self,
        encoder: &Encoder,
        frame: DmaBufFrame,
        prepared: Option<PreparedImage<'_>>,
        max_bytes: usize,
        config: &EncoderConfig,
        decision: &mut vibeshine_sdk::outcome::Decision,
    ) -> Result<usize, &'static str> {
        if self.lost {
            return Err("The PyroWave Vulkan device lost its previous frame completion");
        }
        let color = &config.color;
        let pq = color.space == ColorSpace::Bt2020Pq;
        let ten_bit = config.bit_depth == BitDepth::Ten;
        let input_pq = matches!(frame.color, FrameColor::Bt2020Pq(_));
        let expand = pq && !input_pq;
        let hdr = RtxHdrSettings::from_tuning(&config.tuning)
            .map_err(|_| "The RTX HDR session configuration is invalid")?;
        if matches!(frame.color, FrameColor::Unknown) {
            return Err(
                "The captured DMA-BUF has no verified color transfer for PyroWave conversion",
            );
        }
        if pq && !ten_bit {
            return Err("PQ output requires a ten-bit PyroWave profile");
        }
        if input_pq && !pq {
            return Err("The captured PQ frame does not match the configured SDR PyroWave output");
        }
        let gamma = match &frame.gamma_lut {
            Some(lut) => {
                let api = self.gamma.ok_or(
                    "The installed PyroWave library cannot apply the captured CRTC gamma calibration",
                )?;
                Some(FrameGamma {
                    api,
                    entries: lut.entries(),
                })
            }
            None => None,
        };
        // Session checked every fence on this frame. If preparation wasn't
        // possible while waiting, use the ordinary import path.
        let image = match prepared {
            Some(image) => image,
            None => self.prepare_import(encoder, &frame)?,
        }
        .into_submission();
        let mut view = ImageView::default();
        // SAFETY: image was imported on this device and is valid until destroyed.
        if unsafe { (self.image_view)(image, COLOR_ASPECT, IMAGE_SAMPLED, &mut view) } != 0 {
            unsafe { (self.destroy)(image) };
            return Err("The imported DMA-BUF has no sampleable Vulkan image view");
        }
        let scaling = ScaleInfo {
            view,
            input_space: if input_pq { HDR10_ST2084 } else { 0 },
            output_space: if pq { HDR10_ST2084 } else { 0 },
            intermediate_format: if ten_bit { 70 } else { 9 }, // R16_UNORM or R8_UNORM.
            chroma_midpoint: if ten_bit {
                512.0 / 1023.0
            } else {
                128.0 / 255.0
            },
            force_linear: false,
            skip_dither: true,
            crop: ptr::null(),
            range: u32::from(color.range == ColorRange::Limited),
            range_depth: if ten_bit { 10 } else { 8 },
        };
        let reference = ImageReference {
            image,
            queue_family: FOREIGN_QUEUE,
        };
        let sync = GpuSync {
            references: &reference,
            count: 1,
            semaphore: 0,
            value: 0,
        };
        let transform = color_coefficients(color, ten_bit);
        let rate = RateControl { max_bytes };
        // SAFETY: the caller owns the live encoder and both frame and imported
        // image are live throughout this submission and until confirmed retirement.
        let result = if expand {
            self.encode_expanded_hdr(
                encoder.handle,
                decision,
                HdrFrame {
                    sync: &sync,
                    scaling: &scaling,
                    rate: &rate,
                    transform: &transform,
                    output_size: (config.width, config.height),
                    settings: hdr,
                    gamma,
                },
            )
        } else if let Some(gamma) = gamma {
            // SAFETY: immutable packed RGB16 triplets live with this frame.
            // The native entry point copies or uploads the LUT before returning.
            Ok(unsafe {
                (gamma.api.encode)(
                    encoder.handle,
                    &sync,
                    &sync,
                    &scaling,
                    &rate,
                    transform.as_ptr().cast(),
                    gamma.values(),
                    gamma.len(),
                )
            })
        } else {
            Ok(unsafe {
                (self.scale_encode)(
                    encoder.handle,
                    &sync,
                    &sync,
                    &scaling,
                    &rate,
                    transform.as_ptr().cast(),
                )
            })
        };
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                // HDR staging either failed before submission or proved source
                // retirement before starting CUDA. CUDA-only uncertainty pins
                // its two intermediate buffers and device, not the capture lease.
                unsafe { (self.destroy)(image) };
                return Err(error);
            }
        };
        let readback = if result == 0 {
            encoder.readback_size()
        } else {
            Err("PyroWave GPU conversion or encode failed")
        };
        // SAFETY: successful readback has waited on this encoder's submission.
        // Verify its fence also covers release back to the capture producer.
        let frame_retired =
            readback.is_ok() && unsafe { (self.fence_signaled)(encoder.handle) == 1 };
        let mut device_lost = false;
        if !frame_retired {
            // SAFETY: flushes native Granite work before Vulkan waits on this
            // session's device. The host bounds waiting on this provider thread.
            unsafe { (self.flush)(self.device) };
            let wait = unsafe { (self.wait_idle)(self.vk_device) };
            // Vulkan device loss is equivalent to a successful wait for deciding
            // whether resources are in use. Other wait errors provide no such proof.
            device_lost = wait == ERROR_DEVICE_LOST;
            if wait != 0 && !device_lost {
                // Keep the producer's read lease when the device cannot prove
                // that it is done. A failed session cannot accept another frame.
                self.lost = true;
                std::mem::forget(frame);
                return Err(
                    "The PyroWave device could not verify GPU release of the DMA-BUF lease",
                );
            }
            if let Some(Ok(active)) = &self.hdr
                && !active.renderer.settle()
            {
                self.lost = true;
                std::mem::forget(self.hdr.take());
            }
        }
        // SAFETY: the per-frame fence or a successful device-idle wait retired
        // the last GPU read and the queue-ownership transfer.
        unsafe { (self.destroy)(image) };
        if device_lost {
            return Err("The Vulkan device was lost during PyroWave frame retirement");
        }
        readback
    }

    fn encode_expanded_hdr(
        &mut self,
        encoder: Handle,
        decision: &mut vibeshine_sdk::outcome::Decision,
        frame: HdrFrame<'_>,
    ) -> Result<i32, &'static str> {
        let HdrFrame {
            sync,
            scaling,
            rate,
            transform,
            output_size,
            settings,
            gamma,
        } = frame;
        let mut degradation = None;
        if settings.enabled {
            if self
                .hdr_retry_at
                .is_some_and(|retry| Instant::now() >= retry)
            {
                self.hdr = None;
                self.hdr_retry_at = None;
            }
            let active = self.hdr.get_or_insert_with(|| {
                let api = self
                    .hdr_api
                    .ok_or("The PyroWave library lacks NVIDIA RTX HDR staging")?;
                let bridge = HdrBridge::new(api, encoder)?;
                let renderer = match truehdr::TrueHdr::open(
                    &truehdr::runtime_root(),
                    self.device_uuid,
                    output_size,
                    bridge.buffers()?,
                    bridge.timeline(),
                    settings,
                    &self.logger,
                ) {
                    Ok(renderer) => renderer,
                    Err(truehdr::OpenFailure::Retired(reason)) => return Err(reason),
                    Err(truehdr::OpenFailure::Unsettled(reason)) => {
                        // No frame reached the CUDA bridge. Its setup owner retained
                        // the uncertain resources. Use neutral Vulkan PQ for this instance.
                        self.hdr_startup_unsettled = true;
                        return Err(reason);
                    }
                };
                Ok(ActiveHdr { renderer, bridge })
            });
            match active {
                Ok(active) => {
                    let bridge = &active.bridge;
                    let asynchronous = bridge.api.timeline.filter(|_| {
                        active.renderer.uses_timeline()
                            && gamma.is_none_or(|gamma| gamma.api.prepare_async.is_some())
                    });
                    let mut ready = 0;
                    // SAFETY: both prepare variants transfer GPU buffers to CUDA.
                    // The asynchronous variant queues its ready edge after source retirement.
                    let prepared = unsafe {
                        match (asynchronous, gamma) {
                            (Some(api), None) => {
                                (api.prepare)(bridge.handle, sync, scaling, &mut ready)
                            }
                            (Some(_), Some(gamma)) => {
                                gamma.api.prepare_async.expect("gamma timeline entry")(
                                    bridge.handle,
                                    sync,
                                    scaling,
                                    &mut ready,
                                    gamma.values(),
                                    gamma.len(),
                                )
                            }
                            (None, Some(gamma)) => (gamma.api.prepare)(
                                bridge.handle,
                                sync,
                                scaling,
                                gamma.values(),
                                gamma.len(),
                            ),
                            (None, None) => (bridge.api.prepare)(bridge.handle, sync, scaling),
                        }
                    };
                    match prepared {
                        0 => match active.renderer.run(settings, asynchronous.map(|_| ready)) {
                            Ok(()) => {
                                self.hdr_outcome.applied(decision);
                                let finish =
                                    asynchronous.map_or(bridge.api.finish, |api| api.finish);
                                return Ok(unsafe {
                                    finish(bridge.handle, scaling, rate, transform.as_ptr().cast())
                                });
                            }
                            Err(error) if error.retired => {
                                // SAFETY: CUDA has stopped using both exported buffers.
                                let cancelled = unsafe { (bridge.api.cancel)(bridge.handle) };
                                if cancelled != 0 {
                                    // Native cancellation may have submitted a Vulkan
                                    // ownership transfer. Settle it as a failure.
                                    return Ok(cancelled);
                                }
                                degradation = Some(error.cause);
                            }
                            Err(error) => {
                                // Keep the bridge, CUDA mappings and entire Vulkan
                                // device pinned. Async staging also needs Vulkan
                                // settlement before we return the capture lease.
                                self.lost = true;
                                std::mem::forget(self.hdr.take());
                                if asynchronous.is_some() {
                                    EncoderError::new(EncoderErrorKind::Interrupted, error.cause).warn(
                                        &self.logger, "pyrowave.rtx_hdr", "The CUDA effect did not retire",
                                        "The affected encoder stops while its in-flight GPU resources remain owned.",
                                    );
                                    return Ok(VULKAN_SUBMISSION_UNCONFIRMED);
                                }
                                return Err(error.cause);
                            }
                        },
                        VULKAN_SUBMISSION_UNCONFIRMED => return Ok(VULKAN_SUBMISSION_UNCONFIRMED),
                        _ => {
                            degradation =
                                Some("Vulkan could not prepare the source for NVIDIA RTX HDR")
                        }
                    }
                }
                Err(reason) => degradation = Some(*reason),
            }
            if let Some(reason) = degradation
                && self.hdr_retry_at.is_none()
                && !self.hdr_startup_unsettled
            {
                self.hdr_retry_at = Some(Instant::now() + Duration::from_secs(1));
                self.hdr = Some(Err(reason));
            }
        }

        if gamma.is_none() && self.neutral_hdr.is_none() {
            return Err(degradation.unwrap_or(
                "The PyroWave library cannot convert the SDR source to the requested PQ output",
            ));
        }
        if settings.enabled {
            self.hdr_outcome
                .neutral(decision, &self.logger, degradation);
        }
        // SAFETY: CUDA never received this frame or its submitted use retired.
        // The original source remains leased for neutral Vulkan conversion.
        let white_nits = 100.0 + f32::from(settings.sdr_brightness);
        if let Some(gamma) = gamma {
            Ok(unsafe {
                (gamma.api.neutral_hdr)(
                    encoder,
                    sync,
                    sync,
                    scaling,
                    rate,
                    transform.as_ptr().cast(),
                    white_nits,
                    gamma.values(),
                    gamma.len(),
                )
            })
        } else {
            let neutral = self.neutral_hdr.expect("verified neutral conversion entry");
            Ok(unsafe {
                neutral(
                    encoder,
                    sync,
                    sync,
                    scaling,
                    rate,
                    transform.as_ptr().cast(),
                    white_nits,
                )
            })
        }
    }

    fn import(
        &self,
        frame: &DmaBufFrame,
        backing: &OwnedFd,
        format: u32,
    ) -> Result<Handle, &'static str> {
        let mut layouts = [SubresourceLayout::default(); MAX_PLANES];
        for (plane, layout) in frame.planes.iter().zip(&mut layouts) {
            layout.offset = plane.offset.into();
            layout.row_pitch = plane.pitch.into();
        }
        let modifier = ExplicitModifier {
            s_type: 1_000_158_004,
            next: ptr::null(),
            modifier: frame.modifier,
            plane_count: frame.planes.len() as u32,
            layouts: layouts.as_ptr(),
        };
        let vk_image = ImageCreateInfo {
            s_type: 14,
            next: &modifier,
            flags: 0,
            image_type: IMAGE_2D,
            format,
            extent: [frame.width, frame.height, 1],
            mip_levels: 1,
            array_layers: 1,
            samples: 1,
            tiling: DRM_TILING,
            usage: IMAGE_SAMPLED,
            sharing_mode: 0,
            family_count: 0,
            families: ptr::null(),
            initial_layout: 0,
        };
        let duplicate = backing
            .try_clone()
            .map_err(|_| "Could not duplicate the capture DMA-BUF")?;
        let info = ImportInfo {
            device: self.device,
            external_handle: duplicate.as_raw_fd() as usize,
            handle_type: DMA_BUF_MEMORY,
            image: &vk_image,
        };
        let mut image = ptr::null_mut();
        // SAFETY: Vulkan layouts and the private descriptor are valid. The exact
        // native marker requires the callee to consume this duplicate on success
        // and leave it owned by us on every failure path.
        if unsafe { (self.import_image)(&info, &mut image) } != 0 {
            return Err("PyroWave could not import the selected presentation DMA-BUF");
        }
        let _ = duplicate.into_raw_fd();
        if image.is_null() {
            return Err("PyroWave returned an empty Vulkan image for the presentation");
        }
        Ok(image)
    }
}

/// Resolve an operator-selected render node before PyroWave picks its Vulkan
/// device. Query the physical device's exact DRM minor and UUID so identical
/// GPUs cannot be mistaken for one another.
pub(super) fn render_node_uuid(
    library: &Library,
    expected: (i64, i64),
) -> Result<[u8; 16], &'static str> {
    if cfg!(not(target_pointer_width = "64")) {
        return Err("PyroWave render-node selection requires a 64-bit Vulkan ABI");
    }
    type ResolveDrmUuid = unsafe extern "C" fn(i64, i64, *mut [u8; 16]) -> i32;
    // SAFETY: the private versioned ABI accepts a DRM identity and writes the
    // matching Vulkan UUID. Its resident instance is shared with the encoder.
    if let Ok(resolve) =
        unsafe { library.get::<ResolveDrmUuid>(b"pyrowave_vibeshine_render_node_uuid_v1\0") }
    {
        let mut uuid = [0; 16];
        if unsafe { resolve(expected.0, expected.1, &mut uuid) } == 0 && uuid != [0; 16] {
            return Ok(uuid);
        }
        return Err("No PyroWave Vulkan device matches the requested DRM render node");
    }
    // SAFETY: resolve the installed loader from this trusted process, keeping
    // it loaded until the legacy temporary instance and its resources retire.
    let loader = unsafe { Library::new("libvulkan.so.1") }
        .map_err(|_| "The Vulkan loader could not be opened to resolve the render node")?;
    let get_proc = unsafe { loader.get::<GetProc>(b"vkGetInstanceProcAddr") }
        .map_err(|_| "The Vulkan loader cannot resolve instance commands")?;
    // The core destroy symbol is always exposed by the Vulkan loader. Resolve it
    // before creating the instance so every successful create has a cleanup.
    let destroy = unsafe { loader.get::<DestroyInstance>(b"vkDestroyInstance") }
        .map_err(|_| "The Vulkan loader cannot destroy a probe instance")?;
    let create = proc!(
        *get_proc,
        ptr::null_mut(),
        c"vkCreateInstance",
        CreateInstance
    );
    let app = ApplicationInfo {
        s_type: 0,
        next: ptr::null(),
        application_name: c"Amaterasu PyroWave".as_ptr(),
        application_version: 0,
        engine_name: ptr::null(),
        engine_version: 0,
        api_version: (1 << 22) | (3 << 12), // Vulkan 1.3
    };
    let create_info = InstanceCreateInfo {
        s_type: 1,
        next: ptr::null(),
        flags: 0,
        application: &app,
        layer_count: 0,
        layers: ptr::null(),
        extension_count: 0,
        extensions: ptr::null(),
    };
    let mut handle = ptr::null_mut();
    // SAFETY: create info and its application descriptor remain live through the call.
    if unsafe { create(&create_info, ptr::null(), &mut handle) } != 0 || handle.is_null() {
        return Err("Could not create a Vulkan instance to resolve the selected render node");
    }
    let instance = VulkanInstance {
        handle,
        destroy: *destroy,
    };
    let enumerate = proc!(
        *get_proc,
        handle,
        c"vkEnumeratePhysicalDevices",
        EnumerateDevices
    );
    let properties = proc!(
        *get_proc,
        handle,
        c"vkGetPhysicalDeviceProperties2",
        GetPhysicalProperties
    );
    let mut count = 0;
    // SAFETY: this instance is live and the call returns the available count.
    if unsafe { enumerate(instance.handle, &mut count, ptr::null_mut()) } != 0
        || !(1..=64).contains(&count)
    {
        return Err("The Vulkan loader returned no devices within the probe limit");
    }
    let mut devices = vec![ptr::null_mut(); count as usize];
    // SAFETY: the input count bounds the driver writes to our array. Vulkan
    // INCOMPLETE leaves device discovery unresolved and is reported as failure.
    if unsafe { enumerate(instance.handle, &mut count, devices.as_mut_ptr()) } != 0 {
        return Err("The Vulkan device inventory changed during render-node discovery");
    }
    devices
        .into_iter()
        .take(count as usize)
        .find_map(|physical| {
            let (node, uuid) = device_identity(properties, physical)?;
            (node == expected && uuid != [0; 16]).then_some(uuid)
        })
        .ok_or("No Vulkan physical device matches the requested DRM render node")
}

struct VulkanInstance {
    handle: Handle,
    destroy: DestroyInstance,
}

impl Drop for VulkanInstance {
    fn drop(&mut self) {
        // SAFETY: this instance is owned here, and its Vulkan loader is live.
        unsafe { (self.destroy)(self.handle, ptr::null()) };
    }
}

pub(super) fn render_node_identity(path: &str) -> Result<(i64, i64), &'static str> {
    let node = stat(path).map_err(|_| "The requested PyroWave render node is inaccessible")?;
    let (node_major, node_minor) = (major(node.st_rdev), minor(node.st_rdev));
    if FileType::from_raw_mode(node.st_mode) != FileType::CharacterDevice
        || node_major != 226
        || node_minor < 128
    {
        return Err("The requested PyroWave path is not a DRM render node");
    }
    Ok((node_major.into(), node_minor.into()))
}

fn verify_render_node(
    query: GetPhysicalProperties,
    physical: Handle,
    expected: Option<&str>,
) -> Result<[u8; 16], &'static str> {
    let (node, uuid) = device_identity(query, physical)
        .ok_or("The selected Vulkan device did not identify a hardware DRM render node")?;
    if let Some(expected) = expected {
        let matches = if let Some(hex) = expected.strip_prefix("uuid:") {
            hex.len() == 32
                && hex
                    .as_bytes()
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .zip(uuid)
                    .all(|(pair, byte)| {
                        let high = char::from(pair[0]).to_digit(16);
                        let low = char::from(pair[1]).to_digit(16);
                        high.zip(low)
                            .is_some_and(|(high, low)| (high << 4) | low == u32::from(byte))
                    })
        } else {
            node == render_node_identity(expected)?
        };
        if !matches {
            return Err("The PyroWave Vulkan device does not match the requested adapter identity");
        }
    }
    Ok(uuid)
}

fn device_identity(
    query: GetPhysicalProperties,
    physical: Handle,
) -> Option<((i64, i64), [u8; 16])> {
    let mut drm = DrmProperties {
        s_type: 1_000_353_000,
        ..Default::default()
    };
    let mut identity = DeviceIdProperties {
        s_type: 1_000_071_004,
        next: &mut drm,
        device_uuid: [0; 16],
        driver_uuid: [0; 16],
        device_luid: [0; 8],
        device_node_mask: 0,
        device_luid_valid: 0,
    };
    let mut props = PhysicalDeviceProperties {
        s_type: 1_000_059_001,
        next: ptr::from_mut(&mut identity).cast(),
        properties: [0; 103],
    };
    // SAFETY: the pinned 64-bit VkPhysicalDeviceProperties2 and its chained
    // ID and DRM properties are live and writable throughout the query.
    unsafe { query(physical, &mut props) };
    (drm.has_render == 1).then_some(((drm.render_major, drm.render_minor), identity.device_uuid))
}

/// Keep an unread capture lease with the caller until its producer fences
/// succeed. A failed fence is a property of this frame, not of the encoder.
#[derive(Default)]
pub(super) struct AcquireReadiness {
    blocked: Option<(&'static str, Decision)>,
}

impl AcquireReadiness {
    pub(super) fn check(
        &mut self,
        frame: &DmaBufFrame,
        logger: &Logger,
        prepare: impl FnOnce(),
    ) -> Result<(), Decision> {
        let mut prepare = Some(prepare);
        self.check_with(frame, logger, |fence, deadline| {
            wait_acquire(fence, deadline, &mut prepare)
        })
    }

    fn check_with(
        &mut self,
        frame: &DmaBufFrame,
        logger: &Logger,
        mut wait: impl FnMut(&OwnedFd, Instant) -> Result<(), &'static str>,
    ) -> Result<(), Decision> {
        let deadline = Instant::now() + ACQUIRE_WAIT;
        let result = frame
            .planes
            .iter()
            .filter_map(|plane| plane.acquire_fence.as_ref())
            .try_for_each(|fence| wait(fence, deadline));
        match result {
            Ok(()) => {
                self.blocked = None;
                Ok(())
            }
            Err(reason) => {
                if let Some((previous, decision)) = &self.blocked
                    && *previous == reason
                {
                    return Err(decision.clone());
                }
                let decision = Decision::explained(
                        logger,
                        Warning::new(
                            "A captured frame is not ready for PyroWave",
                            reason,
                            "The encoder leaves the frame unread; the host can retry or drop it at its deadline.",
                        )
                        .for_operation("pyrowave.acquire_fence", FailureAction::Degrade),
                );
                self.blocked = Some((reason, decision.clone()));
                Err(decision)
            }
        }
    }
}

fn presentation_backing(frame: &DmaBufFrame) -> Result<&OwnedFd, &'static str> {
    if frame.planes.is_empty()
        || frame.planes.len() > MAX_PLANES
        || frame.width == 0
        || frame.height == 0
    {
        return Err("The capture DMA-BUF has an invalid extent or plane count");
    }
    let backing = &frame.planes[0].dma_buf;
    let identity = fstat(backing).map_err(|_| "Could not identify the capture DMA-BUF")?;
    for plane in &frame.planes {
        let candidate =
            fstat(&plane.dma_buf).map_err(|_| "Could not identify a capture DMA-BUF plane")?;
        if candidate.st_dev != identity.st_dev
            || candidate.st_ino != identity.st_ino
            || plane.pitch == 0
        {
            return Err(
                "The GPU importer requires one backing allocation with valid plane pitches",
            );
        }
    }
    Ok(backing)
}

fn wait_acquire(
    fd: &OwnedFd,
    deadline: Instant,
    prepare: &mut Option<impl FnOnce()>,
) -> Result<(), &'static str> {
    wait_acquire_with(fd, deadline, prepare, || {
        const FENCE_INFO: rustix::ioctl::Opcode = opcode::read_write::<SyncFileInfo>(b'>', 4);
        let mut info = SyncFileInfo::default();
        // SAFETY: repr(C) matches Linux's sync_file_info ABI. A zero fence count
        // requests state only, so the kernel never dereferences a fence array.
        unsafe { ioctl(fd, Updater::<FENCE_INFO, _>::new(&mut info)) }
            .map_err(|_| "The DMA-BUF acquire fence is not a usable Linux sync file")?;
        Ok(info.status)
    })
}

fn wait_acquire_with(
    fd: &OwnedFd,
    deadline: Instant,
    prepare: &mut Option<impl FnOnce()>,
    mut status: impl FnMut() -> Result<i32, &'static str>,
) -> Result<(), &'static str> {
    loop {
        match status()? {
            1 => return Ok(()),
            0 => (),
            _ => return Err("The DMA-BUF acquire fence reported a failure"),
        }
        if let Some(prepare) = prepare.take() {
            prepare();
            // Import can cover the whole wait. Check the fence again,
            // including its error status, before deciding to sleep.
            continue;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("The DMA-BUF acquire fence did not signal before its deadline");
        }
        let mut fds = [PollFd::new(fd, PollFlags::IN)];
        let timeout = Timespec {
            tv_sec: remaining.as_secs() as i64,
            tv_nsec: remaining.subsec_nanos().into(),
        };
        match poll(&mut fds, Some(&timeout)) {
            Err(Errno::INTR) => continue,
            Ok(0) => return Err("The DMA-BUF acquire fence did not signal before its deadline"),
            Ok(_)
                if fds[0]
                    .revents()
                    .intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) =>
            {
                return Err("The DMA-BUF acquire fence reported a failure");
            }
            Ok(_) => (),
            Err(_) => return Err("The DMA-BUF acquire fence could not be waited"),
        }
    }
}

fn pixel_format(fourcc: u32) -> Option<(u32, bool)> {
    match &fourcc.to_le_bytes() {
        b"XR24" | b"AR24" => Some((44, false)), // B8G8R8A8_UNORM
        b"XB24" | b"AB24" => Some((37, false)), // R8G8B8A8_UNORM
        b"XR30" | b"AR30" => Some((58, true)),  // A2R10G10B10_UNORM_PACK32
        b"XB30" | b"AB30" => Some((64, true)),  // A2B10G10R10_UNORM_PACK32
        _ => None,
    }
}

#[cfg(all(test, target_pointer_width = "64"))]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};
    use vibeshine_sdk::stream::dmabuf::{GammaLut, GammaLutSource};

    #[test]
    fn pending_planes_prepare_once_and_still_require_success_on_each_fence() {
        let fd: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let imports = std::cell::Cell::new(0);
        let mut prepare = Some(|| imports.set(imports.get() + 1));
        let deadline = Instant::now() + ACQUIRE_WAIT;
        assert!(wait_acquire_with(&fd, deadline, &mut prepare, || Ok(1)).is_ok());
        assert_eq!(imports.get(), 0);
        let mut states = [0, 1].into_iter();
        assert!(
            wait_acquire_with(&fd, deadline, &mut prepare, || Ok(states.next().unwrap())).is_ok()
        );
        assert_eq!(imports.get(), 1);
        assert!(wait_acquire_with(&fd, deadline, &mut prepare, || Ok(-1)).is_err());
        assert!(wait_acquire_with(&fd, Instant::now(), &mut prepare, || Ok(0)).is_err());
        assert_eq!(imports.get(), 1);

        // A failure during setup must still prevent submission. The next
        // independent request can proceed on its own successful fence.
        let mut states = [0, -1].into_iter();
        let mut prepare = Some(|| imports.set(imports.get() + 1));
        assert!(
            wait_acquire_with(&fd, deadline, &mut prepare, || Ok(states.next().unwrap())).is_err()
        );
        assert_eq!(imports.get(), 2);
        assert!(wait_acquire_with(&fd, deadline, &mut prepare, || Ok(1)).is_ok());
    }

    #[test]
    fn native_layouts_match_the_pinned_c_abi() {
        // Measurements from vulkan_core.h, Linux sync_file.h and the pinned
        // Canary pyrowave.h on LP64. These protect the handwritten FFI.
        macro_rules! layout {
            ($($type:ty : $size:expr),+ $(,)?) => {
                $(assert_eq!(size_of::<$type>(), $size);
                  assert_eq!(align_of::<$type>(), 8);)+
            };
        }
        layout!(
            PhysicalDeviceProperties: 840,
            DrmProperties: 56,
            DeviceIdProperties: 64,
            ApplicationInfo: 48,
            InstanceCreateInfo: 64,
            ModifierProperties: 16,
            ModifierList: 32,
            FormatProperties: 32,
            ExternalImageInfo: 24,
            ImageModifierInfo: 40,
            PhysicalImageInfo: 40,
            ExternalImageProperties: 32,
            ImageFormatLimits: 48,
            SubresourceLayout: 40,
            ExplicitModifier: 40,
            ImageCreateInfo: 88,
            ImportInfo: 32,
            ImageView: 48,
            ScaleInfo: 88,
            ImageReference: 16,
            GpuSync: 32,
            RateControl: 8,
            BufferExport: 16,
            SyncFileInfo: 56,
        );
        assert_eq!(offset_of!(ScaleInfo, crop), 72);
        assert_eq!(offset_of!(PhysicalDeviceProperties, properties), 16);
    }

    #[test]
    #[ignore = "requires a DRM render node and the patched Canary PyroWave library"]
    fn actual_dmabuf_import_decodes_known_pixels() {
        let (luma, _, decision) = submitted_dmabuf(None, FrameColor::Srgb);
        assert_eq!(decision, Decision::fulfilled());
        for sample in luma {
            assert!(
                sample.abs_diff(128) <= 3,
                "unexpected decoded luma {sample}"
            );
        }
    }

    #[test]
    #[ignore = "requires NVIDIA TrueHDR and the installed PyroWave runtime"]
    fn actual_dmabuf_desktop_game_transitions_preserve_pq() {
        use crate::session::Session;
        use vibeshine_sdk::encoder::{
            ControlResult, EncoderControl, EncoderFrame, EncoderSession, SubmitResult,
        };
        use vibeshine_sdk::lifecycle::ProviderScope;

        let scope = ProviderScope::new(Logger::stderr("pyrowave-focus-test"));
        let path = std::env::var_os("VIBESHINE_PYROWAVE_LIBRARY").unwrap();
        let mut session = None;
        let mut samples = Vec::new();
        for (index, (enabled, sdr_brightness)) in
            [(false, 0), (false, 100), (true, 100), (false, 100), (true, 100)]
                .into_iter()
                .enumerate()
        {
            let (mut frame, _allocation) = fixture_dmabuf(FrameColor::Srgb, [130; 3], None);
            frame.sequence = index as u64 + 1;
            frame.timestamp_ns = frame.sequence * 16_666_667;
            let settings = RtxHdrSettings {
                enabled,
                sdr_brightness,
                ..Default::default()
            };
            let encoder = session.get_or_insert_with(|| {
                let config = dmabuf_config(&frame, Some(settings));
                Session::open(std::path::Path::new(&path), &config, &scope.context()).unwrap()
            });
            assert_eq!(
                encoder.control(EncoderControl::SetRtxHdr(settings)).unwrap(),
                ControlResult::Applied
            );
            let mut decision = Decision::default();
            let result = encoder.submit_reported(EncoderFrame::DmaBuf(frame), &mut decision);
            assert!(matches!(result.unwrap(), SubmitResult::Accepted));
            assert_eq!(decision, Decision::fulfilled());
            let unit = encoder.poll().unwrap().unwrap();
            assert_eq!(unit.sequence, index as u64 + 1);
            let word = u32::from_le_bytes(unit.bytes[12..16].try_into().unwrap());
            assert_eq!((word >> 27) & 15, 15);
            let data = encoder.decode_luma_for_test(&unit);
            samples.push(u16::from_le_bytes(data[..2].try_into().unwrap()));
        }
        eprintln!("PQ luma, baseline / desktop / game / desktop / game: {samples:?}");
        assert!(samples[1] > samples[0] + 8);
        assert!(samples[2].abs_diff(samples[1]) > 8);
        assert!(samples[3].abs_diff(samples[1]) <= 4);
        assert!(samples[4].abs_diff(samples[2]) <= 4);
    }

    #[test]
    #[ignore = "requires NVIDIA hardware, the pinned NVIDIA TrueHDR runtime and patched PyroWave"]
    fn actual_dmabuf_truehdr_differs_from_neutral_pq() {
        let settings = RtxHdrSettings {
            enabled: true,
            peak_brightness: 1600,
            ..Default::default()
        };
        let (neutral, _, neutral_decision) = submitted_dmabuf(
            Some(RtxHdrSettings {
                enabled: false,
                ..settings
            }),
            FrameColor::Srgb,
        );
        let (enhanced, warnings, enhanced_decision) =
            submitted_dmabuf(Some(settings), FrameColor::Srgb);
        assert_eq!(neutral_decision, Decision::fulfilled());
        assert_eq!(enhanced_decision, Decision::fulfilled());
        assert!(
            warnings.is_empty(),
            "unexpected RTX degradation: {warnings:?}"
        );
        let read = |data: &[u8]| u16::from_le_bytes(data[..2].try_into().unwrap());
        assert_eq!(enhanced.len(), 128 * 128 * 2);
        let (neutral, enhanced) = (read(&neutral), read(&enhanced));
        assert!(
            neutral.abs_diff(385) <= 4,
            "neutral SDR-to-PQ decoded to {neutral}"
        );
        assert!((64..=940).contains(&enhanced) && (64..=940).contains(&neutral));
        assert!(
            enhanced.abs_diff(neutral) > 8,
            "expected distinct effect output: {enhanced} vs {neutral}"
        );
    }

    #[test]
    #[ignore = "requires a Vulkan render node, the patched library and an unavailable NVIDIA effect"]
    fn actual_dmabuf_truehdr_falls_back_to_neutral_pq() {
        let settings = RtxHdrSettings {
            enabled: true,
            ..Default::default()
        };
        let (luma, warnings, decision) = submitted_dmabuf(Some(settings), FrameColor::Srgb);
        let y = u16::from_le_bytes(luma[..2].try_into().unwrap());
        assert!(y.abs_diff(385) <= 4, "fallback SDR-to-PQ decoded to {y}");
        assert_eq!(warnings.len(), 1);
        assert_neutral_decision(&decision, &warnings[0]);

        let gamma = fixture_lut(vec![[0; 3], [32768; 3]]);
        let (calibrated, warnings, decision) =
            submitted_dmabuf_pixels(Some(settings), FrameColor::Srgb, [130; 3], Some(gamma));
        let neutral = RtxHdrSettings {
            enabled: false,
            ..settings
        };
        let (reference, _, _) =
            submitted_dmabuf_pixels(Some(neutral), FrameColor::Srgb, [65; 3], None);
        assert_eq!(warnings.len(), 1);
        assert_neutral_decision(&decision, &warnings[0]);
        assert_luma_matches(&calibrated, &reference, true);
    }

    #[test]
    #[ignore = "requires a Vulkan render node and the patched library"]
    fn actual_dmabuf_unsettled_hdr_setup_preserves_neutral_pq() {
        let reason = "Fixture CUDA setup could not retire";
        truehdr::STARTUP_FAILURE.set(Some(truehdr::OpenFailure::Unsettled(reason)));
        let (luma, warnings, decision) = submitted_dmabuf(
            Some(RtxHdrSettings {
                enabled: true,
                ..Default::default()
            }),
            FrameColor::Srgb,
        );
        assert_eq!(warnings, [reason]);
        assert_neutral_decision(&decision, reason);
        let y = u16::from_le_bytes(luma[..2].try_into().unwrap());
        assert!(y.abs_diff(385) <= 4, "neutral PQ decoded to {y}");
    }

    #[test]
    #[ignore = "requires a Vulkan render node and the patched library"]
    fn actual_dmabuf_native_pq_bypasses_truehdr() {
        let settings = RtxHdrSettings {
            enabled: true,
            ..Default::default()
        };
        let (luma, warnings, decision) =
            submitted_dmabuf(Some(settings), FrameColor::Bt2020Pq([0; 32]));
        assert_eq!(decision, Decision::fulfilled());
        let y = u16::from_le_bytes(luma[..2].try_into().unwrap());
        // A PQ source can arrive in XR24. Its nonlinear code must remain
        // intact when scaled to 10-bit narrow range.
        assert!(y.abs_diff(511) <= 4, "direct PQ decoded to {y}");
        assert!(
            warnings.is_empty(),
            "native PQ was incorrectly processed: {warnings:?}"
        );
    }

    fn linear_pq_fixture() -> DmaBufFrame {
        use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
        use vibeshine_sdk::stream::dmabuf::DmaBufPlane;

        // A same-device GBM import may bypass the external DMA-BUF entirely.
        // Use a foreign, linear allocation like the virtual display's scanout.
        #[repr(C)]
        struct Create {
            memfd: u32,
            flags: u32,
            offset: u64,
            size: u64,
        }
        // SAFETY: linux/udmabuf.h defines UDMABUF_CREATE as a read-only
        // request returning a newly owned descriptor on success.
        unsafe impl rustix::ioctl::Ioctl for Create {
            type Output = OwnedFd;
            const IS_MUTATING: bool = false;
            fn opcode(&self) -> rustix::ioctl::Opcode {
                opcode::write::<Self>(b'u', 0x42)
            }
            fn as_ptr(&mut self) -> *mut c_void {
                std::ptr::from_mut(self).cast()
            }
            unsafe fn output_from_ptr(fd: i32, _: *mut c_void) -> rustix::io::Result<OwnedFd> {
                Ok(unsafe { OwnedFd::from_raw_fd(fd) })
            }
        }
        let mem = memfd_create(
            "pyrowave-source",
            MemfdFlags::ALLOW_SEALING | MemfdFlags::CLOEXEC,
        )
        .unwrap();
        let mut mem = std::fs::File::from(mem);
        let pixels: Vec<u8> = [0, 85, 170, 255]
            .into_iter()
            .flat_map(|gray| [gray, gray, gray, 255].repeat(128 * 32))
            .collect();
        std::io::Write::write_all(&mut mem, &pixels).unwrap();
        fcntl_add_seals(&mem, SealFlags::SHRINK).unwrap();
        let dev = std::fs::File::options()
            .read(true)
            .write(true)
            .open("/dev/udmabuf")
            .unwrap();
        let create = Create {
            memfd: mem.as_raw_fd() as u32,
            flags: 1,
            offset: 0,
            size: pixels.len() as u64,
        };
        // SAFETY: both the sealed backing file and the device outlive this ioctl.
        let dma_buf = unsafe { ioctl(&dev, create) }.unwrap();
        DmaBufFrame {
            width: 128,
            height: 128,
            fourcc: u32::from_le_bytes(*b"AR24"),
            modifier: 0,
            sequence: 1,
            timestamp_ns: 10,
            color: FrameColor::Bt2020Pq([0; 32]),
            gamma_lut: None,
            planes: vec![DmaBufPlane {
                dma_buf,
                acquire_fence: None,
                pitch: 512,
                offset: 0,
            }],
        }
    }

    #[test]
    #[ignore = "requires /dev/udmabuf, DMA-BUF fdinfo, a DRM render node and patched PyroWave"]
    fn actual_dmabuf_releases_import_before_next_frame() {
        use crate::session::Session;
        use vibeshine_sdk::encoder::{EncoderFrame, EncoderSession, SubmitResult};
        use vibeshine_sdk::lifecycle::ProviderScope;

        let frame = linear_pq_fixture();
        let mut config = dmabuf_config(&frame, Some(RtxHdrSettings::default()));
        config.color.range = ColorRange::Full;
        let scope = ProviderScope::new(Logger::stderr("pyrowave-retirement-test"));
        let path = std::env::var_os("VIBESHINE_PYROWAVE_LIBRARY").unwrap();
        let mut session =
            Session::open(std::path::Path::new(&path), &config, &scope.context()).unwrap();
        let probe = presentation_backing(&frame).unwrap().try_clone().unwrap();
        let references = || {
            let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", probe.as_raw_fd()))
                .unwrap();
            info.lines()
                .find_map(|line| line.strip_prefix("count:"))
                .expect("DMA-BUF reference count")
                .trim()
                .parse::<usize>()
                .unwrap()
        };
        let before = references();
        let mut decision = Decision::default();
        let result = session
            .submit_reported(EncoderFrame::DmaBuf(frame), &mut decision)
            .unwrap();
        assert!(matches!(result, SubmitResult::Accepted));
        assert_eq!(decision, Decision::fulfilled());
        let unit = session.poll().unwrap().unwrap();
        // A direct scanout lease prevents the next presentation. Neither another
        // submit nor session teardown may be needed to release the input.
        assert_eq!(references(), before - 1);

        let word = u32::from_le_bytes(unit.bytes[12..16].try_into().unwrap());
        assert_eq!((word >> 27) & 15, 7, "full-range BT.2020 PQ signal");
        let luma = session.decode_luma_for_test(&unit);
        for (band, expected) in [0, 341, 682, 1023].into_iter().enumerate() {
            let offset = ((band * 32 + 16) * 128 + 64) * 2;
            let actual = u16::from_le_bytes(luma[offset..offset + 2].try_into().unwrap());
            assert!(
                actual.abs_diff(expected) <= 4,
                "band {band}: {actual} vs {expected}"
            );
        }
    }

    fn fixture_lut(entries: Vec<[u16; 3]>) -> GammaLut {
        GammaLut::new(
            GammaLutSource {
                drm_card: 0,
                crtc_id: 1,
                blob_id: 1,
            },
            entries,
        )
        .unwrap()
    }

    #[test]
    #[ignore = "requires a DRM render node and the PyroWave gamma shader"]
    fn actual_dmabuf_gamma_lut_matches_calibrated_pixels() {
        for (rtx, color) in [
            (None, FrameColor::Srgb),
            (Some(RtxHdrSettings::default()), FrameColor::Srgb),
            (
                Some(RtxHdrSettings::default()),
                FrameColor::Bt2020Pq([0; 32]),
            ),
        ] {
            let gamma = fixture_lut(vec![[0; 3], [32768; 3]]);
            let (actual, _, _) = submitted_dmabuf_pixels(rtx, color, [130; 3], Some(gamma));
            let (expected, _, _) = submitted_dmabuf_pixels(rtx, color, [65; 3], None);
            assert_luma_matches(&actual, &expected, rtx.is_some());
        }
        let gamma = fixture_lut(vec![[0, 0, 32768], [32768, 65535, 65535]]);
        let (actual, _, _) = submitted_dmabuf_pixels(None, FrameColor::Srgb, [130; 3], Some(gamma));
        let (expected, _, _) =
            submitted_dmabuf_pixels(None, FrameColor::Srgb, [65, 130, 193], None);
        assert_luma_matches(&actual, &expected, false);
    }

    #[test]
    #[ignore = "requires a DRM render node and the PyroWave gamma shader"]
    fn actual_calibrated_frames_refresh_the_same_encoder_image() {
        use crate::session::Session;
        use vibeshine_sdk::encoder::{EncoderFrame, EncoderSession, SubmitResult};
        use vibeshine_sdk::lifecycle::ProviderScope;

        let scope = ProviderScope::new(Logger::stderr("pyrowave-test"));
        let path = std::env::var_os("VIBESHINE_PYROWAVE_LIBRARY").unwrap();
        let mut session = None;
        let mut outputs = Vec::new();
        // Exercise reuse, a changed LUT with the same blob ID, and a frame
        // without calibration. Keep the producer alive through each submission.
        for (index, (gray, gain, expected)) in [
            (130, Some(32768), 65),
            (80, Some(32768), 40),
            (80, Some(65535), 80),
            (130, None, 130),
            (130, Some(32768), 65),
        ]
        .into_iter()
        .enumerate()
        {
            let gamma = gain.map(|last| fixture_lut(vec![[0; 3], [last; 3]]));
            let (mut frame, _allocation) = fixture_dmabuf(FrameColor::Srgb, [gray; 3], gamma);
            let encoder = session.get_or_insert_with(|| {
                let config = dmabuf_config(&frame, None);
                Session::open(std::path::Path::new(&path), &config, &scope.context()).unwrap()
            });
            frame.sequence = index as u64 + 1;
            frame.timestamp_ns = frame.sequence * 16_666_667;
            let mut decision = Decision::default();
            let status = encoder
                .submit_reported(EncoderFrame::DmaBuf(frame), &mut decision)
                .unwrap();
            assert!(matches!(status, SubmitResult::Accepted));
            assert_eq!(decision, Decision::fulfilled());
            let unit = encoder.poll().unwrap().unwrap();
            assert_eq!(unit.sequence, index as u64 + 1);
            outputs.push((unit, expected));
        }
        // Decode after all submissions so decoder work cannot serialize them.
        let encoder = session.unwrap();
        for (unit, gray) in outputs {
            let actual = encoder.decode_luma_for_test(&unit);
            let (expected, _, _) = submitted_dmabuf_pixels(None, FrameColor::Srgb, [gray; 3], None);
            assert_luma_matches(&actual, &expected, false);
        }
    }

    #[test]
    #[ignore = "requires NVIDIA hardware, the TrueHDR runtime and the PyroWave gamma shader"]
    fn actual_dmabuf_gamma_lut_reaches_truehdr_once() {
        let gamma = fixture_lut(vec![[0; 3], [32768; 3]]);
        let rtx = Some(RtxHdrSettings {
            enabled: true,
            ..Default::default()
        });
        let (actual, warnings, decision) =
            submitted_dmabuf_pixels(rtx, FrameColor::Srgb, [130; 3], Some(gamma));
        let (expected, expected_warnings, expected_decision) =
            submitted_dmabuf_pixels(rtx, FrameColor::Srgb, [65; 3], None);
        assert!(
            warnings.is_empty() && expected_warnings.is_empty(),
            "unexpected RTX degrade: {warnings:?} {expected_warnings:?}"
        );
        assert_eq!(decision, Decision::fulfilled());
        assert_eq!(expected_decision, Decision::fulfilled());
        assert_luma_matches(&actual, &expected, true);
    }

    #[test]
    #[ignore = "requires a Vulkan render node and a patched PyroWave library"]
    fn actual_calibrated_sessions_can_probe_and_encode_concurrently() {
        use std::sync::Barrier;

        for _ in 0..8 {
            let start = Barrier::new(2);
            let gamma = fixture_lut(vec![[0; 3], [32768; 3]]);
            let (calibrated, _calibrated_allocation) =
                fixture_dmabuf(FrameColor::Srgb, [130; 3], Some(gamma));
            let (reference, _reference_allocation) =
                fixture_dmabuf(FrameColor::Srgb, [65; 3], None);
            // Capture and encoder workers use separate threads. Keep the GBM
            // producer alive while both encoder sessions finish on their workers.
            std::thread::scope(|scope| {
                let encode = |frame| {
                    let (luma, warnings, decision) = submit_dmabuf(None, frame, Some(&start));
                    assert_eq!(decision, Decision::fulfilled());
                    assert!(
                        warnings.is_empty(),
                        "unexpected cleanup warning: {warnings:?}"
                    );
                    luma
                };
                let calibrated = scope.spawn(move || encode(calibrated));
                let reference = scope.spawn(move || encode(reference));
                assert_luma_matches(
                    &calibrated.join().unwrap(),
                    &reference.join().unwrap(),
                    false,
                );
            });
        }
    }

    fn assert_luma_matches(actual: &[u8], expected: &[u8], ten_bit: bool) {
        assert_eq!(actual.len(), expected.len());
        let step = if ten_bit { 2 } else { 1 };
        let read =
            |pixel: &[u8]| u16::from_le_bytes([pixel[0], if ten_bit { pixel[1] } else { 0 }]);
        for (actual, expected) in actual.chunks_exact(step).zip(expected.chunks_exact(step)) {
            let (a, b) = (read(actual), read(expected));
            assert!(
                a.abs_diff(b) <= if ten_bit { 5 } else { 2 },
                "decoded calibrated luma {a} vs {b}"
            );
        }
    }

    fn assert_neutral_decision(decision: &Decision, reason: &str) {
        decision.validate().unwrap();
        let warning = decision.explanation().unwrap();
        assert_eq!(warning.action, FailureAction::Degrade);
        assert_eq!(warning.reason, reason);
        assert!(warning.outcome.contains("neutral SDR-to-PQ conversion"));
    }

    fn submitted_dmabuf(
        rtx: Option<RtxHdrSettings>,
        color: FrameColor,
    ) -> (Vec<u8>, Vec<String>, Decision) {
        submitted_dmabuf_pixels(rtx, color, [130; 3], None)
    }

    fn submitted_dmabuf_pixels(
        rtx: Option<RtxHdrSettings>,
        color: FrameColor,
        rgb: [u8; 3],
        gamma_lut: Option<GammaLut>,
    ) -> (Vec<u8>, Vec<String>, Decision) {
        let (frame, _allocation) = fixture_dmabuf(color, rgb, gamma_lut);
        submit_dmabuf(rtx, frame, None)
    }

    fn dmabuf_config(frame: &DmaBufFrame, rtx: Option<RtxHdrSettings>) -> EncoderConfig {
        use vibeshine_sdk::encoder::{
            Codec, FrameKind, FrameRate, PyroWaveConfig, PyroWaveFraming,
        };

        let render =
            std::env::var("VIBESHINE_TEST_PYROWAVE_ADAPTER").expect("set a DRM render node");
        let mut config = EncoderConfig::new(
            Codec::PyroWave,
            frame.width,
            frame.height,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            40_000_000,
            FrameKind::DmaBuf,
        );
        config.adapter = Some(render);
        config.pyrowave = Some(PyroWaveConfig {
            wire_bitrate_bps: 50_000_000,
            packet_size: 1392,
            frame_header_bytes: 8,
            min_parity_shards: 2,
            critical_fec_percentage: 0,
            framing: PyroWaveFraming::LengthPrefixed,
            peer_link_bps: 0,
            peer_pace_bps: 0,
        });
        if let Some(rtx) = rtx {
            config.color = ColorInfo {
                space: ColorSpace::Bt2020Pq,
                range: ColorRange::Limited,
                hdr: None,
            };
            config.bit_depth = BitDepth::Ten;
            rtx.write_tuning(&mut config.tuning).unwrap();
        }
        config
    }

    fn submit_dmabuf(
        rtx: Option<RtxHdrSettings>,
        frame: DmaBufFrame,
        start: Option<&std::sync::Barrier>,
    ) -> (Vec<u8>, Vec<String>, Decision) {
        use crate::session::Session;
        use std::sync::{Arc, Mutex};
        use vibeshine_sdk::encoder::{EncoderFrame, EncoderSession, SubmitResult};
        use vibeshine_sdk::lifecycle::ProviderScope;
        use vibeshine_sdk::logging::{Diagnostic, Logger};

        let path = std::env::var_os("VIBESHINE_PYROWAVE_LIBRARY")
            .expect("set the Canary PyroWave library");
        let config = dmabuf_config(&frame, rtx);
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let scope = ProviderScope::new(Logger::with_diagnostics({
            let warnings = Arc::clone(&warnings);
            move |diagnostic| {
                if let Diagnostic::Warning(warning) = diagnostic
                    && matches!(
                        warning.operation.as_str(),
                        "pyrowave.rtx_hdr" | "provider.cleanup"
                    )
                {
                    warnings.lock().unwrap().push(warning.reason.clone());
                }
                Ok(())
            }
        }));
        if let Some(start) = start {
            start.wait();
        }
        let mut session =
            Session::open(std::path::Path::new(&path), &config, &scope.context()).unwrap();
        session.verify().unwrap();
        let color = frame.color;
        let mut decision = Decision::default();
        let submitted = session.submit_reported(EncoderFrame::DmaBuf(frame), &mut decision);
        assert!(matches!(submitted.unwrap(), SubmitResult::Accepted));
        let unit = session
            .poll()
            .unwrap()
            .expect("encoded PyroWave access unit");
        assert_eq!((unit.sequence, unit.timestamp_ns), (1, 10));
        assert!(unit.keyframe);
        if rtx.is_some() {
            let word = u32::from_le_bytes(unit.bytes[12..16].try_into().unwrap());
            assert_eq!((word >> 27) & 15, 15, "limited-range BT.2020 PQ signal");
        }
        if rtx.is_some_and(|settings| settings.enabled)
            && color == FrameColor::Srgb
            && let Ok(timeline) = std::env::var("VIBESHINE_TEST_PYROWAVE_EXPECT_TIMELINE")
        {
            assert_eq!(session.uses_truehdr_timeline_for_test(), timeline == "1");
        }
        let luma = session.decode_luma_for_test(&unit);
        drop(session);
        let warnings = warnings.lock().unwrap().clone();
        (luma, warnings, decision)
    }

    struct GbmAllocation {
        device: Handle,
        buffer: Handle,
        destroy_device: unsafe extern "C" fn(Handle),
        destroy_buffer: unsafe extern "C" fn(Handle),
        _library: Library,
        _render_fd: OwnedFd,
    }

    impl Drop for GbmAllocation {
        fn drop(&mut self) {
            // SAFETY: GBM retains the device and library until the buffer is gone.
            unsafe {
                if !self.buffer.is_null() {
                    (self.destroy_buffer)(self.buffer);
                }
                (self.destroy_device)(self.device);
            }
        }
    }

    fn fixture_dmabuf(
        color: FrameColor,
        rgb: [u8; 3],
        gamma_lut: Option<GammaLut>,
    ) -> (DmaBufFrame, GbmAllocation) {
        use vibeshine_sdk::stream::dmabuf::DmaBufPlane;

        let render =
            std::env::var("VIBESHINE_TEST_PYROWAVE_ADAPTER").expect("set a DRM render node");
        let render_fd = rustix::fs::open(
            render.as_str(),
            rustix::fs::OFlags::RDWR | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .unwrap();

        let gbm = unsafe { Library::new("libgbm.so.1") }.unwrap();
        macro_rules! gbm {
            ($name:literal, $type:ty) => {
                *unsafe { gbm.get::<$type>(concat!($name, "\0").as_bytes()) }.unwrap()
            };
        }
        let create_device = gbm!("gbm_create_device", unsafe extern "C" fn(i32) -> Handle);
        let destroy_device = gbm!("gbm_device_destroy", unsafe extern "C" fn(Handle));
        let create_buffer = gbm!(
            "gbm_bo_create",
            unsafe extern "C" fn(Handle, u32, u32, u32, u32) -> Handle
        );
        let destroy_buffer = gbm!("gbm_bo_destroy", unsafe extern "C" fn(Handle));
        let map = gbm!(
            "gbm_bo_map",
            unsafe extern "C" fn(Handle, u32, u32, u32, u32, u32, *mut u32, *mut Handle) -> Handle
        );
        let unmap = gbm!("gbm_bo_unmap", unsafe extern "C" fn(Handle, Handle));
        let get_fds = gbm!(
            "gbm_bo_get_fd_for_plane",
            unsafe extern "C" fn(Handle, i32) -> i32
        );
        let get_offset = gbm!(
            "gbm_bo_get_offset",
            unsafe extern "C" fn(Handle, i32) -> u32
        );
        let get_pitch = gbm!(
            "gbm_bo_get_stride_for_plane",
            unsafe extern "C" fn(Handle, i32) -> u32
        );
        let get_count = gbm!(
            "gbm_bo_get_plane_count",
            unsafe extern "C" fn(Handle) -> i32
        );
        let get_modifier = gbm!("gbm_bo_get_modifier", unsafe extern "C" fn(Handle) -> u64);
        let fourcc = u32::from_le_bytes(*b"XR24");
        let device = unsafe { create_device(render_fd.as_raw_fd()) };
        assert!(!device.is_null(), "GBM render device");
        let mut allocation = GbmAllocation {
            device,
            buffer: ptr::null_mut(),
            destroy_device,
            destroy_buffer,
            _library: gbm,
            _render_fd: render_fd,
        };
        let (width, height) = (128, 128);
        let linear_scanout = (1 << 0) | (1 << 4);
        allocation.buffer = unsafe { create_buffer(device, width, height, fourcc, linear_scanout) };
        let buffer = allocation.buffer;
        assert!(!buffer.is_null(), "linear GBM buffer");
        let (mut stride, mut mapping) = (0, ptr::null_mut());
        let pixels = unsafe { map(buffer, 0, 0, width, height, 2, &mut stride, &mut mapping) };
        assert!(!pixels.is_null(), "writable GBM mapping");
        assert!(stride >= width * 4);
        // SAFETY: each row belongs to the successfully mapped buffer through unmap.
        for y in 0..height as usize {
            let row = unsafe {
                std::slice::from_raw_parts_mut(
                    pixels.cast::<u8>().add(y * stride as usize),
                    width as usize * 4,
                )
            };
            for pixel in row.as_chunks_mut::<4>().0 {
                *pixel = [rgb[2], rgb[1], rgb[0], 255];
            }
        }
        unsafe { unmap(buffer, mapping) };
        let modifier = unsafe { get_modifier(buffer) };
        let count = unsafe { get_count(buffer) };
        assert!((1..=MAX_PLANES as i32).contains(&count));
        let planes = (0..count)
            .map(|plane| {
                use std::os::fd::FromRawFd;
                let fd = unsafe { get_fds(buffer, plane) };
                assert!(fd >= 0, "exportable GBM plane");
                // SAFETY: GBM transfers ownership of each exported file descriptor.
                let dma_buf = unsafe { OwnedFd::from_raw_fd(fd) };
                #[repr(C)]
                struct ExportFence {
                    flags: u32,
                    fd: i32,
                }
                const DMA_BUF_EXPORT_SYNC_FILE: rustix::ioctl::Opcode =
                    opcode::read_write::<ExportFence>(b'b', 2);
                let mut exported = ExportFence { flags: 1, fd: -1 };
                // SAFETY: the kernel returns a privately owned fence from the explicit Linux ABI.
                unsafe {
                    ioctl(
                        &dma_buf,
                        Updater::<DMA_BUF_EXPORT_SYNC_FILE, _>::new(&mut exported),
                    )
                }
                .expect("export an acquire sync-file fence");
                assert!(exported.fd >= 0);
                DmaBufPlane {
                    dma_buf,
                    acquire_fence: Some(unsafe { OwnedFd::from_raw_fd(exported.fd) }),
                    pitch: unsafe { get_pitch(buffer, plane) },
                    offset: unsafe { get_offset(buffer, plane) },
                }
            })
            .collect();
        let frame = DmaBufFrame {
            width,
            height,
            fourcc,
            modifier,
            sequence: 1,
            timestamp_ns: 10,
            color,
            gamma_lut,
            planes,
        };
        (frame, allocation)
    }

    #[test]
    fn ordinary_descriptors_cannot_stand_in_for_gpu_devices_or_fences() {
        assert!(render_node_identity("/dev/null").is_err());
        let fd = rustix::fs::open(
            "/dev/null",
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        assert!(
            wait_acquire(
                &fd,
                Instant::now() + Duration::from_millis(10),
                &mut Some(|| panic!("invalid sync file"))
            )
            .is_err()
        );
    }

    #[test]
    fn unread_acquire_failure_returns_same_frame_and_warns_once_until_ready() {
        use std::sync::{Arc, Mutex};
        use vibeshine_sdk::logging::Diagnostic;
        use vibeshine_sdk::stream::dmabuf::DmaBufPlane;

        let open_null = || {
            rustix::fs::open(
                "/dev/null",
                rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )
            .unwrap()
        };
        let frame = DmaBufFrame {
            width: 2,
            height: 2,
            fourcc: u32::from_le_bytes(*b"XR24"),
            modifier: 0,
            sequence: 19,
            timestamp_ns: 55,
            color: FrameColor::Srgb,
            gamma_lut: None,
            planes: vec![DmaBufPlane {
                dma_buf: open_null(),
                acquire_fence: Some(open_null()),
                pitch: 8,
                offset: 0,
            }],
        };
        let dma_fd = frame.planes[0].dma_buf.as_raw_fd();
        let fence_fd = frame.planes[0].acquire_fence.as_ref().unwrap().as_raw_fd();
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let logger = Logger::with_diagnostics({
            let warnings = Arc::clone(&warnings);
            move |diagnostic| {
                if let Diagnostic::Warning(warning) = diagnostic {
                    warnings.lock().unwrap().push(warning.clone());
                }
                Err(std::io::Error::other("fixture diagnostic failure"))
            }
        });
        let mut readiness = AcquireReadiness::default();
        let unready = readiness
            .check(&frame, &logger, || panic!("invalid fence"))
            .unwrap_err();
        unready.validate().unwrap();
        assert_eq!(frame.sequence, 19);
        assert_eq!(frame.planes[0].dma_buf.as_raw_fd(), dma_fd);
        assert_eq!(
            frame.planes[0].acquire_fence.as_ref().unwrap().as_raw_fd(),
            fence_fd
        );
        assert!(fstat(&frame.planes[0].dma_buf).is_ok());
        assert_eq!(
            readiness
                .check(&frame, &logger, || panic!("invalid fence"))
                .unwrap_err(),
            unready
        );
        assert_eq!(warnings.lock().unwrap().len(), 1);
        assert!(readiness.check_with(&frame, &logger, |_, _| Ok(())).is_ok());
        assert_eq!(frame.planes[0].dma_buf.as_raw_fd(), dma_fd);
        assert_eq!(
            readiness
                .check(&frame, &logger, || panic!("invalid fence"))
                .unwrap_err(),
            unready
        );
        assert_eq!(frame.planes[0].dma_buf.as_raw_fd(), dma_fd);
        let warnings = warnings.lock().unwrap();
        assert_eq!(warnings.len(), 2);
        assert_eq!(unready.explanation(), Some(&warnings[0]));
        assert_eq!(warnings[0].operation, "pyrowave.acquire_fence");
        assert!(warnings[0].reason.contains("not a usable Linux sync file"));
        assert!(warnings[0].outcome.contains("leaves the frame unread"));
    }
}
