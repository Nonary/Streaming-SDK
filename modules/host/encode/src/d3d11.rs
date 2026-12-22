//! Shared D3D11 encoder resource import and adapter selection.
#![allow(unsafe_code)]

pub(crate) mod convert;
pub(crate) mod probe;
pub(crate) mod readback;

use crate::d3d11_sync::{Acquisition, acquire_result, retire_keyed, synchronization_matches};
use crate::windows_adapter::{AdapterLuid, parse_luid};
use std::ffi::c_void;
use vibeshine_sdk::{
    encoder::{EncoderError, EncoderErrorKind, NativeResource, NativeResourceLease, NativeSync},
    logging::{FailureAction, Logger},
};
use windows::{
    Win32::{
        Foundation::{E_INVALIDARG, E_POINTER, HANDLE, HMODULE},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11CreateDevice, ID3D11Device, ID3D11Device1, ID3D11Device5, ID3D11DeviceContext,
                ID3D11Fence, ID3D11Multithread, ID3D11Texture2D,
            },
            Dxgi::{
                CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIAdapter,
                IDXGIAdapter1, IDXGIFactory1, IDXGIKeyedMutex,
            },
        },
    },
    core::{Error, Interface},
};

/// An adapter from the current DXGI inventory, retained through device creation.
pub(crate) struct DeviceAdapter {
    adapter: IDXGIAdapter1,
    luid: AdapterLuid,
}

impl DeviceAdapter {
    pub(crate) fn luid(&self) -> [u8; 8] {
        self.luid.bytes()
    }

    pub(crate) fn identity(&self) -> String {
        self.luid.to_string()
    }

    pub(crate) fn open(&self) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
        let candidate = self.adapter.cast::<IDXGIAdapter>()?;
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                &candidate,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        let device = device.ok_or(E_POINTER)?;
        let context: ID3D11DeviceContext = context.ok_or(E_POINTER)?;
        // Native encoders can use the immediate context from a driver thread.
        let multithread = context.cast::<ID3D11Multithread>()?;
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
        Ok((device, context))
    }
}

/// Use DXGI order in automatic mode. An explicit canonical or raw LUID only
/// yields its exact hardware adapter; a caller can open the retained object.
pub(crate) fn adapters(
    adapter: Option<&str>,
    vendor_id: u32,
) -> windows::core::Result<impl Iterator<Item = windows::core::Result<DeviceAdapter>>> {
    let exact = match adapter {
        Some(adapter) => Some(parse_luid(adapter).ok().flatten().ok_or(E_INVALIDARG)?),
        None => None,
    };
    let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>()? };
    let mut index = 0u32;
    let mut finished = false;
    Ok(std::iter::from_fn(move || {
        while !finished {
            let candidate = match unsafe { factory.EnumAdapters1(index) } {
                Ok(candidate) => candidate,
                Err(error) => {
                    finished = true;
                    return (error.code() != DXGI_ERROR_NOT_FOUND).then_some(Err(error));
                }
            };
            index += 1;
            let description = match unsafe { candidate.GetDesc1() } {
                Ok(description) => description,
                Err(error) => {
                    finished = true;
                    return Some(Err(error));
                }
            };
            if (vendor_id != 0 && description.VendorId != vendor_id)
                || description.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0
            {
                continue;
            }
            let luid = AdapterLuid::new(
                description.AdapterLuid.HighPart as u32,
                description.AdapterLuid.LowPart,
            );
            if exact.is_some_and(|wanted| wanted != luid) {
                continue;
            }
            finished = exact.is_some();
            return Some(Ok(DeviceAdapter {
                adapter: candidate,
                luid,
            }));
        }
        None
    }))
}

#[cfg(any(
    test,
    vibeshine_ffmpeg,
    all(feature = "native-nvenc", target_pointer_width = "64")
))]
pub(crate) fn open(
    adapter: Option<&str>,
    vendor_id: u32,
) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    adapters(adapter, vendor_id)?
        .next()
        .ok_or(DXGI_ERROR_NOT_FOUND)??
        .open()
}

#[derive(Debug)]
pub(crate) enum TextureError {
    Busy,
    Driver(Error),
}

impl From<Error> for TextureError {
    fn from(error: Error) -> Self {
        Self::Driver(error)
    }
}

pub(crate) struct TextureLease {
    mutex: Option<(IDXGIKeyedMutex, u64, Logger)>,
    backing: Option<RetainedTexture>,
}

struct RetainedTexture {
    texture: ID3D11Texture2D,
    _source: NativeResourceLease,
}

