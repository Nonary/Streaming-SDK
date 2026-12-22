//! The pinned NVIDIA Video Effects TrueHDR runtime and its NvCVImage C ABI.
use super::{Handle, check};
use libloading::os::unix::{Library, RTLD_GLOBAL, RTLD_NOW};
use std::ffi::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const CUDART: &str = "nvidia_vfx.libs/libcudart-256e6409.so.12.9.79";
const LIB_DIRECTORY: &str = "nvvfx/libs";
const LIBRARIES: &[&str] = &[
    "libnppc.so.12",
    "libnppial.so.12",
    "libnppicc.so.12",
    "libnppidei.so.12",
    "libnppig.so.12",
    "libcudnn.so.9",
    "libNVCVImage.so",
    "libnvngxruntime.so",
    "libVideoFXLocal.so",
    "libVideoFX.so",
    "libnvVFXTrueHDR.so",
    "libnvidia-ngx-truehdr.so.1.2.3",
];

#[repr(C)]
#[derive(Default)]
pub(crate) struct Image {
    width: u32,
    height: u32,
    pub(super) pitch: c_int,
    pixel_format: c_int,
    component_type: c_int,
    pixel_bytes: u8,
    component_bytes: u8,
    num_components: u8,
    planar: u8,
    gpu_mem: u8,
    colorspace: u8,
    reserved: [u8; 2],
    pub(super) pixels: *mut c_void,
    delete_ptr: *mut c_void,
    delete_proc: *mut c_void,
    buffer_bytes: u64,
}

pub(super) struct Runtime {
    pub(super) create: unsafe extern "C" fn(*const c_char, *mut Handle) -> c_int,
    pub(super) destroy: unsafe extern "C" fn(Handle),
    pub(super) set_image: unsafe extern "C" fn(Handle, *const c_char, *mut Image) -> c_int,
    pub(super) set_u32: unsafe extern "C" fn(Handle, *const c_char, u32) -> c_int,
    pub(super) set_stream: unsafe extern "C" fn(Handle, *const c_char, Handle) -> c_int,
    pub(super) create_stream: unsafe extern "C" fn(*mut Handle) -> c_int,
    pub(super) destroy_stream: unsafe extern "C" fn(Handle) -> c_int,
    pub(super) load: unsafe extern "C" fn(Handle) -> c_int,
    pub(super) run: unsafe extern "C" fn(Handle, c_int) -> c_int,
    alloc: unsafe extern "C" fn(*mut Image, u32, u32, u32, u32, u32, u32, u32) -> c_int,
    pub(super) dealloc: unsafe extern "C" fn(*mut Image),
    _libraries: Vec<Library>,
}

impl Runtime {
    pub(super) fn get(root: &Path) -> Result<&'static Self, &'static str> {
        static LOAD: Mutex<()> = Mutex::new(());
        static LOADED: OnceLock<(PathBuf, Runtime)> = OnceLock::new();
        // Runtime directory comes from the host environment, not from a stream.
        if !root.is_absolute() {
            return Err("The NVIDIA TrueHDR runtime directory must be an absolute path");
        }
        let root = root
            .canonicalize()
            .map_err(|_| "The trusted NVIDIA TrueHDR runtime is missing")?;
        let _guard = LOAD
            .lock()
            .map_err(|_| "The NVIDIA TrueHDR runtime could not be initialized")?;
        if let Some((existing, runtime)) = LOADED.get() {
            return if *existing == root {
                Ok(runtime)
            } else {
                Err("A different NVIDIA TrueHDR runtime is already active")
            };
        }
        let runtime = Self::load(&root)?;
        // These libraries may install process-wide CUDA callbacks. Keep them
        // mapped; effects and CUDA streams remain owned by each session.
        let (_, runtime) = LOADED.get_or_init(|| (root, runtime));
        Ok(runtime)
    }

    fn load(root: &Path) -> Result<Self, &'static str> {
        let directory = root.join(LIB_DIRECTORY);
        let paths: Vec<_> = std::iter::once(root.join(CUDART))
            .chain(LIBRARIES.iter().map(|name| directory.join(name)))
            .collect();
        if paths.iter().any(|path| !path.is_file()) {
            return Err("The trusted NVIDIA TrueHDR runtime is missing required libraries");
        }
        let loaded = paths
            .iter()
            .map(|path| {
                // SAFETY: dependencies come from the host's trusted absolute
                // runtime directory. Preserve its hashed CUDA runtime SONAME
                // and dependency order without changing the loader environment.
                unsafe { Library::open(Some(path), RTLD_NOW | RTLD_GLOBAL) }
                    .map_err(|_| "The NVIDIA TrueHDR runtime dependencies could not be loaded")
            })
            .collect::<Result<Vec<_>, _>>()?;
        let cv = &loaded[7];
        let vfx = &loaded[10];
        Ok(Self {
            create: symbol(vfx, b"NvVFX_CreateEffect\0")?,
            destroy: symbol(vfx, b"NvVFX_DestroyEffect\0")?,
            set_image: symbol(vfx, b"NvVFX_SetImage\0")?,
            set_u32: symbol(vfx, b"NvVFX_SetU32\0")?,
            set_stream: symbol(vfx, b"NvVFX_SetCudaStream\0")?,
            create_stream: symbol(vfx, b"NvVFX_CudaStreamCreate\0")?,
            destroy_stream: symbol(vfx, b"NvVFX_CudaStreamDestroy\0")?,
            load: symbol(vfx, b"NvVFX_Load\0")?,
            run: symbol(vfx, b"NvVFX_Run\0")?,
            alloc: symbol(cv, b"NvCVImage_Alloc\0")?,
            dealloc: symbol(cv, b"NvCVImage_Dealloc\0")?,
            _libraries: loaded,
        })
    }

    pub(super) fn allocate(
        &self,
        image: &mut Image,
        width: u32,
        height: u32,
        pq: bool,
    ) -> Result<(), &'static str> {
        let format = if pq { (13, 11) } else { (6, 1) }; // RGB10A2 or RGBA8
        // SAFETY: fields match the NvCVImage ABI and a CUDA context is current.
        check(
            unsafe { (self.alloc)(image, width, height, format.0, format.1, 0, 1, 1) },
            "The NVIDIA TrueHDR runtime could not allocate GPU images",
        )?;
        if image.width != width
            || image.height != height
            || image.pixels.is_null()
            || image.pitch < (width * 4) as c_int
        {
            return Err("The NVIDIA TrueHDR runtime returned an incompatible image layout");
        }
        Ok(())
    }
}

fn symbol<T: Copy>(library: &Library, name: &[u8]) -> Result<T, &'static str> {
    // SAFETY: these names are resolved with their published C signatures and
    // Runtime retains the loader handles for their entire use.
    unsafe { library.get::<T>(name) }
        .map(|symbol| *symbol)
        .map_err(|_| "The NVIDIA TrueHDR runtime ABI is incomplete")
}

#[cfg(test)]
mod tests {
    use super::Image;

    #[test]
    fn nv_cv_image_c_abi() {
        assert_eq!(std::mem::size_of::<Image>(), 64);
        assert_eq!(std::mem::offset_of!(Image, pixels), 32);
        assert_eq!(std::mem::offset_of!(Image, buffer_bytes), 56);
    }
}
