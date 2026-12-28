//! The native contract (runtime/native/sdl_surface.h) and the CoreVideo calls
//! needed to build synthetic pixel buffers.
use sdl3::sys::{rect::SDL_FRect, render::SDL_Renderer};
use std::{
    ffi::{CStr, c_char, c_void},
    sync::atomic::{AtomicPtr, AtomicUsize, Ordering},
};

pub const OK: i32 = 0;
pub const NO_PASS: i32 = 1;
pub const SETUP: i32 = -1;
pub const FORMAT: i32 = -2;
pub const IMPORT: i32 = -3;
pub const BUSY: i32 = -4;
pub const STATE: i32 = -5;
pub const METADATA: i32 = -16;

pub fn status_name(status: i32) -> &'static str {
    match status {
        OK => "OK",
        NO_PASS => "NO_PASS",
        SETUP => "SETUP",
        FORMAT => "FORMAT",
        IMPORT => "IMPORT",
        BUSY => "BUSY",
        STATE => "STATE",
        METADATA => "METADATA",
        _ => "?",
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Colour {
    pub matrix: i32,
    pub full_range: i32,
}

#[repr(C)]
pub struct MlSurface {
    _opaque: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct Counts {
    pub imported: u64,
    pub import_failed: u64,
    pub cap_timeouts: u64,
    pub drawn: u64,
    pub redrawn: u64,
    pub no_pass: u64,
    pub textures_created: u64,
    pub textures_destroyed: u64,
    pub owners_created: u64,
    pub owners_destroyed: u64,
    pub peak_live: u64,
}

unsafe extern "C" {
    pub fn ml_surface_open(
        renderer: *mut SDL_Renderer,
        width: u32,
        height: u32,
        linear: i32,
        out: *mut *mut MlSurface,
    ) -> i32;
    pub fn ml_surface_import(
        ctx: *mut c_void,
        pixel_buffer: *mut c_void,
        colour: *const Colour,
    ) -> i32;
    pub fn ml_surface_draw(
        surface: *mut MlSurface,
        renderer: *mut SDL_Renderer,
        dst: *const SDL_FRect,
    ) -> i32;
    pub fn ml_surface_redraw(
        surface: *mut MlSurface,
        renderer: *mut SDL_Renderer,
        dst: *const SDL_FRect,
    ) -> i32;
    pub fn ml_surface_reset(surface: *mut MlSurface);
    pub fn ml_surface_close(surface: *mut MlSurface);
    pub fn ml_surface_error(surface: *const MlSurface) -> *const c_char;
    pub fn ml_surface_counts(out: *mut Counts);
    pub fn ml_surface_drain(timeout_ms: u32) -> u64;
}

pub fn counts() -> Counts {
    let mut counts = Counts::default();
    unsafe { ml_surface_counts(&mut counts) };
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
    pub fn CFDictionaryCreate(
        allocator: CfRef,
        keys: *const CfRef,
        values: *const CfRef,
        count: isize,
        key_callbacks: *const DictionaryCallbacks,
        value_callbacks: *const DictionaryCallbacks,
    ) -> CfRef;
    pub fn CFNumberCreate(allocator: CfRef, kind: isize, value: *const c_void) -> CfRef;
    pub fn CFRelease(object: CfRef);
    pub fn CFGetRetainCount(object: CfRef) -> isize;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    pub static kCVPixelBufferIOSurfacePropertiesKey: CfRef;
    pub static kCVPixelBufferPixelFormatTypeKey: CfRef;
    pub static kCVPixelBufferWidthKey: CfRef;
    pub static kCVPixelBufferHeightKey: CfRef;
    pub static kCVPixelBufferPoolMinimumBufferCountKey: CfRef;
    pub static kCVPixelBufferPoolAllocationThresholdKey: CfRef;
    pub fn CVPixelBufferCreate(
        allocator: CfRef,
        width: usize,
        height: usize,
        format: u32,
        attributes: CfRef,
        out: *mut *mut c_void,
    ) -> i32;
    pub fn CVPixelBufferPoolCreate(
        allocator: CfRef,
        pool_attributes: CfRef,
        buffer_attributes: CfRef,
        out: *mut *mut c_void,
    ) -> i32;
    pub fn CVPixelBufferPoolCreatePixelBufferWithAuxAttributes(
        allocator: CfRef,
        pool: *mut c_void,
        aux: CfRef,
        out: *mut *mut c_void,
    ) -> i32;
    pub fn CVPixelBufferLockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
    pub fn CVPixelBufferUnlockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
    pub fn CVPixelBufferGetBaseAddressOfPlane(buffer: *mut c_void, plane: usize) -> *mut u8;
    pub fn CVPixelBufferGetBytesPerRowOfPlane(buffer: *mut c_void, plane: usize) -> usize;
    pub fn CVPixelBufferGetIOSurface(buffer: *mut c_void) -> *const c_void;
}

unsafe extern "C" {
    fn sel_registerName(name: *const c_char) -> *const c_void;
    fn objc_msgSend();
    fn object_getClass(object: *mut c_void) -> *mut c_void;
    fn class_getInstanceMethod(class: *mut c_void, sel: *const c_void) -> *mut c_void;
    fn method_setImplementation(method: *mut c_void, imp: *const c_void) -> *const c_void;
    fn objc_release(object: *mut c_void);
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

/// Autoreleased references die here, so lifetime checks do not depend on when
/// the caller's pool drains.
pub fn pooled<T>(body: impl FnOnce() -> T) -> T {
    let pool = unsafe { objc_autoreleasePoolPush() };
    let value = body();
    unsafe { objc_autoreleasePoolPop(pool) };
    value
}

fn selector(name: &CStr) -> *const c_void {
    unsafe { sel_registerName(name.as_ptr()) }
}

/// `objc_msgSend` as the signature `F`.
///
/// # Safety
/// `F` must be the `extern "C"` signature of the method it is used to call.
unsafe fn send<F: Copy>() -> F {
    let send = objc_msgSend as unsafe extern "C" fn();
    unsafe { std::mem::transmute_copy(&send) }
}

type Get = unsafe extern "C" fn(*mut c_void, *const c_void) -> *mut c_void;

fn get(object: *mut c_void, name: &CStr) -> *mut c_void {
    // SAFETY: only used for methods that take nothing and return an object.
    unsafe { send::<Get>()(object, selector(name)) }
}

/// One replaced method, put back on drop.
struct Swizzle {
    method: *mut c_void,
    original: *const c_void,
}

impl Swizzle {
    fn new(object: *mut c_void, name: &CStr, hook: Get, original: &AtomicPtr<c_void>) -> Swizzle {
        // SAFETY: the hook has the signature of the method it replaces.
        unsafe {
            let method = class_getInstanceMethod(object_getClass(object), selector(name));
            assert!(!method.is_null(), "no method {name:?}");
            let previous = method_setImplementation(method, hook as *const c_void);
            original.store(previous.cast_mut(), Ordering::SeqCst);
            Swizzle {
                method,
                original: previous,
            }
        }
    }
}

impl Drop for Swizzle {
    fn drop(&mut self) {
        unsafe { method_setImplementation(self.method, self.original) };
    }
}

fn original(slot: &AtomicPtr<c_void>) -> Get {
    // SAFETY: stored from a method with this signature before the hook ran.
    unsafe { std::mem::transmute::<*mut c_void, Get>(slot.load(Ordering::SeqCst)) }
}

static NEXT_DRAWABLE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static NILS: AtomicUsize = AtomicUsize::new(0);
static ASKED: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn next_drawable(layer: *mut c_void, sel: *const c_void) -> *mut c_void {
    ASKED.fetch_add(1, Ordering::SeqCst);
    // Only the render thread asks.
    let nils = NILS.load(Ordering::SeqCst);
    if nils > 0 {
        NILS.store(nils - 1, Ordering::SeqCst);
        return std::ptr::null_mut();
    }
    unsafe { original(&NEXT_DRAWABLE)(layer, sel) }
}

/// The layer's next `count` calls of `nextDrawable` return nil, as after a
/// timeout; later ones succeed again.
pub struct NilDrawables(#[allow(dead_code)] Swizzle);

impl NilDrawables {
    pub fn new(layer: *mut c_void, count: usize) -> NilDrawables {
        NILS.store(count, Ordering::SeqCst);
        ASKED.store(0, Ordering::SeqCst);
        NilDrawables(Swizzle::new(
            layer,
            c"nextDrawable",
            next_drawable,
            &NEXT_DRAWABLE,
        ))
    }

    /// How many of the nils SDL has been given.
    pub fn taken(&self, count: usize) -> usize {
        count - NILS.load(Ordering::SeqCst)
    }
}

static COMMAND_BUFFER: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static EVENT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

unsafe extern "C" fn stalled_buffer(queue: *mut c_void, sel: *const c_void) -> *mut c_void {
    type Wait = unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void, u64);
    unsafe {
        let buffer = original(&COMMAND_BUFFER)(queue, sel);
        send::<Wait>()(
            buffer,
            selector(c"encodeWaitForEvent:value:"),
            EVENT.load(Ordering::SeqCst),
            1,
        );
        buffer
    }
}

/// Every command buffer made while this lives waits on the GPU until it is
/// dropped, so nothing SDL commits can finish early.
pub struct Stall {
    hook: Option<Swizzle>,
    event: *mut c_void,
}

impl Stall {
    pub fn new(layer: *mut c_void) -> Stall {
        pooled(|| {
            let device = get(layer, c"device");
            let event = get(device, c"newSharedEvent");
            assert!(!event.is_null(), "no shared event");
            EVENT.store(event, Ordering::SeqCst);
            // Only to learn the class SDL's command queue has.
            let queue = get(device, c"newCommandQueue");
            let hook = Swizzle::new(queue, c"commandBuffer", stalled_buffer, &COMMAND_BUFFER);
            unsafe { objc_release(queue) };
            Stall {
                hook: Some(hook),
                event,
            }
        })
    }
}

impl Drop for Stall {
    fn drop(&mut self) {
        type Signal = unsafe extern "C" fn(*mut c_void, *const c_void, u64);
        self.hook = None;
        // SAFETY: a live MTLSharedEvent; command buffers keep it while they wait.
        unsafe {
            send::<Signal>()(self.event, selector(c"setSignaledValue:"), 1);
            objc_release(self.event);
        }
    }
}

/// A CAMetalLayer without a device has no drawable, so SDL has no render pass.
/// A minimised window does not cause that here.
pub struct NoDrawable {
    layer: *mut c_void,
    device: *mut c_void,
}

impl NoDrawable {
    pub fn new(layer: *mut c_void) -> NoDrawable {
        // The renderer keeps the device alive.
        let device = pooled(|| get(layer, c"device"));
        set_device(layer, std::ptr::null_mut());
        NoDrawable { layer, device }
    }
}

fn set_device(layer: *mut c_void, device: *mut c_void) {
    type Set = unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void);
    // SAFETY: `setDevice:` takes an MTLDevice or nil.
    pooled(|| unsafe { send::<Set>()(layer, selector(c"setDevice:"), device) });
}

impl Drop for NoDrawable {
    fn drop(&mut self) {
        set_device(self.layer, self.device);
    }
}
