//! VideoToolbox pictures drawn by SDL's Metal renderer without CPU pixels.
//! Off unless STREAMING_METAL_DIRECT is `1` (fall back to the ordinary path on
//! failure) or `require` (failure ends the stream). See native/metal_direct.h.
use super::*;
use sdl2::rect::Rect;
use std::{cell::Cell, ffi::CStr, marker::PhantomData, rc::Rc};

const OK: i32 = 0;
const NO_PASS: i32 = 1;
const METADATA: i32 = -16;
const DRAIN: Duration = Duration::from_secs(1);

#[repr(C)]
struct NativeRect {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

unsafe extern "C" {
    fn ml_metal_open(renderer: *mut c_void, width: u32, height: u32, linear: i32,
                     out: *mut *mut c_void) -> i32;
    fn ml_metal_import(ctx: *mut c_void, pixel_buffer: *mut c_void, full_range: i32) -> i32;
    fn ml_metal_draw(ctx: *mut c_void, renderer: *mut c_void, dst: *const NativeRect) -> i32;
    fn ml_metal_reset(ctx: *mut c_void);
    fn ml_metal_close(ctx: *mut c_void);
    fn ml_metal_error(ctx: *const c_void) -> *const c_char;
    fn ml_metal_pixel_format(ctx: *const c_void) -> u32;
    fn ml_metal_counts(out: *mut Counts);
    fn ml_metal_drain(timeout_ms: u32) -> u64;
    fn ml_decoder_receive_direct(
        decoder: *mut c_void, output: *mut u8, len: i32, meta: *mut FrameMeta,
        import: unsafe extern "C" fn(*mut c_void, *mut c_void, i32) -> i32, ctx: *mut c_void,
        direct: *mut i32, reason: *mut i32,
    ) -> i32;
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Policy {
    Off,
    Try,
    Required,
}
impl Policy {
    pub(super) fn from_env() -> Self {
        match std::env::var("STREAMING_METAL_DIRECT").as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("" | "0") => Self::Off,
            Ok("1") => Self::Try,
            Ok("require") => Self::Required,
            _ => {
                eprintln!("[metal] STREAMING_METAL_DIRECT takes 0, 1 or require; leaving direct pictures off");
                Self::Off
            }
        }
    }
}

/// Process-wide, mirrors MlMetalCounts. `peak_live` is a session maximum.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Counts {
    pub imported: u64,
    pub import_failed: u64,
    pub cap_timeouts: u64,
    pub drawn: u64,
    pub no_pass: u64,
    pub owners_created: u64,
    pub owners_destroyed: u64,
    pub peak_live: u64,
}

pub(super) enum Drawn {
    Picture,
    /// SDL had no drawable. Nothing was drawn and the picture is gone.
    NoPass,
}

pub(super) struct Direct {
    ctx: NonNull<c_void>,
    required: bool,
    failed: Cell<bool>,
    linear: bool,
    // Tags of the pending picture. Set and cleared together with the native slot.
    expect: Cell<Option<[u32; 2]>>,
    /// Set by the benchmark only while its timers are on.
    pub(super) timer: Cell<Option<fn() -> [u64; 2]>>,
    /// Last import, {wall, thread CPU} ns, measured inside the callback.
    pub(super) import_ns: Cell<[u64; 2]>,
    _local: PhantomData<Rc<()>>,
}

fn native_error(ctx: *const c_void) -> String {
    // SAFETY: the native side returns NULL or a string valid until its next
    // call on this thread; it is copied immediately.
    unsafe {
        let text = ml_metal_error(ctx);
        if text.is_null() { return "no further detail".into(); }
        CStr::from_ptr(text).to_string_lossy().into_owned()
    }
}

impl Direct {
    pub(super) fn open(
        canvas: &Canvas<Window>,
        texture: &Texture,
        mode: Mode,
        profile: Profile,
        policy: Policy,
    ) -> Result<Option<Self>> {
        if policy == Policy::Off { return Ok(None); }
        match Self::create(canvas, texture, mode, profile, policy == Policy::Required) {
            Ok(direct) => {
                println!("[metal] direct VideoToolbox pictures enabled ({})", direct.filter());
                Ok(Some(direct))
            }
            Err(error) if policy == Policy::Required => Err(error),
            Err(error) => {
                Self::warn(&error.to_string());
                Ok(None)
            }
        }
    }

