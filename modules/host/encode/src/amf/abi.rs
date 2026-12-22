//! Narrow AMD AMF C ABI declarations for runtime version 1.4.36.
//!
//! Vtable prefixes follow AMD's public Factory, Context, Component, Data,
//! Buffer, PropertyStorage, and Variant headers. Unused ABI slots are named
//! by interface and left opaque. AMF interfaces own references independently
//! of the D3D11 COM objects used as input.

use std::{
    ffi::c_void,
    marker::PhantomData,
    ptr::{self, NonNull},
};

use windows::{
    Win32::Foundation::HMODULE,
    core::{BOOL, GUID, PCSTR, PCWSTR},
};

pub type Status = i32;
pub const OK: Status = 0;
pub const FAIL: Status = 1;
pub const ACCESS_DENIED: Status = 3;
pub const INVALID_ARG: Status = 4;
pub const NOT_IMPLEMENTED: Status = 9;
pub const NOT_SUPPORTED: Status = 10;
pub const NOT_FOUND: Status = 11;
pub const NOT_INITIALIZED: Status = 13;
pub const EOF: Status = 23;
pub const REPEAT: Status = 24;
pub const INPUT_FULL: Status = 25;
pub const DECODER_NO_FREE_SURFACES: Status = 35;
pub const NEED_MORE_INPUT: Status = 44;
pub const NV12: i32 = 1;
pub const P010: i32 = 10;
pub const DX11_1: i32 = 111;
pub const MEMORY_HOST: i32 = 1;
const SDK_VERSION: u64 = (1 << 48) | (4 << 32) | (36 << 16);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Variant {
    tag: i32,
    value: Value,
}

#[repr(C)]
#[derive(Clone, Copy)]
union Value {
    integer: i64,
    flag: u8,
    rate: [u32; 2],
    interface: *mut c_void,
    // AMD's AMFRect and AMFFloatVector4D also occupy this union.
    storage: [u64; 2],
}

impl Variant {
    pub fn empty() -> Self {
        Self {
            tag: 0,
            value: Value { storage: [0; 2] },
        }
    }

    pub fn integer(value: i64) -> Self {
        let mut variant = Self::empty();
        variant.tag = 2;
        variant.value.integer = value;
        variant
    }

    pub fn flag(value: bool) -> Self {
        let mut variant = Self::empty();
        variant.tag = 1;
        variant.value.flag = u8::from(value);
        variant
    }

    pub fn rate(numerator: u32, denominator: u32) -> Self {
        let mut variant = Self::empty();
        variant.tag = 7;
        variant.value.rate = [numerator, denominator];
        variant
    }

    pub fn interface<T>(object: Option<&Object<T>>) -> Self {
        let mut variant = Self::empty();
        variant.tag = 12;
        variant.value.interface = object.map_or(ptr::null_mut(), Object::raw);
        variant
    }

    pub fn scalar(self) -> Option<i64> {
        match self.tag {
            1 => Some(i64::from(unsafe { self.value.flag })),
            2 => Some(unsafe { self.value.integer }),
            _ => None,
        }
    }
}

#[repr(C)]
struct Interface {
    acquire: unsafe extern "system" fn(*mut c_void) -> i32,
    release: unsafe extern "system" fn(*mut c_void) -> i32,
    query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> Status,
}

#[repr(C)]
pub struct Properties {
    interface: Interface,
    set: unsafe extern "system" fn(*mut c_void, *const u16, Variant) -> Status,
    get: unsafe extern "system" fn(*mut c_void, *const u16, *mut Variant) -> Status,
    _unused_property_storage: [usize; 8],
}

#[repr(C)]
pub struct Factory {
    pub create_context: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Status,
    pub create_component:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *const u16, *mut *mut c_void) -> Status,
}

#[repr(C)]
pub struct Context {
    properties: Properties,
    pub terminate: unsafe extern "system" fn(*mut c_void) -> Status,
    _dx9: [usize; 4],
    pub init_dx11: unsafe extern "system" fn(*mut c_void, *mut c_void, i32) -> Status,
    _dx11: [usize; 3],
    _opencl: [usize; 8],
    _opengl: [usize; 5],
    _xv: [usize; 4],
    _gralloc: [usize; 4],
    pub alloc_buffer:
        unsafe extern "system" fn(*mut c_void, i32, usize, *mut *mut c_void) -> Status,
    _other_surfaces: [usize; 5],
    pub surface_from_dx11: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        *mut *mut c_void,
        *const SurfaceObserver,
    ) -> Status,
}

