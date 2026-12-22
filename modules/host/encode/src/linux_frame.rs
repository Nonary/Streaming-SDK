//! Import a leased DRM scanout on the selected EGL render device. A GPU
//! consumer can use the image or an owned renderable texture. Software
//! consumers use synchronous readback before releasing the producer's lease.

#![allow(unsafe_code)]

use crate::gbm_device::GbmDevice;
use std::cell::RefCell;
use std::ffi::{CStr, CString, OsStr, c_char, c_void};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use vibeshine_sdk::encoder::{
    BitDepth, Chroma, ColorRange, ColorSpace, CpuFrame, EncoderConfig, EncoderError,
    EncoderErrorKind, EncoderResult,
};
use vibeshine_sdk::lifecycle::CleanupFailure;
use vibeshine_sdk::logging::{FailureAction, Logger};
use vibeshine_sdk::outcome::Decision;
use vibeshine_sdk::stream::dmabuf::{DmaBufFrame, FrameColor, GammaLut};

#[path = "linux_frame/gamma_shader.rs"]
mod gamma_shader;

const EGL_NONE: i32 = 0x3038;
const EGL_EXTENSIONS: i32 = 0x3055;
const EGL_DRM_RENDER_NODE_FILE_EXT: i32 = 0x3377;
const EGL_PLATFORM_DEVICE_EXT: u32 = 0x313f;
const EGL_PLATFORM_GBM: u32 = 0x31d7;
const EGL_OPENGL_API: u32 = 0x30a2;
const EGL_OPENGL_ES_API: u32 = 0x30a0;
const EGL_CONTEXT_CLIENT_VERSION: i32 = 0x3098;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
#[cfg(any(
    vibeshine_ffmpeg,
    vibeshine_ffmpeg_cuda,
    vibeshine_ffmpeg_dma,
    all(feature = "native-nvenc", target_pointer_width = "64")
))]
const EGL_GL_TEXTURE_2D_KHR: u32 = 0x30b1;
#[cfg(any(
    vibeshine_ffmpeg,
    vibeshine_ffmpeg_cuda,
    vibeshine_ffmpeg_dma,
    all(feature = "native-nvenc", target_pointer_width = "64")
))]
const EGL_IMAGE_PRESERVED_KHR: i32 = 0x30d2;
const EGL_WIDTH: i32 = 0x3057;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
const EGL_DMA_BUF_PLANE0_FD_EXT: i32 = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: i32 = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: i32 = 0x3274;
const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: i32 = 0x3443;
const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: i32 = 0x3444;
const DRM_FORMAT_MOD_INVALID: u64 = (1 << 56) - 1;

const GL_TEXTURE_2D: u32 = 0x0de1;
const GL_FRAMEBUFFER: u32 = 0x8d40;
const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8cd5;
const GL_COLOR_ATTACHMENT0: u32 = 0x8ce0;
const GL_TEXTURE0: u32 = 0x84c0;
const GL_TEXTURE1: u32 = 0x84c1;
const GL_RGBA: u32 = 0x1908;
const GL_RGBA_INTEGER: u32 = 0x8d99;
const GL_RGBA16UI: i32 = 0x8d76;
const GL_RGBA8: i32 = 0x8058;
const GL_RGB10_A2: i32 = 0x8059;
#[cfg(any(
    vibeshine_ffmpeg_cuda,
    all(feature = "native-nvenc", target_pointer_width = "64")
))]
const GL_RGBA16: i32 = 0x805b;
const GL_UNSIGNED_INT_2_10_10_10_REV: u32 = 0x8368;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_UNSIGNED_SHORT: u32 = 0x1403;
const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8d65;
const GAMMA_ROW_WIDTH: usize = 256;

type Handle = *mut c_void;
type EglProc = unsafe extern "C" fn();
type GetProcAddress = unsafe extern "C" fn(*const c_char) -> Option<EglProc>;

macro_rules! functions {
    ($name:ident { $($field:ident: $symbol:literal ($($input:ty),*) -> $output:ty),* $(,)? }) => {
        struct $name {
            $($field: unsafe extern "C" fn($($input),*) -> $output),*
        }

        impl $name {
            unsafe fn load(get: GetProcAddress) -> EncoderResult<Self> {
                Ok(Self {
                    $(
                        // SAFETY: EGL declares these exact symbol signatures.
                        $field: unsafe {
                            std::mem::transmute::<*const (), unsafe extern "C" fn($($input),*) -> $output>(
                                get(concat!($symbol, "\0").as_ptr().cast()).ok_or_else(|| {
                                    unavailable(concat!("Required EGL or GL entry point is unavailable: ", $symbol))
                                })? as *const (),
                            )
                        }
                    ),*
                })
            }
        }
    };
}

functions!(Egl {
    query_devices: "eglQueryDevicesEXT"(i32, *mut Handle, *mut i32) -> u32,
    query_device_string: "eglQueryDeviceStringEXT"(Handle, i32) -> *const c_char,
    get_platform_display: "eglGetPlatformDisplayEXT"(u32, Handle, *const i32) -> Handle,
    initialize: "eglInitialize"(Handle, *mut i32, *mut i32) -> u32,
    terminate: "eglTerminate"(Handle) -> u32,
    query_string: "eglQueryString"(Handle, i32) -> *const c_char,
    bind_api: "eglBindAPI"(u32) -> u32,
    create_context: "eglCreateContext"(Handle, Handle, Handle, *const i32) -> Handle,
    destroy_context: "eglDestroyContext"(Handle, Handle) -> u32,
    current_context: "eglGetCurrentContext"() -> Handle,
    make_current: "eglMakeCurrent"(Handle, Handle, Handle, Handle) -> u32,
    create_image: "eglCreateImageKHR"(Handle, Handle, u32, Handle, *const i32) -> Handle,
    destroy_image: "eglDestroyImageKHR"(Handle, Handle) -> u32,
});

struct EglLoader {
    _library: libloading::Library,
    get_proc: GetProcAddress,
    egl: Egl,
}

impl EglLoader {
    fn shared() -> EncoderResult<&'static Self> {
        // Keep the EGL loader and its vendor dispatch alive across encoder
        // worker turnover. Each reader still retires its contexts and display.
        static LOADER: OnceLock<EglLoader> = OnceLock::new();
        if let Some(loader) = LOADER.get() {
            return Ok(loader);
        }
        // SAFETY: The library and symbols refer to the fixed system EGL ABI.
        // Resolve them before publishing so a concurrent reader never waits
        // for vendor code under the OnceLock initialization lock.
        let loader = unsafe {
            let library = libloading::Library::new("libEGL.so.1")
                .map_err(|_| unavailable("The EGL loader is unavailable for DMA-BUF input"))?;
            let get_proc: GetProcAddress = *library.get(b"eglGetProcAddress\0").map_err(|_| {
                unavailable("The EGL loader does not expose its procedure resolver")
            })?;
            Self {
                egl: Egl::load(get_proc)?,
                _library: library,
                get_proc,
            }
        };
        Ok(LOADER.get_or_init(|| loader))
    }
}

functions!(Gl {
    gen_textures: "glGenTextures"(i32, *mut u32) -> (),
    delete_textures: "glDeleteTextures"(i32, *const u32) -> (),
    bind_texture: "glBindTexture"(u32, u32) -> (),
    image_target: "glEGLImageTargetTexture2DOES"(u32, Handle) -> (),
    gen_framebuffers: "glGenFramebuffers"(i32, *mut u32) -> (),
    delete_framebuffers: "glDeleteFramebuffers"(i32, *const u32) -> (),
    bind_framebuffer: "glBindFramebuffer"(u32, u32) -> (),
    attach: "glFramebufferTexture2D"(u32, u32, u32, u32, i32) -> (),
    framebuffer_status: "glCheckFramebufferStatus"(u32) -> u32,
    read_pixels: "glReadPixels"(i32, i32, i32, i32, u32, u32, *mut c_void) -> (),
    error: "glGetError"() -> u32,
});

functions!(ExternalGl {
    create_shader: "glCreateShader"(u32) -> u32,
    shader_source: "glShaderSource"(u32, i32, *const *const c_char, *const i32) -> (),
    compile_shader: "glCompileShader"(u32) -> (),
    shader_status: "glGetShaderiv"(u32, u32, *mut i32) -> (),
    delete_shader: "glDeleteShader"(u32) -> (),
    create_program: "glCreateProgram"() -> u32,
    attach_shader: "glAttachShader"(u32, u32) -> (),
    link_program: "glLinkProgram"(u32) -> (),
    delete_program: "glDeleteProgram"(u32) -> (),
    program_status: "glGetProgramiv"(u32, u32, *mut i32) -> (),
    uniform_location: "glGetUniformLocation"(u32, *const c_char) -> i32,
    uniform_int: "glUniform1i"(i32, i32) -> (),
    use_program: "glUseProgram"(u32) -> (),
    active_texture: "glActiveTexture"(u32) -> (),
    tex_parameter: "glTexParameteri"(u32, u32, i32) -> (),
    tex_image: "glTexImage2D"(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void) -> (),
    viewport: "glViewport"(i32, i32, i32, i32) -> (),
    disable: "glDisable"(u32) -> (),
    draw: "glDrawArrays"(u32, i32, i32) -> (),
    finish: "glFinish"() -> (),
});

#[cfg(any(
    vibeshine_ffmpeg,
    vibeshine_ffmpeg_cuda,
    vibeshine_ffmpeg_dma,
    all(feature = "native-nvenc", target_pointer_width = "64")
))]
#[path = "linux_frame/probe.rs"]
mod probe;

#[cfg(any(
    vibeshine_ffmpeg_cuda,
    all(feature = "native-nvenc", target_pointer_width = "64")
))]
#[path = "linux_frame/nvenc.rs"]
mod nvenc;

#[cfg(vibeshine_ffmpeg_vaapi_dma)]
#[path = "linux_frame/vaapi.rs"]
mod vaapi;

