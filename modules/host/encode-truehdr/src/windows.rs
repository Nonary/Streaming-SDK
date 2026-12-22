//! Optional NVIDIA TrueHDR feature using Canary's `vibeshine_truehdr.dll` ABI.
//! Each initializer owns its references until the native call returns, even
//! when the encoder has timed out or already retired.
#![allow(unsafe_code)]

use super::Parameters;
use ::windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Device5,
            ID3D11Multithread, ID3D11Texture2D,
        },
        Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
        },
    },
    core::Interface,
};
use libloading::os::windows::{
    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, Library,
};
use std::{
    ffi::{OsString, c_void},
    num::NonZeroUsize,
    path::PathBuf,
    sync::{Mutex, MutexGuard, TryLockError, mpsc},
    thread,
    time::{Duration, Instant},
};

const INITIALIZATION_TIMEOUT: Duration = Duration::from_secs(8);
const BUSY_RETRY: Duration = Duration::from_millis(250);
const INITIALIZING: &str = "The NVIDIA TrueHDR feature is initializing";
const BUSY: &str = "The NVIDIA TrueHDR runtime is busy in another session";
const GATE_FAILURE: &str = "The NVIDIA TrueHDR runtime did not retire its previous operation";

// Never wait behind another session or hold this gate during Destroy. The
// shim serializes its vendor operations internally and releases the D3D11
// device outside its own lock. A final Release can stall in the display driver.
static RUNTIME: Mutex<()> = Mutex::new(());

type Create = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type Convert = unsafe extern "C" fn(*mut c_void, *mut c_void, i32, i32, i32, i32) -> *mut c_void;
type Destroy = unsafe extern "C" fn(*mut c_void);

pub enum Outcome {
    /// Same-device FP16 scRGB output. Finish reading it before submitting a new frame.
    Ready(ID3D11Texture2D),
    /// Explain the neutral conversion to the user through the Logging SDK.
    Fallback(&'static str),
}

unsafe extern "C" {
    fn streaming_auto_open(device: *mut c_void) -> *mut c_void;
    fn streaming_auto_close(handle: *mut c_void);
    fn streaming_auto_convert(
        handle: *mut c_void,
        source: *mut c_void,
        peak: i32,
        output: *mut *mut c_void,
    ) -> i32;
}

pub struct WindowsHdr {
    nvidia: Option<TrueHdr>,
    auto: Option<NonZeroUsize>,
    failed: bool,
}

impl WindowsHdr {
    pub fn for_adapter(nvidia: bool) -> Self {
        let requested = std::env::var("STREAMING_HDR_PROVIDER").as_deref() == Ok("auto-hdr");
        Self {
            nvidia: (!super::use_auto_hdr(nvidia, requested)).then(TrueHdr::new),
            auto: None,
            failed: false,
        }
    }

