//! Stacked D3D11 R16_UINT planes to the CUDA surface required by 10-bit 4:4:4 NVENC.
//! Based on Vibeshine Canary b8e976613424, src/nvenc/nvenc_d3d11_on_cuda.cpp.

use super::super::bindings::*;
use super::{Error, Kind, Result};
use libloading::{
    Library,
    os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library as SystemLibrary},
};
use std::{ffi::c_void, ptr::null_mut};
use vibeshine_sdk::{lifecycle::CleanupFailure, logging::Logger};
use windows::{
    Win32::Graphics::{
        Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Texture2D},
        Dxgi::{Common::DXGI_FORMAT_R16_UINT, IDXGIDevice},
    },
    core::Interface,
};

type Context = *mut c_void;
type GraphicsResource = *mut c_void;
type Array = *mut c_void;
type DevicePtr = u64;
type Status = i32;

const BLOCKING_SYNC: u32 = 4;
const CUDA_MEMORY_DEVICE: u32 = 2;
const CUDA_MEMORY_ARRAY: u32 = 3;

// CUDA's Windows SDK uses CUDAAPI for these functions. The C structure has
// pointer-width pitch and extent fields and 64-bit device addresses on x64.
#[repr(C)]
struct Copy2d {
    source_x: usize,
    source_y: usize,
    source_type: u32,
    source_host: *const c_void,
    source_device: DevicePtr,
    source_array: Array,
    source_pitch: usize,
    destination_x: usize,
    destination_y: usize,
    destination_type: u32,
    destination_host: *mut c_void,
    destination_device: DevicePtr,
    destination_array: Array,
    destination_pitch: usize,
    width: usize,
    height: usize,
}

const _: () = {
    assert!(std::mem::size_of::<Copy2d>() == 128);
    assert!(std::mem::offset_of!(Copy2d, source_array) == 40);
    assert!(std::mem::offset_of!(Copy2d, destination_device) == 88);
    assert!(std::mem::offset_of!(Copy2d, width) == 112);
};

struct Api {
    _library: Library,
    init: unsafe extern "system" fn(u32) -> Status,
    d3d_device: unsafe extern "system" fn(*mut i32, *mut c_void) -> Status,
    create_context: unsafe extern "system" fn(*mut Context, u32, i32) -> Status,
    destroy_context: unsafe extern "system" fn(Context) -> Status,
    push_context: unsafe extern "system" fn(Context) -> Status,
    pop_context: unsafe extern "system" fn(*mut Context) -> Status,
    synchronize: unsafe extern "system" fn() -> Status,
    allocate: unsafe extern "system" fn(*mut DevicePtr, *mut usize, usize, usize, u32) -> Status,
    free: unsafe extern "system" fn(DevicePtr) -> Status,
    register_texture: unsafe extern "system" fn(*mut GraphicsResource, *mut c_void, u32) -> Status,
    unregister: unsafe extern "system" fn(GraphicsResource) -> Status,
    map: unsafe extern "system" fn(u32, *mut GraphicsResource, *mut c_void) -> Status,
    unmap: unsafe extern "system" fn(u32, *mut GraphicsResource, *mut c_void) -> Status,
    mapped_array: unsafe extern "system" fn(*mut Array, GraphicsResource, u32, u32) -> Status,
    copy: unsafe extern "system" fn(*const Copy2d) -> Status,
}

impl Api {
    fn load() -> Result<Self> {
        // SAFETY: select the system-installed NVIDIA CUDA driver exclusively.
        let library =
            unsafe { SystemLibrary::load_with_flags("nvcuda.dll", LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .map(Library::from)
                .map_err(|_| {
                    Error::new(
                        Kind::Unavailable,
                        "The system NVIDIA CUDA driver could not load",
                    )
                })?;
        Ok(Self {
            init: super::super::symbol(&library, b"cuInit\0")?,
            d3d_device: super::super::symbol(&library, b"cuD3D11GetDevice\0")?,
            create_context: super::super::symbol(&library, b"cuCtxCreate_v2\0")?,
            destroy_context: super::super::symbol(&library, b"cuCtxDestroy_v2\0")?,
            push_context: super::super::symbol(&library, b"cuCtxPushCurrent_v2\0")?,
            pop_context: super::super::symbol(&library, b"cuCtxPopCurrent_v2\0")?,
            synchronize: super::super::symbol(&library, b"cuCtxSynchronize\0")?,
            allocate: super::super::symbol(&library, b"cuMemAllocPitch_v2\0")?,
            free: super::super::symbol(&library, b"cuMemFree_v2\0")?,
            register_texture: super::super::symbol(&library, b"cuGraphicsD3D11RegisterResource\0")?,
            unregister: super::super::symbol(&library, b"cuGraphicsUnregisterResource\0")?,
            map: super::super::symbol(&library, b"cuGraphicsMapResources\0")?,
            unmap: super::super::symbol(&library, b"cuGraphicsUnmapResources\0")?,
            mapped_array: super::super::symbol(&library, b"cuGraphicsSubResourceGetMappedArray\0")?,
            copy: super::super::symbol(&library, b"cuMemcpy2D_v2\0")?,
            _library: library,
        })
    }
}

fn status(code: Status, error_kind: Kind, operation: &str) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(Error::new(
            error_kind,
            format!("{operation} (CUDA status {code})"),
        ))
    }
}

