//! A minimal SDL Metal renderer, readback and image comparison, plus a safe
//! wrapper over the native object.
use super::{ffi::*, pattern::Yuv};
use sdl2::sys;
use std::{ffi::{CStr, CString, c_void}, mem::MaybeUninit, ptr};

pub fn sdl_error() -> String {
    unsafe { CStr::from_ptr(sys::SDL_GetError()) }.to_string_lossy().into_owned()
}

const ARGB: u32 = sys::SDL_PixelFormatEnum::SDL_PIXELFORMAT_ARGB8888 as u32;
const IYUV: u32 = sys::SDL_PixelFormatEnum::SDL_PIXELFORMAT_IYUV as u32;

pub struct Screen {
    pub window: *mut sys::SDL_Window,
    pub renderer: *mut sys::SDL_Renderer,
}

impl Screen {
    pub fn open(w: i32, h: i32) -> Result<Screen, String> {
        unsafe {
            sys::SDL_SetHint(c"SDL_RENDER_DRIVER".as_ptr(), c"metal".as_ptr());
            sys::SDL_SetHint(c"SDL_VIDEO_MINIMIZE_ON_FOCUS_LOSS".as_ptr(), c"0".as_ptr());
            if sys::SDL_Init(sys::SDL_INIT_VIDEO) != 0 {
                return Err(format!("SDL_Init: {}", sdl_error()));
            }
            // As the player sets it (video.rs).
            sys::SDL_SetYUVConversionMode(
                sys::SDL_YUV_CONVERSION_MODE::SDL_YUV_CONVERSION_BT709);
            let title = CString::new("metal_direct test").unwrap();
            let centred = sys::SDL_WINDOWPOS_CENTERED_MASK as i32;
            let window = sys::SDL_CreateWindow(title.as_ptr(), centred, centred, w, h,
                sys::SDL_WindowFlags::SDL_WINDOW_RESIZABLE as u32);
            if window.is_null() {
                return Err(format!("SDL_CreateWindow: {}", sdl_error()));
            }
            let renderer = sys::SDL_CreateRenderer(window, -1,
                sys::SDL_RendererFlags::SDL_RENDERER_ACCELERATED as u32);
            if renderer.is_null() {
                return Err(format!("SDL_CreateRenderer: {}", sdl_error()));
            }
            let mut info = MaybeUninit::<sys::SDL_RendererInfo>::zeroed();
            sys::SDL_GetRendererInfo(renderer, info.as_mut_ptr());
            let name = CStr::from_ptr(info.assume_init().name).to_string_lossy().into_owned();
            if name != "metal" {
                return Err(format!("SDL renderer is {name}, not metal"));
            }
            let screen = Screen { window, renderer };
            screen.pump(200);
            Ok(screen)
        }
    }

    pub fn raw(&self) -> *mut c_void {
        self.renderer.cast()
    }

    /// Process window events for at least `ms` milliseconds.
    pub fn pump(&self, ms: u32) {
        unsafe {
            let start = sys::SDL_GetTicks();
            loop {
                let mut event = MaybeUninit::<sys::SDL_Event>::uninit();
                while sys::SDL_PollEvent(event.as_mut_ptr()) != 0 {}
                if sys::SDL_GetTicks().wrapping_sub(start) >= ms {
                    break;
                }
                sys::SDL_Delay(5);
            }
        }
    }

    pub fn clear(&self) {
        unsafe {
            sys::SDL_SetRenderDrawColor(self.renderer, 0, 0, 0, 255);
            sys::SDL_RenderClear(self.renderer);
        }
    }

    pub fn present(&self) {
        unsafe { sys::SDL_RenderPresent(self.renderer) }
        self.pump(0);
    }

    /// Render into a fresh ARGB (BGRA8Unorm) target of the given size and read it back.
    pub fn render(&self, w: usize, h: usize,
                  draw: impl FnOnce() -> Result<(), String>) -> Result<Image, String> {
        unsafe {
            let target = sys::SDL_CreateTexture(self.renderer, ARGB,
                sys::SDL_TextureAccess::SDL_TEXTUREACCESS_TARGET as i32, w as i32, h as i32);
            if target.is_null() {
                return Err(format!("target texture: {}", sdl_error()));
            }
            if sys::SDL_SetRenderTarget(self.renderer, target) != 0 {
                sys::SDL_DestroyTexture(target);
                return Err(format!("SDL_SetRenderTarget: {}", sdl_error()));
            }
            self.clear();
            let mut result = draw().map(|()| Image { w, h, bgra: vec![0x5a; w * h * 4] });
            if let Ok(image) = &mut result
                && sys::SDL_RenderReadPixels(self.renderer, ptr::null(), ARGB,
                    image.bgra.as_mut_ptr().cast(), (w * 4) as i32) != 0
            {
                result = Err(format!("SDL_RenderReadPixels: {}", sdl_error()));
            }
            sys::SDL_SetRenderTarget(self.renderer, ptr::null_mut());
            sys::SDL_DestroyTexture(target);
            self.pump(0);
            result
        }
    }

    /// Clear, draw and read back the window itself, with no target bound.
    pub fn render_window(&self, draw: impl FnOnce() -> Result<(), String>)
                         -> Result<Image, String> {
        unsafe {
            let (mut w, mut h) = (0, 0);
            if sys::SDL_GetRendererOutputSize(self.renderer, &mut w, &mut h) != 0 {
                return Err(format!("SDL_GetRendererOutputSize: {}", sdl_error()));
            }
            let (w, h) = (w as usize, h as usize);
            self.clear();
            draw()?;
            let mut image = Image { w, h, bgra: vec![0x5a; w * h * 4] };
            if sys::SDL_RenderReadPixels(self.renderer, ptr::null(), ARGB,
                image.bgra.as_mut_ptr().cast(), (w * 4) as i32) != 0
            {
                return Err(format!("SDL_RenderReadPixels: {}", sdl_error()));
            }
            self.present();
            Ok(image)
        }
    }