#[repr(C)]
pub struct Component {
    properties: Properties,
    _property_storage_extensions: [usize; 4],
    pub init: unsafe extern "system" fn(*mut c_void, i32, i32, i32) -> Status,
    _reinitialize: usize,
    pub terminate: unsafe extern "system" fn(*mut c_void) -> Status,
    pub drain: unsafe extern "system" fn(*mut c_void) -> Status,
    _flush: usize,
    pub submit: unsafe extern "system" fn(*mut c_void, *mut c_void) -> Status,
    pub output: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Status,
    _get_context: usize,
    _set_output_allocator: usize,
    pub get_caps: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Status,
}

#[repr(C)]
pub struct Data {
    properties: Properties,
    _unused_data_properties: [usize; 6],
    pub set_pts: unsafe extern "system" fn(*mut c_void, i64),
    pub pts: unsafe extern "system" fn(*mut c_void) -> i64,
    _duration: [usize; 2],
}

#[repr(C)]
pub struct Surface {
    pub data: Data,
    _surface_properties: [usize; 6],
    pub set_crop: unsafe extern "system" fn(*mut c_void, i32, i32, i32, i32) -> Status,
}

#[repr(C)]
pub struct Buffer {
    _data: Data,
    _set_size: usize,
    pub size: unsafe extern "system" fn(*mut c_void) -> usize,
    pub native: unsafe extern "system" fn(*mut c_void) -> *mut c_void,
}

const _: () = {
    // Slot indices are from the versioned public C headers. In particular the
    // native texture wrapper takes the observer as its final parameter.
    let slot = size_of::<usize>();
    assert!(std::mem::offset_of!(Component, init) == 17 * slot);
    assert!(std::mem::offset_of!(Component, output) == 23 * slot);
    assert!(std::mem::offset_of!(Component, get_caps) == 26 * slot);
    assert!(std::mem::offset_of!(Context, init_dx11) == 18 * slot);
    assert!(std::mem::offset_of!(Context, alloc_buffer) == 43 * slot);
    assert!(std::mem::offset_of!(Context, surface_from_dx11) == 49 * slot);
    assert!(std::mem::offset_of!(Data, pts) == 20 * slot);
    assert!(std::mem::offset_of!(Surface, set_crop) == 29 * slot);
    assert!(std::mem::offset_of!(Buffer, native) == 25 * slot);
    assert!(size_of::<Variant>() == 24);
};

#[repr(C)]
pub struct SurfaceObserver {
    vtable: &'static ObserverVtable,
    pub released: std::sync::atomic::AtomicBool,
}

#[repr(C)]
struct ObserverVtable {
    release: unsafe extern "system" fn(*const SurfaceObserver, *mut c_void),
}

impl SurfaceObserver {
    pub fn new() -> Self {
        static VTABLE: ObserverVtable = ObserverVtable {
            release: surface_released,
        };
        Self {
            vtable: &VTABLE,
            released: false.into(),
        }
    }
}

unsafe extern "system" fn surface_released(observer: *const SurfaceObserver, _: *mut c_void) {
    // The caller keeps the boxed observer live until AMF relinquishes the
    // surface. The callback has no access to it after publishing the flag.
    unsafe {
        (*observer)
            .released
            .store(true, std::sync::atomic::Ordering::Release)
    };
}

#[repr(C)]
pub struct HdrMetadata {
    pub primaries: [[u16; 2]; 3],
    pub white: [u16; 2],
    pub max_luminance_10k: u32,
    pub min_luminance_10k: u32,
    pub max_content_light: u16,
    pub max_frame_average_light: u16,
}

pub struct Object<T>(NonNull<c_void>, PhantomData<T>);

/// Only the AMF component is shared with the output helper. AMD's AMF API
/// reference guarantees that SubmitInput and QueryOutput can run concurrently.
/// The retained native library outlives the acquired component reference.
pub(super) struct OutputComponent {
    component: Object<Component>,
    _library: Library,
}

// SAFETY: this wrapper only exposes QueryOutput to its owning worker. The
// session keeps the context and surfaces alive and settles the helper before
// explicit driver termination. AMFData and AMFSurface stay thread-local.
unsafe impl Send for OutputComponent {}

