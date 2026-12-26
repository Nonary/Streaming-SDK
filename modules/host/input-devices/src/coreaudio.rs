//! Private CoreAudio HAL property for the SDK's optional output-only driver.
//! Each open gets a fresh reader key, unrelated to the published device UID.
#![allow(unsafe_code)]

use std::{ffi::c_void, io, ptr};
type Ref = *const c_void;
const PTR: u32 = size_of::<Ref>() as u32;

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}
impl Address {
    const fn global(selector: [u8; 4]) -> Self {
        Self {
            selector: u32::from_be_bytes(selector),
            scope: u32::from_be_bytes(*b"glob"),
            element: 0,
        }
    }
}
const PROPERTY: Address = Address::global(*b"dsh1");

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyData(
        id: u32,
        address: *const Address,
        qlen: u32,
        qualifier: *const Ref,
        size: *mut u32,
        value: *mut c_void,
    ) -> i32;
    fn AudioObjectHasProperty(id: u32, address: *const Address) -> u8;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(
        allocator: Ref,
        string: *const std::ffi::c_char,
        encoding: u32,
    ) -> Ref;
    fn CFDataCreate(allocator: Ref, bytes: *const u8, count: isize) -> Ref;
    fn CFDataGetBytePtr(data: Ref) -> *const u8;
    fn CFDataGetLength(data: Ref) -> isize;
    fn CFGetTypeID(value: Ref) -> usize;
    fn CFDataGetTypeID() -> usize;
    fn CFRelease(value: *mut c_void);
}

fn driver() -> Option<u32> {
    let mut id = 0_u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: static terminated UTF-8; qualifier and result buffers are live
    // through the synchronous CoreAudio query. Release our create reference.
    unsafe {
        let bundle = CFStringCreateWithCString(
            ptr::null(),
            c"org.streaming-sdk.dualsense.audio".as_ptr(),
            0x08000100,
        );
        if bundle.is_null() {
            return None;
        }
        let status = AudioObjectGetPropertyData(
            1,
            &Address::global(*b"bidp"),
            PTR,
            &bundle,
            &mut size,
            ptr::from_mut(&mut id).cast(),
        );
        CFRelease(bundle.cast_mut());
        (status == 0 && size == 4 && id != 0 && AudioObjectHasProperty(id, &PROPERTY) != 0)
            .then_some(id)
    }
}

pub(crate) fn available() -> bool {
    driver().is_some()
}

pub(crate) struct Output {
    id: u32,
    command: [u8; 18],
}

impl Output {
    pub(crate) fn open(pad: u8) -> io::Result<Self> {
        if pad >= 16 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let id = driver().ok_or(io::ErrorKind::NotFound)?;
        let mut command = [0; 18];
        command[1] = pad;
        getrandom::fill(&mut command[2..])
            .map_err(|_| io::Error::other("CoreAudio reader identity unavailable"))?;
        let mut out = Self { id, command };
        out.exchange(1, &mut [])?;
        Ok(out)
    }

    pub(crate) fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.exchange(2, buffer)
    }

    fn exchange(&mut self, operation: u8, buffer: &mut [u8]) -> io::Result<usize> {
        self.command[0] = operation;
        let mut data: Ref = ptr::null();
        let mut size = PTR;
        // SAFETY: CFDataCreate copies our initialized bytes. The property
        // declares a CFPropertyList qualifier and a retained CFPropertyList
        // result. Check its actual type and byte count before borrowing it.
        unsafe {
            let request = CFDataCreate(
                ptr::null(),
                self.command.as_ptr(),
                self.command.len() as isize,
            );
            if request.is_null() {
                return Err(io::ErrorKind::OutOfMemory.into());
            }
            let status = AudioObjectGetPropertyData(
                self.id,
                &PROPERTY,
                PTR,
                &request,
                &mut size,
                ptr::from_mut(&mut data).cast(),
            );
            CFRelease(request.cast_mut());
            if status != 0 || size != PTR || data.is_null() {
                return Err(io::Error::other(format!(
                    "CoreAudio haptic operation {operation} failed ({status})"
                )));
            }
            let result = if CFGetTypeID(data) == CFDataGetTypeID() {
                let n = CFDataGetLength(data) as usize;
                if n > buffer.len() || !n.is_multiple_of(8) {
                    Err(io::ErrorKind::InvalidData.into())
                } else {
                    if n > 0 {
                        ptr::copy_nonoverlapping(CFDataGetBytePtr(data), buffer.as_mut_ptr(), n);
                    }
                    Ok(n)
                }
            } else {
                Err(io::ErrorKind::InvalidData.into())
            };
            CFRelease(data.cast_mut());
            result
        }
    }
}
impl Drop for Output {
    fn drop(&mut self) {
        let _ = self.exchange(3, &mut []);
    }
}
