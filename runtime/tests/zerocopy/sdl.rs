//! A minimal SDL 3 Metal renderer, readback and image comparison, plus a safe
//! wrapper over the native object.
use super::{ffi::*, pattern::Yuv};
use sdl3::sys::{
    self,
    blendmode::*,
    pixels::*,
    rect::SDL_FRect,
    render::*,
    surface::{SDL_ConvertSurface, SDL_DestroySurface, SDL_ScaleMode},
    video::*,
};
use std::{
    ffi::{CStr, c_void},
    mem::MaybeUninit,
    ptr,
};

pub fn sdl_error() -> String {
    unsafe { CStr::from_ptr(sys::error::SDL_GetError()) }
        .to_string_lossy()
        .into_owned()
}

fn check(ok: bool, what: &str) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(format!("{what}: {}", sdl_error()))
    }
}

pub fn rect(x: i32, y: i32, w: usize, h: usize) -> SDL_FRect {
    SDL_FRect {
        x: x as f32,
        y: y as f32,
        w: w as f32,
        h: h as f32,
    }
}

/// Whether there is a window session with a Metal renderer at all.
pub fn probe() -> Result<(), String> {
    Screen::open(64, 64).map(drop)
}

pub struct Screen {
    pub window: *mut SDL_Window,
    pub renderer: *mut SDL_Renderer,
}

impl Screen {
    pub fn open(w: i32, h: i32) -> Result<Screen, String> {
        unsafe {
            sys::hints::SDL_SetHint(c"SDL_VIDEO_MINIMIZE_ON_FOCUS_LOSS".as_ptr(), c"0".as_ptr());
            check(sys::init::SDL_Init(sys::init::SDL_INIT_VIDEO), "SDL_Init")?;
            // For CI, where there is nobody to show a window to.
            let hidden = if std::env::var_os("ZEROCOPY_HIDDEN").is_some() {
                SDL_WINDOW_HIDDEN
            } else {
                SDL_WindowFlags(0)
            };
            let flags = SDL_WINDOW_RESIZABLE | hidden;
            let window = SDL_CreateWindow(c"sdl_zerocopy test".as_ptr(), w, h, flags);
            check(!window.is_null(), "SDL_CreateWindow")?;
            let renderer = SDL_CreateRenderer(window, c"metal".as_ptr());
            if renderer.is_null() {
                SDL_DestroyWindow(window);
                return Err(format!("no metal renderer: {}", sdl_error()));
            }
            let screen = Screen { window, renderer };
            let name = CStr::from_ptr(SDL_GetRendererName(renderer));
            if name != c"metal" {
                return Err(format!("SDL renderer is {name:?}, not metal"));
            }
            screen.pump(100);
            Ok(screen)
        }
    }

    /// Process window events for at least `ms` milliseconds.
    pub fn pump(&self, ms: u64) {
        unsafe {
            let start = sys::timer::SDL_GetTicks();
            loop {
                let mut event = MaybeUninit::<sys::events::SDL_Event>::uninit();
                while sys::events::SDL_PollEvent(event.as_mut_ptr()) {}
                if sys::timer::SDL_GetTicks() - start >= ms {
                    break;
                }
                sys::timer::SDL_Delay(2);
            }
        }
    }

    pub fn clear(&self) {
        unsafe {
            SDL_SetRenderDrawColor(self.renderer, 0, 0, 0, 255);
            SDL_RenderClear(self.renderer);
        }
    }

    pub fn present(&self) {
        unsafe { SDL_RenderPresent(self.renderer) };
        self.pump(0);
    }

    pub fn output_size(&self) -> (usize, usize) {
        let (mut w, mut h) = (0, 0);
        unsafe { SDL_GetCurrentRenderOutputSize(self.renderer, &mut w, &mut h) };
        (w as usize, h as usize)
    }

    pub fn fill(&self, area: SDL_FRect, rgba: [u8; 4]) {
        unsafe {
            SDL_SetRenderDrawBlendMode(
                self.renderer,
                if rgba[3] == 255 {
                    SDL_BLENDMODE_NONE
                } else {
                    SDL_BLENDMODE_BLEND
                },
            );
            SDL_SetRenderDrawColor(self.renderer, rgba[0], rgba[1], rgba[2], rgba[3]);
            SDL_RenderFillRect(self.renderer, &area);
        }
    }