    pub fn prepare(
        &mut self,
        device: &ID3D11Device5,
        source: &ID3D11Texture2D,
        tuning: Parameters,
    ) -> Outcome {
        if let Some(model) = &mut self.nvidia {
            return model.prepare(device, source, tuning);
        }
        if self.auto.is_none() && !self.failed {
            // SAFETY: the initializer retains its own reference to this device.
            self.auto = NonZeroUsize::new(unsafe { streaming_auto_open(device.as_raw()) } as usize);
            self.failed = self.auto.is_none();
        }
        let Some(handle) = self.auto else {
            return Outcome::Fallback("Windows Auto HDR could not initialize");
        };
        let mut output = std::ptr::null_mut();
        // SAFETY: the handle belongs to this session, source stays live for the
        // call and the converter transfers one COM reference on success.
        match unsafe {
            streaming_auto_convert(
                handle.get() as *mut _,
                source.as_raw(),
                tuning.peak_brightness,
                &mut output,
            )
        } {
            0 => Outcome::Fallback("Windows Auto HDR is initializing"),
            1 if !output.is_null() => {
                // SAFETY: the converter returned an owned ID3D11Texture2D.
                Outcome::Ready(unsafe { ID3D11Texture2D::from_raw(output) })
            }
            _ => {
                Outcome::Fallback("Windows Auto HDR transform unavailable for this device or frame")
            }
        }
    }
}

impl Drop for WindowsHdr {
    fn drop(&mut self) {
        if let Some(handle) = self.auto.take() {
            // SAFETY: uniquely owned handle from streaming_auto_open.
            unsafe { streaming_auto_close(handle.get() as *mut _) };
        }
    }
}

pub struct TrueHdr {
    state: State,
    device: Option<ID3D11Device>,
}

enum State {
    New,
    Initializing {
        receiver: mpsc::Receiver<Result<Feature, InitError>>,
        deadline: Instant,
    },
    RetryAt(Instant),
    Ready(Feature),
    Unavailable(&'static str),
}

#[derive(Debug)]
enum InitError {
    Busy,
    Unavailable(&'static str),
}

impl Default for TrueHdr {
    fn default() -> Self {
        Self {
            state: State::New,
            device: None,
        }
    }
}

impl TrueHdr {
    pub fn new() -> Self {
        Self::default()
    }