/// EGL may return the same display to multiple encoder sessions. Only the last
/// session can terminate it.
enum DisplayState {
    Transition,
    Ready(usize),
}

static DISPLAYS: Mutex<Vec<(usize, DisplayState)>> = Mutex::new(Vec::new());

fn acquire_display(egl: &Egl, display: Handle) -> EncoderResult<()> {
    let key = display as usize;
    {
        let mut displays = DISPLAYS.lock().unwrap_or_else(|error| error.into_inner());
        if let Some((_, state)) = displays.iter_mut().find(|entry| entry.0 == key) {
            return match state {
                DisplayState::Ready(count) => {
                    *count += 1;
                    Ok(())
                }
                DisplayState::Transition => Err(unavailable(
                    "The selected EGL display is initializing or retiring",
                )),
            };
        }
        displays.push((key, DisplayState::Transition));
    }
    // SAFETY: The fixed EGL entry point receives its opened display and
    // optional major/minor outputs. Driver calls run outside the registry lock.
    let ready = unsafe { (egl.initialize)(display, null_mut(), null_mut()) != 0 };
    let mut displays = DISPLAYS.lock().unwrap_or_else(|error| error.into_inner());
    if ready {
        if let Some((_, state)) = displays.iter_mut().find(|entry| entry.0 == key) {
            *state = DisplayState::Ready(1);
        }
        Ok(())
    } else {
        displays.retain(|entry| entry.0 != key);
        Err(unavailable(
            "EGL could not initialize the selected DRM render device",
        ))
    }
}

fn release_display(egl: &Egl, display: Handle) -> bool {
    let key = display as usize;
    {
        let mut displays = DISPLAYS.lock().unwrap_or_else(|error| error.into_inner());
        let Some((_, state)) = displays.iter_mut().find(|entry| entry.0 == key) else {
            return false;
        };
        if let DisplayState::Ready(count) = state
            && *count > 1
        {
            *count -= 1;
            return true;
        }
        *state = DisplayState::Transition;
    }
    // SAFETY: The registry held the last initialized reference, and it
    // prevents another reader from grabbing it until retirement settles.
    let terminated = unsafe { (egl.terminate)(display) != 0 };
    DISPLAYS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .retain(|entry| entry.0 != key);
    terminated
}

fn unavailable(reason: &'static str) -> EncoderError {
    EncoderError::new(EncoderErrorKind::Unavailable, reason)
}

fn invalid(reason: &'static str) -> EncoderError {
    EncoderError::new(EncoderErrorKind::InvalidInput, reason)
}

fn unsupported(reason: &'static str) -> EncoderError {
    EncoderError::new(EncoderErrorKind::Unsupported, reason)
}

pub(crate) fn render_node(adapter: Option<&str>) -> EncoderResult<PathBuf> {
    fn is_render_node(path: &Path) -> bool {
        path.parent() == Some(Path::new("/dev/dri"))
            && path
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| {
                    name.strip_prefix("renderD")
                        .is_some_and(|minor| minor.parse::<u32>().is_ok_and(|number| number >= 128))
                })
    }

    let worker_grant = std::env::var_os("VIBESHINE_RENDER_NODE");
    if let Some(name) = adapter {
        let path = Path::new(name);
        if is_render_node(path) {
            if worker_grant
                .as_deref()
                .is_some_and(|allowed| allowed != path.as_os_str())
            {
                return Err(unavailable(
                    "The requested render node is outside this worker's device grant",
                ));
            }
            return Ok(path.to_owned());
        }
    }
    if adapter.is_none()
        && let Some(grant) = &worker_grant
        && is_render_node(Path::new(grant))
    {
        return Ok(PathBuf::from(grant));
    }

    let pci = match adapter {
        Some(name) => Some(
            name.strip_prefix("pci:")
                .filter(|value| {
                    !value.is_empty()
                        && value
                            .bytes()
                            .all(|byte| byte.is_ascii_hexdigit() || b":.".contains(&byte))
                })
                .ok_or_else(|| {
                    invalid("Expected a DRM render node or PCI address for DMA-BUF import")
                })?,
        ),
        None => None,
    };

    let mut nodes = std::fs::read_dir("/dev/dri")
        .map_err(|_| unavailable("No DRM render device is accessible for DMA-BUF import"))?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if !is_render_node(&path) {
                return None;
            }
            if worker_grant
                .as_deref()
                .is_some_and(|allowed| allowed != path.as_os_str())
            {
                return None;
            }
            if let Some(pci) = pci {
                let class = Path::new("/sys/class/drm")
                    .join(entry.file_name())
                    .join("device");
                let device = class.canonicalize().ok()?;
                if !device.file_name()?.to_str()?.eq_ignore_ascii_case(pci) {
                    return None;
                }
            }
            Some(path)
        })
        .collect::<Vec<_>>();
    nodes.sort();
    nodes
        .into_iter()
        .next()
        .ok_or_else(|| unavailable("The selected adapter has no accessible DRM render node"))
}

pub(crate) struct FrameReader {
    egl: &'static Egl,
    display: Handle,
    context: Handle,
    external_context: Handle,
    external: Option<ExternalRenderer>,
    #[cfg(vibeshine_ffmpeg_vaapi_dma)]
    vaapi_gamma: Option<vaapi::VaapiGammaProgram>,
    #[cfg(any(
        vibeshine_ffmpeg_cuda,
        all(feature = "native-nvenc", target_pointer_width = "64")
    ))]
    gpu_texture: Option<RenderedTexture>,
    #[cfg(any(
        vibeshine_ffmpeg_cuda,
        all(feature = "native-nvenc", target_pointer_width = "64")
    ))]
    nvenc_p010: Option<nvenc::Renderer>,
    get_proc: GetProcAddress,
    modifiers: bool,
    gl: Option<Gl>,
    logger: Logger,
    #[cfg(any(
        vibeshine_ffmpeg,
        vibeshine_ffmpeg_cuda,
        vibeshine_ffmpeg_dma,
        all(feature = "native-nvenc", target_pointer_width = "64")
    ))]
    render_node: PathBuf,
    _gbm: Option<GbmDevice>,
}

impl FrameReader {
    pub(crate) fn open(render_node: &Path, logger: &Logger) -> EncoderResult<Self> {
        Self::open_platform(render_node, logger, false)
            .or_else(|_| Self::open_platform(render_node, logger, true))
    }

