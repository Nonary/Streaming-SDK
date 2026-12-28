//! VideoToolbox pictures drawn by SDL's Metal renderer without CPU pixels.
//! STREAMING_SDL_ZEROCOPY is `1` (default, fall back to downloaded pictures),
//! `0`, or `require` (a fallback ends playback). See native/sdl_surface.h.
use super::*;
use sdl3::sys::render::SDL_Renderer;
use std::{cell::Cell, ffi::CStr, rc::Rc};

const OK: i32 = 0;
const NO_PASS: i32 = 1;
const DRAIN_MS: u32 = 1000;
/// Busy frames in a row before giving up. Each has cost a 50 ms wait.
const MAX_BUSY: u32 = 3;

type Import = unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void) -> i32;
unsafe extern "C" {
    fn ml_surface_open(
        renderer: *mut SDL_Renderer,
        width: u32,
        height: u32,
        linear: i32,
        out: *mut *mut c_void,
    ) -> i32;
    fn ml_surface_import(ctx: *mut c_void, pixel_buffer: *mut c_void, colour: *const c_void)
    -> i32;
    fn ml_surface_draw(
        surface: *mut c_void,
        renderer: *mut SDL_Renderer,
        dst: *const c_void,
    ) -> i32;
    fn ml_surface_redraw(
        surface: *mut c_void,
        renderer: *mut SDL_Renderer,
        dst: *const c_void,
    ) -> i32;
    fn ml_surface_reset(surface: *mut c_void);
    fn ml_surface_close(surface: *mut c_void);
    fn ml_surface_error(surface: *const c_void) -> *const c_char;
    fn ml_surface_counts(out: *mut Counts);
    fn ml_surface_drain(timeout_ms: u32) -> u64;
    fn ml_decoder_receive_direct(
        decoder: *mut c_void,
        output: *mut u8,
        len: i32,
        meta: *mut FrameMeta,
        import: Import,
        ctx: *mut c_void,
        direct: *mut i32,
        reason: *mut i32,
    ) -> i32;
}

/// Process-wide, mirrors MlSurfaceCounts.
#[repr(C)]
#[derive(Default)]
struct Counts {
    imported: u64,
    import_failed: u64,
    cap_timeouts: u64,
    drawn: u64,
    redrawn: u64,
    no_pass: u64,
    textures_created: u64,
    textures_destroyed: u64,
    owners_created: u64,
    owners_destroyed: u64,
    peak_live: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Policy {
    Off,
    Try,
    Required,
}
impl Policy {
    fn parse(value: Option<&str>) -> Option<Self> {
        match value {
            None | Some("" | "1") => Some(Self::Try),
            Some("0") => Some(Self::Off),
            Some("require") => Some(Self::Required),
            _ => None,
        }
    }
    fn from_env() -> Self {
        let value = std::env::var_os("STREAMING_SDL_ZEROCOPY").unwrap_or_default();
        Self::parse(value.to_str()).unwrap_or_else(|| {
            eprintln!("STREAMING_SDL_ZEROCOPY takes 0, 1 or require; using 1");
            Self::Try
        })
    }
}

/// Fixtures hash every picture, which needs it downloaded, unless zero-copy
/// was asked for by name.
pub(super) fn requested() -> bool {
    std::env::var_os("STREAMING_SDL_ZEROCOPY").is_some_and(|v| !v.is_empty())
        && Policy::from_env() != Policy::Off
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Reason {
    Setup,
    Format,
    Metadata,
    Import,
    Busy,
    Draw,
    DeviceLost,
}
impl Reason {
    fn name(self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::Format => "format",
            Self::Metadata => "metadata",
            Self::Import => "import",
            Self::Busy => "busy",
            Self::Draw => "draw",
            Self::DeviceLost => "device-lost",
        }
    }
    fn refused(status: i32) -> Self {
        match status {
            -1 => Self::Setup,
            -2 => Self::Format,
            -4 => Self::Busy,
            -16 => Self::Metadata,
            _ => Self::Import,
        }
    }
}

/// Ends the process with exit code 3 when playback runs as a command.
#[derive(Debug)]
pub(crate) struct Required(&'static str);
impl std::fmt::Display for Required {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "zero-copy required: {}", self.0)
    }
}
impl std::error::Error for Required {}

/// Outlives the canvas, whose last command buffer can still hold a picture.
pub(super) struct Session {
    policy: Policy,
    fallbacks: Rc<Cell<u64>>,
    opened: bool,
}
impl Session {
    pub(super) fn from_env() -> Self {
        Self {
            policy: Policy::from_env(),
            fallbacks: Default::default(),
            opened: false,
        }
    }