    /// Submit an immutable, ready SDR RGB texture on the owning D3D11 device.
    /// Keep it alive through any deferred vendor reads, and keep the output
    /// alive until the caller's conversion fence proves its read is complete.
    pub fn prepare(
        &mut self,
        device: &ID3D11Device5,
        source: &ID3D11Texture2D,
        tuning: Parameters,
    ) -> Outcome {
        let Ok(identity) = device.cast::<ID3D11Device>() else {
            return Outcome::Fallback(
                "The selected TrueHDR device could not resolve its D3D11 identity",
            );
        };
        if self
            .device
            .as_ref()
            .is_some_and(|stored| *stored != identity)
        {
            return Outcome::Fallback("The TrueHDR feature belongs to a different D3D11 device");
        }
        let Some(source_desc) = texture_on_device(source, &identity) else {
            return Outcome::Fallback(
                "The TrueHDR source does not belong to the selected D3D11 device",
            );
        };
        if !matches!(
            source_desc.Format,
            DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R10G10B10A2_UNORM
        ) || !(0..=200).contains(&tuning.contrast)
            || !(0..=200).contains(&tuning.saturation)
            || !(10..=100).contains(&tuning.middle_gray)
            || !(400..=1000).contains(&tuning.peak_brightness)
        {
            return Outcome::Fallback(
                "The TrueHDR input format or model parameters are unsupported",
            );
        }
        self.device.get_or_insert(identity.clone());
        let now = Instant::now();
        let transition = match &self.state {
            State::New => Some(start(device, now)),
            State::RetryAt(retry) if now >= *retry => Some(start(device, now)),
            State::Initializing { receiver, deadline } => match receiver.try_recv() {
                Ok(Ok(feature)) => Some(State::Ready(feature)),
                Ok(Err(InitError::Busy)) => Some(State::RetryAt(now + BUSY_RETRY)),
                Ok(Err(InitError::Unavailable(reason))) => Some(State::Unavailable(reason)),
                Err(mpsc::TryRecvError::Empty) if now >= *deadline => Some(State::Unavailable(
                    "The NVIDIA TrueHDR feature did not initialize within eight seconds",
                )),
                Err(mpsc::TryRecvError::Disconnected) => Some(State::Unavailable(
                    "The NVIDIA TrueHDR initializer stopped unexpectedly",
                )),
                Err(mpsc::TryRecvError::Empty) => None,
            },
            _ => None,
        };
        if let Some(state) = transition {
            self.state = state;
        }
        match &self.state {
            State::Ready(feature) => match feature.convert(source, tuning) {
                Outcome::Ready(hdr)
                    if texture_on_device(&hdr, &identity).is_some_and(|desc| {
                        desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT
                            && desc.Width == source_desc.Width
                            && desc.Height == source_desc.Height
                    }) =>
                {
                    Outcome::Ready(hdr)
                }
                Outcome::Ready(_) => {
                    Outcome::Fallback("The NVIDIA runtime returned an incompatible scRGB texture")
                }
                fallback => fallback,
            },
            State::Unavailable(reason) => Outcome::Fallback(reason),
            State::RetryAt(_) => Outcome::Fallback(BUSY),
            State::New | State::Initializing { .. } => Outcome::Fallback(INITIALIZING),
        }
    }
}

fn texture_on_device(
    texture: &ID3D11Texture2D,
    device: &ID3D11Device,
) -> Option<D3D11_TEXTURE2D_DESC> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: the live COM resource owns its device and this descriptor is writable.
    let correct_device = unsafe {
        texture.GetDesc(&mut desc);
        texture
            .GetDevice()
            .is_ok_and(|identity| identity == *device)
    };
    (correct_device
        && desc.Width > 0
        && desc.Height > 0
        && desc.MipLevels == 1
        && desc.ArraySize == 1
        && desc.SampleDesc.Count == 1
        && desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 != 0)
        .then_some(desc)
}

fn start(device: &ID3D11Device5, now: Instant) -> State {
    match runtime_gate() {
        Ok(gate) => drop(gate),
        Err(InitError::Busy) => return State::RetryAt(now + BUSY_RETRY),
        Err(InitError::Unavailable(reason)) => return State::Unavailable(reason),
    }
    // The provider's exact device can submit the neutral conversion while the
    // initializer is active. Protect its immediate context before spawning.
    // SAFETY: the encoder owns a live D3D11 device and these calls take their
    // own COM references to the device's immediate context and synchronization.
    let context = unsafe { device.GetImmediateContext() };
    let multithread = context
        .and_then(|context| context.cast::<ID3D11Multithread>())
        .or_else(|_| device.cast::<ID3D11Multithread>());
    let Ok(multithread) = multithread else {
        return State::Unavailable(
            "D3D11 cannot protect the TrueHDR initializer's immediate context",
        );
    };
    // SAFETY: the interface belongs to our own device. Set returns the
    // previous state. Query the new state before using the context in parallel.
    let protected = unsafe {
        let _ = multithread.SetMultithreadProtected(true);
        multithread.GetMultithreadProtected().as_bool()
    };
    if !protected {
        return State::Unavailable("D3D11 did not enable immediate context protection for TrueHDR");
    }

    let device = device.clone();
    let (sender, receiver) = mpsc::channel();
    match thread::Builder::new()
        .name("vibeshine-truehdr-init".into())
        .spawn(move || {
            let result = Feature::create(&device);
            // A retired receiver leaves the result with this thread. Dropping
            // the unsent feature destroys only the handle we created and keeps
            // both the D3D11 reference and the DLL alive through destruction.
            drop(sender.send(result));
        }) {
        Ok(_) => State::Initializing {
            receiver,
            deadline: now + INITIALIZATION_TIMEOUT,
        },
        Err(_) => State::Unavailable("The NVIDIA TrueHDR initializer thread could not be started"),
    }
}

fn runtime_gate() -> Result<MutexGuard<'static, ()>, InitError> {
    RUNTIME.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => InitError::Busy,
        TryLockError::Poisoned(_) => InitError::Unavailable(GATE_FAILURE),
    })
}

fn library_path(override_path: Option<OsString>) -> Result<PathBuf, InitError> {
    if let Some(path) = override_path {
        let path = PathBuf::from(path);
        return if path.is_absolute() {
            Ok(path)
        } else {
            Err(InitError::Unavailable(
                "The configured TrueHDR library path is not absolute",
            ))
        };
    }
    std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.parent()
                .map(|parent| parent.join("vibeshine_truehdr.dll"))
        })
        .filter(|path| path.is_absolute())
        .ok_or(InitError::Unavailable(
            "The host could not locate its application directory for TrueHDR",
        ))
}