    fn open_platform(render_node: &Path, logger: &Logger, use_gbm: bool) -> EncoderResult<Self> {
        // SAFETY: Only fixed, system EGL library and ABI symbols are loaded.
        unsafe {
            let EglLoader { egl, get_proc, .. } = EglLoader::shared()?;
            // The pointer returned by EGLQueryDeviceString is borrowed until
            // the driver is unloaded.
            let gbm = use_gbm.then(|| GbmDevice::open(render_node)).transpose()?;
            let (platform, device) = match &gbm {
                Some(gbm) => (EGL_PLATFORM_GBM, gbm.device),
                None => (
                    EGL_PLATFORM_DEVICE_EXT,
                    query_render_device(egl, render_node)?,
                ),
            };
            let display = (egl.get_platform_display)(platform, device, std::ptr::null());
            if display.is_null() {
                return Err(unavailable(
                    "EGL could not open the selected DRM render device",
                ));
            }
            acquire_display(egl, display)?;
            let mut reader = Self {
                egl,
                display,
                context: null_mut(),
                external_context: null_mut(),
                external: None,
                #[cfg(vibeshine_ffmpeg_vaapi_dma)]
                vaapi_gamma: None,
                #[cfg(any(
                    vibeshine_ffmpeg_cuda,
                    all(feature = "native-nvenc", target_pointer_width = "64")
                ))]
                gpu_texture: None,
                #[cfg(any(
                    vibeshine_ffmpeg_cuda,
                    all(feature = "native-nvenc", target_pointer_width = "64")
                ))]
                nvenc_p010: None,
                get_proc: *get_proc,
                modifiers: false,
                gl: None,
                logger: logger.clone(),
                #[cfg(any(
                    vibeshine_ffmpeg,
                    vibeshine_ffmpeg_cuda,
                    vibeshine_ffmpeg_dma,
                    all(feature = "native-nvenc", target_pointer_width = "64")
                ))]
                render_node: render_node.to_owned(),
                _gbm: gbm,
            };
            let extensions = (reader.egl.query_string)(display, EGL_EXTENSIONS);
            let has = |name: &[u8]| {
                !extensions.is_null()
                    && CStr::from_ptr(extensions)
                        .to_bytes()
                        .split(|byte| *byte == b' ')
                        .any(|extension| extension == name)
            };
            if !has(b"EGL_EXT_image_dma_buf_import")
                || !has(b"EGL_KHR_surfaceless_context")
                || !(has(b"EGL_KHR_no_config_context") || has(b"EGL_MESA_configless_context"))
            {
                return Err(unavailable(
                    "The selected EGL device lacks surfaceless DMA-BUF image import",
                ));
            }
            reader.modifiers = has(b"EGL_EXT_image_dma_buf_import_modifiers");
            if (reader.egl.bind_api)(EGL_OPENGL_API) == 0 {
                return Err(unavailable(
                    "The selected EGL device cannot bind the OpenGL readback API",
                ));
            }
            reader.context =
                (reader.egl.create_context)(display, null_mut(), null_mut(), [EGL_NONE].as_ptr());
            if reader.context.is_null() || !reader.make_current() {
                return Err(unavailable(
                    "The selected EGL device could not create a DMA-BUF readback context",
                ));
            }
            reader.gl = Some(Gl::load(*get_proc)?);
            reader.release_current();
            Ok(reader)
        }
    }

    fn make_current(&self) -> bool {
        // SAFETY: The reader acquired the display and owns this thread-local context.
        unsafe {
            (self.egl.bind_api)(EGL_OPENGL_API) != 0
                && (self.egl.make_current)(self.display, null_mut(), null_mut(), self.context) != 0
        }
    }

    fn release_current(&self) {
        // SAFETY: Leave unrelated contexts alone, including during rollback.
        unsafe {
            let current = (self.egl.current_context)();
            if !current.is_null()
                && (current == self.context || current == self.external_context)
                && (self.egl.make_current)(self.display, null_mut(), null_mut(), null_mut()) == 0
            {
                self.warn_cleanup("EGL could not unbind the readback context");
            }
        }
    }

    fn warn_cleanup(&self, reason: &'static str) {
        CleanupFailure::new(reason).warn(
            &self.logger,
            "Could not release an EGL encoder readback resource",
            "The host continues to close or replace the encoder.",
        );
    }

    #[cfg(any(
        vibeshine_ffmpeg_cuda,
        all(feature = "native-nvenc", target_pointer_width = "64")
    ))]
    pub(crate) fn import_gpu_image<'reader, 'frame>(
        &'reader mut self,
        frame: &'frame DmaBufFrame,
    ) -> EncoderResult<GpuImage<'reader, 'frame>> {
        let attributes = image_attributes(frame, self.modifiers)?;
        if let Some(fence) = &frame.planes[0].acquire_fence {
            wait_fence(fence.as_fd(), Duration::from_millis(50))?;
        }
        // SAFETY: The selected display and the checked, terminated attribute
        // list are live. The returned guard retains the source frame.
        let image = unsafe {
            (self.egl.create_image)(
                self.display,
                null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                null_mut(),
                attributes.as_ptr(),
            )
        };
        if image.is_null() {
            return Err(unsupported(
                "The selected EGL device could not import the frame's fourcc and modifier",
            ));
        }
        Ok(GpuImage {
            reader: self,
            frame,
            image,
            materialized: None,
            materialized_calibration: false,
            exported: null_mut(),
            active: false,
        })
    }

    fn read_rgb(&mut self, frame: &DmaBufFrame) -> EncoderResult<Vec<u32>> {
        let attributes = image_attributes(frame, self.modifiers)?;
        let count = checked_pixels(frame.width, frame.height)?;
        let mut pixels = zeroed_buffer::<u32>(count)?;
        let plane = &frame.planes[0];
        if let Some(fence) = &plane.acquire_fence {
            wait_fence(fence.as_fd(), Duration::from_millis(50))?;
        }
        if !self.make_current() {
            return Err(unavailable(
                "The DMA-BUF reader could not activate its EGL context",
            ));
        }
        let gl = self
            .gl
            .as_ref()
            .expect("open resolves GL operations before use");
        // SAFETY: Image creation borrows the descriptor while frame retains its
        // lease. ReadPixels writes four bytes per pixel into this exact buffer
        // and completes the read before deleting the image and its attachment.
        unsafe {
            let image = (self.egl.create_image)(
                self.display,
                null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                null_mut(),
                attributes.as_ptr(),
            );
            if image.is_null() {
                self.release_current();
                return Err(unsupported(
                    "The selected EGL device could not import the frame's fourcc and modifier",
                ));
            }
            let mut texture = 0;
            let mut fbo = 0;
            (gl.gen_textures)(1, &mut texture);
            (gl.bind_texture)(GL_TEXTURE_2D, texture);
            (gl.image_target)(GL_TEXTURE_2D, image);
            (gl.gen_framebuffers)(1, &mut fbo);
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, fbo);
            (gl.attach)(
                GL_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                texture,
                0,
            );
            let status = (gl.framebuffer_status)(GL_FRAMEBUFFER);
            if status == GL_FRAMEBUFFER_COMPLETE {
                (gl.read_pixels)(
                    0,
                    0,
                    frame.width as i32,
                    frame.height as i32,
                    GL_RGBA,
                    GL_UNSIGNED_INT_2_10_10_10_REV,
                    pixels.as_mut_ptr().cast(),
                );
            }
            let error = (gl.error)();
            (gl.delete_framebuffers)(1, &fbo);
            (gl.delete_textures)(1, &texture);
            let result = if error == 0 && status == GL_FRAMEBUFFER_COMPLETE {
                Ok(())
            } else {
                self.release_current();
                self.read_external(image, frame, &mut pixels)
            };
            if (self.egl.destroy_image)(self.display, image) == 0 {
                self.warn_cleanup("EGL could not release the imported DMA-BUF image");
            }
            self.release_current();
            result?;
        }
        Ok(pixels)
    }

    fn read_external(
        &mut self,
        image: Handle,
        frame: &DmaBufFrame,
        pixels: &mut [u32],
    ) -> EncoderResult<()> {
        let renderer = self.external_renderer()?;
        let ten_bit = ten_bit_rgb(frame);
        // SAFETY: The image's lease stays owned by the caller and survives
        // the synchronous readback from this thread's private GLES context.
        unsafe {
            renderer.read(
                image,
                frame.width as i32,
                frame.height as i32,
                pixels,
                ten_bit,
            )
        }
    }

    fn external_renderer(&mut self) -> EncoderResult<&ExternalRenderer> {
        // SAFETY: This thread owns the private GLES context and its commands.
        unsafe {
            if (self.egl.bind_api)(EGL_OPENGL_ES_API) == 0 {
                return Err(unsupported("EGL cannot bind the external-image GLES API"));
            }
            if self.external_context.is_null() {
                self.external_context = (self.egl.create_context)(
                    self.display,
                    null_mut(),
                    null_mut(),
                    [EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE].as_ptr(),
                );
            }
            if self.external_context.is_null()
                || (self.egl.make_current)(
                    self.display,
                    null_mut(),
                    null_mut(),
                    self.external_context,
                ) == 0
            {
                return Err(unsupported(
                    "EGL cannot create an external-image rendering context",
                ));
            }
            if self.external.is_none() {
                self.external = Some(ExternalRenderer::load(self.get_proc)?);
            }
            Ok(self
                .external
                .as_ref()
                .expect("external renderer was initialized"))
        }
    }
}

/// An imported image and optional materialized texture. CUDA must finish and
/// unregister before this guard can release its references. When ownership of
/// submitted GPU work remains uncertain, the caller retires the entire device
/// and retains this guard's resources and the producer lease.
#[cfg(any(
    vibeshine_ffmpeg_cuda,
    all(feature = "native-nvenc", target_pointer_width = "64")
))]
pub(crate) struct GpuImage<'reader, 'frame> {
    reader: &'reader mut FrameReader,
    frame: &'frame DmaBufFrame,
    image: Handle,
    materialized: Option<RenderedTexture>,
    materialized_calibration: bool,
    exported: Handle,
    active: bool,
}

#[cfg(any(
    vibeshine_ffmpeg_cuda,
    all(feature = "native-nvenc", target_pointer_width = "64")
))]
impl GpuImage<'_, '_> {
    pub(crate) fn image(&self) -> Handle {
        self.image
    }

    /// Materialize unadjusted source pixels for CUDA's scaler and CRTC LUT.
    /// Keep 10-bit samples in RGBA16 and leave the owning EGL context current.
    pub(crate) fn materialize(&mut self) -> EncoderResult<u32> {
        self.materialize_rgb(ten_bit_rgb(self.frame), false)
    }

    /// TrueHDR takes source-resolution RGBA8 with the CRTC LUT applied.
    pub(crate) fn materialize_rgba8(&mut self) -> EncoderResult<u32> {
        self.materialize_rgb(false, self.frame.gamma_lut.is_some())
    }

    fn materialize_rgb(&mut self, ten_bit: bool, calibrated: bool) -> EncoderResult<u32> {
        let (format, storage) = if ten_bit {
            (GL_RGBA16, GL_UNSIGNED_SHORT)
        } else {
            (GL_RGBA8, GL_UNSIGNED_BYTE)
        };
        if let Some(texture) = &self.materialized {
            return if texture.format == format && self.materialized_calibration == calibrated {
                Ok(texture.name)
            } else {
                Err(invalid(
                    "The imported DMA-BUF already owns a different RGB target",
                ))
            };
        }
        self.active = true;
        self.reader.external_renderer()?;
        let cached = self.reader.gpu_texture.take();
        let renderer = self
            .reader
            .external
            .as_ref()
            .expect("the GLES renderer was initialized");
        // SAFETY: The renderer's context is current and the captured image
        // stays leased until the draw and GPU consumer finish.
        let texture = unsafe {
            renderer.render(
                self.image,
                [self.frame.width as i32, self.frame.height as i32],
                format,
                storage,
                cached,
                self.frame.gamma_lut.as_ref().filter(|_| calibrated),
            )
        }?;
        let name = texture.name;
        self.materialized = Some(texture);
        self.materialized_calibration = calibrated;
        Ok(name)
    }

    pub(crate) fn texture_image(&mut self) -> EncoderResult<Handle> {
        if self.exported.is_null() {
            let texture = match &self.materialized {
                Some(texture) => texture.name,
                None => self.materialize()?,
            };
            // SAFETY: The complete texture belongs to this guard and remains
            // live along with its context until the exported image is released.
            self.exported = unsafe {
                (self.reader.egl.create_image)(
                    self.reader.display,
                    self.reader.external_context,
                    EGL_GL_TEXTURE_2D_KHR,
                    texture as usize as Handle,
                    [EGL_IMAGE_PRESERVED_KHR, 1, EGL_NONE].as_ptr(),
                )
            };
            if self.exported.is_null() {
                return Err(unsupported(
                    "EGL could not export the materialized RGB texture",
                ));
            }
        }
        Ok(self.exported)
    }
}