impl OutputComponent {
    pub fn acquire(component: &Object<Component>) -> Option<Self> {
        let library = Library::load()?;
        let table = unsafe { &**component.0.as_ptr().cast::<*const Interface>() };
        unsafe { (table.acquire)(component.raw()) };
        Some(Self {
            component: Object(component.0, PhantomData),
            _library: library,
        })
    }

    pub fn get(&self) -> &Object<Component> {
        &self.component
    }
}

impl<T> Object<T> {
    /// The pointer must hold one owned reference to an interface with this
    /// vtable prefix. The session keeps the AMD DLL loaded through release.
    pub unsafe fn from_raw(pointer: *mut c_void) -> Option<Self> {
        NonNull::new(pointer).map(|pointer| Self(pointer, PhantomData))
    }

    pub fn raw(&self) -> *mut c_void {
        self.0.as_ptr()
    }

    pub fn table(&self) -> &T {
        // AMF objects start with a pointer to their immutable vtable.
        unsafe { &**self.0.as_ptr().cast::<*const T>() }
    }

    pub fn set(&self, name: &str, value: Variant) -> Status {
        let name = wide(name);
        let table = unsafe { &**self.0.as_ptr().cast::<*const Properties>() };
        unsafe { (table.set)(self.raw(), name.as_ptr(), value) }
    }

    /// Read driver properties declared by AMF as amf_int64 or amf_bool.
    pub fn scalar(&self, name: &str) -> Option<i64> {
        self.scalar_status(name).1
    }

    pub fn scalar_status(&self, name: &str) -> (Status, Option<i64>) {
        let name = wide(name);
        let table = unsafe { &**self.0.as_ptr().cast::<*const Properties>() };
        let mut value = Variant::empty();
        let result = unsafe { (table.get)(self.raw(), name.as_ptr(), &mut value) };
        (result, (result == OK).then(|| value.scalar()).flatten())
    }

    pub fn query_buffer(&self) -> Option<Object<Buffer>> {
        let table = unsafe { &**self.0.as_ptr().cast::<*const Interface>() };
        let mut buffer = ptr::null_mut();
        let iid = GUID::from_u128(0xb04b7248_b6f0_4321_b691_baa4740f9fcb);
        let status = unsafe { (table.query)(self.raw(), &iid, &mut buffer) };
        let object = unsafe { Object::from_raw(buffer) };
        if status == OK { object } else { None }
    }
}

impl<T> Drop for Object<T> {
    fn drop(&mut self) {
        let table = unsafe { &**self.0.as_ptr().cast::<*const Interface>() };
        unsafe { (table.release)(self.raw()) };
    }
}

pub fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryExW(path: PCWSTR, file: *mut c_void, flags: u32) -> HMODULE;
    fn GetProcAddress(module: HMODULE, proc: PCSTR)
    -> Option<unsafe extern "system" fn() -> isize>;
    fn FreeLibrary(module: HMODULE) -> BOOL;
}

pub struct Library(HMODULE);

impl Library {
    pub fn load() -> Option<Self> {
        let name = if cfg!(target_pointer_width = "64") {
            "amfrt64.dll"
        } else {
            "amfrt32.dll"
        };
        let name = wide(name);
        // LOAD_LIBRARY_SEARCH_SYSTEM32 excludes the current directory and PATH.
        let module = unsafe { LoadLibraryExW(PCWSTR(name.as_ptr()), ptr::null_mut(), 0x800) };
        (!module.is_invalid()).then(|| Self(module))
    }

    pub fn factory(&self) -> Option<(*mut c_void, &Factory)> {
        let initialize = unsafe { GetProcAddress(self.0, PCSTR(c"AMFInit".as_ptr().cast()))? };
        // AMD exports AMFInit as C calling convention on 32-bit Windows too.
        let initialize = unsafe {
            std::mem::transmute::<_, unsafe extern "C" fn(u64, *mut *mut c_void) -> Status>(
                initialize,
            )
        };
        let mut factory = ptr::null_mut();
        let result = unsafe { initialize(SDK_VERSION, &mut factory) };
        if result != OK || factory.is_null() {
            return None;
        }
        Some((factory, unsafe { &**factory.cast::<*const Factory>() }))
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        let _ = unsafe { FreeLibrary(self.0) };
    }
}
