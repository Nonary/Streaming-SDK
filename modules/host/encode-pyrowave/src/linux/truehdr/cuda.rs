//! Exact-device CUDA driver ABI used for Vulkan external-buffer ownership.
use libloading::Library;
use std::ffi::{c_int, c_void};
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd};
use std::ptr;
use vibeshine_sdk::{lifecycle::CleanupFailure, logging::Logger};

pub(super) type Handle = *mut c_void;

#[repr(C)]
struct ExternalMemory {
    kind: c_int,
    handle: [usize; 2],
    len: u64,
    flags: u32,
    reserved: [u32; 16],
}

#[repr(C)]
struct ExternalSemaphore {
    kind: c_int,
    handle: [usize; 2],
    flags: u32,
    reserved: [u32; 16],
}

#[repr(C)]
struct SemaphorePoint {
    value: u64,
    parameters_reserved: [u32; 16],
    flags: u32,
    reserved: [u32; 16],
}

type EnqueuePoint =
    unsafe extern "C" fn(*const Handle, *const SemaphorePoint, u32, Handle) -> c_int;

#[repr(C)]
struct Buffer {
    offset: u64,
    len: u64,
    flags: u32,
    reserved: [u32; 16],
}

#[repr(C)]
struct Copy2d {
    from_x: usize,
    from_y: usize,
    from_type: c_int,
    from_host: *const c_void,
    from_device: u64,
    from_array: Handle,
    from_pitch: usize,
    to_x: usize,
    to_y: usize,
    to_type: c_int,
    to_host: Handle,
    to_device: u64,
    to_array: Handle,
    to_pitch: usize,
    width: usize,
    height: usize,
}

pub(super) struct Cuda {
    library: Library,
    device: c_int,
    context: Handle,
    push: unsafe extern "C" fn(Handle) -> c_int,
    pop: unsafe extern "C" fn(*mut Handle) -> c_int,
    release: unsafe extern "C" fn(c_int) -> c_int,
    import: unsafe extern "C" fn(*mut Handle, *const ExternalMemory) -> c_int,
    map: unsafe extern "C" fn(*mut u64, Handle, *const Buffer) -> c_int,
    destroy: unsafe extern "C" fn(Handle) -> c_int,
    free: unsafe extern "C" fn(u64) -> c_int,
    copy: unsafe extern "C" fn(*const Copy2d, Handle) -> c_int,
    logger: Logger,
}

impl Cuda {
    pub(super) fn open(uuid: [u8; 16], logger: &Logger) -> Result<Self, &'static str> {
        // SAFETY: these symbols are the versioned NVIDIA CUDA driver C ABI.
        let library = unsafe { Library::new("libcuda.so.1") }
            .map_err(|_| "The NVIDIA CUDA driver could not be loaded")?;
        let init: unsafe extern "C" fn(u32) -> c_int = function(&library, b"cuInit\0")?;
        let count: unsafe extern "C" fn(*mut c_int) -> c_int =
            function(&library, b"cuDeviceGetCount\0")?;
        let get: unsafe extern "C" fn(*mut c_int, c_int) -> c_int =
            function(&library, b"cuDeviceGet\0")?;
        let get_uuid: unsafe extern "C" fn(*mut [u8; 16], c_int) -> c_int =
            function(&library, b"cuDeviceGetUuid\0")?;
        let retain: unsafe extern "C" fn(*mut Handle, c_int) -> c_int =
            function(&library, b"cuDevicePrimaryCtxRetain\0")?;
        let mut n = 0;
        check(unsafe { init(0) }, "CUDA could not initialize for RTX HDR")?;
        check(
            unsafe { count(&mut n) },
            "CUDA could not list RTX HDR devices",
        )?;
        let device = (0..n)
            .find_map(|index| {
                let mut device = 0;
                let mut candidate = [0u8; 16];
                (unsafe { get(&mut device, index) } == 0
                    && unsafe { get_uuid(&mut candidate, device) } == 0
                    && candidate == uuid)
                    .then_some(device)
            })
            .ok_or("CUDA has no NVIDIA device matching the selected Vulkan UUID")?;
        let mut result = Self {
            push: function(&library, b"cuCtxPushCurrent_v2\0")?,
            pop: function(&library, b"cuCtxPopCurrent_v2\0")?,
            release: function(&library, b"cuDevicePrimaryCtxRelease_v2\0")?,
            import: function(&library, b"cuImportExternalMemory\0")?,
            map: function(&library, b"cuExternalMemoryGetMappedBuffer\0")?,
            destroy: function(&library, b"cuDestroyExternalMemory\0")?,
            free: function(&library, b"cuMemFree_v2\0")?,
            copy: function(&library, b"cuMemcpy2DAsync_v2\0")?,
            library,
            device,
            context: ptr::null_mut(),
            logger: logger.clone(),
        };
        check(
            unsafe { retain(&mut result.context, device) },
            "CUDA could not retain the selected device context",
        )?;
        Ok(result)
    }

    pub(super) fn current(&self) -> Result<Current<'_>, &'static str> {
        check(
            unsafe { (self.push)(self.context) },
            "CUDA could not enter the RTX HDR context",
        )?;
        Ok(Current(self))
    }
}