    /// GPU work that leaves the picture as it is: transparent rects over the
    /// whole output, each one blended.
    pub fn load(&self, rects: usize) {
        let (w, h) = self.output_size();
        let areas = vec![rect(0, 0, w, h); rects];
        unsafe {
            SDL_SetRenderDrawBlendMode(self.renderer, SDL_BLENDMODE_BLEND);
            SDL_SetRenderDrawColor(self.renderer, 0, 0, 0, 0);
            SDL_RenderFillRects(self.renderer, areas.as_ptr(), areas.len() as i32);
        }
    }

    pub fn target(&self, w: usize, h: usize) -> Result<Texture, String> {
        let texture = unsafe {
            SDL_CreateTexture(
                self.renderer,
                SDL_PIXELFORMAT_ARGB8888,
                SDL_TEXTUREACCESS_TARGET,
                w as i32,
                h as i32,
            )
        };
        check(!texture.is_null(), "target texture")?;
        Ok(Texture(texture))
    }

    pub fn bind(&self, target: Option<&Texture>) -> Result<(), String> {
        let texture = target.map_or(ptr::null_mut(), |t| t.0);
        check(
            unsafe { SDL_SetRenderTarget(self.renderer, texture) },
            "SDL_SetRenderTarget",
        )
    }

    /// Read the bound output back.
    pub fn read(&self) -> Result<Image, String> {
        unsafe {
            let got = SDL_RenderReadPixels(self.renderer, ptr::null());
            check(!got.is_null(), "SDL_RenderReadPixels")?;
            let argb = SDL_ConvertSurface(got, SDL_PIXELFORMAT_ARGB8888);
            SDL_DestroySurface(got);
            check(!argb.is_null(), "SDL_ConvertSurface")?;
            let surface = &*argb;
            let (w, h, pitch) = (
                surface.w as usize,
                surface.h as usize,
                surface.pitch as usize,
            );
            let mut bgra = Vec::with_capacity(w * h * 4);
            for row in 0..h {
                let line = surface.pixels.cast::<u8>().add(row * pitch);
                bgra.extend_from_slice(std::slice::from_raw_parts(line, w * 4));
            }
            SDL_DestroySurface(argb);
            Ok(Image { w, h, bgra })
        }
    }

    /// Render into a fresh target of the given size and read it back.
    pub fn render(
        &self,
        w: usize,
        h: usize,
        draw: impl FnOnce() -> Result<(), String>,
    ) -> Result<Image, String> {
        let target = self.target(w, h)?;
        self.bind(Some(&target))?;
        self.clear();
        let result = draw().and_then(|()| self.read());
        self.bind(None)?;
        self.pump(0);
        result
    }

    /// The copy path's picture: a streaming IYUV texture with the stream's
    /// colourspace.
    pub fn iyuv(&self, yuv: &Yuv, space: SDL_Colorspace, linear: bool) -> Result<Texture, String> {
        unsafe {
            let props = sys::properties::SDL_CreateProperties();
            for (name, value) in [
                (
                    SDL_PROP_TEXTURE_CREATE_FORMAT_NUMBER,
                    i64::from(SDL_PIXELFORMAT_IYUV.0 as u32),
                ),
                (
                    SDL_PROP_TEXTURE_CREATE_ACCESS_NUMBER,
                    i64::from(SDL_TEXTUREACCESS_STREAMING.0),
                ),
                (SDL_PROP_TEXTURE_CREATE_WIDTH_NUMBER, yuv.w as i64),
                (SDL_PROP_TEXTURE_CREATE_HEIGHT_NUMBER, yuv.h as i64),
                (
                    SDL_PROP_TEXTURE_CREATE_COLORSPACE_NUMBER,
                    i64::from(space.0 as u32),
                ),
            ] {
                sys::properties::SDL_SetNumberProperty(props, name, value);
            }
            let texture = SDL_CreateTextureWithProperties(self.renderer, props);
            sys::properties::SDL_DestroyProperties(props);
            check(!texture.is_null(), "IYUV texture")?;
            let texture = Texture(texture);
            SDL_SetTextureScaleMode(
                texture.0,
                if linear {
                    SDL_ScaleMode::LINEAR
                } else {
                    SDL_ScaleMode::NEAREST
                },
            );
            SDL_SetTextureBlendMode(texture.0, SDL_BLENDMODE_NONE);
            let half = (yuv.w / 2) as i32;
            check(
                SDL_UpdateYUVTexture(
                    texture.0,
                    ptr::null(),
                    yuv.y.as_ptr(),
                    yuv.w as i32,
                    yuv.cb.as_ptr(),
                    half,
                    yuv.cr.as_ptr(),
                    half,
                ),
                "SDL_UpdateYUVTexture",
            )?;
            Ok(texture)
        }
    }

