use super::{Cancellation, Profile, Result};
use std::{ffi::c_void, ptr::null_mut};
use windows_sys::Win32::{
    Foundation::{FreeLibrary, HMODULE},
    System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
        LoadLibraryExW,
    },
};

struct Library(HMODULE);
impl Library {
    fn open() -> Result<Self> {
        let name: Vec<u16> = "moonlight7-pyro.dll\0".encode_utf16().collect();
        let handle = unsafe {
            LoadLibraryExW(
                name.as_ptr(),
                null_mut(),
                LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if handle.is_null() {
            return Err("PyroWave calibration requires the Vulkan provider DLL".into());
        }
        Ok(Self(handle))
    }
}
impl Drop for Library {
    fn drop(&mut self) {
        unsafe { FreeLibrary(self.0) };
    }
}

type Stop = unsafe extern "C" fn(*mut c_void) -> i32;
type Measure = unsafe extern "C" fn(i32, i32, i32, i32, i32, Stop, *mut c_void, *mut f64) -> i32;
type Hdr = unsafe extern "C" fn() -> i32;

const TEST: &[u8] = b"m7_pyro_measure_v1\0";
const HDR: &[u8] = b"m7_pyro_hdr_active_v1\0";

pub(super) fn available() -> Result<()> {
    let lib = Library::open()?;
    if unsafe { GetProcAddress(lib.0, TEST.as_ptr()) }.is_none()
        || unsafe { GetProcAddress(lib.0, HDR.as_ptr()) }.is_none()
    {
        return Err("the installed PyroWave DLL does not provide calibration; update it".into());
    }
    Ok(())
}

pub(super) fn hdr() -> bool {
    Library::open().is_ok_and(|lib| {
        // ABI owned by the paired native provider. Keep the DLL loaded through the call.
        unsafe { GetProcAddress(lib.0, HDR.as_ptr()) }.is_some_and(|symbol| {
            let hdr = unsafe { std::mem::transmute::<_, Hdr>(symbol) };
            unsafe { hdr() != 0 }
        })
    })
}

unsafe extern "C" fn stopped(context: *mut c_void) -> i32 {
    let stop = unsafe { &*context.cast::<Cancellation>() };
    i32::from(stop.stopped())
}

pub(super) fn measure(
    profile: Profile,
    width: u32,
    height: u32,
    fps: u32,
    image: u32,
    stop: &Cancellation,
) -> Result<f64> {
    let lib = Library::open()?;
    let symbol = unsafe { GetProcAddress(lib.0, TEST.as_ptr()) }.ok_or("benchmark unavailable")?;
    let measure = unsafe { std::mem::transmute::<_, Measure>(symbol) };
    let mut seconds = 0.0;
    let code = unsafe {
        measure(
            profile.0,
            width as i32,
            height as i32,
            fps as i32,
            image as i32,
            stopped,
            std::ptr::from_ref(stop).cast_mut().cast(),
            &mut seconds,
        )
    };
    if code != 0 || !seconds.is_finite() || seconds <= 0.0 {
        return Err("could not produce and measure a representative Vulkan decode workload".into());
    }
    Ok(seconds)
}