impl Drop for Cuda {
    fn drop(&mut self) {
        if !self.context.is_null() {
            // The effect and imported memory have already been retired.
            if unsafe { (self.release)(self.device) } != 0 {
                warn_cleanup(
                    &self.logger,
                    "CUDA could not release the RTX HDR device context",
                );
            }
        }
    }
}

pub(super) struct Current<'a>(&'a Cuda);
impl Current<'_> {
    pub(super) fn import_timeline(&self, fd: OwnedFd) -> Result<Timeline, &'static str> {
        let library = &self.0.library;
        let import: unsafe extern "C" fn(*mut Handle, *const ExternalSemaphore) -> c_int =
            function(library, b"cuImportExternalSemaphore\0")?;
        let wait = function(library, b"cuWaitExternalSemaphoresAsync\0")?;
        let signal = function(library, b"cuSignalExternalSemaphoresAsync\0")?;
        let destroy = function(library, b"cuDestroyExternalSemaphore\0")?;
        let descriptor = ExternalSemaphore {
            kind: 9, // CU_EXTERNAL_SEMAPHORE_HANDLE_TYPE_TIMELINE_SEMAPHORE_FD
            handle: [fd.as_raw_fd() as usize, 0],
            flags: 0,
            reserved: [0; 16],
        };
        let mut handle = ptr::null_mut();
        check(
            unsafe { import(&mut handle, &descriptor) },
            "CUDA could not import the Vulkan RTX HDR timeline",
        )?;
        let _ = fd.into_raw_fd();
        Ok(Timeline {
            handle,
            wait,
            signal,
            destroy,
            logger: self.0.logger.clone(),
        })
    }

    pub(super) fn import_buffer(
        &self,
        fd: OwnedFd,
        allocation: u64,
        len: u64,
    ) -> Result<Mapping, &'static str> {
        let descriptor = ExternalMemory {
            kind: 1, // CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD
            handle: [fd.as_raw_fd() as usize, 0],
            len: allocation,
            flags: 1, // CUDA_EXTERNAL_MEMORY_DEDICATED
            reserved: [0; 16],
        };
        let mut mapping = Mapping {
            external: ptr::null_mut(),
            address: 0,
            free: self.0.free,
            destroy: self.0.destroy,
            logger: self.0.logger.clone(),
        };
        check(
            unsafe { (self.0.import)(&mut mapping.external, &descriptor) },
            "CUDA could not import the Vulkan RTX HDR buffer",
        )?;
        // CUDA consumes only successful imports.
        let _ = fd.into_raw_fd();
        let buffer = Buffer {
            offset: 0,
            len,
            flags: 0,
            reserved: [0; 16],
        };
        check(
            unsafe { (self.0.map)(&mut mapping.address, mapping.external, &buffer) },
            "CUDA could not map the shared RTX HDR buffer",
        )?;
        Ok(mapping)
    }

    pub(super) fn copy_gpu(
        &self,
        stream: Handle,
        source: (u64, usize),
        target: (u64, usize),
        width_bytes: usize,
        height: usize,
    ) -> Result<(), &'static str> {
        let copy = Copy2d {
            from_x: 0,
            from_y: 0,
            from_type: 2, // CU_MEMORYTYPE_DEVICE
            from_host: ptr::null(),
            from_device: source.0,
            from_array: ptr::null_mut(),
            from_pitch: source.1,
            to_x: 0,
            to_y: 0,
            to_type: 2,
            to_host: ptr::null_mut(),
            to_device: target.0,
            to_array: ptr::null_mut(),
            to_pitch: target.1,
            width: width_bytes,
            height,
        };
        check(
            unsafe { (self.0.copy)(&copy, stream) },
            "CUDA could not copy the shared RTX HDR frame",
        )
    }
}