struct State {
    api: Api,
    texture: ID3D11Texture2D,
    context: Context,
    resource: GraphicsResource,
    pointer: DevicePtr,
    pitch: usize,
    mapped: bool,
    pending: bool,
}

/// Thread-affine CUDA state. The owning NVENC session destroys its encoder
/// before calling cleanup. If encoder destruction fails it keeps this lease.
pub(super) struct Cuda444 {
    state: Option<State>,
    width: u32,
    height: u32,
    rows: usize,
    row_bytes: usize,
    logger: Logger,
}

impl Cuda444 {
    pub(super) fn new(
        device: &ID3D11Device,
        output: &ID3D11Texture2D,
        width: u32,
        height: u32,
        logger: &Logger,
    ) -> Result<Self> {
        let rows = height.checked_mul(3).ok_or_else(|| {
            Error::new(
                Kind::InvalidInput,
                "The stacked D3D11 YUV texture is too tall",
            )
        })?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the converter owns a live, typed D3D11 texture.
        unsafe { output.GetDesc(&mut desc) };
        if width == 0
            || height == 0
            || desc.Width != width
            || desc.Height != rows
            || desc.Format != DXGI_FORMAT_R16_UINT
            || desc.MipLevels != 1
            || desc.ArraySize != 1
            || desc.SampleDesc.Count != 1
        {
            return Err(Error::new(
                Kind::InvalidInput,
                "The D3D11 texture does not match the stacked R16_UINT 4:4:4 input",
            ));
        }
        let adapter = device
            .cast::<IDXGIDevice>()
            // SAFETY: the DXGI view belongs to the selected D3D11 device.
            .and_then(|device| unsafe { device.GetAdapter() })
            .map_err(|_| {
                Error::new(
                    Kind::Unavailable,
                    "D3D11 could not identify the selected adapter for CUDA",
                )
            })?;
        let api = Api::load()?;
        let mut ordinal = 0;
        // SAFETY: CUDA receives the exact owning DXGI adapter and live result pointer.
        unsafe {
            status(
                (api.init)(0),
                Kind::Unavailable,
                "Could not initialize the CUDA driver",
            )?;
            status(
                (api.d3d_device)(&mut ordinal, adapter.as_raw()),
                Kind::Unavailable,
                "CUDA could not find the selected D3D11 adapter",
            )?;
        }
        let mut result = Self {
            state: Some(State {
                api,
                texture: output.clone(),
                context: null_mut(),
                resource: null_mut(),
                pointer: 0,
                pitch: 0,
                mapped: false,
                pending: false,
            }),
            width,
            height,
            rows: rows as usize,
            row_bytes: width as usize * 2,
            logger: logger.clone(),
        };
        let state = result.state.as_mut().expect("state initialized above");
        // SAFETY: the result slot is live, and the ordinal was queried from the selected adapter.
        status(
            unsafe { (state.api.create_context)(&mut state.context, BLOCKING_SYNC, ordinal) },
            Kind::Unavailable,
            "CUDA could not create the D3D11 interop context",
        )?;
        if state.context.is_null() {
            return Err(Error::new(
                Kind::Failed,
                "CUDA returned an empty D3D11 interop context",
            ));
        }
        // cuCtxCreate made this context current. Always restore the previous
        // stack entry, including when registration or allocation fails.
        let allocated = state.allocate(result.row_bytes, result.rows);
        let popped = state.pop();
        preserve(allocated, popped, &result.logger)?;
        Ok(result)
    }

