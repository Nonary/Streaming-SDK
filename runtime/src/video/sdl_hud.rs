use super::timing_snapshot::NativeSnapshot;
use super::*;
use tsuki_sdk::timing_feed::{GraphFrame, StatsLayout, TimingSnapshot};

#[derive(Default)]
#[repr(C)]
pub(super) struct CaptureSample {
    pub client_us: u64,
    pub uncertainty_us: u64,
}

unsafe extern "C" {
    fn ml_stats_start(now: u64, settings: *const i32);
    pub(super) fn ml_stats_decode(now: u64, assembled: u64, start: u64);
    pub(super) fn ml_stats_render(
        now: u64,
        decoded: u64,
        start: u64,
        submit: u64,
        accepted: i32,
        repair: i32,
    );
    fn ml_sdl_hud_create(
        renderer: *mut c_void,
        font: *const u8,
        len: i32,
        timing: *mut c_void,
        layout: *const u8,
    ) -> *mut c_void;
    fn ml_timing_open() -> *mut c_void;
    fn ml_timing_close(timing: *mut c_void);
    fn ml_timing_frame(
        timing: *mut c_void,
        id: u64,
        submit: u64,
        target: u64,
        start: u64,
        prepared: u64,
    );
    fn ml_sdl_snapshot(
        timing: *mut c_void,
        now: u64,
        tracker: *mut c_void,
        fps: u32,
        hz: u32,
        out: *mut NativeSnapshot,
        size: usize,
    ) -> i32;
    fn ml_feedback_annotate(tracker: *mut c_void, now: u64, frames: *mut GraphFrame, count: u32);
    fn ml_sdl_points(timing: *mut c_void, out: *mut GraphFrame, capacity: u32) -> u32;
    fn ml_timing_submit(
        timing: *mut c_void,
        id: u64,
        submit: u64,
        meta: *const FrameMeta,
    ) -> CaptureSample;
    fn ml_timing_reset(timing: *mut c_void);
    fn ml_feedback_gate(tracker: *mut c_void, timing: *mut c_void);
    fn ml_feedback_poll_stats(tracker: *mut c_void, timing: *mut c_void);
    #[cfg(linux_pyrowave)]
    fn ml_sdl_hud_pixels(
        hud: *mut c_void,
        width: *mut i32,
        height: *mut i32,
        stride: *mut i32,
        revision: *mut u64,
    ) -> *const u32;
    fn ml_sdl_hud_bind(hud: *mut c_void, format: streaming_hud::Format);
    fn ml_sdl_hud_close(hud: *mut c_void);
    fn ml_sdl_hud_draw(
        hud: *mut c_void,
        renderer: *mut c_void,
        now: u64,
        width: u32,
        height: u32,
        fps: i32,
        codec: *const c_char,
        tracker: *mut c_void,
    ) -> i32;
}

// Owned by SdlRenderer, which borrows the canvas for its entire lifetime.
pub(super) struct Hud {
    handle: Option<NonNull<c_void>>,
    timing: Option<NonNull<c_void>>,
    layout: StatsLayout,
    presentation: Option<streaming_hud::Presentation>,
    feed: bool,
    pub(super) enabled: bool,
    failed: bool,
    codec: CString,
    mode: Mode,
}

impl Hud {
    pub fn new(mode: Mode, profile: Profile, vrr: Option<VrrSettings>) -> Self {
        let settings = vrr.map(|v| v.for_stream(mode.fps));
        unsafe {
            ml_stats_start(
                ml_frame_clock(),
                settings.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
            )
        };
        let name = match profile.0 {
            1 | 4 => "H.264",
            0x100..=0x800 => "HEVC",
            0x1000..=0x8000 => "AV1",
            _ => "PyroWave",
        };
        let depth = match (profile.ten(), profile.1) {
            (true, true) => " 10-bit HDR",
            (true, false) => " 10-bit SDR",
            _ => "",
        };
        let chroma = if profile.full() { " 4:4:4" } else { "" };
        let codec = format!("{name}{depth}{chroma}");
        #[cfg(test)]
        let codec = if std::env::var_os("SOOKI_TEST_TIMELINE").is_some() {
            let ullm = if std::env::var_os("SOOKI_TEST_DISABLE_ULLM").is_some() {
                "OFF"
            } else {
                "ON"
            };
            format!("{codec} | Replay ULLM {ullm}")
        } else {
            codec
        };
        Self {
            handle: None,
            timing: None,
            layout: StatsLayout::default(),
            presentation: None,
            feed: false,
            enabled: false,
            failed: false,
            mode,
            codec: CString::new(codec).unwrap(),
        }
    }