#[cfg(any(
    vibeshine_ffmpeg_cuda,
    all(feature = "native-nvenc", target_pointer_width = "64")
))]
impl Drop for GpuImage<'_, '_> {
    fn drop(&mut self) {
        // SAFETY: The CUDA consumer has settled or never acquired this image.
        // Release the exported view before its backing texture.
        let export_retired = self.exported.is_null()
            || unsafe { (self.reader.egl.destroy_image)(self.reader.display, self.exported) != 0 };
        if let Some(texture) = self.materialized.take() {
            if export_retired {
                self.reader.gpu_texture = Some(texture);
            } else {
                // Retire this backing texture without reusing an unresolved EGL alias.
                drop(texture);
                self.reader
                    .warn_cleanup("EGL could not release the exported RGB texture");
            }
        }
        // SAFETY: The import holds the borrowed capture descriptor until here.
        unsafe {
            if (self.reader.egl.destroy_image)(self.reader.display, self.image) == 0 {
                self.reader
                    .warn_cleanup("EGL could not release the imported DMA-BUF image");
            }
        }
        if self.active {
            self.reader.release_current();
        }
    }
}

fn ten_bit_rgb(frame: &DmaBufFrame) -> bool {
    matches!(
        &frame.fourcc.to_le_bytes(),
        b"XR30" | b"AR30" | b"XB30" | b"AB30"
    )
}

impl Drop for FrameReader {
    fn drop(&mut self) {
        #[cfg(any(
            vibeshine_ffmpeg_cuda,
            all(feature = "native-nvenc", target_pointer_width = "64")
        ))]
        if let Some(renderer) = self.nvenc_p010.take() {
            if self.make_current() {
                drop(renderer);
                if let Some(gl) = &self.gl
                    && unsafe { (gl.error)() } != 0
                {
                    self.warn_cleanup("OpenGL could not release the NVENC P010 renderer");
                }
            } else {
                // The owning GL context releases these resources when it closes.
                std::mem::forget(renderer);
                self.warn_cleanup("EGL could not activate the NVENC P010 rendering context");
            }
        }
        #[cfg(vibeshine_ffmpeg_vaapi_dma)]
        if let Some(program) = self.vaapi_gamma.take() {
            match self.external_renderer() {
                Ok(renderer) => {
                    drop(program);
                    // SAFETY: This reader's GLES context owns the program.
                    if unsafe { (renderer.gl.error)() } != 0 {
                        self.warn_cleanup("GLES could not release the calibrated VA-API program");
                    }
                }
                Err(_) => {
                    std::mem::forget(program);
                    self.warn_cleanup(
                        "EGL could not activate the context to delete the VA-API program",
                    );
                }
            }
        }
        #[cfg(any(
            vibeshine_ffmpeg_cuda,
            all(feature = "native-nvenc", target_pointer_width = "64")
        ))]
        if let Some(texture) = self.gpu_texture.take() {
            match self.external_renderer() {
                Ok(renderer) => {
                    drop(texture);
                    // SAFETY: The private GLES context owns the resources just deleted.
                    if unsafe { (renderer.gl.error)() } != 0 {
                        self.warn_cleanup("GLES could not release the cached RGB texture");
                    }
                }
                Err(_) => {
                    // The GLES context below still owns these finished resources.
                    std::mem::forget(texture);
                    self.warn_cleanup(
                        "EGL could not activate the context to delete the RGB texture",
                    );
                }
            }
        }
        // SAFETY: This instance owns the context. The registry retains the
        // display until all contexts created by this reader are destroyed.
        unsafe {
            self.release_current();
            if !self.external_context.is_null()
                && (self.egl.destroy_context)(self.display, self.external_context) == 0
            {
                self.warn_cleanup("EGL could not release the external-image readback context");
            }
            if !self.context.is_null()
                && (self.egl.destroy_context)(self.display, self.context) == 0
            {
                self.warn_cleanup("EGL could not release the readback context");
            }
        }
        if !release_display(self.egl, self.display) {
            self.warn_cleanup("EGL could not release the readback display");
        }
    }
}

struct ExternalRenderer {
    gl: Gl,
    ext: ExternalGl,
    program: u32,
    gamma_size: i32,
    gamma: RefCell<GammaTexture>,
}

/// GLES3 guarantees a small integer texture. Packing the SDK's maximum
/// table into short rows avoids relying on a 16384-pixel texture limit.
#[derive(Default)]
struct GammaTexture {
    name: u32,
    ready: bool,
    uploaded: Option<GammaLut>,
}

struct RenderedTexture {
    name: u32,
    framebuffer: u32,
    dimensions: [i32; 2],
    format: i32,
    delete_texture: unsafe extern "C" fn(i32, *const u32),
    delete_framebuffer: unsafe extern "C" fn(i32, *const u32),
}

impl Drop for RenderedTexture {
    fn drop(&mut self) {
        // SAFETY: The owning EGL context is still current on this thread.
        unsafe {
            (self.delete_framebuffer)(1, &self.framebuffer);
            (self.delete_texture)(1, &self.name);
        }
    }
}

impl ExternalRenderer {
    unsafe fn load(get_proc: GetProcAddress) -> EncoderResult<Self> {
        // SAFETY: A private GLES 3 context is current. Sources are static,
        // nul-terminated shader strings with no user-supplied content.
        unsafe {
            let gl = Gl::load(get_proc)?;
            let ext = ExternalGl::load(get_proc)?;
            let compile = |stage, text: &CStr| {
                let shader = (ext.create_shader)(stage);
                (ext.shader_source)(shader, 1, &text.as_ptr(), std::ptr::null());
                (ext.compile_shader)(shader);
                shader
            };
            let vertex = compile(
                0x8b31,
                c"#version 300 es\nout highp vec2 uv;
                void main() {
                    vec2 corner = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2);
                    uv = corner;
                    gl_Position = vec4(2.0 * corner - 1.0, 0.0, 1.0);
                }",
            );
            let fragment_source = CString::new(format!(
                "#version 300 es\n#extension GL_OES_EGL_image_external_essl3 : require\n
                precision highp float;
                precision highp int;
                uniform samplerExternalOES image;
                in highp vec2 uv;
                out vec4 pixel;
                {}
                void main() {{
                    pixel = texture(image, uv);
                    pixel.rgb = apply_output_gamma(pixel.rgb);
                }}",
                gamma_shader::SOURCE,
            ))
            .expect("fixed gamma shader has no interior NUL");
            let fragment = compile(0x8b30, &fragment_source);
            let mut vertex_ok = 0;
            let mut fragment_ok = 0;
            (ext.shader_status)(vertex, 0x8b81, &mut vertex_ok);
            (ext.shader_status)(fragment, 0x8b81, &mut fragment_ok);
            let program = if vertex_ok != 0 && fragment_ok != 0 {
                let program = (ext.create_program)();
                (ext.attach_shader)(program, vertex);
                (ext.attach_shader)(program, fragment);
                (ext.link_program)(program);
                program
            } else {
                0
            };
            (ext.delete_shader)(vertex);
            (ext.delete_shader)(fragment);
            let mut linked = 0;
            if program != 0 {
                (ext.program_status)(program, 0x8b82, &mut linked);
            }
            if linked == 0 {
                if program != 0 {
                    (ext.delete_program)(program);
                }
                return Err(unsupported(
                    "GLES cannot compile the external DMA-BUF import shader",
                ));
            }
            (ext.use_program)(program);
            let source_image = (ext.uniform_location)(program, c"image".as_ptr());
            let gamma_rgb = (ext.uniform_location)(program, c"gamma_rgb".as_ptr());
            let gamma_size = (ext.uniform_location)(program, c"gamma_size".as_ptr());
            if source_image < 0 || gamma_rgb < 0 || gamma_size < 0 {
                (ext.delete_program)(program);
                return Err(unsupported(
                    "GLES could not bind the RGB import shader uniforms",
                ));
            }
            (ext.uniform_int)(source_image, 0);
            (ext.uniform_int)(gamma_rgb, 1);
            (ext.disable)(0x0bd0); // GL_DITHER
            Ok(Self {
                gl,
                ext,
                program,
                gamma_size,
                gamma: RefCell::new(GammaTexture::default()),
            })
        }
    }

    unsafe fn bind_gamma(&self, lut: Option<&GammaLut>) -> EncoderResult<i32> {
        let mut texture = self.gamma.borrow_mut();
        let update =
            !texture.ready || lut.is_some_and(|lut| Some(lut) != texture.uploaded.as_ref());
        let mut pixels = Vec::new();
        if update {
            let entries = lut.map_or(&[[0; 3]][..], GammaLut::entries);
            let capacity = entries.len().div_ceil(GAMMA_ROW_WIDTH) * GAMMA_ROW_WIDTH;
            pixels
                .try_reserve_exact(capacity)
                .map_err(|_| unavailable("The encoder could not allocate its gamma LUT upload"))?;
            pixels.extend(entries.iter().map(|&[r, g, b]| [r, g, b, 0]));
            pixels.resize(capacity, [0; 4]);
        }
        // SAFETY: This shader and its private texture belong to the active
        // GLES context. With RGBA16UI each row is already four-byte aligned.
        unsafe {
            let gl = &self.gl;
            let ext = &self.ext;
            (ext.active_texture)(GL_TEXTURE1);
            if texture.name == 0 {
                (gl.gen_textures)(1, &mut texture.name);
            }
            (gl.bind_texture)(GL_TEXTURE_2D, texture.name);
            if update && texture.name != 0 {
                for parameter in [0x2800, 0x2801] {
                    (ext.tex_parameter)(GL_TEXTURE_2D, parameter, 0x2600);
                }
                (ext.tex_image)(
                    GL_TEXTURE_2D,
                    0,
                    GL_RGBA16UI,
                    GAMMA_ROW_WIDTH as i32,
                    (pixels.len() / GAMMA_ROW_WIDTH) as i32,
                    0,
                    GL_RGBA_INTEGER,
                    GL_UNSIGNED_SHORT,
                    pixels.as_ptr().cast(),
                );
            }
            (ext.active_texture)(GL_TEXTURE0);
            if texture.name == 0 || (gl.error)() != 0 {
                texture.ready = false;
                return Err(unsupported("GLES could not bind the CRTC gamma LUT"));
            }
        }
        if update {
            texture.ready = true;
            texture.uploaded = lut.cloned();
        }
        Ok(lut.map_or(0, |lut| lut.entries().len() as i32))
    }

    unsafe fn render(
        &self,
        image: Handle,
        dimensions: [i32; 2],
        format: i32,
        storage: u32,
        target: Option<RenderedTexture>,
        gamma: Option<&GammaLut>,
    ) -> EncoderResult<RenderedTexture> {
        let [width, height] = dimensions;
        let mut source = 0;
        let mut target = target
            .filter(|target| target.dimensions == dimensions && target.format == format)
            .unwrap_or(RenderedTexture {
                name: 0,
                framebuffer: 0,
                dimensions,
                format,
                delete_texture: self.gl.delete_textures,
                delete_framebuffer: self.gl.delete_framebuffers,
            });
        // SAFETY: Both targets belong to the current GLES context. The draw
        // completes before releasing the borrowed input.
        let result = unsafe {
            let gl = &self.gl;
            let ext = &self.ext;
            let gamma_size = self.bind_gamma(gamma)?;
            (gl.gen_textures)(1, &mut source);
            (gl.bind_texture)(GL_TEXTURE_EXTERNAL_OES, source);
            for name in [0x2800, 0x2801] {
                // GL_TEXTURE_MAG_FILTER / GL_TEXTURE_MIN_FILTER
                (ext.tex_parameter)(GL_TEXTURE_EXTERNAL_OES, name, 0x2600); // GL_NEAREST
            }
            (gl.image_target)(GL_TEXTURE_EXTERNAL_OES, image);
            if target.name == 0 {
                (gl.gen_textures)(1, &mut target.name);
                (gl.bind_texture)(GL_TEXTURE_2D, target.name);
                for parameter in [0x2800, 0x2801] {
                    (ext.tex_parameter)(GL_TEXTURE_2D, parameter, 0x2600);
                }
                (ext.tex_image)(
                    GL_TEXTURE_2D,
                    0,
                    format,
                    width,
                    height,
                    0,
                    GL_RGBA,
                    storage,
                    std::ptr::null(),
                );
                (gl.gen_framebuffers)(1, &mut target.framebuffer);
                (gl.bind_framebuffer)(GL_FRAMEBUFFER, target.framebuffer);
                (gl.attach)(
                    GL_FRAMEBUFFER,
                    GL_COLOR_ATTACHMENT0,
                    GL_TEXTURE_2D,
                    target.name,
                    0,
                );
            } else {
                (gl.bind_framebuffer)(GL_FRAMEBUFFER, target.framebuffer);
            }
            let status = (gl.framebuffer_status)(GL_FRAMEBUFFER);
            let first_error = (gl.error)();
            if status == GL_FRAMEBUFFER_COMPLETE && first_error == 0 {
                (ext.viewport)(0, 0, width, height);
                (ext.use_program)(self.program);
                (ext.uniform_int)(self.gamma_size, gamma_size);
                (ext.draw)(0x0004, 0, 3); // GL_TRIANGLES
                (ext.finish)();
            }
            let error = (gl.error)();
            (gl.delete_textures)(1, &source);
            (status, first_error | error)
        };
        if result != (GL_FRAMEBUFFER_COMPLETE, 0) {
            return Err(unsupported(
                "GLES cannot sample the external DMA-BUF image into the RGB texture",
            ));
        }
        Ok(target)
    }

    unsafe fn read(
        &self,
        image: Handle,
        width: i32,
        height: i32,
        pixels: &mut [u32],
        ten_bit: bool,
    ) -> EncoderResult<()> {
        let (format, storage) = if ten_bit {
            (GL_RGB10_A2, GL_UNSIGNED_INT_2_10_10_10_REV)
        } else {
            (GL_RGBA8, GL_UNSIGNED_BYTE)
        };
        // SAFETY: The draw uses the current GLES context. ReadPixels writes
        // four bytes per pixel into the checked, owned output buffer.
        unsafe {
            let _target = self.render(image, [width, height], format, storage, None, None)?;
            (self.gl.read_pixels)(
                0,
                0,
                width,
                height,
                GL_RGBA,
                storage,
                pixels.as_mut_ptr().cast(),
            );
            if (self.gl.error)() != 0 {
                return Err(unsupported("GLES cannot read the rendered DMA-BUF image"));
            }
        }
        if !ten_bit {
            for pixel in pixels {
                let [r, g, b, _] = pixel.to_ne_bytes();
                let expand = |sample: u8| (u32::from(sample) << 2) | (u32::from(sample) >> 6);
                *pixel = expand(r) | (expand(g) << 10) | (expand(b) << 20);
            }
        }
        Ok(())
    }
}