struct Feature {
    pointer: NonZeroUsize,
    convert: Convert,
    destroy: Destroy,
    _library: Library,
}

impl Feature {
    fn create(device: &ID3D11Device5) -> Result<Self, InitError> {
        let path = library_path(std::env::var_os("VIBESHINE_TRUEHDR_LIBRARY"))?;
        // SAFETY: load the app's own shim or the operator's explicit absolute
        // path. Load dependencies from the shim's directory and System32.
        let library = unsafe {
            Library::load_with_flags(
                path,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .map_err(|_| InitError::Unavailable("The NVIDIA TrueHDR shim could not be loaded"))?;
        // SAFETY: these names and declarations are the pinned Canary shim ABI.
        // All pointers below stay backed by the loaded Library in Feature.
        let (create, convert, destroy) = unsafe {
            let missing =
                |_| InitError::Unavailable("The TrueHDR shim is missing a required export");
            (
                *library
                    .get::<Create>(b"VBSTrueHDR_Create\0")
                    .map_err(missing)?,
                *library
                    .get::<Convert>(b"VBSTrueHDR_Convert\0")
                    .map_err(missing)?,
                *library
                    .get::<Destroy>(b"VBSTrueHDR_Destroy\0")
                    .map_err(missing)?,
            )
        };
        let pointer = {
            let _gate = runtime_gate()?;
            // SAFETY: ID3D11Device5 inherits ID3D11Device. The cloned device
            // stays alive through the call and the shim retains its own copy.
            NonZeroUsize::new(unsafe { create(device.as_raw()) } as usize).ok_or(
                InitError::Unavailable(
                    "The NVIDIA GPU, driver, or feature runtime did not open TrueHDR",
                ),
            )?
        };
        Ok(Self {
            pointer,
            convert,
            destroy,
            _library: library,
        })
    }

    fn convert(&self, source: &ID3D11Texture2D, tuning: Parameters) -> Outcome {
        let _gate = match runtime_gate() {
            Ok(gate) => gate,
            Err(InitError::Busy) => return Outcome::Fallback(BUSY),
            Err(InitError::Unavailable(reason)) => return Outcome::Fallback(reason),
        };
        // SAFETY: the feature and source are live on this device. The shim
        // owns the returned texture until it is replaced or destroyed. Take
        // our own COM reference while its feature/gate is still held.
        unsafe {
            let output = (self.convert)(
                self.pointer.get() as *mut c_void,
                source.as_raw(),
                tuning.contrast,
                tuning.saturation,
                tuning.middle_gray,
                tuning.peak_brightness,
            );
            match ID3D11Texture2D::from_raw_borrowed(&output).cloned() {
                Some(texture) => Outcome::Ready(texture),
                None => Outcome::Fallback("NVIDIA TrueHDR could not convert the current frame"),
            }
        }
    }
}

impl Drop for Feature {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of the handle returned by Create. The
        // shim library stays loaded and serializes its vendor calls internally.
        unsafe { (self.destroy)(self.pointer.get() as *mut c_void) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_relative_and_drive_relative_library_paths() {
        for path in ["vibeshine_truehdr.dll", r"C:vibeshine_truehdr.dll"] {
            assert!(matches!(
                library_path(Some(path.into())),
                Err(InitError::Unavailable(_))
            ));
        }
        let absolute = r"C:\Program Files\Vibeshine\vibeshine_truehdr.dll";
        assert_eq!(
            library_path(Some(absolute.into())).unwrap(),
            PathBuf::from(absolute)
        );
    }

    #[test]
    fn contending_runtime_operations_return_immediately() {
        let _guard = runtime_gate().unwrap();
        assert!(matches!(runtime_gate(), Err(InitError::Busy)));
    }
}