    fn create(
        canvas: &Canvas<Window>,
        texture: &Texture,
        mode: Mode,
        profile: Profile,
        required: bool,
    ) -> Result<Self> {
        if profile.ten() || profile.full() || profile.1 || profile.0 & 0xf0000 != 0 {
            return Err("direct Metal pictures need an 8-bit 4:2:0 SDR profile".into());
        }
        use sdl2::sys::SDL_ScaleMode;
        let mut scale = SDL_ScaleMode::SDL_ScaleModeNearest;
        // SAFETY: a live texture of this canvas and a writable result.
        if unsafe { sdl2::sys::SDL_GetTextureScaleMode(texture.raw(), &mut scale) } != 0 {
            return Err(sdl2::get_error().into());
        }
        let linear = match scale {
            SDL_ScaleMode::SDL_ScaleModeNearest => false,
            SDL_ScaleMode::SDL_ScaleModeLinear => true,
            _ => return Err("direct Metal pictures support nearest and linear scaling only".into()),
        };
        let mut ctx = std::ptr::null_mut();
        // SAFETY: the canvas owns a live renderer on this thread. It is not stored.
        let status = unsafe {
            ml_metal_open(canvas.raw().cast(), mode.width, mode.height, linear.into(), &mut ctx)
        };
        let ctx = NonNull::new(ctx).filter(|_| status == OK).ok_or_else(|| {
            format!("direct Metal setup failed ({status}): {}", native_error(std::ptr::null()))
        })?;
        Ok(Self {
            ctx,
            required,
            failed: Cell::new(false),
            linear,
            expect: Cell::new(None),
            timer: Cell::new(None),
            import_ns: Cell::new([0; 2]),
            _local: PhantomData,
        })
    }

    fn warn(reason: &str) {
        crate::incident::warn("video.metal", "Direct Metal pictures unavailable", reason,
            "Continuing with downloaded pictures");
    }

    pub(super) fn ready(&self) -> bool { !self.failed.get() }
    pub(super) fn required(&self) -> bool { self.required }
    pub(super) fn filter(&self) -> &'static str {
        if self.linear { "linear" } else { "nearest" }
    }
    /// An undrawn picture, whichever frame it belongs to.
    pub(super) fn pending(&self) -> bool { self.expect.get().is_some() }
    /// The pending picture belongs to this frame, whose CPU planes are stale.
    pub(super) fn holds(&self, meta: &FrameMeta) -> bool {
        self.expect.get() == Some([meta.tags[0], meta.tags[1]])
    }

    /// Draws and consumes the pending picture. The caller has cleared the
    /// canvas, may draw on top and presents.
    pub(super) fn draw(
        &self,
        canvas: &mut Canvas<Window>,
        meta: &FrameMeta,
        dst: Option<Rect>,
    ) -> Result<Drawn> {
        if !self.holds(meta) {
            self.reset();
            return Err("the pending Metal picture belongs to another frame".into());
        }
        self.expect.set(None);
        let dst = dst.map(|r| NativeRect { x: r.x(), y: r.y(), w: r.width(), h: r.height() });
        // SAFETY: exclusive live context and renderer; dst outlives the call.
        let status = unsafe {
            ml_metal_draw(self.ctx.as_ptr(), canvas.raw().cast(),
                dst.as_ref().map_or(std::ptr::null(), std::ptr::from_ref))
        };
        match status {
            OK => Ok(Drawn::Picture),
            NO_PASS => Ok(Drawn::NoPass),
            _ => Err(format!("direct Metal draw failed ({status}): {}",
                native_error(self.ctx.as_ptr())).into()),
        }
    }

    pub(super) fn reset(&self) {
        self.expect.set(None);
        // SAFETY: live context on its own thread.
        unsafe { ml_metal_reset(self.ctx.as_ptr()) }
    }

    /// Turns direct pictures off for this session. An error only if required.
    pub(super) fn fail(&self, reason: &str) -> Result<()> {
        self.reset();
        let first = !self.failed.replace(true);
        if self.required { return Err(reason.into()); }
        if first { Self::warn(reason); }
        Ok(())
    }

    /// FourCC of the last imported picture, empty before the first.
    pub(super) fn pixel_format(&self) -> String {
        // SAFETY: live context.
        match unsafe { ml_metal_pixel_format(self.ctx.as_ptr()) } {
            0 => String::new(),
            code => code.to_be_bytes().iter().map(|&b| char::from(b)).collect(),
        }
    }
    pub(super) fn counts() -> Counts {
        let mut counts = Counts::default();
        // SAFETY: writable matching C layout; callable from any thread.
        unsafe { ml_metal_counts(&mut counts) };
        counts
    }
    /// Waits for released pictures and returns how many are still held.
    pub(super) fn drain(timeout: Duration) -> u64 {
        // SAFETY: no preconditions; callable from any thread.
        unsafe { ml_metal_drain(timeout.as_millis().min(u32::MAX.into()) as u32) }
    }
}

