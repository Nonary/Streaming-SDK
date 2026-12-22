//! NVIDIA CUDA graphics interop scoped to the current encoder CUDA context.

use super::convert::PackedInput;
use super::{CU_MEMORYTYPE_DEVICE, Copy2d, Copy2dFn, DevicePtr, Error, GpuFailure, Kind};
use libloading::Library;
use std::ffi::{c_int, c_uint, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::null_mut;
use vibeshine_sdk::lifecycle::CleanupFailure;
use vibeshine_sdk::logging::Logger;

type Native = *mut c_void;
type RegisterEgl = unsafe extern "C" fn(*mut Native, Native, c_uint) -> c_int;
type RegisterGl = unsafe extern "C" fn(*mut Native, c_uint, c_uint, c_uint) -> c_int;
type RegisterBuffer = unsafe extern "C" fn(*mut Native, c_uint, c_uint) -> c_int;
type GetEgl = unsafe extern "C" fn(*mut EglFrame, Native, c_uint, c_uint) -> c_int;
type GetGl = unsafe extern "C" fn(*mut Native, Native, c_uint, c_uint) -> c_int;
type GetBuffer = unsafe extern "C" fn(*mut DevicePtr, *mut usize, Native) -> c_int;
type Map = unsafe extern "C" fn(c_uint, *mut Native, Native) -> c_int;
type Unregister = unsafe extern "C" fn(Native) -> c_int;
type Describe = unsafe extern "C" fn(*mut ArrayDescriptor, Native) -> c_int;
type Synchronize = unsafe extern "C" fn() -> c_int;
type Outcome<T> = std::result::Result<T, GpuFailure>;

const READ_ONLY: u32 = 1;
const WRITE_DISCARD: u32 = 2;
const GL_TEXTURE_2D: u32 = 0x0de1;
const CUDA_ARRAY: u32 = 0;
const CUDA_EGL_ARGB: u32 = 0x06;
const CUDA_EGL_ABGR: u32 = 0x0e;
const CUDA_UINT8: u32 = 0x01;
const CUDA_UINT16: u32 = 0x02;
const CUDA_HALF: u32 = 0x10;
const CUDA_UNORM_1010102: u32 = 0x50;
const CUDA_UNORM8X4: u32 = 0xc2;
const CUDA_UNORM16X4: u32 = 0xc5;

// CUDA's union stores either three array handles or three pitch pointers.
// They have identical representation. Only read it as handles after checking
// the frame type against CU_EGL_FRAME_TYPE_ARRAY.
#[repr(C)]
#[derive(Default)]
struct EglFrame {
    planes: [Native; 3],
    width: u32,
    height: u32,
    depth: u32,
    pitch: u32,
    plane_count: u32,
    channels: u32,
    frame_type: u32,
    color_format: u32,
    array_format: u32,
}

#[repr(C)]
#[derive(Default)]
struct ArrayDescriptor {
    width: usize,
    height: usize,
    format: u32,
    channels: u32,
}

pub(super) struct Array {
    pub(super) handle: Native,
    pub(super) swizzle_bgr: bool,
    pub(super) rgba8: bool,
}

struct Egl {
    register: RegisterEgl,
    array: GetEgl,
}

struct Gl {
    register: RegisterGl,
    array: GetGl,
    map: Map,
    unmap: Map,
    buffer: Option<GlBuffer>,
}

struct GlBuffer {
    register: RegisterBuffer,
    pointer: GetBuffer,
    copy: Copy2dFn,
    synchronize: Synchronize,
}

pub(super) struct Interop {
    egl: Option<Egl>,
    gl: Option<Gl>,
    unregister: Unregister,
    describe: Describe,
    logger: Logger,
}

impl Interop {
    pub(super) fn load(cuda: &Library, logger: &Logger) -> super::Result<Self> {
        use super::symbol;

        let egl = (|| -> super::Result<_> {
            Ok(Egl {
                register: symbol(cuda, b"cuGraphicsEGLRegisterImage\0")?,
                array: symbol(cuda, b"cuGraphicsResourceGetMappedEglFrame\0")?,
            })
        })()
        .ok();
        let gl = (|| -> super::Result<_> {
            Ok(Gl {
                register: symbol(cuda, b"cuGraphicsGLRegisterImage\0")?,
                array: symbol(cuda, b"cuGraphicsSubResourceGetMappedArray\0")?,
                map: symbol(cuda, b"cuGraphicsMapResources\0")?,
                unmap: symbol(cuda, b"cuGraphicsUnmapResources\0")?,
                buffer: (|| -> super::Result<_> {
                    Ok(GlBuffer {
                        register: symbol(cuda, b"cuGraphicsGLRegisterBuffer\0")?,
                        pointer: symbol(cuda, b"cuGraphicsResourceGetMappedPointer_v2\0")?,
                        copy: symbol(cuda, b"cuMemcpy2D_v2\0")?,
                        synchronize: symbol(cuda, b"cuCtxSynchronize\0")?,
                    })
                })()
                .ok(),
            })
        })()
        .ok();
        if egl.is_none() && gl.is_none() {
            return Err(Error::new(
                Kind::Unsupported,
                "CUDA has no graphics interop entry points for the selected driver",
            ));
        }
        Ok(Self {
            egl,
            gl,
            unregister: symbol(cuda, b"cuGraphicsUnregisterResource\0")?,
            describe: symbol(cuda, b"cuArrayGetDescriptor_v2\0")?,
            logger: logger.clone(),
        })
    }

    /// Use one packed RGB CUDA array from a borrowed EGL image.
    ///
    /// # Safety
    /// The owning CUDA context must be current for this call. The EGL image
    /// and its source lease must be live, with all producer work complete.
    /// `consume` must settle all CUDA reads before reporting a settled result.
    /// The caller retains the image, its source and the CUDA context if the
    /// operation is unsettled.
    pub(super) unsafe fn with_image<T>(
        &self,
        image: Native,
        width: u32,
        height: u32,
        consume: impl FnOnce(Array) -> Outcome<T>,
    ) -> Outcome<T> {
        let egl = self.egl.as_ref().ok_or_else(|| {
            Error::new(Kind::Unsupported, "CUDA EGL image interop is unavailable")
        })?;
        let mut resource = null_mut();
        // SAFETY: The caller retains the live input and has settled its producer.
        let status = unsafe { (egl.register)(&mut resource, image, READ_ONLY) };
        self.registration_status(status, resource, "CUDA could not register the EGL image")?;

        let result = (|| {
            let mut mapped = EglFrame::default();
            // No map/unmap is required for cuGraphicsEGLRegisterImage.
            // SAFETY: This is an owned registered image with only one input level.
            if unsafe { (egl.array)(&mut mapped, resource, 0, 0) } != 0 {
                return Err(fallback("CUDA could not expose the EGL image as an array"));
            }
            let swizzle_bgr = match mapped.color_format {
                // The CUDA enum names describe the packed order, with the
                // least significant byte at the right on little endian hosts.
                CUDA_EGL_ABGR => false,
                CUDA_EGL_ARGB => true,
                _ => {
                    return Err(fallback(
                        "CUDA EGL image reports an unsupported channel order",
                    ));
                }
            };
            if mapped.frame_type != CUDA_ARRAY
                || mapped.width != width
                || mapped.height != height
                || mapped.plane_count != 1
                || mapped.channels != 4
            {
                return Err(fallback("CUDA EGL image is not one packed RGBA array"));
            }
            let handle = mapped.planes[0];
            let descriptor = self.check_array(handle, width, height)?;
            invoke(
                Array {
                    handle,
                    swizzle_bgr,
                    rgba8: !swizzle_bgr && matches!(descriptor.format, CUDA_UINT8 | CUDA_UNORM8X4),
                },
                consume,
            )
        })();
        self.finish(resource, None, result)
    }

    /// Use the mapped CUDA array from an owned logical RGBA GL texture.
    ///
    /// # Safety
    /// The caller's GL context that owns the live texture and the associated
    /// CUDA context must both be current. The caller must keep the texture and
    /// both contexts alive through consumer completion, including any failure
    /// classified as unsettled. The texture is a settled linear RGBA image
    /// with the given dimensions, and `consume` settles all CUDA reads.
    pub(super) unsafe fn with_gl_texture<T>(
        &self,
        texture: u32,
        width: u32,
        height: u32,
        consume: impl FnOnce(Array) -> Outcome<T>,
    ) -> Outcome<T> {
        // SAFETY: The texture and its owning contexts are live and current.
        unsafe {
            self.with_gl_array(texture, |handle| {
                let descriptor = self.check_array(handle, width, height)?;
                invoke(
                    Array {
                        handle,
                        swizzle_bgr: false,
                        rgba8: matches!(descriptor.format, CUDA_UINT8 | CUDA_UNORM8X4),
                    },
                    consume,
                )
            })
        }
    }

    /// Read the settled R16 luma and RG16 chroma outputs in one CUDA operation.
    ///
    /// # Safety
    /// The matching GL and CUDA contexts must both be current and own these
    /// live textures. `consume` settles every queued read before reporting a
    /// settled result. The caller retains both contexts and textures, as well
    /// as any GPU destination, if GPU work cannot be verified idle.
    pub(super) unsafe fn with_gl_p010<T>(
        &self,
        [y, uv]: [u32; 2],
        [width, height]: [u32; 2],
        consume: impl FnOnce([Native; 2]) -> Outcome<T>,
    ) -> Outcome<T> {
        if y == 0
            || uv == 0
            || y == uv
            || width == 0
            || height == 0
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
        {
            return Err(fallback(
                "CUDA requires two distinct textures for an even P010 extent",
            ));
        }
        // SAFETY: Both texture mappings stay live for the same transfer.
        // An unsettled inner operation also keeps the outer mapping alive.
        unsafe {
            self.with_gl_array(y, |y| {
                self.check_p010_array(y, width, height, 1)?;
                self.with_gl_array(uv, |uv| {
                    self.check_p010_array(uv, width / 2, height / 2, 2)?;
                    invoke([y, uv], consume)
                })
            })
        }
    }

    unsafe fn with_gl_array<T>(
        &self,
        texture: u32,
        consume: impl FnOnce(Native) -> Outcome<T>,
    ) -> Outcome<T> {
        let gl = self.gl()?;
        // SAFETY: The texture and both owning contexts are current. The
        // actual array is fetched at mip level zero after the mapping succeeds.
        unsafe {
            self.with_mapped_gl(
                gl,
                "CUDA could not register the GL texture",
                |out| (gl.register)(out, texture, GL_TEXTURE_2D, READ_ONLY),
                |resource| {
                    let mut handle = null_mut();
                    if (gl.array)(&mut handle, resource, 0, 0) != 0 {
                        return Err(fallback("CUDA could not expose the GL texture as an array"));
                    }
                    consume(handle)
                },
            )
        }
    }

    /// Copy a settled CUDA RGB10A2 surface into tightly packed GL storage.
    ///
    /// # Safety
    /// The matching GL and CUDA contexts must both be current. `input`
    /// describes a live CUDA allocation and `buffer` is a live GL buffer that
    /// may be overwritten. The caller retains the input, buffer and contexts
    /// on an unsettled error. GL may consume the buffer after success.
    pub(super) unsafe fn copy_pq_to_gl_buffer(
        &self,
        buffer: u32,
        input: &PackedInput,
    ) -> Outcome<()> {
        let gl = self.gl()?;
        let api = gl.buffer.as_ref().ok_or_else(|| {
            fallback("CUDA OpenGL pixel buffer interop is unavailable for RTX HDR")
        })?;
        let row_bytes = input.width as usize * 4;
        let height = input.height as usize;
        let size = row_bytes
            .checked_mul(height)
            .filter(|size| {
                *size != 0 && input.pitch >= row_bytes && input.pointer != 0 && buffer != 0
            })
            .ok_or_else(|| fallback("RTX HDR requires a matching packed OpenGL buffer"))?;
        // SAFETY: Both formats describe live storage on the selected device.
        // The buffer is CUDA-owned for the entire copy and completion check.
        unsafe {
            self.with_mapped_gl(
                gl,
                "CUDA could not register the GL pixel buffer",
                |out| (api.register)(out, buffer, WRITE_DISCARD),
                |resource| {
                    let mut pointer = 0;
                    let mut available = 0;
                    if (api.pointer)(&mut pointer, &mut available, resource) != 0
                        || pointer == 0
                        || available < size
                    {
                        return Err(fallback("CUDA could not map the full RTX HDR pixel buffer"));
                    }
                    let copy = Copy2d {
                        src_x_in_bytes: 0,
                        src_y: 0,
                        src_type: CU_MEMORYTYPE_DEVICE,
                        src_host: null_mut(),
                        src_device: input.pointer,
                        src_array: null_mut(),
                        src_pitch: input.pitch,
                        dst_x_in_bytes: 0,
                        dst_y: 0,
                        dst_type: CU_MEMORYTYPE_DEVICE,
                        dst_host: null_mut(),
                        dst_device: pointer,
                        dst_array: null_mut(),
                        dst_pitch: row_bytes,
                        width_in_bytes: row_bytes,
                        height,
                    };
                    let copied = (api.copy)(&copy);
                    let synchronized = (api.synchronize)();
                    if synchronized != 0 {
                        return Err(GpuFailure::Unsettled(Error::new(
                            Kind::Interrupted,
                            format!("CUDA could not confirm retirement of the RTX HDR pixel buffer upload (copy status {copied}, sync status {synchronized})"),
                        )));
                    }
                    if copied != 0 {
                        return Err(fallback(format!(
                            "CUDA could not upload RTX HDR output to the GL pixel buffer (CUDA status {copied})"
                        )));
                    }
                    Ok(())
                },
            )
        }
    }

    fn gl(&self) -> Outcome<&Gl> {
        self.gl
            .as_ref()
            .ok_or_else(|| fallback("CUDA OpenGL interop is unavailable"))
    }

    unsafe fn with_mapped_gl<T>(
        &self,
        gl: &Gl,
        registration_error: &'static str,
        register: impl FnOnce(*mut Native) -> c_int,
        consume: impl FnOnce(Native) -> Outcome<T>,
    ) -> Outcome<T> {
        let mut resource = null_mut();
        let status = register(&mut resource);
        self.registration_status(status, resource, registration_error)?;
        // SAFETY: Map exactly the one registered handle on the default stream.
        if unsafe { (gl.map)(1, &mut resource, null_mut()) } != 0 {
            return self.finish(
                resource,
                None,
                Err(fallback("CUDA could not map the GL graphics resource")),
            );
        }
        let result = consume(resource);
        self.finish(resource, Some(gl.unmap), result)
    }

    fn check_array(&self, handle: Native, width: u32, height: u32) -> Outcome<ArrayDescriptor> {
        let descriptor = self.describe_array(handle)?;
        if !supported_array(&descriptor, width, height) {
            return Err(fallback("CUDA imported an incompatible RGB array layout"));
        }
        Ok(descriptor)
    }

    fn check_p010_array(
        &self,
        handle: Native,
        width: u32,
        height: u32,
        channels: u32,
    ) -> Outcome<()> {
        let descriptor = self.describe_array(handle)?;
        if descriptor.width != width as usize
            || descriptor.height != height as usize
            || descriptor.format != CUDA_UINT16
            || descriptor.channels != channels
        {
            return Err(fallback("CUDA imported an incompatible P010 plane layout"));
        }
        Ok(())
    }

    fn describe_array(&self, handle: Native) -> Outcome<ArrayDescriptor> {
        let mut descriptor = ArrayDescriptor::default();
        // SAFETY: Only live arrays mapped by the import or GL operation reach
        // here. The descriptor matches CUDA_ARRAY_DESCRIPTOR.
        if handle.is_null() || unsafe { (self.describe)(&mut descriptor, handle) } != 0 {
            return Err(fallback(
                "CUDA could not describe the imported graphics array",
            ));
        }
        Ok(descriptor)
    }

    fn registration_status(
        &self,
        status: c_int,
        resource: Native,
        reason: &'static str,
    ) -> Outcome<()> {
        if status == 0 && !resource.is_null() {
            return Ok(());
        }
        let error = if status == 0 {
            fallback("CUDA returned an empty graphics resource")
        } else {
            fallback(format!("{reason} (CUDA status {status})"))
        };
        if resource.is_null() {
            return Err(error);
        }
        self.finish(resource, None, Err(error))
    }

    fn finish<T>(
        &self,
        mut resource: Native,
        unmap: Option<Map>,
        result: Outcome<T>,
    ) -> Outcome<T> {
        if matches!(result, Err(GpuFailure::Unsettled(_))) {
            return result;
        }
        // SAFETY: The resource belongs to this current CUDA context. At this
        // point no consumer work remains in flight on it. Consume the handle
        // only after a successful unmap if this was a GL resource.
        if let Some(unmap) = unmap
            && unsafe { unmap(1, &mut resource, null_mut()) } != 0
        {
            return self.retirement_failed(result, "CUDA could not unmap the imported GL resource");
        }
        // SAFETY: Register returned this live handle and it has not been freed.
        if unsafe { (self.unregister)(resource) } != 0 {
            return self.retirement_failed(
                result,
                "CUDA could not unregister the imported graphics resource",
            );
        }
        result
    }

    fn retirement_failed<T>(&self, result: Outcome<T>, cause: &'static str) -> Outcome<T> {
        CleanupFailure::new(cause).warn(
            &self.logger,
            "Could not retire a CUDA encoder input resource",
            "The host can replace the encoder. The old instance keeps this input alive.",
        );
        let error = match result {
            Err(
                GpuFailure::Fallback(error)
                | GpuFailure::Unsettled(error)
                | GpuFailure::FeatureUnavailable(error),
            ) => error,
            Ok(_) => Error::new(Kind::Interrupted, cause),
        };
        Err(GpuFailure::Unsettled(error))
    }
}

fn supported_array(descriptor: &ArrayDescriptor, width: u32, height: u32) -> bool {
    descriptor.width == width as usize
        && descriptor.height == height as usize
        && match descriptor.format {
            CUDA_UINT8 | CUDA_UINT16 | CUDA_HALF => descriptor.channels == 4,
            CUDA_UNORM8X4 | CUDA_UNORM16X4 | CUDA_UNORM_1010102 => {
                matches!(descriptor.channels, 1 | 4)
            }
            _ => false,
        }
}

fn fallback(reason: impl Into<String>) -> GpuFailure {
    GpuFailure::Fallback(Error::new(Kind::Unsupported, reason))
}

fn invoke<Input, T>(input: Input, consume: impl FnOnce(Input) -> Outcome<T>) -> Outcome<T> {
    catch_unwind(AssertUnwindSafe(|| consume(input))).unwrap_or_else(|_| {
        Err(GpuFailure::Unsettled(Error::new(
            Kind::Interrupted,
            "The CUDA conversion callback did not establish that its GPU reads completed",
        )))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        static CALLS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    }

    fn record(call: &'static str) {
        CALLS.with_borrow_mut(|calls| calls.push(call));
    }

    fn take_calls() -> Vec<&'static str> {
        CALLS.with_borrow_mut(std::mem::take)
    }

    unsafe extern "C" fn register_egl(out: *mut Native, _: Native, _: c_uint) -> c_int {
        record("register EGL");
        // SAFETY: The test invokes the same validated out pointer as the driver.
        unsafe { *out = std::ptr::dangling_mut() };
        0
    }

    unsafe extern "C" fn register_gl(out: *mut Native, texture: u32, _: u32, _: u32) -> c_int {
        record("register GL");
        // SAFETY: The test invokes the same validated out pointer as the driver.
        unsafe { *out = std::ptr::without_provenance_mut(texture as usize) };
        0
    }

    unsafe extern "C" fn egl_array(out: *mut EglFrame, _: Native, _: u32, _: u32) -> c_int {
        record("get EGL array");
        // SAFETY: The test caller provides valid space for the whole EGL frame.
        unsafe {
            *out = EglFrame {
                planes: [std::ptr::dangling_mut(), null_mut(), null_mut()],
                width: 16,
                height: 16,
                plane_count: 1,
                channels: 4,
                color_format: CUDA_EGL_ARGB,
                ..Default::default()
            }
        };
        0
    }

    unsafe extern "C" fn gl_array(out: *mut Native, resource: Native, _: u32, _: u32) -> c_int {
        record("get GL array");
        // SAFETY: The test caller provides valid space for an array handle.
        unsafe { *out = resource };
        0
    }

    unsafe extern "C" fn register_buffer(out: *mut Native, _: u32, flags: u32) -> c_int {
        record("register GL buffer");
        if flags != WRITE_DISCARD {
            return 1;
        }
        // SAFETY: The test calls the function with a live output pointer.
        unsafe { *out = std::ptr::dangling_mut() };
        0
    }

    unsafe extern "C" fn buffer_pointer(out: *mut DevicePtr, size: *mut usize, _: Native) -> c_int {
        record("get GL buffer pointer");
        // SAFETY: The test calls the function with both matching output slots.
        unsafe {
            *out = 512;
            *size = 48;
        }
        0
    }

    unsafe extern "C" fn copy_buffer<const STATUS: c_int>(desc: *const Copy2d) -> c_int {
        record("copy GL buffer");
        // SAFETY: This test caller supplies a live CUDA copy descriptor.
        let desc = unsafe { &*desc };
        if desc.src_type != CU_MEMORYTYPE_DEVICE
            || desc.src_device != 256
            || desc.src_pitch != 64
            || desc.dst_type != CU_MEMORYTYPE_DEVICE
            || desc.dst_device != 512
            || desc.dst_pitch != 16
            || desc.width_in_bytes != 16
            || desc.height != 3
        {
            return 42;
        }
        STATUS
    }

    unsafe extern "C" fn synchronize<const STATUS: c_int>() -> c_int {
        record("synchronize GL buffer");
        STATUS
    }

    unsafe extern "C" fn describe(out: *mut ArrayDescriptor, _: Native) -> c_int {
        record("describe");
        // SAFETY: The test caller provides valid space for the entire descriptor.
        unsafe {
            *out = ArrayDescriptor {
                width: 16,
                height: 16,
                format: CUDA_UINT8,
                channels: 4,
            }
        };
        0
    }

    unsafe extern "C" fn describe_p010(out: *mut ArrayDescriptor, resource: Native) -> c_int {
        record("describe");
        let (size, channels) = match resource.addr() {
            1 => (16, 1),
            2 => (8, 2),
            _ => (8, 1),
        };
        // SAFETY: The test caller provides valid space for the description.
        unsafe {
            *out = ArrayDescriptor {
                width: size,
                height: size,
                format: CUDA_UINT16,
                channels,
            }
        };
        0
    }

    unsafe extern "C" fn map(_: u32, _: *mut Native, _: Native) -> c_int {
        record("map");
        0
    }

    unsafe extern "C" fn unmap(_: u32, _: *mut Native, _: Native) -> c_int {
        record("unmap");
        0
    }

    unsafe extern "C" fn unregister(_: Native) -> c_int {
        record("unregister");
        0
    }

    unsafe extern "C" fn unregister_fails(_: Native) -> c_int {
        record("unregister failed");
        1
    }

    fn driver(unregister: Unregister) -> Interop {
        Interop {
            egl: Some(Egl {
                register: register_egl,
                array: egl_array,
            }),
            gl: Some(Gl {
                register: register_gl,
                array: gl_array,
                map,
                unmap,
                buffer: None,
            }),
            unregister,
            describe,
            logger: Logger::new(|_| Ok(())),
        }
    }

    #[test]
    fn cuda_egl_abi_layout() {
        assert_eq!(std::mem::size_of::<EglFrame>(), 64);
        assert_eq!(std::mem::offset_of!(EglFrame, frame_type), 48);
        assert_eq!(std::mem::offset_of!(EglFrame, array_format), 56);
        assert_eq!(std::mem::size_of::<ArrayDescriptor>(), 24);
    }

    #[test]
    fn rejects_wrong_geometry_and_interpretation() {
        let descriptor = ArrayDescriptor {
            width: 1920,
            height: 1080,
            format: CUDA_UINT16,
            channels: 4,
        };
        assert!(supported_array(&descriptor, 1920, 1080));
        assert!(!supported_array(&descriptor, 1280, 720));
        let descriptor = ArrayDescriptor {
            channels: 3,
            ..descriptor
        };
        assert!(!supported_array(&descriptor, 1920, 1080));
    }

    #[test]
    fn egl_uses_driver_channel_order_and_does_not_map_twice() {
        // SAFETY: The mock driver never dereferences graphics handles.
        let result = unsafe {
            driver(unregister).with_image(std::ptr::dangling_mut(), 16, 16, |array| {
                record("consume");
                assert!(!array.handle.is_null());
                assert!(array.swizzle_bgr);
                Ok(())
            })
        };
        assert!(result.is_ok());
        assert_eq!(
            take_calls(),
            [
                "register EGL",
                "get EGL array",
                "describe",
                "consume",
                "unregister"
            ]
        );
    }

    #[test]
    fn gl_unmaps_after_settled_conversion_but_retains_an_unsettled_read() {
        for unsettled in [false, true] {
            // SAFETY: The mock driver never dereferences graphics handles.
            let result: Outcome<()> = unsafe {
                driver(unregister).with_gl_texture(1, 16, 16, |array| {
                    record("consume");
                    assert!(!array.swizzle_bgr);
                    if unsettled {
                        Err(GpuFailure::Unsettled(Error::new(
                            Kind::Interrupted,
                            "test sync",
                        )))
                    } else {
                        Err(fallback("test conversion"))
                    }
                })
            };
            let mut expected = vec!["register GL", "map", "get GL array", "describe", "consume"];
            if unsettled {
                assert!(matches!(result, Err(GpuFailure::Unsettled(_))));
            } else {
                assert!(matches!(result, Err(GpuFailure::Fallback(_))));
                expected.extend(["unmap", "unregister"]);
            }
            assert_eq!(take_calls(), expected);
        }
    }

    #[test]
    fn gl_p010_checks_both_planes_and_retains_the_pair_until_the_read_settles() {
        let mut interop = driver(unregister);
        interop.describe = describe_p010;
        let mapped = ["register GL", "map", "get GL array", "describe"].repeat(2);

        for unsettled in [false, true] {
            // SAFETY: The mock driver never dereferences graphics handles.
            let result = unsafe {
                interop.with_gl_p010([1, 2], [16, 16], |planes| {
                    assert_eq!(planes.map(|array| array.addr()), [1, 2]);
                    record("consume");
                    if unsettled {
                        Err(GpuFailure::Unsettled(Error::new(
                            Kind::Interrupted,
                            "test sync",
                        )))
                    } else {
                        Ok(())
                    }
                })
            };
            let mut expected = mapped.clone();
            expected.push("consume");
            if unsettled {
                assert!(matches!(result, Err(GpuFailure::Unsettled(_))));
            } else {
                assert!(result.is_ok());
                expected.extend(["unmap", "unregister", "unmap", "unregister"]);
            }
            assert_eq!(take_calls(), expected);
        }

        // SAFETY: Resource 3 is valid in the mock but has the wrong channel count.
        let result = unsafe { interop.with_gl_p010([1, 3], [16, 16], |_| Ok(())) };
        assert!(matches!(result, Err(GpuFailure::Fallback(_))));
        let mut expected = mapped;
        expected.extend(["unmap", "unregister", "unmap", "unregister"]);
        assert_eq!(take_calls(), expected);
    }

    #[test]
    fn gl_pq_upload_retires_only_after_a_synchronized_copy() {
        let input = PackedInput {
            pointer: 256,
            pitch: 64,
            width: 4,
            height: 3,
        };
        let mut interop = driver(unregister);
        let expected = [
            "register GL buffer",
            "map",
            "get GL buffer pointer",
            "copy GL buffer",
            "synchronize GL buffer",
        ];
        for (copy, sync, copy_status, sync_status) in [
            (
                copy_buffer::<0> as Copy2dFn,
                synchronize::<0> as Synchronize,
                0,
                0,
            ),
            (copy_buffer::<7>, synchronize::<0>, 7, 0),
            (copy_buffer::<7>, synchronize::<8>, 7, 8),
        ] {
            interop.gl.as_mut().unwrap().buffer = Some(GlBuffer {
                register: register_buffer,
                pointer: buffer_pointer,
                copy,
                synchronize: sync,
            });
            // SAFETY: The mock driver never dereferences GPU allocations.
            let result = unsafe { interop.copy_pq_to_gl_buffer(1, &input) };
            let mut calls = expected.to_vec();
            match (result, copy_status, sync_status) {
                (Ok(()), 0, 0) => calls.extend(["unmap", "unregister"]),
                (Err(GpuFailure::Fallback(error)), 7, 0)
                    if error.reason().ends_with("status 7)") =>
                {
                    calls.extend(["unmap", "unregister"])
                }
                (Err(GpuFailure::Unsettled(error)), 7, 8)
                    if error.reason().contains("copy status 7, sync status 8") => {}
                _ => panic!("unexpected result for RTX HDR pixel buffer transfer"),
            }
            assert_eq!(take_calls(), calls);
        }
    }

    #[test]
    fn failed_resource_retirement_keeps_the_conversion_error() {
        // SAFETY: The mock driver never dereferences graphics handles.
        let result: Outcome<()> = unsafe {
            driver(unregister_fails).with_image(std::ptr::dangling_mut(), 16, 16, |_| {
                Err(fallback("test conversion"))
            })
        };
        assert!(
            matches!(result, Err(GpuFailure::Unsettled(error)) if error.reason() == "test conversion")
        );
        assert_eq!(
            take_calls(),
            [
                "register EGL",
                "get EGL array",
                "describe",
                "unregister failed"
            ]
        );
    }
}