    pub fn configure(&mut self, layout: StatsLayout, feed: bool) -> Result<()> {
        // A new selection must not unload code still referenced by the rasterizer.
        if let Some(handle) = self.handle.take() {
            unsafe { ml_sdl_hud_close(handle.as_ptr()) };
        }
        self.presentation = if crate::plugins::authority::isolated() {
            None
        } else {
            streaming_hud::Presentation::for_layout(layout)
        };
        self.layout = self.presentation.as_ref().map_or(layout, |p| p.layout);
        self.feed = feed;
        if feed && !self.ensure_history() {
            return Err("cannot allocate SDL presentation timing history".into());
        }
        Ok(())
    }

    #[cfg(linux_pyrowave)]
    pub fn scale_percent(&self) -> u8 {
        self.layout.renderer_bytes()[0]
    }

    fn ensure_history(&mut self) -> bool {
        if self.timing.is_none() {
            self.timing = NonNull::new(unsafe { ml_timing_open() });
        }
        self.timing.is_some()
    }

    pub fn observing(&self) -> bool {
        self.feed || self.enabled
    }

    // An invisible feed keeps both the history and the optional compositor
    // tracker alive. Toggling the text must not create a new feed epoch.
    pub fn visibility(
        &mut self,
        enabled: bool,
        window: &Window,
        tracker: &mut Option<WaylandFeedback>,
        automatic: &mut bool,
    ) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        if !self.feed {
            self.reset();
            if enabled {
                Self::open_tracker(window, tracker, automatic);
            } else if *automatic {
                *tracker = None;
                *automatic = false;
            }
        }
    }

    pub fn open_tracker(
        window: &Window,
        tracker: &mut Option<WaylandFeedback>,
        automatic: &mut bool,
    ) {
        if tracker.is_none() && window.subsystem().current_video_driver() == "wayland" {
            let ptr = unsafe { ml_feedback_open(window.raw().cast(), 1) };
            *tracker = NonNull::new(ptr).map(WaylandFeedback);
            *automatic = tracker.is_some();
        }
    }

    pub fn reset(&mut self) {
        if let Some(timing) = self.timing {
            unsafe { ml_timing_reset(timing.as_ptr()) };
        }
    }

    pub fn record(&self, id: u64, submit: u64, target: u64, start: u64, prepared: u64) {
        let t = self.timing_ptr();
        if !t.is_null() {
            unsafe { ml_timing_frame(t, id, submit, target, start, prepared) };
        }
    }

    pub fn snapshot(
        &self,
        window: &Window,
        backend: &str,
        tracker: Option<&WaylandFeedback>,
    ) -> Option<TimingSnapshot> {
        let timing = self.timing?.as_ptr();
        let tracker = tracker.map_or(std::ptr::null_mut(), |f| f.0.as_ptr());
        let hz = display_hz(window).max(0) as u32;
        let mut snapshot = NativeSnapshot::default();
        // The renderer still owns the tracker and history. Neither pointer
        // escapes to the JSON writer or the presentation worker here.
        if unsafe {
            ml_sdl_snapshot(
                timing,
                ml_frame_clock(),
                tracker,
                self.mode.fps as u32,
                hz,
                &mut snapshot,
                size_of::<NativeSnapshot>(),
            )
        } == 0
        {
            return None;
        }
        let mut graph = vec![GraphFrame::default(); 64];
        let count = unsafe { ml_sdl_points(timing, graph.as_mut_ptr(), graph.len() as u32) };
        graph.truncate(count as usize);
        unsafe {
            ml_feedback_annotate(
                tracker,
                snapshot.observed_us,
                graph.as_mut_ptr(),
                graph.len() as u32,
            )
        };
        Some(snapshot.into_snapshot(backend, graph))
    }

    pub(super) fn sample(
        &mut self,
        id: u64,
        submit: u64,
        meta: Option<&FrameMeta>,
        trace: bool,
    ) -> CaptureSample {
        let timing = self.timing_ptr();
        if timing.is_null() && !trace {
            return CaptureSample::default();
        }
        unsafe {
            ml_timing_submit(
                timing,
                id,
                submit,
                meta.map_or(std::ptr::null(), std::ptr::from_ref),
            )
        }
    }

    pub(super) fn timing_ptr(&self) -> *mut c_void {
        self.timing
            .filter(|_| self.observing())
            .map_or(std::ptr::null_mut(), NonNull::as_ptr)
    }

    pub fn poll(&mut self, tracker: &WaylandFeedback, gate: bool) {
        let timing = self.timing_ptr();
        if gate {
            unsafe { ml_feedback_gate(tracker.0.as_ptr(), timing) };
        } else {
            unsafe { ml_feedback_poll_stats(tracker.0.as_ptr(), timing) };
        }
    }

    pub fn draw(&mut self, canvas: &mut Canvas<Window>, tracker: Option<&WaylandFeedback>) -> i32 {
        self.raster(canvas.raw().cast(), tracker)
    }

    #[cfg(linux_pyrowave)]
    pub fn pixels(
        &mut self,
        tracker: Option<&WaylandFeedback>,
    ) -> (*const u32, i32, i32, i32, u64) {
        self.raster(std::ptr::null_mut(), tracker);
        if self.enabled
            && !self.failed
            && let Some(h) = self.handle
        {
            let (mut w, mut hgt, mut stride, mut revision) = (0, 0, 0, 0);
            let ptr = unsafe {
                ml_sdl_hud_pixels(h.as_ptr(), &mut w, &mut hgt, &mut stride, &mut revision)
            };
            return (ptr, w, hgt, stride, revision);
        }
        (std::ptr::null(), 0, 0, 0, 0)
    }

    fn raster(&mut self, renderer: *mut c_void, tracker: Option<&WaylandFeedback>) -> i32 {
        if !self.enabled || self.failed {
            return 0;
        }
        static FONT: &[u8] = include_bytes!("../../assets/ModeSeven.ttf");
        // The font stays resident for the lifetime of the native FreeType face.
        if self.handle.is_none() && self.ensure_history() {
            self.handle = NonNull::new(unsafe {
                ml_sdl_hud_create(
                    renderer,
                    FONT.as_ptr(),
                    FONT.len() as i32,
                    self.timing_ptr(),
                    self.layout.renderer_bytes().as_ptr(),
                )
            });
            if let (Some(h), Some(presentation)) = (self.handle, &self.presentation) {
                // The library stays resident until the native HUD is closed in Drop.
                unsafe { ml_sdl_hud_bind(h.as_ptr(), presentation.formatter()) };
            }
        }
        let bottom = self.handle.map_or(-1, |h| unsafe {
            ml_sdl_hud_draw(
                h.as_ptr(),
                renderer,
                ml_frame_clock(),
                self.mode.width,
                self.mode.height,
                self.mode.fps,
                self.codec.as_ptr(),
                tracker.map_or(std::ptr::null_mut(), |f| f.0.as_ptr()),
            )
        });
        if bottom < 0 {
            self.failed = true;
            eprintln!("[stats] overlay disabled: {}", sdl3::get_error());
            return 0;
        }
        bottom
    }
}

impl Drop for Hud {
    fn drop(&mut self) {
        if let Some(h) = self.handle {
            unsafe { ml_sdl_hud_close(h.as_ptr()) };
        }
        if let Some(t) = self.timing {
            unsafe { ml_timing_close(t.as_ptr()) };
        }
    }
}
