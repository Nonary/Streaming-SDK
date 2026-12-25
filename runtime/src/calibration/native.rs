use super::{Cancellation, Profile, Result};
use std::ffi::c_void;
#[cfg(windows)]
use std::ptr::null_mut;
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{FreeLibrary, HMODULE},
    System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
        LoadLibraryExW,
    },
};

#[cfg(windows)]
struct Library(HMODULE);
#[cfg(windows)]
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
#[cfg(windows)]
impl Drop for Library {
    fn drop(&mut self) {
        unsafe { FreeLibrary(self.0) };
    }
}

type Stop = unsafe extern "C" fn(*mut c_void) -> i32;
type Measure = unsafe extern "C" fn(i32, i32, i32, i32, i32, Stop, *mut c_void, *mut f64) -> i32;
type Hdr = unsafe extern "C" fn() -> i32;

#[cfg(linux_pyrowave)]
unsafe extern "C" {
    fn m7_pyro_measure_v1(
        format: i32,
        width: i32,
        height: i32,
        fps: i32,
        image_kbps: i32,
        stopped: Stop,
        context: *mut c_void,
        seconds: *mut f64,
    ) -> i32;
    fn m7_pyro_hdr_active_v1() -> i32;
}

pub(super) struct Provider {
    #[cfg(windows)]
    _library: Library,
    measure: Measure,
    hdr: Hdr,
}

unsafe extern "C" fn stopped(context: *mut c_void) -> i32 {
    // SAFETY: the synchronous measure call borrows this live token.
    let stop = unsafe { &*context.cast::<Cancellation>() };
    i32::from(stop.stopped())
}

impl Provider {
    #[cfg(windows)]
    pub(super) fn open() -> Result<Self> {
        let lib = Library::open()?;
        let missing = "the installed PyroWave DLL does not provide calibration; update it";
        // SAFETY: calibration.cpp exports both v1 C signatures. The library
        // remains loaded for the entire lifetime of the function pointers.
        unsafe {
            let measure =
                GetProcAddress(lib.0, c"m7_pyro_measure_v1".as_ptr().cast()).ok_or(missing)?;
            let hdr =
                GetProcAddress(lib.0, c"m7_pyro_hdr_active_v1".as_ptr().cast()).ok_or(missing)?;
            Ok(Self {
                _library: lib,
                measure: std::mem::transmute::<_, Measure>(measure),
                hdr: std::mem::transmute::<_, Hdr>(hdr),
            })
        }
    }

    #[cfg(linux_pyrowave)]
    pub(super) fn open() -> Result<Self> {
        Ok(Self {
            measure: m7_pyro_measure_v1,
            hdr: m7_pyro_hdr_active_v1,
        })
    }

    #[cfg(not(any(windows, linux_pyrowave)))]
    pub(super) fn open() -> Result<Self> {
        Err("PyroWave decoder calibration is unsupported by this build".into())
    }

    pub(super) fn hdr(&self) -> bool {
        // The native probe reports only confirmed active HDR on the target
        // display. Linux returns false until that evidence is available.
        unsafe { (self.hdr)() != 0 }
    }

    pub(super) fn measure(
        &self,
        profile: Profile,
        width: u32,
        height: u32,
        fps: u32,
        image: u32,
        stop: &Cancellation,
    ) -> Result<f64> {
        let mut seconds = 0.0;
        // SAFETY: the provider never retains either pointer. The callback
        // reads only the cancellation token's atomic flag.
        let code = unsafe {
            (self.measure)(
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
        super::check(stop)?;
        if code != 0 || !seconds.is_finite() || seconds <= 0.0 {
            return Err(
                "could not produce and measure a representative Vulkan decode workload".into(),
            );
        }
        Ok(seconds)
    }
}