    pub(super) fn open(
        &mut self,
        canvas: &Canvas<Window>,
        texture: &Texture,
        mode: Mode,
        profile: Profile,
    ) -> Result<Option<Direct>> {
        if self.policy == Policy::Off {
            return Ok(None);
        }
        let linear = texture.scale_mode() == sdl3::render::ScaleMode::Linear;
        let mut ctx = std::ptr::null_mut();
        let planar = profile.ten() || profile.full() || profile.1 || profile.0 & 0xf0000 != 0;
        // SAFETY: the canvas owns a live renderer on this thread, and the
        // context is closed before it.
        let status = if planar {
            -2
        } else {
            unsafe {
                ml_surface_open(
                    canvas.raw(),
                    mode.width,
                    mode.height,
                    linear.into(),
                    &mut ctx,
                )
            }
        };
        if status != OK || ctx.is_null() {
            let reason = Reason::refused(status).name();
            println!("[zerocopy] fallback reason={reason} frame=0");
            return if self.policy == Policy::Required {
                Err(Required(reason).into())
            } else {
                Ok(None)
            };
        }
        self.opened = true;
        let version = sdl3::sys::version::SDL_GetVersion();
        println!(
            "[zerocopy] enabled renderer=metal sdl={}.{}.{} filter={}",
            version / 1_000_000,
            version / 1000 % 1000,
            version % 1000,
            if linear { "linear" } else { "nearest" }
        );
        Ok(Some(Direct {
            ctx: Cell::new(ctx),
            required: self.policy == Policy::Required,
            fallbacks: self.fallbacks.clone(),
            falling_back: Cell::new(false),
            disabled: Cell::new(None),
            busy: Cell::new(0),
            taken: Cell::new(None),
            pending: Cell::new(false),
            current: Cell::new(false),
        }))
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        if !self.opened {
            return;
        }
        let mut n = Counts::default();
        // SAFETY: both are callable from any thread; the layout matches.
        let live = unsafe {
            let live = ml_surface_drain(DRAIN_MS);
            ml_surface_counts(&mut n);
            live
        };
        println!(
            "[zerocopy] closed imported={} drawn={} redrawn={} no_pass={} fallback={} owners_created={} owners_destroyed={} peak_live={} live={live}",
            n.imported,
            n.drawn,
            n.redrawn,
            n.no_pass,
            self.fallbacks.get(),
            n.owners_created,
            n.owners_destroyed,
            n.peak_live
        );
    }
}

pub(super) enum Drawn {
    Picture,
    /// SDL had no drawable. The picture stays current.
    NoPass,
}

pub(super) struct Direct {
    // Null once the renderer is lost.
    ctx: Cell<*mut c_void>,
    required: bool,
    fallbacks: Rc<Cell<u64>>,
    falling_back: Cell<bool>,
    disabled: Cell<Option<Reason>>,
    busy: Cell<u32>,
    /// Tags of the last imported frame, whose CPU planes were never filled.
    taken: Cell<Option<[u32; 2]>>,
    pending: Cell<bool>,
    current: Cell<bool>,
}

impl Direct {
    /// Why this session no longer imports pictures.
    pub(super) fn disabled(&self) -> Option<Reason> {
        self.disabled.get()
    }
    /// This frame has no CPU pixels.
    pub(super) fn holds(&self, meta: &FrameMeta) -> bool {
        self.taken.get() == Some([meta.tags[0], meta.tags[1]])
    }
    /// The frame's planes were filled after all.
    pub(super) fn downloaded(&self, meta: &FrameMeta) {
        if self.holds(meta) {
            self.taken.set(None);
        }
    }

    /// Counts a frame that was not shown directly. An error only if required.
    pub(super) fn fallback(&self, reason: Reason, id: u64) -> Result<()> {
        self.fallbacks.set(self.fallbacks.get() + 1);
        if !self.falling_back.replace(true) {
            println!("[zerocopy] fallback reason={} frame={id}", reason.name());
            if matches!(reason, Reason::Import | Reason::Draw) {
                eprintln!("[zerocopy] {}: {}", reason.name(), self.error());
            }
        }
        if self.required {
            return Err(Required(reason.name()).into());
        }
        Ok(())
    }

    fn error(&self) -> String {
        // SAFETY: a live context or NULL. The text is copied immediately.
        unsafe {
            CStr::from_ptr(ml_surface_error(self.ctx.get()))
                .to_string_lossy()
                .into_owned()
        }
    }