// SAFETY: receive_direct passes a live Direct on its own thread, and the
// decoder lends the pixel buffer for the duration of the call.
unsafe extern "C" fn import(ctx: *mut c_void, pixel_buffer: *mut c_void, full_range: i32) -> i32 {
    let direct = unsafe { &*ctx.cast_const().cast::<Direct>() };
    let timer = direct.timer.get();
    let begin = timer.map(|now| now());
    let status = unsafe { ml_metal_import(direct.ctx.as_ptr(), pixel_buffer, full_range) };
    if let Some((now, begin)) = timer.zip(begin) {
        let end = now();
        direct.import_ns.set([end[0] - begin[0], end[1] - begin[1]]);
    }
    status
}

impl Drop for Direct {
    fn drop(&mut self) {
        // SAFETY: sole owner; the canvas outlives the renderer holding this.
        unsafe { ml_metal_close(self.ctx.as_ptr()) };
        let live = Self::drain(DRAIN);
        println!("[metal] direct pictures closed: {:?}", Self::counts());
        if live != 0 {
            crate::incident::warn("video.metal", "Decoded surfaces are still held",
                format!("{live} surfaces remained one second after closing"),
                "Closing the renderer");
        }
    }
}

impl Decoder {
    /// As `receive`, but offers a VideoToolbox picture to `direct` before
    /// downloading it. On success `frame.0` is stale and `direct.holds` it.
    /// If the picture is refused, this same one arrives downloaded.
    pub(super) fn receive_direct(
        &mut self,
        frame: &mut Frame,
        direct: &Direct,
    ) -> Result<DecodeOutput> {
        #[cfg(test)]
        if std::mem::take(&mut self.inject_failure) {
            return Err("injected decoder-output failure".into());
        }
        let DecoderHandle::Linked(native, _) = &self.handle else {
            return Err("direct Metal pictures need the linked decoder".into());
        };
        let (mut taken, mut reason) = (0, 0);
        // SAFETY: macOS always links this decoder. The frame is an exclusive
        // buffer of the stated size and `direct` outlives the call.
        let result = unsafe {
            ml_decoder_receive_direct(
                native.as_ptr(), frame.0.as_mut_ptr(), frame.0.len() as i32, &mut frame.1,
                import, std::ptr::from_ref(direct).cast_mut().cast(), &mut taken, &mut reason,
            )
        };
        if result == 0 { return Ok(DecodeOutput::Empty); }
        // A refusal counts even if the download that followed it failed too.
        if reason != 0 {
            direct.fail(&match reason {
                METADATA => "the stream is not progressive, uncropped BT.709 SDR".to_owned(),
                _ => format!("a decoded picture was refused ({reason}): {}",
                    native_error(direct.ctx.as_ptr())),
            })?;
        }
        if result != frame.0.len() as i32 {
            return Err(format!("decoder could not output negotiated planar frame ({result})").into());
        }
        if taken != 0 {
            direct.expect.set(Some([frame.1.tags[0], frame.1.tags[1]]));
        }
        Ok(DecodeOutput::Frame)
    }
}
