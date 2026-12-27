//! The native contract (runtime/native/metal_direct.h) and the CoreVideo calls
//! needed to build synthetic pixel buffers.
use std::ffi::{c_char, c_void};

pub const OK: i32 = 0;
pub const NO_PASS: i32 = 1;
pub const SETUP: i32 = -1;
pub const FORMAT: i32 = -2;
pub const IMPORT: i32 = -3;
pub const BUSY: i32 = -4;
pub const STATE: i32 = -5;

pub fn status_name(status: i32) -> &'static str {
    match status {
        OK => "OK",
        NO_PASS => "NO_PASS",
        SETUP => "SETUP",
        FORMAT => "FORMAT",
        IMPORT => "IMPORT",
        BUSY => "BUSY",
        STATE => "STATE",
        -16 => "METADATA",
        _ => "?",
    }
}

#[repr(C)]
pub struct MlMetal {
    _opaque: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct Counts {
    pub imported: u64,
    pub import_failed: u64,
    pub cap_timeouts: u64,
    pub drawn: u64,
    pub no_pass: u64,
    pub owners_created: u64,
    pub owners_destroyed: u64,
    pub peak_live: u64,
}

unsafe extern "C" {
    pub fn ml_metal_open(renderer: *mut c_void, width: u32, height: u32, linear: i32,
                         out: *mut *mut MlMetal) -> i32;
    pub fn ml_metal_import(ctx: *mut c_void, pixel_buffer: *mut c_void, full_range: i32) -> i32;
    pub fn ml_metal_draw(metal: *mut MlMetal, renderer: *mut c_void, dst: *const Rect) -> i32;
    pub fn ml_metal_reset(metal: *mut MlMetal);
    pub fn ml_metal_close(metal: *mut MlMetal);
    pub fn ml_metal_error(metal: *const MlMetal) -> *const c_char;
    pub fn ml_metal_pixel_format(metal: *const MlMetal) -> u32;
    pub fn ml_metal_counts(out: *mut Counts);
    pub fn ml_metal_drain(timeout_ms: u32) -> u64;
}

pub fn counts() -> Counts {
    let mut counts = Counts::default();
    unsafe { ml_metal_counts(&mut counts) };
    counts
}

pub const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*code)
}

pub type CfRef = *const c_void;

#[repr(C)]
pub struct DictionaryCallbacks {
    _opaque: [u8; 0],
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub static kCFTypeDictionaryKeyCallBacks: DictionaryCallbacks;
    pub static kCFTypeDictionaryValueCallBacks: DictionaryCallbacks;
    pub fn CFDictionaryCreate(allocator: CfRef, keys: *const CfRef, values: *const CfRef,
                              count: isize, key_callbacks: *const DictionaryCallbacks,
                              value_callbacks: *const DictionaryCallbacks) -> CfRef;
    pub fn CFRelease(object: CfRef);
    pub fn CFGetRetainCount(object: CfRef) -> isize;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    pub static kCVPixelBufferIOSurfacePropertiesKey: CfRef;
    pub fn CVPixelBufferCreate(allocator: CfRef, width: usize, height: usize, format: u32,
                               attributes: CfRef, out: *mut *mut c_void) -> i32;
    pub fn CVPixelBufferLockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
    pub fn CVPixelBufferUnlockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
    pub fn CVPixelBufferGetBaseAddressOfPlane(buffer: *mut c_void, plane: usize) -> *mut u8;
    pub fn CVPixelBufferGetBytesPerRowOfPlane(buffer: *mut c_void, plane: usize) -> usize;
    pub fn CVPixelBufferGetIOSurface(buffer: *mut c_void) -> *const c_void;
}