    /// Draws a frame that `holds`. None if a reset has dropped its picture.
    /// Clears the canvas. The caller may draw on top and presents a picture.
    pub(super) fn draw(&self, canvas: &Canvas<Window>, id: u64) -> Result<Option<Drawn>> {
        if !self.pending.replace(false) {
            return Ok(None);
        }
        // SAFETY: live context and its own renderer; NULL is the whole output.
        let status = unsafe { ml_surface_draw(self.ctx.get(), canvas.raw(), std::ptr::null()) };
        if matches!(status, OK | NO_PASS) {
            self.current.set(true);
        }
        match status {
            OK => Ok(Some(Drawn::Picture)),
            NO_PASS => Ok(Some(Drawn::NoPass)),
            _ => {
                self.disabled.set(Some(Reason::Draw));
                let result = self.fallback(Reason::Draw, id);
                self.reset();
                result.map(|()| None)
            }
        }
    }

    /// The current picture again, for a resized or uncovered window.
    pub(super) fn can_redraw(&self) -> bool {
        self.current.get()
    }
    pub(super) fn redraw(&self, canvas: &Canvas<Window>) -> bool {
        // SAFETY: as in draw.
        unsafe { ml_surface_redraw(self.ctx.get(), canvas.raw(), std::ptr::null()) == OK }
    }

    pub(super) fn reset(&self) {
        self.pending.set(false);
        self.current.set(false);
        if !self.ctx.get().is_null() {
            // SAFETY: live context on its own thread.
            unsafe { ml_surface_reset(self.ctx.get()) }
        }
    }

    pub(super) fn device_lost(&self) {
        self.reset();
        self.disabled.set(Some(Reason::DeviceLost));
        // SAFETY: the renderer still exists; the context is not used again.
        unsafe { ml_surface_close(self.ctx.replace(std::ptr::null_mut())) }
    }
}
impl Drop for Direct {
    fn drop(&mut self) {
        // SAFETY: sole owner; the canvas outlives the renderer holding this.
        unsafe { ml_surface_close(self.ctx.get()) }
    }
}

impl Decoder {
    /// As `receive`, but offers the surface to `direct` before downloading it.
    /// A refused picture arrives downloaded. A taken one leaves `frame.0`
    /// unfilled and `direct.holds` it.
    pub(super) fn receive_direct(
        &mut self,
        frame: &mut Frame,
        direct: &Direct,
        id: u64,
    ) -> Result<DecodeOutput> {
        #[cfg(test)]
        if std::mem::take(&mut self.inject_failure) {
            return Err("injected decoder-output failure".into());
        }
        let DecoderHandle::Linked(native, _) = &self.handle else {
            return Err("zero-copy needs the linked decoder".into());
        };
        let (mut taken, mut refused) = (0, 0);
        // SAFETY: the frame is an exclusive buffer of the stated size, and the
        // context outlives the call. The callback borrows the pixel buffer.
        let result = unsafe {
            ml_decoder_receive_direct(
                native.as_ptr(),
                frame.0.as_mut_ptr(),
                frame.0.len() as i32,
                &mut frame.1,
                ml_surface_import,
                direct.ctx.get(),
                &mut taken,
                &mut refused,
            )
        };
        if result == 0 {
            return Ok(DecodeOutput::Empty);
        }
        if refused != 0 {
            let reason = Reason::refused(refused);
            let busy = if reason == Reason::Busy {
                direct.busy.get() + 1
            } else {
                0
            };
            direct.busy.set(busy);
            if busy == MAX_BUSY {
                direct.disabled.set(Some(reason));
            }
            direct.fallback(reason, id)?;
        }
        if result != frame.0.len() as i32 {
            return Err(
                format!("decoder could not output negotiated planar frame ({result})").into(),
            );
        }
        if taken != 0 {
            direct.taken.set(Some([frame.1.tags[0], frame.1.tags[1]]));
            direct.pending.set(true);
            direct.busy.set(0);
            direct.falling_back.set(false);
        } else {
            direct.downloaded(&frame.1);
        }
        Ok(DecodeOutput::Frame)
    }
}

#[test]
fn policy_defaults_to_trying() {
    for (value, policy) in [
        (None, Some(Policy::Try)),
        (Some(""), Some(Policy::Try)),
        (Some("1"), Some(Policy::Try)),
        (Some("0"), Some(Policy::Off)),
        (Some("require"), Some(Policy::Required)),
        (Some("yes"), None),
    ] {
        assert_eq!(Policy::parse(value), policy);
    }
}
