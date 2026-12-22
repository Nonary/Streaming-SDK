//! Check Windows interop against the capture adapter before creating an
//! encoder device. The probe needs NT textures and a D3D fence.
use super::{
    D3D12_FENCE, DeviceIdentity, DeviceProperties, Handle, R8_UNORM, R16_UNORM, Result, SAMPLED,
    TRANSFER_SRC, VkDeviceProperties, VkFormatProperties, VkGetProc, color, supports_import,
    texture_format,
};
use libloading::os::windows::Library;
use std::{
    ffi::{CStr, c_char, c_void},
    ptr,
};
use vibeshine_sdk::encoder::{
    BitDepth, ColorSpace, EncoderConfig, EncoderError, EncoderErrorKind, EncoderResult, FrameKind,
    NativeFormat,
};

const VULKAN_1_1: u32 = (1 << 22) | (1 << 12);
const VK_INCOMPLETE: i32 = 5;
const VK_EXTERNAL_SEMAPHORE_IMPORTABLE: u32 = 2;
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;

type CreateInstance =
    unsafe extern "system" fn(*const InstanceInfo, *const c_void, *mut Handle) -> i32;
type DestroyInstance = unsafe extern "system" fn(Handle, *const c_void);
type EnumerateDevices = unsafe extern "system" fn(Handle, *mut u32, *mut Handle) -> i32;
type EnumerateExtensions =
    unsafe extern "system" fn(Handle, *const c_char, *mut u32, *mut Extension) -> i32;
type SemaphorePropertiesFn =
    unsafe extern "system" fn(Handle, *const SemaphoreInfo, *mut SemaphoreProperties);

#[repr(C)]
struct ApplicationInfo {
    kind: u32,
    next: *const c_void,
    application_name: *const c_char,
    application_version: u32,
    engine_name: *const c_char,
    engine_version: u32,
    api_version: u32,
}