    pub(super) fn handle(&self) -> Context {
        self.state
            .as_ref()
            .map_or_else(null_mut, |state| state.context)
    }

    pub(super) fn prepare(&mut self) -> Result<NV_ENC_REGISTER_RESOURCE> {
        let state = self.state.as_mut().ok_or_else(|| {
            Error::new(
                Kind::Interrupted,
                "The CUDA D3D11 interop instance is retiring",
            )
        })?;
        if state.pending || state.mapped {
            return Err(Error::new(
                Kind::Interrupted,
                "The previous CUDA texture read has not settled",
            ));
        }
        state.push()?;
        let result = state.copy_texture(self.row_bytes, self.rows, &self.logger);
        let popped = state.pop();
        preserve(result, popped, &self.logger)?;
        Ok(NV_ENC_REGISTER_RESOURCE {
            resourceType: _NV_ENC_INPUT_RESOURCE_TYPE_NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR,
            width: self.width,
            height: self.height,
            pitch: state.pitch as u32,
            resourceToRegister: state.pointer as usize as *mut c_void,
            bufferFormat: _NV_ENC_BUFFER_FORMAT_NV_ENC_BUFFER_FORMAT_YUV444_10BIT,
            bufferUsage: _NV_ENC_BUFFER_USAGE_NV_ENC_INPUT_IMAGE,
            ..Default::default()
        })
    }

    pub(super) fn cleanup(&mut self) -> Result<()> {
        let Some(mut state) = self.state.take() else {
            return Ok(());
        };
        if state.context.is_null() {
            return Ok(());
        }
        let released = match state.push() {
            Ok(()) => {
                let released = state.release(&self.logger);
                let popped = state.pop();
                preserve(released, popped, &self.logger)
            }
            Err(error) => Err(error),
        };
        // SAFETY: this instance owns the context, its texture and all allocations.
        // The caller settled NVENC before teardown. Context retirement is tried
        // even if explicit release failed, while the D3D object is still alive.
        let retired = status(
            unsafe { (state.api.destroy_context)(state.context) },
            Kind::Interrupted,
            "CUDA could not retire the D3D11 interop context",
        );
        if retired.is_err() {
            // CUDA might still own a COM resource reference, use a device
            // address, or run driver code. Preserve this instance until exit.
            std::mem::forget(state);
        }
        preserve(released, retired, &self.logger)
    }
}

impl Drop for Cuda444 {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            warn_cleanup(&self.logger, &error);
        }
    }
}

impl State {
    fn push(&self) -> Result<()> {
        // SAFETY: this context belongs to the encoder thread.
        status(
            unsafe { (self.api.push_context)(self.context) },
            Kind::Interrupted,
            "CUDA could not make the D3D11 interop context current",
        )
    }

    fn pop(&self) -> Result<()> {
        let mut popped = null_mut();
        // SAFETY: a successful create or push made our context current here.
        status(
            unsafe { (self.api.pop_context)(&mut popped) },
            Kind::Interrupted,
            "CUDA could not restore the previous encoder thread context",
        )?;
        if popped != self.context {
            if !popped.is_null() {
                // SAFETY: return the unexpected context to the stack that owned it.
                status(
                    unsafe { (self.api.push_context)(popped) },
                    Kind::Interrupted,
                    "CUDA could not restore an unexpected thread context",
                )?;
            }
            return Err(Error::new(
                Kind::Interrupted,
                "CUDA returned an unexpected thread context",
            ));
        }
        Ok(())
    }

    fn allocate(&mut self, row_bytes: usize, rows: usize) -> Result<()> {
        // SAFETY: current context uses the exact device owning the live D3D texture.
        status(
            unsafe { (self.api.register_texture)(&mut self.resource, self.texture.as_raw(), 0) },
            Kind::Unavailable,
            "CUDA could not register the stacked D3D11 YUV texture",
        )?;
        // SAFETY: CUDA receives valid output storage for one pitched 3-plane allocation.
        status(
            unsafe { (self.api.allocate)(&mut self.pointer, &mut self.pitch, row_bytes, rows, 16) },
            Kind::Unavailable,
            "CUDA could not allocate the pitched 4:4:4 NVENC surface",
        )?;
        if self.resource.is_null()
            || self.pointer == 0
            || self.pitch < row_bytes
            || u32::try_from(self.pitch).is_err()
        {
            return Err(Error::new(
                Kind::Failed,
                "CUDA returned an incomplete 4:4:4 NVENC surface",
            ));
        }
        Ok(())
    }