unsafe fn query_render_device(egl: &Egl, node: &Path) -> EncoderResult<Handle> {
    let mut devices = [null_mut(); 32];
    let mut count = 0;
    // SAFETY: The device array has the exact capacity passed to EGL, and
    // each returned string belongs to the initialized vendor.
    unsafe {
        if (egl.query_devices)(devices.len() as i32, devices.as_mut_ptr(), &mut count) == 0 {
            return Err(unavailable(
                "EGL could not enumerate devices for DMA-BUF import",
            ));
        }
        devices
            .into_iter()
            .take(count.max(0) as usize)
            .find(|device| {
                let name = (egl.query_device_string)(*device, EGL_DRM_RENDER_NODE_FILE_EXT);
                !name.is_null() && CStr::from_ptr(name).to_bytes() == node.as_os_str().as_bytes()
            })
            .ok_or_else(|| unavailable("EGL does not expose the exact selected DRM render node"))
    }
}

fn image_attributes(frame: &DmaBufFrame, modifiers: bool) -> EncoderResult<Vec<i32>> {
    checked_pixels(frame.width, frame.height)?;
    let [plane] = frame.planes.as_slice() else {
        return Err(unsupported(
            "EGL readback requires one packed RGB DMA-BUF plane",
        ));
    };
    if !matches!(
        &frame.fourcc.to_le_bytes(),
        b"XR24" | b"AR24" | b"XB24" | b"AB24" | b"XR30" | b"AR30" | b"XB30" | b"AB30"
    ) {
        return Err(unsupported(
            "EGL readback does not support this DMA-BUF pixel format",
        ));
    }
    let offset =
        i32::try_from(plane.offset).map_err(|_| invalid("DMA-BUF offset exceeds EGL limits"))?;
    let pitch =
        i32::try_from(plane.pitch).map_err(|_| invalid("DMA-BUF pitch exceeds EGL limits"))?;
    if plane.pitch < frame.width * 4 {
        return Err(invalid(
            "DMA-BUF row pitch is shorter than its packed RGB pixels",
        ));
    }
    let mut attributes = vec![
        EGL_WIDTH,
        frame.width as i32,
        EGL_HEIGHT,
        frame.height as i32,
        EGL_LINUX_DRM_FOURCC_EXT,
        frame.fourcc as i32,
        EGL_DMA_BUF_PLANE0_FD_EXT,
        plane.dma_buf.as_raw_fd(),
        EGL_DMA_BUF_PLANE0_OFFSET_EXT,
        offset,
        EGL_DMA_BUF_PLANE0_PITCH_EXT,
        pitch,
    ];
    if frame.modifier != DRM_FORMAT_MOD_INVALID {
        if modifiers {
            attributes.extend([
                EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
                frame.modifier as i32,
                EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
                (frame.modifier >> 32) as i32,
            ]);
        } else if frame.modifier != 0 {
            return Err(unsupported(
                "This EGL device cannot preserve the explicit DMA-BUF modifier",
            ));
        }
    }
    attributes.push(EGL_NONE);
    Ok(attributes)
}

fn checked_pixels(width: u32, height: u32) -> EncoderResult<usize> {
    if !(1..=8192).contains(&width) || !(1..=8192).contains(&height) {
        return Err(invalid(
            "EGL frame dimensions are outside the readback limits",
        ));
    }
    Ok((width * height) as usize)
}

fn zeroed_buffer<T: Copy + Default>(length: usize) -> EncoderResult<Vec<T>> {
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(length)
        .map_err(|_| unavailable("The encoder could not allocate its DMA-BUF readback buffer"))?;
    buffer.resize(length, T::default());
    Ok(buffer)
}

/// A readable sync-file can represent a failed producer fence. Check both
/// the descriptor type and its final status before accessing the DMA-BUF.
pub(crate) fn require_sync_file_success(fence: BorrowedFd<'_>) -> EncoderResult<()> {
    use rustix::ioctl::{Updater, ioctl, opcode};

    // Linux UAPI `struct sync_file_info`; requesting zero fence details still
    // returns the aggregate status for the sync-file.
    #[repr(C)]
    #[derive(Default)]
    struct SyncFileInfo {
        name: [u8; 32],
        status: i32,
        flags: u32,
        num_fences: u32,
        pad: u32,
        sync_fence_info: u64,
    }
    const _: () = assert!(std::mem::size_of::<SyncFileInfo>() == 56);
    const FILE_INFO: rustix::ioctl::Opcode = opcode::read_write::<SyncFileInfo>(b'>', 4);
    let mut info = SyncFileInfo::default();
    // SAFETY: the owned descriptor remains live for this ioctl; the kernel
    // writes the fixed Linux sync-file info ABI into the initialized buffer.
    unsafe { ioctl(fence, Updater::<FILE_INFO, _>::new(&mut info)) }.map_err(|_| {
        EncoderError::new(
            EncoderErrorKind::Failed,
            "The DMA-BUF acquire fence is not a valid sync file",
        )
    })?;
    require_completed_sync_status(info.status)
}

fn require_completed_sync_status(status: i32) -> EncoderResult<()> {
    if status == 1 {
        Ok(())
    } else {
        Err(EncoderError::new(
            EncoderErrorKind::Failed,
            "The DMA-BUF acquire sync file did not complete successfully",
        ))
    }
}