impl Drop for Current<'_> {
    fn drop(&mut self) {
        let mut context = ptr::null_mut();
        if unsafe { (self.0.pop)(&mut context) } != 0 {
            warn_cleanup(
                &self.0.logger,
                "CUDA could not restore the preceding context",
            );
        }
    }
}

/// Imported mapped allocation. Drop occurs with the owning CUDA context current.
pub(super) struct Mapping {
    external: Handle,
    pub(super) address: u64,
    free: unsafe extern "C" fn(u64) -> c_int,
    destroy: unsafe extern "C" fn(Handle) -> c_int,
    logger: Logger,
}
impl Drop for Mapping {
    fn drop(&mut self) {
        if self.address != 0 && unsafe { (self.free)(self.address) } != 0 {
            warn_cleanup(
                &self.logger,
                "CUDA could not free the mapped RTX HDR buffer",
            );
            return;
        }
        if !self.external.is_null() && unsafe { (self.destroy)(self.external) } != 0 {
            warn_cleanup(
                &self.logger,
                "CUDA could not release imported RTX HDR memory",
            );
        }
    }
}

pub(super) struct Timeline {
    handle: Handle,
    wait: EnqueuePoint,
    signal: EnqueuePoint,
    destroy: unsafe extern "C" fn(Handle) -> c_int,
    logger: Logger,
}

impl Timeline {
    pub(super) fn wait(&self, stream: Handle, value: u64) -> Result<(), &'static str> {
        self.enqueue(
            self.wait,
            stream,
            value,
            "CUDA could not wait for the Vulkan RTX HDR source",
        )
    }

    pub(super) fn signal(&self, stream: Handle, value: u64) -> Result<(), &'static str> {
        self.enqueue(
            self.signal,
            stream,
            value,
            "CUDA could not signal the Vulkan RTX HDR output",
        )
    }

    fn enqueue(
        &self,
        operation: EnqueuePoint,
        stream: Handle,
        value: u64,
        reason: &'static str,
    ) -> Result<(), &'static str> {
        let point = SemaphorePoint {
            value,
            parameters_reserved: [0; 16],
            flags: 0,
            reserved: [0; 16],
        };
        // SAFETY: call on the effect's current context. The handle and the
        // semaphore remain live until the GPU work on this stream retires.
        check(
            unsafe { operation(&self.handle, &point, 1, stream) },
            reason,
        )
    }
}

impl Drop for Timeline {
    fn drop(&mut self) {
        if unsafe { (self.destroy)(self.handle) } != 0 {
            warn_cleanup(
                &self.logger,
                "CUDA could not release the Vulkan RTX HDR timeline",
            );
        }
    }
}

fn warn_cleanup(logger: &Logger, reason: &str) {
    CleanupFailure::new(reason).warn(
        logger,
        "Could not release a CUDA RTX HDR resource",
        "The host continues teardown.",
    );
}

pub(super) fn check(status: c_int, reason: &'static str) -> Result<(), &'static str> {
    if status == 0 { Ok(()) } else { Err(reason) }
}

fn function<T: Copy>(library: &Library, name: &[u8]) -> Result<T, &'static str> {
    // SAFETY: all call sites use a named function with its known C ABI. Cuda
    // owns the library for the lifetime of these function pointers.
    unsafe { library.get::<T>(name) }
        .map(|symbol| *symbol)
        .map_err(|_| "The CUDA driver does not export the requested RTX HDR function")
}