impl TextureLease {
    pub(crate) fn texture(&self) -> &ID3D11Texture2D {
        &self
            .backing
            .as_ref()
            .expect("the live lease owns its D3D11 texture")
            .texture
    }
}

impl Drop for TextureLease {
    fn drop(&mut self) {
        if let Some((mutex, key, logger)) = self.mutex.take() {
            // SAFETY: this is the exact mutex acquired by this lease. The caller
            // keeps the lease alive until its final GPU read has retired.
            let status = unsafe { (mutex.vtable().ReleaseSync)(mutex.as_raw(), key) };
            let backing = self
                .backing
                .take()
                .expect("the keyed lease owns its D3D11 texture");
            // An unconfirmed release must keep the exact producer generation,
            // opened COM texture, and mutex alive. It must not recycle the frame.
            if !retire_keyed(status.0, (backing, mutex), std::mem::forget) {
                EncoderError::new(
                    EncoderErrorKind::Failed,
                    "DXGI did not confirm releasing the acquired keyed mutex",
                )
                .warn_action(
                    &logger,
                    "encoder.cleanup",
                    FailureAction::Degrade,
                    "Could not release the captured D3D11 texture",
                    "Encoder retirement continues while this capture generation stays retained.",
                );
            }
        }
    }
}

/// The returned lease pins the original capture owner. Release the lease
/// after the final GPU read. An unsignaled fence or mutex leaves the frame
/// available for retry.
pub(crate) fn acquire(
    device: &ID3D11Device,
    resource: &NativeResource,
    logger: &Logger,
) -> Result<TextureLease, TextureError> {
    let handle = HANDLE(resource.handle().get() as *mut c_void);
    let texture: ID3D11Texture2D = unsafe {
        device
            .cast::<ID3D11Device1>()?
            .OpenSharedResource1(handle)?
    };
    let mut descriptor = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: OpenSharedResource1 supplied this owned texture, and descriptor is writable.
    unsafe { texture.GetDesc(&mut descriptor) };
    let sync = resource.synchronization();
    let actual_keyed = descriptor.MiscFlags & D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32 != 0;
    if !synchronization_matches(sync, actual_keyed) {
        EncoderError::new(
            EncoderErrorKind::InvalidInput,
            "The opened texture's keyed-mutex flag differs from its synchronization declaration",
        )
        .warn(
            logger,
            "encoder.acquire",
            "Could not acquire the shared D3D11 texture",
            "The encoder returns without reading this capture frame.",
        );
        return Err(Error::from(E_INVALIDARG).into());
    }
    let backing = RetainedTexture {
        texture,
        _source: resource.retain(),
    };
    let mutex = match sync {
        NativeSync::Ready => None,
        NativeSync::WindowsFence {
            shared_handle,
            value,
        } => {
            let mut fence: Option<ID3D11Fence> = None;
            let handle = HANDLE(shared_handle.get() as *mut c_void);
            unsafe {
                device
                    .cast::<ID3D11Device5>()?
                    .OpenSharedFence(handle, &mut fence)?
            };
            let completed = unsafe {
                fence
                    .ok_or_else(|| Error::from(E_POINTER))?
                    .GetCompletedValue()
            };
            if completed == u64::MAX {
                return Err(Error::from_hresult(
                    windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED,
                )
                .into());
            }
            if completed < value {
                return Err(TextureError::Busy);
            }
            None
        }
        NativeSync::WindowsKeyedMutex {
            acquire_key,
            release_key,
        } => {
            let mutex = backing.texture.cast::<IDXGIKeyedMutex>()?;
            // AcquireSync can return the positive value WAIT_TIMEOUT or
            // WAIT_ABANDONED. Result<()> would erase both statuses.
            let result = unsafe { (mutex.vtable().AcquireSync)(mutex.as_raw(), acquire_key, 0) };
            match acquire_result(result.0) {
                Acquisition::Acquired => Some((mutex, release_key, logger.clone())),
                Acquisition::Busy => return Err(TextureError::Busy),
                Acquisition::Abandoned => {
                    // DXGI reports that the source generation is inconsistent.
                    // Preserve the original capture owner and exact COM objects.
                    std::mem::forget((backing, mutex));
                    EncoderError::new(EncoderErrorKind::Failed, "DXGI reported an abandoned D3D11 capture mutex")
                        .warn(logger, "encoder.acquire", "Could not acquire the shared D3D11 texture",
                            "This capture generation stays retained and the encoder returns without reading it.");
                    return Err(Error::from_hresult(result).into());
                }
                Acquisition::Failed => return Err(Error::from_hresult(result).into()),
            }
        }
    };
    Ok(TextureLease {
        backing: Some(backing),
        mutex,
    })
}