#[repr(C)]
struct InstanceInfo {
    kind: u32,
    next: *const c_void,
    flags: u32,
    application: *const ApplicationInfo,
    layer_count: u32,
    layers: *const *const c_char,
    extension_count: u32,
    extensions: *const *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Extension {
    name: [u8; 256],
    version: u32,
}

impl Default for Extension {
    fn default() -> Self {
        Self {
            name: [0; 256],
            version: 0,
        }
    }
}

#[repr(C)]
struct SemaphoreInfo {
    kind: u32,
    next: *const c_void,
    handle_type: u32,
}

#[repr(C)]
struct SemaphoreProperties {
    kind: u32,
    next: *mut c_void,
    export_from_imported: u32,
    compatible: u32,
    features: u32,
}

struct Instance {
    handle: Handle,
    destroy: DestroyInstance,
    get: VkGetProc,
    _loader: Library,
}

impl Instance {
    fn new() -> Result<Self> {
        // SAFETY: load the system Vulkan loader and use the Vulkan core ABI.
        // Its module stays alive through instance destruction.
        unsafe {
            let loader = Library::load_with_flags("vulkan-1.dll", LOAD_LIBRARY_SEARCH_SYSTEM32)
                .map_err(|_| "The system Vulkan loader is unavailable")?;
            let get = *loader
                .get::<VkGetProc>(c"vkGetInstanceProcAddr".to_bytes_with_nul())
                .map_err(|_| "The Vulkan loader cannot resolve its entry points")?;
            let destroy = *loader
                .get::<DestroyInstance>(c"vkDestroyInstance".to_bytes_with_nul())
                .map_err(|_| "The Vulkan loader cannot destroy an instance")?;
            let create: CreateInstance = std::mem::transmute(
                get(ptr::null_mut(), c"vkCreateInstance".as_ptr())
                    .ok_or("The Vulkan loader cannot create an instance")?,
            );
            let application = ApplicationInfo {
                kind: 0,
                next: ptr::null(),
                application_name: c"pyrowave-c".as_ptr(),
                application_version: 0,
                engine_name: c"Granite".as_ptr(),
                engine_version: 0,
                api_version: VULKAN_1_1,
            };
            let info = InstanceInfo {
                kind: 1,
                next: ptr::null(),
                flags: 0,
                application: &application,
                layer_count: 0,
                layers: ptr::null(),
                extension_count: 0,
                extensions: ptr::null(),
            };
            let mut handle = ptr::null_mut();
            if create(&info, ptr::null(), &mut handle) != 0 || handle.is_null() {
                return Err("A Vulkan 1.1 instance is unavailable");
            }
            Ok(Self {
                handle,
                destroy,
                get,
                _loader: loader,
            })
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: the temporary instance owns no logical devices and is live
        // until this call returns.
        unsafe { (self.destroy)(self.handle, ptr::null()) };
    }
}

#[derive(Clone, Copy)]
pub(crate) struct AdapterIdentity {
    pub device_uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
    pub luid: [u8; 8],
}

impl AdapterIdentity {
    fn from_vulkan(
        properties: &DeviceProperties,
        identity: DeviceIdentity,
        luid: Option<[u8; 8]>,
        uuid: Option<[u8; 16]>,
    ) -> Option<Self> {
        let api_version = properties.properties[0] as u32;
        (api_version >= VULKAN_1_1
            && identity.luid_valid != 0
            && luid.is_none_or(|luid| luid == identity.luid)
            && uuid.is_none_or(|uuid| uuid == identity.device_uuid))
        .then_some(Self {
            device_uuid: identity.device_uuid,
            driver_uuid: identity.driver_uuid,
            luid: identity.luid,
        })
    }
}

pub(crate) fn adapters(
    config: &EncoderConfig,
    luid: Option<[u8; 8]>,
    uuid: Option<[u8; 16]>,
) -> EncoderResult<Vec<AdapterIdentity>> {
    let incompatible = |reason| {
        EncoderError::new(EncoderErrorKind::Unsupported, reason).with_requirement(
            "Import Windows capture on the requested Vulkan adapter at the negotiated format",
        )
    };
    let FrameKind::Native(NativeFormat::D3d11Texture(pixel_format)) = config.input else {
        return Err(incompatible(
            "This Vulkan preflight requires a shared D3D11 texture",
        ));
    };
    let raw_format = texture_format(pixel_format, config.color.space).map_err(incompatible)?;
    let plane_format = match config.bit_depth {
        BitDepth::Eight => R8_UNORM,
        BitDepth::Ten => R16_UNORM,
    };
    let instance = Instance::new()
        .map_err(|reason| EncoderError::new(EncoderErrorKind::Unavailable, reason))?;
    macro_rules! resolve {
        ($symbol:literal, $type:ty) => {{
            // SAFETY: this command is defined for a live Vulkan 1.1 instance
            // and uses the declared Vulkan ABI.
            unsafe {
                std::mem::transmute::<super::VoidFn, $type>(
                    (instance.get)(instance.handle, $symbol.as_ptr()).ok_or_else(|| {
                        EncoderError::new(
                            EncoderErrorKind::Interrupted,
                            "The Vulkan loader cannot query Windows interop",
                        )
                    })?,
                )
            }
        }};
    }
    let enumerate_devices = resolve!(c"vkEnumeratePhysicalDevices", EnumerateDevices);
    let enumerate_extensions =
        resolve!(c"vkEnumerateDeviceExtensionProperties", EnumerateExtensions);
    let device_properties = resolve!(c"vkGetPhysicalDeviceProperties2", VkDeviceProperties);
    let format_properties = resolve!(
        c"vkGetPhysicalDeviceImageFormatProperties2",
        VkFormatProperties
    );
    let semaphore_properties = resolve!(
        c"vkGetPhysicalDeviceExternalSemaphoreProperties",
        SemaphorePropertiesFn
    );

    let mut detail = "No Vulkan device matches the Windows capture adapter";
    let mut compatible = Vec::new();
    // SAFETY: both enumeration calls use storage sized by the preceding
    // count query. Only the entries reported initialized are read.
    let devices =
        enumerate(|count, out| unsafe { enumerate_devices(instance.handle, count, out) })?;
    for physical in devices.into_iter().filter(|handle| !handle.is_null()) {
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
        // SAFETY: the instance owns physical, and Vulkan initializes its
        // properties and the chained identity when available.
        unsafe { device_properties(physical, &mut properties) };
        let Some(identity) = AdapterIdentity::from_vulkan(&properties, identity, luid, uuid) else {
            continue;
        };

        // SAFETY: the physical device is live and the same count contract applies.
        let extensions = enumerate(|count, out| unsafe {
            enumerate_extensions(physical, ptr::null(), count, out)
        })?;
        if !(has_extension(&extensions, c"VK_KHR_external_memory_win32")
            && has_extension(&extensions, c"VK_KHR_external_semaphore_win32"))
        {
            detail = "The capture adapter lacks Vulkan Win32 memory or semaphore sharing";
            continue;
        }
        let planes = supports_import(
            format_properties,
            physical,
            plane_format,
            SAMPLED | TRANSFER_SRC,
            config,
        );
        let raw_scaling = !planes
            && !color::required(config)
            && matches!(config.color.space, ColorSpace::Bt709 | ColorSpace::Bt2020Pq)
            && supports_import(format_properties, physical, raw_format, SAMPLED, config);
        if !(planes || raw_scaling) {
            detail = "The Vulkan capture adapter cannot import the negotiated D3D11 texture format";
            continue;
        }

        // Use the legacy capability query for this handle type. Implementations
        // can mishandle a semaphore type extension in the query chain.
        let fence = SemaphoreInfo {
            kind: 1_000_076_000,
            next: ptr::null(),
            handle_type: D3D12_FENCE,
        };
        let mut properties = SemaphoreProperties {
            kind: 1_000_076_001,
            next: ptr::null_mut(),
            export_from_imported: 0,
            compatible: 0,
            features: 0,
        };
        // SAFETY: only the Vulkan query writes to this initialized output.
        unsafe { semaphore_properties(physical, &fence, &mut properties) };
        if properties.features & VK_EXTERNAL_SEMAPHORE_IMPORTABLE == 0 {
            detail = "The Vulkan capture adapter cannot import shared Windows fences";
            continue;
        }
        compatible.push(identity);
    }
    if compatible.is_empty() {
        return Err(incompatible(detail));
    }
    Ok(compatible)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_keeps_the_matching_dxgi_adapter_and_driver() {
        let identity = || DeviceIdentity {
            ty: 1_000_071_004,
            next: ptr::null_mut(),
            device_uuid: [1; 16],
            driver_uuid: [2; 16],
            luid: [3; 8],
            node_mask: 0,
            luid_valid: 1,
        };
        let mut properties = DeviceProperties {
            ty: 1_000_059_001,
            next: ptr::null_mut(),
            properties: [0; 103],
        };
        assert!(AdapterIdentity::from_vulkan(&properties, identity(), None, None).is_none());
        properties.properties[0] = u64::from(VULKAN_1_1);
        assert!(
            AdapterIdentity::from_vulkan(&properties, identity(), Some([4; 8]), None).is_none()
        );
        assert!(
            AdapterIdentity::from_vulkan(&properties, identity(), None, Some([4; 16])).is_none()
        );
        let found =
            AdapterIdentity::from_vulkan(&properties, identity(), Some([3; 8]), Some([1; 16]))
                .expect("matching Vulkan adapter");
        assert_eq!(found.luid, [3; 8]);
        assert_eq!(found.device_uuid, [1; 16]);
        assert_eq!(found.driver_uuid, [2; 16]);
    }

    #[test]
    fn interrupted_vulkan_inventory_retries_the_count_and_recovers() {
        let mut counts = 0;
        let ready = enumerate(|count, out: *mut u32| {
            // SAFETY: enumerate supplies a live count and either no array
            // or an array sized by the count returned on the previous call.
            unsafe {
                if out.is_null() {
                    counts += 1;
                    *count = counts;
                    return 0;
                }
                if counts == 1 {
                    return VK_INCOMPLETE;
                }
                *count = 2;
                out.write(17);
                out.add(1).write(23);
                0
            }
        })
        .expect("stable inventory after hot-plug");
        assert_eq!(ready, [17, 23]);
        let interrupted = enumerate(|count, out: *mut u64| {
            if out.is_null() {
                // SAFETY: the count storage remains live through the call.
                unsafe { count.write(1) };
                0
            } else {
                VK_INCOMPLETE
            }
        })
        .expect_err("an incomplete inventory is no proof of incompatibility");
        assert_eq!(interrupted.kind(), EncoderErrorKind::Interrupted);
    }
}

fn has_extension(extensions: &[Extension], name: &CStr) -> bool {
    extensions.iter().any(|extension| {
        CStr::from_bytes_until_nul(&extension.name)
            .is_ok_and(|extension_name| extension_name == name)
    })
}

fn enumerate<T: Copy + Default>(
    mut query: impl FnMut(*mut u32, *mut T) -> i32,
) -> EncoderResult<Vec<T>> {
    for _ in 0..3 {
        let mut count = 0;
        if query(&mut count, ptr::null_mut()) != 0 {
            break;
        }
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut items = vec![T::default(); count as usize];
        match query(&mut count, items.as_mut_ptr()) {
            0 if count as usize <= items.len() => {
                items.truncate(count as usize);
                return Ok(items);
            }
            VK_INCOMPLETE => continue,
            _ => break,
        }
    }
    Err(EncoderError::new(
        EncoderErrorKind::Interrupted,
        "Vulkan could not complete its Windows interop inventory",
    ))
}
