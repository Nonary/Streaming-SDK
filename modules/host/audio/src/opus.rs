// Load the platform's Opus library without requiring development packages.
#![allow(unsafe_code)]

use super::CHANNELS;
use libloading::Library;
use std::ffi::{c_int, c_void};
use std::io;
type Create = unsafe extern "C" fn(c_int, c_int, c_int, *mut c_int) -> *mut c_void;
type Ctl = unsafe extern "C" fn(*mut c_void, c_int, ...) -> c_int;
type Encode = unsafe extern "C" fn(*mut c_void, *const i16, c_int, *mut u8, c_int) -> c_int;
type Destroy = unsafe extern "C" fn(*mut c_void);
pub struct Encoder {
    state: *mut c_void,
    encode: Encode,
    destroy: Destroy,
    _library: Library,
}
// The encoder moves to one capture thread and is never accessed concurrently.
unsafe impl Send for Encoder {}
impl Encoder {
    pub fn new() -> io::Result<Self> {
        unsafe {
            let library = load_library().map_err(|_| io::Error::other("libopus is unavailable"))?;
            let create: Create = *library
                .get(b"opus_encoder_create\0")
                .map_err(|_| io::Error::other("libopus is incompatible"))?;
            let ctl: Ctl = *library
                .get(b"opus_encoder_ctl\0")
                .map_err(|_| io::Error::other("libopus is incompatible"))?;
            let encode: Encode = *library
                .get(b"opus_encode\0")
                .map_err(|_| io::Error::other("libopus is incompatible"))?;
            let destroy: Destroy = *library
                .get(b"opus_encoder_destroy\0")
                .map_err(|_| io::Error::other("libopus is incompatible"))?;
            let mut error = 0;
            let state = create(48_000, CHANNELS as c_int, 2051, &mut error); // restricted low delay
            if state.is_null() || error != 0 {
                return Err(io::Error::other("Opus encoder initialization failed"));
            }
            let result = Self {
                state,
                encode,
                destroy,
                _library: library,
            };
            if ctl(state, 4002, 96_000 as c_int) != 0 || ctl(state, 4006, 0 as c_int) != 0 {
                return Err(io::Error::other("Opus encoder configuration failed"));
            }
            Ok(result)
        }
    }
    pub fn encode(&mut self, pcm: &[i16]) -> io::Result<Vec<u8>> {
        let mut packet = [0_u8; 1275];
        let length = unsafe {
            (self.encode)(
                self.state,
                pcm.as_ptr(),
                (pcm.len() / CHANNELS) as c_int,
                packet.as_mut_ptr(),
                packet.len() as c_int,
            )
        };
        if length != (pcm.len() / CHANNELS / 4) as c_int {
            return Err(io::Error::other("Opus produced an unexpected packet size"));
        }
        Ok(packet[..length as usize].to_vec())
    }
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { (self.destroy)(self.state) }
    }
}

#[cfg(target_os = "linux")]
unsafe fn load_library() -> Result<Library, libloading::Error> {
    unsafe { Library::new("libopus.so.0") }
}

#[cfg(target_os = "macos")]
unsafe fn load_library() -> Result<Library, libloading::Error> {
    // A signed app can carry its own codec. Development builds can use
    // Homebrew on Apple Silicon or Intel without searching the current directory.
    let bundled = std::env::current_exe().ok().and_then(|exe| {
        let contents = exe.parent()?.parent()?;
        exe.parent()?
            .ends_with("Contents/MacOS")
            .then(|| contents.join("Frameworks/libopus.0.dylib"))
    });
    let mut paths = bundled.into_iter().chain([
        "/opt/homebrew/opt/opus/lib/libopus.0.dylib".into(),
        "/opt/homebrew/lib/libopus.0.dylib".into(),
        "/usr/local/opt/opus/lib/libopus.0.dylib".into(),
        "/usr/local/lib/libopus.0.dylib".into(),
    ]);
    let mut result = unsafe { Library::new(paths.next().unwrap()) };
    for path in paths {
        if result.is_ok() {
            break;
        }
        result = unsafe { Library::new(path) };
    }
    result
}

#[cfg(windows)]
pub(super) unsafe fn load_library() -> Result<Library, libloading::Error> {
    use libloading::os::windows::{LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, Library as WinLibrary};
    // Search the executable directory, System32 and explicitly registered
    // DLL directories. The process working directory and PATH are excluded.
    unsafe {
        WinLibrary::load_with_flags("libopus-0.dll", LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)
            .map(Library::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(windows, ignore = "requires libopus-0.dll beside the test executable")]
    fn opus_output_decodes_as_stereo_at_both_packet_durations() {
        // Independently decode the produced packets with libopus rather than just
        // checking that the provider returned a buffer.
        #[allow(unsafe_code)]
        unsafe {
            use std::ffi::{c_int, c_void};
            let library = load_library().unwrap();
            let create: libloading::Symbol<
                unsafe extern "C" fn(c_int, c_int, *mut c_int) -> *mut c_void,
            > = library.get(b"opus_decoder_create\0").unwrap();
            let decode: libloading::Symbol<
                unsafe extern "C" fn(
                    *mut c_void,
                    *const u8,
                    c_int,
                    *mut i16,
                    c_int,
                    c_int,
                ) -> c_int,
            > = library.get(b"opus_decode\0").unwrap();
            let destroy: libloading::Symbol<unsafe extern "C" fn(*mut c_void)> =
                library.get(b"opus_decoder_destroy\0").unwrap();
            for samples in [240, 480] {
                let mut encoder = Encoder::new().unwrap();
                let pcm: Vec<i16> = (0..samples * 2)
                    .map(|i| if (i / 2) % 48 < 24 { 12000 } else { -12000 })
                    .collect();
                let packet = encoder.encode(&pcm).unwrap();
                assert_eq!(packet.len(), samples / 4);
                let mut error = 0;
                let decoder = create(48_000, 2, &mut error);
                assert_eq!(error, 0);
                let mut output = vec![0i16; samples * 2];
                assert_eq!(
                    decode(
                        decoder,
                        packet.as_ptr(),
                        packet.len() as c_int,
                        output.as_mut_ptr(),
                        samples as c_int,
                        0
                    ),
                    samples as c_int
                );
                assert!(output.iter().any(|&s| s != 0));
                destroy(decoder);
            }
        }
    }
}