/// Check the producer's fences before handing a frame to an encoder. A fence
/// failure affects this particular capture frame, not the availability of the
/// encoder route. The caller returns the unread frame as Busy for a bounded
/// retry and may drop it when its frame deadline expires.
#[derive(Default)]
pub(crate) struct AcquireFenceReadiness {
    unready: Option<Decision>,
}

impl AcquireFenceReadiness {
    pub(crate) fn ready(
        &mut self,
        frame: &DmaBufFrame,
        logger: &Logger,
        decision: &mut Decision,
    ) -> bool {
        let deadline = Instant::now() + Duration::from_millis(50);
        let result = frame
            .planes
            .iter()
            .filter_map(|plane| plane.acquire_fence.as_ref())
            .try_for_each(|fence| {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(EncoderError::new(
                        EncoderErrorKind::Failed,
                        "The DMA-BUF acquire fences missed the frame deadline",
                    ));
                }
                wait_fence(fence.as_fd(), remaining)
            });
        match result {
            Ok(()) => {
                self.unready = None;
                true
            }
            Err(error) => {
                *decision = self.unready.get_or_insert_with(|| {
                    Decision::explained(
                        logger,
                        error.warning(
                            "encoder.acquire_fence",
                            FailureAction::Degrade,
                            "A captured frame is not ready for encoding",
                            "The encoder leaves this frame unread; it can be retried or dropped at its deadline.",
                        ),
                    )
                }).clone();
                false
            }
        }
    }
}

fn wait_fence(fence: BorrowedFd<'_>, timeout: Duration) -> EncoderResult<()> {
    let deadline = Instant::now() + timeout;
    let mut pollfd = libc::pollfd {
        fd: fence.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        // SAFETY: poll receives a single initialized pollfd for a live descriptor.
        let ready = unsafe { libc::poll(&mut pollfd, 1, remaining.as_millis().max(1) as i32) };
        if ready > 0
            && pollfd.revents & (libc::POLLERR | libc::POLLNVAL | libc::POLLHUP) == 0
            && pollfd.revents & libc::POLLIN != 0
        {
            return require_sync_file_success(fence);
        }
        if ready < 0
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            && Instant::now() < deadline
        {
            continue;
        }
        return Err(EncoderError::new(
            EncoderErrorKind::Failed,
            "The DMA-BUF acquire fence failed or missed its read deadline",
        ));
    }
}

impl FrameReader {
    #[cfg(feature = "ffmpeg")]
    pub(crate) fn read(
        &mut self,
        frame: &DmaBufFrame,
        config: &EncoderConfig,
    ) -> EncoderResult<CpuFrame> {
        self.read_converted(frame, config, frame.gamma_lut.as_ref())
    }

    #[cfg(feature = "ffmpeg")]
    pub(crate) fn read_without_display_gamma(
        &mut self,
        frame: &DmaBufFrame,
        config: &EncoderConfig,
    ) -> EncoderResult<CpuFrame> {
        self.read_converted(frame, config, None)
    }

    #[cfg(feature = "ffmpeg")]
    fn read_converted(
        &mut self,
        frame: &DmaBufFrame,
        config: &EncoderConfig,
        gamma_lut: Option<&vibeshine_sdk::stream::dmabuf::GammaLut>,
    ) -> EncoderResult<CpuFrame> {
        if matches!(frame.color, FrameColor::Bt2020Pq(_))
            != (config.color.space == ColorSpace::Bt2020Pq)
        {
            return Err(unsupported(
                "DMA-BUF readback cannot convert between HDR and SDR transfer functions",
            ));
        }
        let pixels = self.read_rgb(frame)?;
        convert(&pixels, frame, config, None, gamma_lut, false)
    }

    #[cfg(any(
        vibeshine_ffmpeg_cuda,
        all(feature = "native-nvenc", target_pointer_width = "64")
    ))]
    pub(crate) fn read_for_nvenc(
        &mut self,
        frame: &DmaBufFrame,
        config: &EncoderConfig,
        neutral_white_nits: Option<f32>,
    ) -> EncoderResult<CpuFrame> {
        if let Some(white_nits) = neutral_white_nits {
            if frame.color != FrameColor::Srgb
                || config.color.space != ColorSpace::Bt2020Pq
                || config.bit_depth != BitDepth::Ten
                || !(100.0..=200.0).contains(&white_nits)
            {
                return Err(unsupported(
                    "The neutral HDR route requires sRGB input and negotiated 10-bit BT.2020 PQ",
                ));
            }
        } else if matches!(frame.color, FrameColor::Bt2020Pq(_))
            != (config.color.space == ColorSpace::Bt2020Pq)
        {
            return Err(unsupported(
                "DMA-BUF readback cannot convert between HDR and SDR transfer functions",
            ));
        }
        let pixels = self.read_rgb(frame)?;
        convert(
            &pixels,
            frame,
            config,
            neutral_white_nits,
            frame.gamma_lut.as_ref(),
            true,
        )
    }
}

fn convert(
    pixels: &[u32],
    frame: &DmaBufFrame,
    config: &EncoderConfig,
    neutral_white_nits: Option<f32>,
    gamma_lut: Option<&GammaLut>,
    native_nvenc_geometry: bool,
) -> EncoderResult<CpuFrame> {
    use vibeshine_sdk::encoder::{CpuPlane, PixelFormat};

    let count = checked_pixels(config.width, config.height)?;
    if checked_pixels(frame.width, frame.height)? != pixels.len() {
        return Err(invalid("Readback pixels do not match DMA-BUF dimensions"));
    }
    let subsampled = config.chroma == Chroma::Yuv420;
    if subsampled && (!config.width.is_multiple_of(2) || !config.height.is_multiple_of(2)) {
        return Err(invalid("4:2:0 readback output requires even dimensions"));
    }
    let ten_bit = config.bit_depth == BitDepth::Ten;
    let p010_matrix = (native_nvenc_geometry && subsampled && ten_bit)
        .then(|| canary_p010_matrix(config.color.space, config.color.range));
    let sample_bytes = if ten_bit { 2 } else { 1 };
    let (format, cbcr_count) = match (subsampled, ten_bit) {
        (true, false) => (PixelFormat::Nv12, count / 2),
        (true, true) => (PixelFormat::P010, count / 2),
        (false, false) => (PixelFormat::I444, count * 2),
        (false, true) => (PixelFormat::I444P10, count * 2),
    };
    let y_size = count * sample_bytes;
    let mut bytes = zeroed_buffer((count + cbcr_count) * sample_bytes)?;
    let stride = config.width as usize * sample_bytes;
    let mut planes = vec![
        CpuPlane { offset: 0, stride },
        CpuPlane {
            offset: y_size,
            stride,
        },
    ];
    if !subsampled {
        planes.push(CpuPlane {
            offset: y_size * 2,
            stride,
        });
    }

    let (red_weight, blue_weight) = match config.color.space {
        ColorSpace::Srgb | ColorSpace::Bt709 => (0.2126, 0.0722),
        ColorSpace::Bt601 => (0.299, 0.114),
        ColorSpace::Bt2020 | ColorSpace::Bt2020Pq => (0.2627, 0.0593),
    };
    let green_weight = 1.0 - red_weight - blue_weight;
    let (y_offset, y_range, uv_offset, uv_range) = match (config.color.range, ten_bit) {
        (ColorRange::Limited, false) => (16.0, 219.0, 128.0, 224.0),
        (ColorRange::Limited, true) => (64.0, 876.0, 512.0, 896.0),
        (ColorRange::Full, false) => (0.0, 255.0, 128.0, 255.0),
        (ColorRange::Full, true) => (0.0, 1023.0, 512.0, 1023.0),
    };
    let width = config.width as usize;
    let height = config.height as usize;
    let source_width = frame.width as usize;
    let source_height = frame.height as usize;
    let (fitted_width, fitted_height) = if width * source_height <= height * source_width {
        (width, (width * source_height / source_width).max(1))
    } else {
        ((height * source_width / source_height).max(1), height)
    };
    let left = (width - fitted_width) / 2;
    let top = (height - fitted_height) / 2;
    let raw = |x: usize, y: usize| {
        let packed = pixels[y * source_width + x];
        [
            (packed & 1023) as f32 / 1023.0,
            ((packed >> 10) & 1023) as f32 / 1023.0,
            ((packed >> 20) & 1023) as f32 / 1023.0,
        ]
    };
    let calibrated = |rgb: [f32; 3]| {
        gamma_lut.map_or(rgb, |table| {
            table
                .sample(rgb.map(|component| (component * 65535.0).round() as u16))
                .map(|component| f32::from(component) / 65535.0)
        })
    };
    let matrix = |[red, green, blue]: [f32; 3]| {
        let luma = red_weight * red + green_weight * green + blue_weight * blue;
        (
            luma,
            (blue - luma) / (2.0 * (1.0 - blue_weight)),
            (red - luma) / (2.0 * (1.0 - red_weight)),
        )
    };
    let yuv = |x: usize, y: usize| {
        if !(left..left + fitted_width).contains(&x) || !(top..top + fitted_height).contains(&y) {
            return (0.0, 0.0, 0.0);
        }
        let source_x = (x - left) * source_width / fitted_width;
        let source_y = (y - top) * source_height / fitted_height;
        let rgb = calibrated(raw(source_x, source_y));
        matrix(neutral_white_nits.map_or(rgb, |nits| srgb_to_pq(rgb, nits)))
    };
    let mut store = |sample: usize, value: f32| {
        if p010_matrix.is_some() {
            let packed = canary_nvenc_p010_word(value);
            bytes[sample * 2..sample * 2 + 2].copy_from_slice(&packed.to_le_bytes());
            return;
        }
        let rounded = value
            .round()
            .clamp(0.0, if ten_bit { 1023.0 } else { 255.0 }) as u16;
        if ten_bit {
            let packed = if subsampled { rounded << 6 } else { rounded };
            bytes[sample * 2..sample * 2 + 2].copy_from_slice(&packed.to_le_bytes());
        } else {
            bytes[sample] = rounded as u8;
        }
    };
    if native_nvenc_geometry {
        let source = [source_width, source_height];
        let output = [width, height];
        let viewport = nvenc_viewport(source, output);
        let codes = |rgb: [f32; 3]| {
            if let Some(rows) = p010_matrix {
                rows.map(|[r, g, b, offset]| rgb[0] * r + rgb[1] * g + rgb[2] * b + offset)
            } else {
                let (luma, cb, cr) = matrix(rgb);
                [
                    y_offset + luma * y_range,
                    uv_offset + cb * uv_range,
                    uv_offset + cr * uv_range,
                ]
            }
        };
        let uv_clear = if p010_matrix.is_some() {
            0.5
        } else {
            uv_offset
        };
        // Canary's TrueHDR fallback grades and quantizes the complete source
        // before the viewport resize. The ordinary path grades sampled RGB.
        let source_pixel = |x, y| {
            let rgb = raw(x, y);
            neutral_white_nits.map_or(rgb, |nits| srgb_to_pq(calibrated(rgb), nits))
        };
        let lookup = |u, v| {
            let rgb = bilinear_rgb(source, [u, v], source_pixel);
            if neutral_white_nits.is_some() {
                rgb
            } else {
                calibrated(rgb)
            }
        };
        for y in 0..height {
            for x in 0..width {
                let sample = y * width + x;
                let Some([u, v]) = viewport.coordinates(x, y) else {
                    // The fitted viewport leaves the target's raw clear values.
                    store(sample, 0.0);
                    if !subsampled {
                        store(count + sample, uv_offset);
                        store(count * 2 + sample, uv_offset);
                    }
                    continue;
                };
                let [luma, cb, cr] = codes(lookup(u, v));
                store(sample, luma);
                if !subsampled {
                    store(count + sample, cb);
                    store(count * 2 + sample, cr);
                }
            }
        }
        if subsampled {
            let chroma = viewport.chroma();
            for y in 0..height / 2 {
                for x in 0..width / 2 {
                    let index = count + y * width + x * 2;
                    let (cb, cr) =
                        chroma
                            .coordinates(x, y)
                            .map_or((uv_clear, uv_clear), |[u, v]| {
                                let left = lookup(u - 1.0 / viewport.width as f32, v);
                                let right = lookup(u, v);
                                let rgb = std::array::from_fn(|i| (left[i] + right[i]) * 0.5);
                                let [_, cb, cr] = codes(rgb);
                                (cb, cr)
                            });
                    store(index, cb);
                    store(index + 1, cr);
                }
            }
        }
    } else if subsampled {
        for y in (0..height).step_by(2) {
            for x in (0..width).step_by(2) {
                let mut cb = 0.0;
                let mut cr = 0.0;
                for dy in 0..2 {
                    for dx in 0..2 {
                        let (luma, u, v) = yuv(x + dx, y + dy);
                        store((y + dy) * width + x + dx, y_offset + luma * y_range);
                        cb += u;
                        cr += v;
                    }
                }
                let uv = count + y / 2 * width + x;
                store(uv, uv_offset + cb * uv_range / 4.0);
                store(uv + 1, uv_offset + cr * uv_range / 4.0);
            }
        }
    } else {
        for y in 0..height {
            for x in 0..width {
                let sample = y * width + x;
                let (luma, cb, cr) = yuv(x, y);
                store(sample, y_offset + luma * y_range);
                store(count + sample, uv_offset + cb * uv_range);
                store(count * 2 + sample, uv_offset + cr * uv_range);
            }
        }
    }
    Ok(CpuFrame {
        width: config.width,
        height: config.height,
        format,
        color: Some(config.color),
        sequence: frame.sequence,
        timestamp_ns: frame.timestamp_ns,
        bytes,
        planes,
    })
}

