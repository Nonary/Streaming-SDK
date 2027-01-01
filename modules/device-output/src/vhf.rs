//! Per-worker VHF driver ports. No handle may move between implementations.
//! A signed native release can update discovery, driver I/O and feedback
//! without changing host-side ownership, protocol validation or isolation.
#![allow(unsafe_code)]
use std::{marker::PhantomData, rc::Rc, sync::Arc};
#[cfg(windows)]
use windows::{
    Win32::{
        Devices::DeviceAndDriverInstallation::{
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_List_SizeW,
            CM_Get_Device_Interface_ListW, CR_BUFFER_SMALL, CR_SUCCESS,
        },
        Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE},
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
            SECURITY_CONTEXT_TRACKING, SECURITY_IMPERSONATION, SECURITY_SQOS_PRESENT,
        },
        System::IO::DeviceIoControl,
    },
    core::{GUID, PCWSTR},
};

#[cfg(windows)]
const INTERFACE: GUID = GUID::from_u128(0x27debbf5_1d1e_4e9c_906d_d104b1418b2b);

/// ABI v1. All return values are zero on success or a Win32 error.
/// Open returns a null handle at end of enumeration, and negates errors
/// local to a single candidate so the host can try the next interface.
type Open = unsafe extern "C" fn(u32, *mut usize) -> i32;
type Close = unsafe extern "C" fn(usize);
type Exchange = unsafe extern "C" fn(usize, u32, *const u8, u32, *mut u8, u32, *mut u32) -> i32;

struct Api {
    open: Open,
    close: Close,
    exchange: Exchange,
    _library: Option<libloading::Library>,
}

pub struct Device {
    handle: usize,
    api: Arc<Api>,
    _worker: PhantomData<Rc<()>>,
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: Only this device owns the handle returned by this API.
        unsafe { (self.api.close)(self.handle) }
    }
}
impl Device {
    pub fn exchange(&self, function: u32, request: &[u8], reply: &mut [u8]) -> Result<usize, i32> {
        if !(0x800..=0x807).contains(&function)
            || !(8..=64).contains(&request.len())
            || reply.len() > 64
        {
            return Err(87);
        }
        let mut written = 0;
        // SAFETY: The synchronous exchange cannot retain the borrowed buffers.
        let status = unsafe {
            (self.api.exchange)(
                self.handle,
                function,
                request.as_ptr(),
                request.len() as u32,
                reply.as_mut_ptr(),
                reply.len() as u32,
                &mut written,
            )
        };
        if status != 0 {
            return Err(status);
        }
        if written as usize > reply.len() {
            return Err(13);
        }
        Ok(written as usize)
    }
}

pub struct Provider(Arc<Api>);
#[cfg(windows)]
impl Default for Provider {
    fn default() -> Self {
        Self(Arc::new(Api {
            open,
            exchange,
            close,
            _library: None,
        }))
    }
}
impl Provider {
    pub fn selected() -> streaming_updates::Result<Self> {
        let provider = streaming_updates::open_recovering(&super::VHF, |image| {
            // SAFETY: A pinned native publisher signs this exact target and ABI.
            // Resolve every symbol before opening a device. Pin code per handle.
            unsafe {
                let lib = libloading::Library::new(image.path)?;
                Ok(Self(Arc::new(Api {
                    open: *lib.get(b"streaming_vhf_open_v1")?,
                    close: *lib.get(b"streaming_vhf_close_v1")?,
                    exchange: *lib.get(b"streaming_vhf_exchange_v1")?,
                    _library: Some(lib),
                })))
            }
        })?;
        if let Some(provider) = provider {
            return Ok(provider);
        }
        #[cfg(windows)]
        return Ok(Self::default());
        #[cfg(not(windows))]
        Err("no test port selected".into())
    }

    pub fn is_updated(&self) -> bool {
        self.0._library.is_some()
    }