    pub fn copy(&self, texture: &Texture, dst: SDL_FRect) -> Result<(), String> {
        check(
            unsafe { SDL_RenderTexture(self.renderer, texture.0, ptr::null(), &dst) },
            "SDL_RenderTexture",
        )
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        unsafe {
            SDL_DestroyRenderer(self.renderer);
            SDL_DestroyWindow(self.window);
            sys::init::SDL_Quit();
        }
    }
}

pub struct Texture(pub *mut SDL_Texture);
impl Drop for Texture {
    fn drop(&mut self) {
        unsafe { SDL_DestroyTexture(self.0) }
    }
}

pub struct Surface<'a> {
    pub raw: *mut MlSurface,
    pub screen: &'a Screen,
}

impl<'a> Surface<'a> {
    pub fn open(screen: &'a Screen, w: usize, h: usize, linear: bool) -> Result<Self, String> {
        let mut out = ptr::null_mut();
        let status = unsafe {
            ml_surface_open(screen.renderer, w as u32, h as u32, linear.into(), &mut out)
        };
        if status != OK {
            return Err(format!(
                "ml_surface_open({w}x{h}) returned {status} ({})",
                status_name(status)
            ));
        }
        if out.is_null() {
            return Err("ml_surface_open returned OK with a null object".into());
        }
        Ok(Surface { raw: out, screen })
    }

    pub fn error(&self) -> String {
        let text = unsafe { ml_surface_error(self.raw) };
        if text.is_null() {
            return String::new();
        }
        unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned()
    }

    fn must(&self, what: &str, status: i32) -> Result<(), String> {
        match status {
            OK => Ok(()),
            s => Err(format!(
                "{what} returned {s} ({}): {}",
                status_name(s),
                self.error()
            )),
        }
    }

    pub fn import(&self, buffer: *mut c_void, matrix: i32, full_range: i32) -> i32 {
        let colour = Colour { matrix, full_range };
        pooled(|| unsafe { ml_surface_import(self.raw.cast(), buffer, &colour) })
    }

    pub fn must_import(&self, buffer: *mut c_void, matrix: i32, full: i32) -> Result<(), String> {
        let status = self.import(buffer, matrix, full);
        self.must("ml_surface_import", status)
    }

    pub fn draw(&self, dst: SDL_FRect) -> i32 {
        pooled(|| unsafe { ml_surface_draw(self.raw, self.screen.renderer, &dst) })
    }

    pub fn redraw(&self, dst: SDL_FRect) -> i32 {
        pooled(|| unsafe { ml_surface_redraw(self.raw, self.screen.renderer, &dst) })
    }

    pub fn must_draw(&self, dst: SDL_FRect) -> Result<(), String> {
        let status = self.draw(dst);
        self.must("ml_surface_draw", status)
    }

    pub fn must_redraw(&self, dst: SDL_FRect) -> Result<(), String> {
        let status = self.redraw(dst);
        self.must("ml_surface_redraw", status)
    }

    pub fn reset(&self) {
        pooled(|| unsafe { ml_surface_reset(self.raw) })
    }
}

impl Drop for Surface<'_> {
    fn drop(&mut self) {
        pooled(|| unsafe { ml_surface_close(self.raw) })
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
    /// Compare `got` with `want(x, y)`; None skips the pixel.
    pub fn scan(
        &mut self,
        label: &str,
        got: &Image,
        want: impl Fn(usize, usize) -> Option<[u8; 3]>,
    ) -> u8 {
        let mut max = 0;
        let mut at = None;
        for y in 0..got.h {
            for x in 0..got.w {
                let Some(w) = want(x, y) else { continue };
                let g = got.rgb(x, y);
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