    pub fn iyuv(&self, yuv: &Yuv, linear: bool) -> Result<Texture, String> {
        unsafe {
            let texture = sys::SDL_CreateTexture(self.renderer, IYUV,
                sys::SDL_TextureAccess::SDL_TEXTUREACCESS_STREAMING as i32,
                yuv.w as i32, yuv.h as i32);
            if texture.is_null() {
                return Err(format!("IYUV texture: {}", sdl_error()));
            }
            let texture = Texture(texture);
            sys::SDL_SetTextureScaleMode(texture.0, if linear {
                sys::SDL_ScaleMode::SDL_ScaleModeLinear
            } else {
                sys::SDL_ScaleMode::SDL_ScaleModeNearest
            });
            let half = (yuv.w / 2) as i32;
            if sys::SDL_UpdateYUVTexture(texture.0, ptr::null(), yuv.y.as_ptr(), yuv.w as i32,
                yuv.cb.as_ptr(), half, yuv.cr.as_ptr(), half) != 0
            {
                return Err(format!("SDL_UpdateYUVTexture: {}", sdl_error()));
            }
            Ok(texture)
        }
    }

    pub fn copy(&self, texture: &Texture, dst: Rect) -> Result<(), String> {
        let dst = sys::SDL_Rect { x: dst.x, y: dst.y, w: dst.w as i32, h: dst.h as i32 };
        if unsafe { sys::SDL_RenderCopy(self.renderer, texture.0, ptr::null(), &dst) } != 0 {
            return Err(format!("SDL_RenderCopy: {}", sdl_error()));
        }
        Ok(())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        unsafe {
            sys::SDL_DestroyRenderer(self.renderer);
            sys::SDL_DestroyWindow(self.window);
            sys::SDL_Quit();
        }
    }
}

pub struct Texture(pub *mut sys::SDL_Texture);
impl Drop for Texture {
    fn drop(&mut self) {
        unsafe { sys::SDL_DestroyTexture(self.0) }
    }
}

pub struct Metal(pub *mut MlMetal);

impl Metal {
    pub fn open(screen: &Screen, w: usize, h: usize, linear: bool) -> Result<Metal, String> {
        let mut out = ptr::null_mut();
        let status = unsafe {
            ml_metal_open(screen.raw(), w as u32, h as u32, linear.into(), &mut out)
        };
        if status != OK {
            return Err(format!("ml_metal_open({w}x{h}) returned {status} ({})", status_name(status)));
        }
        if out.is_null() {
            return Err("ml_metal_open returned OK with a null object".into());
        }
        Ok(Metal(out))
    }

    pub fn error(&self) -> String {
        let text = unsafe { ml_metal_error(self.0) };
        if text.is_null() {
            return String::new();
        }
        unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned()
    }

    pub fn import(&self, buffer: *mut c_void, full: bool) -> i32 {
        unsafe { ml_metal_import(self.0.cast(), buffer, full.into()) }
    }

    pub fn must_import(&self, buffer: *mut c_void, full: bool) -> Result<(), String> {
        match self.import(buffer, full) {
            OK => Ok(()),
            s => Err(format!("ml_metal_import returned {s} ({}): {}", status_name(s), self.error())),
        }
    }

    pub fn draw(&self, screen: &Screen, dst: Option<Rect>) -> i32 {
        let dst = dst.as_ref().map_or(ptr::null(), |r| r as *const Rect);
        unsafe { ml_metal_draw(self.0, screen.raw(), dst) }
    }

    pub fn must_draw(&self, screen: &Screen, dst: Option<Rect>) -> Result<(), String> {
        match self.draw(screen, dst) {
            OK => Ok(()),
            s => Err(format!("ml_metal_draw returned {s} ({}): {}", status_name(s), self.error())),
        }
    }

    pub fn reset(&self) {
        unsafe { ml_metal_reset(self.0) }
    }

    pub fn pixel_format(&self) -> u32 {
        unsafe { ml_metal_pixel_format(self.0) }
    }
}

impl Drop for Metal {
    fn drop(&mut self) {
        unsafe { ml_metal_close(self.0) }
    }
}

/// BGRA8 readback.
pub struct Image {
    pub w: usize,
    pub h: usize,
    pub bgra: Vec<u8>,
}

impl Image {
    pub fn rgb(&self, x: usize, y: usize) -> [u8; 3] {
        let p = &self.bgra[(y * self.w + x) * 4..];
        [p[2], p[1], p[0]]
    }
}

/// Largest per-channel difference seen, and where.
#[derive(Clone, Default)]
pub struct Worst {
    pub error: u8,
    pub what: String,
}

impl Worst {
    /// Compare `got` with `want(x, y)` over every pixel.
    pub fn scan(&mut self, label: &str, got: &Image, want: impl Fn(usize, usize) -> [u8; 3]) -> u8 {
        let mut max = 0;
        let mut at = None;
        for y in 0..got.h {
            for x in 0..got.w {
                let (g, w) = (got.rgb(x, y), want(x, y));
                for c in 0..3 {
                    let d = g[c].abs_diff(w[c]);
                    if d > max {
                        max = d;
                        at = Some((x, y, g, w));
                    }
                }
            }
        }
        if let Some((x, y, g, w)) = at
            && max > self.error
        {
            self.error = max;
            self.what = format!("{label} at ({x},{y}) got RGB {g:?} want {w:?}");
        }
        max
    }
}