    /// Return one candidate or the end of enumeration. On error the boolean
    /// tells the host whether another candidate may be available.
    pub fn candidate(&self, index: u32) -> Result<Option<Device>, (i32, bool)> {
        let mut handle = 0;
        // SAFETY: handle is a writable output for the duration of this call.
        let code = unsafe { (self.0.open)(index, &mut handle) };
        if code != 0 {
            return Err((code.saturating_abs(), code < 0));
        }
        Ok((handle != 0).then(|| Device {
            handle,
            api: self.0.clone(),
            _worker: PhantomData,
        }))
    }
}

/// # Safety
/// The caller passes one writable handle slot and closes each result once.
#[cfg(windows)]
pub unsafe extern "C" fn open(index: u32, out: *mut usize) -> i32 {
    if out.is_null() {
        return 87;
    }
    // SAFETY: The v1 host loans an initialized handle slot for this call.
    unsafe {
        *out = 0;
    }
    let flags = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;

    for _ in 0..2 {
        let mut count = 0;
        // SAFETY: the size is in UTF-16 elements. A null device ID asks
        // Configuration Manager for present interfaces of this class only.
        let result = unsafe {
            CM_Get_Device_Interface_List_SizeW(&mut count, &INTERFACE, PCWSTR::null(), flags)
        };
        if result != CR_SUCCESS || count > 65536 {
            return 31;
        }
        if count < 2 {
            return 0;
        }
        let mut list = vec![0; count as usize];
        // SAFETY: the API receives the exact capacity via the mutable slice.
        let result =
            unsafe { CM_Get_Device_Interface_ListW(&INTERFACE, PCWSTR::null(), &mut list, flags) };
        if result == CR_BUFFER_SMALL {
            continue;
        }
        if result != CR_SUCCESS {
            return 31;
        }

        if let Some(path) = list.split_inclusive(|c| *c == 0).nth(index as usize) {
            if path.len() < 2 || path.last() != Some(&0) {
                return 0;
            }
            // Other sessions and read-only discovery need independent files.
            // The driver checks controller ownership against the creating file.
            // SAFETY: Use only a terminated interface from Configuration Manager.
            let handle = unsafe {
                CreateFileW(
                    PCWSTR(path.as_ptr()),
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL
                        | SECURITY_SQOS_PRESENT
                        | SECURITY_IMPERSONATION
                        | SECURITY_CONTEXT_TRACKING,
                    None,
                )
            };

            match handle {
                Ok(handle) => {
                    // SAFETY: The callee owns this newly created handle until
                    // responsibility transfers through the caller's out slot.
                    unsafe {
                        *out = handle.0 as usize;
                    }
                }
                Err(error) => return -(error.code().0 & 0xffff).max(1),
            }
        }
        return 0;
    }
    170
}

/// # Safety
/// A successful, nonzero handle from this library must be closed once.
#[cfg(windows)]
pub unsafe extern "C" fn close(handle: usize) {
    // SAFETY: The port owns the unique handle obtained from CreateFileW.
    let _ = unsafe { CloseHandle(HANDLE(handle as _)) };
}

/// # Safety
/// The host owns the handle and lends valid disjoint buffers and an output
/// count for one synchronous request. An empty reply needs no storage.
#[cfg(windows)]
pub unsafe extern "C" fn exchange(
    handle: usize,
    function: u32,
    request: *const u8,
    request_size: u32,
    reply: *mut u8,
    reply_size: u32,
    written: *mut u32,
) -> i32 {
    if handle == 0
        || !(0x800..=0x807).contains(&function)
        || !(8..=64).contains(&request_size)
        || request.is_null()
        || reply_size > 64
        || (reply_size != 0 && reply.is_null())
        || written.is_null()
    {
        return 87;
    }
    let code = (0x22 << 16) | (3 << 14) | (function << 2);
    // SAFETY: Both buffers remain valid until synchronous completion.
    unsafe {
        DeviceIoControl(
            HANDLE(handle as _),
            code,
            Some(request.cast()),
            request_size,
            (reply_size != 0).then_some(reply.cast()),
            reply_size,
            Some(written),
            None,
        )
    }
    .map_or_else(|error| (error.code().0 & 0xffff).max(1), |()| 0)
}

#[cfg(all(test, target_os = "linux"))]
#[path = "vhf_tests.rs"]
mod tests;