pub(crate) fn canary_p010_matrix(space: ColorSpace, range: ColorRange) -> [[f32; 4]; 3] {
    let (red, blue) = match space {
        ColorSpace::Srgb | ColorSpace::Bt709 => (0.2126_f64, 0.0722_f64),
        ColorSpace::Bt601 => (0.299, 0.114),
        ColorSpace::Bt2020 | ColorSpace::Bt2020Pq => (0.2627, 0.0593),
    };
    let green = 1.0 - red - blue;
    let (y_scale, y_offset, uv_scale) = match range {
        ColorRange::Limited => (876.0 / 1023.0, 64.0 / 1023.0, 896.0 / 1023.0),
        ColorRange::Full => (1.0, 0.0, 1.0),
    };
    let uv_offset = 512.0 / 1023.0;
    // Canary calculates the UNORM coefficients in double precision before
    // uploading them as floats to the shader.
    [
        [red * y_scale, green * y_scale, blue * y_scale, y_offset],
        [
            -0.5 * red / (1.0 - blue) * uv_scale,
            -0.5 * green / (1.0 - blue) * uv_scale,
            0.5 * uv_scale,
            uv_offset,
        ],
        [
            0.5 * uv_scale,
            -0.5 * green / (1.0 - red) * uv_scale,
            -0.5 * blue / (1.0 - red) * uv_scale,
            uv_offset,
        ],
    ]
    .map(|row| row.map(|coefficient| coefficient as f32))
}

fn canary_nvenc_p010_word(value: f32) -> u16 {
    // NVIDIA's R16/RG16 draw output truncates to 20 fractional bits and
    // rounds to UNORM16 with half ties down. NVENC consumes the high ten bits.
    let fixed = (value.clamp(0.0, 1.0) * (1 << 20) as f32) as u64;
    let unorm16 = ((fixed * 65535 + ((1 << 19) - 1)) >> 20) as u16;
    unorm16 & 0xffc0
}

struct Viewport {
    left: usize,
    top: usize,
    width: usize,
    height: usize,
}

impl Viewport {
    fn chroma(&self) -> Self {
        Self {
            left: self.left / 2,
            top: self.top / 2,
            width: self.width / 2,
            height: self.height / 2,
        }
    }

    fn coordinates(&self, x: usize, y: usize) -> Option<[f32; 2]> {
        if !(self.left..self.left + self.width).contains(&x)
            || !(self.top..self.top + self.height).contains(&y)
        {
            return None;
        }
        Some([
            ((x - self.left) as f32 + 0.5) / self.width as f32,
            ((y - self.top) as f32 + 0.5) / self.height as f32,
        ])
    }
}

fn nvenc_viewport(source: [usize; 2], output: [usize; 2]) -> Viewport {
    let [sw, sh] = source.map(|v| v as f32);
    let [ow, oh] = output.map(|v| v as f32);
    let scale = (ow / sw).min(oh / sh);
    let width = sw * scale;
    let height = sh * scale;
    Viewport {
        left: ((ow - width) * 0.5) as usize,
        top: ((oh - height) * 0.5) as usize,
        width: width as usize,
        height: height as usize,
    }
}

fn bilinear_rgb(
    extent: [usize; 2],
    normalized: [f32; 2],
    source: impl Fn(usize, usize) -> [f32; 3],
) -> [f32; 3] {
    let point = std::array::from_fn::<_, 2, _>(|i| {
        (normalized[i] * extent[i] as f32 - 0.5).clamp(0.0, (extent[i] - 1) as f32)
    });
    let [x, y] = point.map(|v| v.floor() as usize);
    let right = (x + 1).min(extent[0] - 1);
    let bottom = (y + 1).min(extent[1] - 1);
    let dx = point[0] - x as f32;
    let dy = point[1] - y as f32;
    let top_left = source(x, y);
    let top_right = source(right, y);
    let bottom_left = source(x, bottom);
    let bottom_right = source(right, bottom);
    std::array::from_fn(|i| {
        let top = top_left[i] + (top_right[i] - top_left[i]) * dx;
        let bottom = bottom_left[i] + (bottom_right[i] - bottom_left[i]) * dx;
        top + (bottom - top) * dy
    })
}