    fn copy_texture(&mut self, row_bytes: usize, rows: usize, logger: &Logger) -> Result<()> {
        // SAFETY: the converter confirmed completion of the D3D writes. The
        // exact CUDA resource belongs to this current context and device.
        status(
            unsafe { (self.api.map)(1, &mut self.resource, null_mut()) },
            Kind::Unavailable,
            "CUDA could not map the stacked D3D11 YUV texture",
        )?;
        self.mapped = true;
        self.pending = true;
        let copied = self.copy_mapped(row_bytes, rows);
        let unmapped = self.unmap();
        let synchronized = self.synchronize();
        preserve(preserve(copied, unmapped, logger), synchronized, logger)
    }

    fn copy_mapped(&self, row_bytes: usize, rows: usize) -> Result<()> {
        let mut array = null_mut();
        // SAFETY: subresource zero is the only level and array slot of the mapped texture.
        status(
            unsafe { (self.api.mapped_array)(&mut array, self.resource, 0, 0) },
            Kind::Unavailable,
            "CUDA could not acquire the mapped D3D11 array",
        )?;
        if array.is_null() {
            return Err(Error::new(
                Kind::Failed,
                "CUDA returned an empty D3D11 array",
            ));
        }
        let copy = Copy2d {
            source_x: 0,
            source_y: 0,
            source_type: CUDA_MEMORY_ARRAY,
            source_host: std::ptr::null(),
            source_device: 0,
            source_array: array,
            source_pitch: 0,
            destination_x: 0,
            destination_y: 0,
            destination_type: CUDA_MEMORY_DEVICE,
            destination_host: null_mut(),
            destination_device: self.pointer,
            destination_array: null_mut(),
            destination_pitch: self.pitch,
            width: row_bytes,
            height: rows,
        };
        // SAFETY: the mapped array and pitched allocation both cover these rows.
        status(
            unsafe { (self.api.copy)(&copy) },
            Kind::Unavailable,
            "CUDA could not copy the D3D11 planes into the NVENC surface",
        )
    }

    fn unmap(&mut self) -> Result<()> {
        // SAFETY: this state successfully mapped this texture in the current context.
        status(
            unsafe { (self.api.unmap)(1, &mut self.resource, null_mut()) },
            Kind::Interrupted,
            "CUDA could not unmap the stacked D3D11 texture",
        )?;
        self.mapped = false;
        self.pending = true;
        Ok(())
    }

    fn synchronize(&mut self) -> Result<()> {
        // SAFETY: this context owns the queued copy and any texture unmap.
        status(
            unsafe { (self.api.synchronize)() },
            Kind::Interrupted,
            "CUDA could not confirm completion of the D3D11 texture read",
        )?;
        self.pending = false;
        Ok(())
    }

    fn release(&mut self, logger: &Logger) -> Result<()> {
        let unmapped = if self.mapped { self.unmap() } else { Ok(()) };
        let settled = if self.pending {
            self.synchronize()
        } else {
            Ok(())
        };
        let mut result = preserve(unmapped, settled, logger);
        if !self.pending {
            if !self.resource.is_null() && !self.mapped {
                // SAFETY: CUDA has settled this registered, unmapped D3D11 reference.
                let released = status(
                    unsafe { (self.api.unregister)(self.resource) },
                    Kind::Interrupted,
                    "CUDA could not unregister the stacked D3D11 texture",
                );
                result = preserve(result, released, logger);
            }
            if self.pointer != 0 {
                // SAFETY: CUDA work settled and NVENC retired before this instance.
                let freed = status(
                    unsafe { (self.api.free)(self.pointer) },
                    Kind::Interrupted,
                    "CUDA could not release the pitched NVENC surface",
                );
                result = preserve(result, freed, logger);
            }
        }
        result
    }
}

fn preserve<T>(primary: Result<T>, secondary: Result<()>, logger: &Logger) -> Result<T> {
    match primary {
        Ok(value) => secondary.map(|()| value),
        Err(original) => {
            if let Err(error) = secondary {
                warn_cleanup(logger, &error);
            }
            Err(original)
        }
    }
}

fn warn_cleanup(logger: &Logger, error: &Error) {
    CleanupFailure::new(error.reason()).warn(
        logger,
        "Could not settle CUDA D3D11 interop resources",
        "The host continues teardown. The retiring provider keeps any resources still owned by the driver.",
    );
}