fn srgb_to_pq(rgb: [f32; 3], white_nits: f32) -> [f32; 3] {
    // Neutral transfer matches Canary's Linux TrueHDR fallback shader.
    let [r, g, b] = rgb.map(|sample| {
        if sample <= 0.04045 {
            sample / 12.92
        } else {
            ((sample + 0.055) / 1.055).powf(2.4)
        }
    });
    [
        0.627_404 * r + 0.329_283 * g + 0.043_313 * b,
        0.069_097 * r + 0.919_540 * g + 0.011_362 * b,
        0.016_391 * r + 0.088_013 * g + 0.895_595 * b,
    ]
    .map(|sample| {
        let p = (sample.max(0.0) * white_nits / 10000.0).powf(2610.0 / 16384.0);
        let encoded = ((3424.0 / 4096.0 + (2413.0 / 128.0) * p) / (1.0 + (2392.0 / 128.0) * p))
            .powf(2523.0 / 32.0);
        (encoded * 1023.0).round() / 1023.0
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::AsFd;
    use vibeshine_sdk::encoder::{Codec, FrameKind, FrameRate, PixelFormat};
    use vibeshine_sdk::stream::dmabuf::DmaBufPlane;

    fn frame(modifier: u64) -> DmaBufFrame {
        DmaBufFrame {
            width: 2,
            height: 2,
            fourcc: u32::from_le_bytes(*b"XR24"),
            modifier,
            sequence: 8,
            timestamp_ns: 256,
            color: FrameColor::Srgb,
            gamma_lut: None,
            planes: vec![DmaBufPlane {
                dma_buf: File::open("/dev/zero").unwrap().into(),
                acquire_fence: None,
                pitch: 16,
                offset: 64,
            }],
        }
    }

    fn config() -> EncoderConfig {
        EncoderConfig::new(
            Codec::H264,
            2,
            2,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            500_000,
            FrameKind::DmaBuf,
        )
    }

    #[test]
    fn image_handoff_keeps_pitch_offset_and_modifier() {
        let frame = frame(0xabcd_ef01_2345_6789);
        assert!(image_attributes(&frame, false).is_err());
        let attributes = image_attributes(&frame, true).unwrap();
        assert!(
            attributes
                .windows(2)
                .any(|pair| pair == [EGL_DMA_BUF_PLANE0_PITCH_EXT, 16])
        );
        assert!(
            attributes
                .windows(2)
                .any(|pair| pair == [EGL_DMA_BUF_PLANE0_OFFSET_EXT, 64])
        );
        assert!(
            attributes
                .windows(2)
                .any(|pair| pair == [EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT, 0x2345_6789])
        );
        assert!(
            attributes
                .windows(2)
                .any(|pair| pair == [EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT, 0xabcd_ef01u32 as i32])
        );
    }

    #[test]
    fn conversion_preserves_timing_and_output_range() {
        let frame = frame(0);
        let mut config = config();
        config.color.range = ColorRange::Limited;
        let pixels = [0, 0x3fff_ffff, 0, 0x3fff_ffff];
        let output = convert(&pixels, &frame, &config, None, None, false).unwrap();
        assert_eq!(output.format, PixelFormat::Nv12);
        assert_eq!(output.bytes, [16, 235, 16, 235, 128, 128]);
        assert_eq!(output.sequence, frame.sequence);
        assert_eq!(output.timestamp_ns, frame.timestamp_ns);
        assert_eq!(output.planes[1].offset, 4);
        config.bit_depth = BitDepth::Ten;
        let output = convert(&pixels, &frame, &config, None, None, false).unwrap();
        assert_eq!(output.format, PixelFormat::P010);
        assert_eq!(output.bytes, [0, 16, 0, 235, 0, 16, 0, 235, 0, 128, 0, 128]);
    }

    #[test]
    fn neutral_hdr_maps_srgb_white_to_the_requested_pq_level() {
        let frame = frame(0);
        let mut config = config();
        config.color.space = ColorSpace::Bt2020Pq;
        config.color.range = ColorRange::Limited;
        config.bit_depth = BitDepth::Ten;
        let pixels = [0, 0x3fff_ffff, 0, 0x3fff_ffff];
        let sample = |nits| {
            let planes = convert(&pixels, &frame, &config, Some(nits), None, false).unwrap();
            let code = |offset| {
                u16::from_le_bytes(planes.bytes[offset..offset + 2].try_into().unwrap()) >> 6
            };
            (code(0), code(2))
        };
        assert_eq!(sample(100.0), (64, 509));
        assert_eq!(sample(200.0), (64, 571));
    }

    #[test]
    fn capture_gamma_applies_before_yuv_matrix_and_neutral_hdr_transfer() {
        use vibeshine_sdk::stream::dmabuf::{GammaLut, GammaLutSource};
        let mut frame = frame(0);
        frame.gamma_lut = GammaLut::new(
            GammaLutSource {
                drm_card: 0,
                crtc_id: 7,
                blob_id: 13,
            },
            vec![[0; 3], [u16::MAX, 0, 0]],
        );
        let pixels = [0, 0x3fff_ffff, 0, 0x3fff_ffff];
        let mut config = config();
        config.color.range = ColorRange::Limited;
        let sdr = convert(
            &pixels,
            &frame,
            &config,
            None,
            frame.gamma_lut.as_ref(),
            false,
        )
        .unwrap();
        assert_eq!(&sdr.bytes[..4], &[16, 63, 16, 63]);
        config.color.space = ColorSpace::Bt2020Pq;
        config.bit_depth = BitDepth::Ten;
        let hdr = convert(
            &pixels,
            &frame,
            &config,
            Some(100.0),
            frame.gamma_lut.as_ref(),
            false,
        )
        .unwrap();
        assert_eq!(&hdr.bytes[..8], &[0, 16, 64, 85, 0, 16, 64, 85]);
    }

    #[test]
    fn nvenc_staging_matches_canary_lut_order_and_chroma_viewport() {
        use vibeshine_sdk::stream::dmabuf::GammaLutSource;
        let mut frame = frame(0);
        frame.gamma_lut = GammaLut::new(
            GammaLutSource {
                drm_card: 0,
                crtc_id: 2,
                blob_id: 3,
            },
            vec![[0; 3], [0; 3], [u16::MAX; 3]],
        );
        let mut config = config();
        config.width = 10;
        config.height = 6;
        let pixels = [0, 0x3fff_ffff, 0, 0x3fff_ffff];
        let scaled = convert(
            &pixels,
            &frame,
            &config,
            None,
            frame.gamma_lut.as_ref(),
            true,
        )
        .unwrap();
        assert_eq!(&scaled.bytes[..10], &[0, 0, 16, 16, 16, 89, 235, 235, 0, 0]);

        config.width = 2;
        config.height = 2;
        let pixels = [1023, 1023 << 20, 1023, 1023 << 20];
        let chroma = convert(&pixels, &frame, &config, None, None, true).unwrap();
        assert_eq!(&chroma.bytes[4..], &[137, 209]);

        let odd = nvenc_viewport([5, 3], [8, 6]);
        assert_eq!((odd.width, odd.height, odd.top), (8, 4, 0));
        assert_eq!((odd.chroma().width, odd.chroma().height), (4, 2));
    }

    #[test]
    fn nvenc_p010_staging_uses_the_nvidia_unorm16_high_bits() {
        let frame = frame(0);
        let mut config = config();
        config.bit_depth = BitDepth::Ten;
        config.width = 4;
        let encode = |config: &EncoderConfig, pixel, nits| {
            let converted = convert(&[pixel; 4], &frame, config, nits, None, true).unwrap();
            assert_eq!(converted.format, PixelFormat::P010);
            std::array::from_fn::<_, 12, _>(|i| {
                let word = u16::from_le_bytes(converted.bytes.as_chunks::<2>().0[i]);
                assert_eq!(word & 63, 0);
                word >> 6
            })
        };
        assert_eq!(
            encode(&config, 125, None),
            [0, 86, 86, 0, 0, 86, 86, 0, 499, 567, 511, 511],
        );
        config.color.range = ColorRange::Full;
        let gray = |value: u32| value | value << 10 | value << 20;
        assert_eq!(
            encode(&config, gray(511), None),
            [0, 511, 511, 0, 0, 511, 511, 0, 512, 512, 511, 511],
        );
        config.color.range = ColorRange::Limited;
        config.color.space = ColorSpace::Bt2020Pq;
        assert_eq!(
            encode(&config, gray(514), Some(100.0)),
            [0, 382, 382, 0, 0, 382, 382, 0, 512, 512, 511, 511],
        );
        assert_eq!(canary_nvenc_p010_word(-0.1), 0);
        assert_eq!(canary_nvenc_p010_word(0.5), 511 << 6);
        assert_eq!(canary_nvenc_p010_word(512.0 / 1023.0), 512 << 6);
        assert_eq!(canary_nvenc_p010_word(1.1), 1023 << 6);
    }

    #[test]
    fn fence_wait_rejects_timeout_and_readable_non_sync_files() {
        let (read, mut write) = std::io::pipe().unwrap();
        assert!(wait_fence(read.as_fd(), Duration::from_millis(1)).is_err());
        write.write_all(&[1]).unwrap();
        assert!(wait_fence(read.as_fd(), Duration::from_millis(1)).is_err());
    }

    #[test]
    fn sync_file_requires_successful_completion_status() {
        assert!(require_completed_sync_status(1).is_ok());
        for status in [0, -1, -5, 2] {
            assert!(require_completed_sync_status(status).is_err());
        }
    }

    #[test]
    fn unavailable_frame_fence_warns_once_without_consuming_frame() {
        use std::sync::{Arc, Mutex};
        use vibeshine_sdk::logging::Diagnostic;
        use vibeshine_sdk::outcome::Disposition;

        let records = Arc::new(Mutex::new(Vec::new()));
        let logger = Logger::with_diagnostics({
            let records = Arc::clone(&records);
            move |diagnostic| {
                if let Diagnostic::Warning(warning) = diagnostic {
                    records.lock().unwrap().push(warning.clone());
                }
                Ok(())
            }
        });
        let (read, mut write) = std::io::pipe().unwrap();
        let mut frame = frame(0);
        frame.planes[0].acquire_fence = Some(read.into());
        let fd = frame.planes[0].acquire_fence.as_ref().unwrap().as_raw_fd();
        let mut readiness = AcquireFenceReadiness::default();

        // An unsignaled fence times out. A readable pipe is still not a valid
        // sync-file. Neither result consumes or reads the frame.
        let mut first = Decision::default();
        assert!(!readiness.ready(&frame, &logger, &mut first));
        write.write_all(&[1]).unwrap();
        let mut repeated = Decision::default();
        assert!(!readiness.ready(&frame, &logger, &mut repeated));
        assert_eq!(first, repeated);
        assert_eq!(
            frame.planes[0].acquire_fence.as_ref().unwrap().as_raw_fd(),
            fd
        );
        let warnings = records.lock().unwrap();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].action, FailureAction::Degrade);
        assert!(warnings[0].outcome.contains("unread"));
        assert_eq!(first.explanation(), Some(&warnings[0]));
        drop(warnings);

        frame.planes[0].acquire_fence = None;
        let mut healthy = Decision::default();
        assert!(readiness.ready(&frame, &logger, &mut healthy));
        assert_eq!(healthy.disposition(), Disposition::Pending);
        let (read, mut write) = std::io::pipe().unwrap();
        write.write_all(&[1]).unwrap();
        frame.planes[0].acquire_fence = Some(read.into());
        let mut failed = Decision::default();
        assert!(!readiness.ready(&frame, &logger, &mut failed));
        assert_ne!(failed.explanation(), first.explanation());
        assert_eq!(records.lock().unwrap().len(), 2);

        let panic_logger = Logger::with_diagnostics(|_| panic!("failed diagnostic sink"));
        let mut readiness = AcquireFenceReadiness::default();
        let mut failed = Decision::default();
        assert!(!readiness.ready(&frame, &panic_logger, &mut failed));
        failed.check_result(true).unwrap();
    }
}
