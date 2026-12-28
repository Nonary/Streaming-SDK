use super::*;
use super::{
    drawing::{DrawInputs, Drawing},
    pacing_plugin::PacingPlugin,
};
use crate::desktop::{Panel, provider::Viewport};
use crate::plugins::native::{Factories, RepairFn, VideoDraw, VideoRepair, VideoSource};
use crate::plugins::sdk_worker::renderer;

#[repr(C)]
struct RepairInput {
    context: *mut c_void,
    run: RepairFn,
    result: i32,
}
use super::timing_snapshot::NativeSnapshot;
use tsuki_sdk::timing_feed::{GraphFrame, TimingSnapshot};
// Synchronous, viewer-local callback. Only the nine numeric capabilities
// cross the SDK boundary. The D3D device and the mode request stay local.
unsafe extern "C" fn select_mode(
    policy: *mut c_void,
    caps: *const [i32; 9],
    output: *mut [u8; 3],
) -> i32 {
    // SAFETY: ml_dxgi_open owns both arrays for this call. The borrow of
    // render_policy lasts through ml_dxgi_open and has no concurrent users.
    let (policy, caps) = unsafe { (&mut *policy.cast::<layers::RenderPolicy>(), &*caps) };
    let mut request = vec![renderer::DXGI_MODE];
    request.extend(caps[..7].iter().map(|&v| v as u8));
    request.extend(caps[7].to_le_bytes());
    request.extend(caps[8].to_le_bytes());
    match policy.query(&request) {
        Ok(reply) => {
            // SAFETY: output is a writable three-byte buffer in ml_dxgi_open.
            unsafe { *output = reply };
            1
        }
        Err(e) => {
            eprintln!("[display] DXGI policy failed: {e}");
            0
        }
    }
}
unsafe extern "C" {
    fn ml_dxgi_points(p: *mut c_void, now: u64, out: *mut GraphFrame, count: u32) -> u32;
    fn ml_dxgi_timing(p: *mut c_void, out: *mut NativeSnapshot, size: usize) -> i32;
    fn ml_dxgi_prepare_window();
    fn ml_dxgi_open(
        w: *mut c_void,
        format: i32,
        hdr: i32,
        pace: *const c_void,
        settings: *const i32,
        fixed_budget: i32,
        width: u32,
        height: u32,
        fps: i32,
        vsync: i32,
        pacing: i32,
        ultra_low_latency: i32,
        layout: *const u8,
        font: *const u8,
        font_len: u32,
        policy: *mut c_void,
        choose: unsafe extern "C" fn(*mut c_void, *const [i32; 9], *mut [u8; 3]) -> i32,
    ) -> *mut c_void;
    fn ml_dxgi_composition_active(p: *mut c_void) -> i32;
    fn ml_dxgi_vrr_active(p: *mut c_void) -> i32;
    fn ml_dxgi_ullm_rate_limit_hz(p: *mut c_void) -> i32;
    fn ml_dxgi_bind_hud(p: *mut c_void, format: streaming_hud::Format);
    fn ml_dxgi_close(p: *mut c_void);
    fn ml_dxgi_shared_open(p: *mut c_void, handle: *mut c_void, gray: u8) -> i32;
    fn ml_dxgi_shared_acquire(p: *mut c_void) -> i32;
    fn ml_dxgi_shared_release(p: *mut c_void) -> i32;
    fn ml_dxgi_device(p: *mut c_void) -> *mut c_void;
    fn ml_dxgi_receive_pyro(
        p: *mut c_void,
        decoder: *mut c_void,
        id: u64,
        meta: *mut FrameMeta,
        packets: *const PyroPacket,
        count: usize,
        critical: u32,
    ) -> i32;
    fn ml_dxgi_submit(
        p: *mut c_void,
        data: *const u8,
        id: u64,
        overlay: i32,
        check_upload: i32,
        meta: *const FrameMeta,
        decoded: u64,
        observation: *mut crate::diagnostics::Sample,
        repair: *mut RepairInput,
        draws: *mut DrawInputs,
    ) -> i32;
    fn ml_dxgi_clock(p: *mut c_void) -> u64;
    fn ml_stats_decode(now: u64, assembled: u64, start: u64);
    fn ml_dxgi_handoff_ready(p: *mut c_void) -> i32;
    fn ml_dxgi_wait_handoff(p: *mut c_void);
    fn ml_dxgi_local_skip(
        p: *mut c_void,
        meta: *const FrameMeta,
        decoded: u64,
        sample: *mut crate::diagnostics::Sample,
    );
    fn ml_dxgi_reset(p: *mut c_void);
    fn ml_dxgi_poll(p: *mut c_void);
    fn ml_dxgi_resolve_trace(
        p: *mut c_void,
        id: u64,
        sample: *mut crate::diagnostics::Sample,
    ) -> i32;
}
const DPI_HINT: &str = "SDL_WINDOWS_DPI_AWARENESS";
pub(super) fn prepare_window() {
    // Embedded clients inherit their host UI's DPI policy. Only the CLI owns
    // the process. SDL 3 declares per-monitor awareness for the whole process
    // unless this hint is set to something it does not know.
    if crate::CLI.load(Ordering::Relaxed) {
        unsafe { ml_dxgi_prepare_window() };
    } else {
        sdl3::hint::set(DPI_HINT, "");
    }
}

#[test]
fn embedded_window_preserves_host_dpi_policy() {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetThreadDpiAwarenessContext() -> *mut c_void;
    }
    let original = unsafe { GetThreadDpiAwarenessContext() };
    prepare_window();
    assert_eq!(unsafe { GetThreadDpiAwarenessContext() }, original);
    assert_eq!(sdl3::hint::get(DPI_HINT).as_deref(), Some(""));
}

pub(super) struct Dxgi {
    p: NonNull<c_void>,
    render_policy: layers::RenderPolicy,
    shared: bool,
    _pacing: Option<PacingPlugin>,
    _hud: Option<streaming_hud::Presentation>,
    repair: Option<Instance<VideoRepair>>,
    drawing: Option<Drawing>,
    overlay: bool,
    stats: bool,
    check_upload: bool,
    // The decoder keeps a reusable CPU buffer even when it wrote only GPU planes.
    direct_frame: Option<u64>,
    direct_shown: bool,
    sample: crate::diagnostics::Sample,
}
crate::plugins::builtin!(Dxgi, "dxgi-render", "DirectX renderer", "video-render/2");

impl Dxgi {
    pub fn open(
        w: &Window,
        mut render_policy: layers::RenderPolicy,
        profile: Profile,
        mut pacing: Option<PacingPlugin>,
        settings: Option<VrrSettings>,
        mode: Mode,
        presentation: Presentation,
        layout: tsuki_sdk::timing_feed::StatsLayout,
        ultra_low_latency: Ullm,
        repair: Option<Factory<VideoRepair>>,
        draws: Factories<VideoDraw>,
        sources: Factories<VideoSource>,
    ) -> Result<Self> {
        static FONT: &[u8] = include_bytes!("../../assets/ModeSeven.ttf");
        let profile_settings = settings.map(|s| s.for_stream(mode.fps));
        let hud = if crate::plugins::authority::isolated() {
            None
        } else {
            streaming_hud::Presentation::for_layout(layout)
        };
        let layout = hud.as_ref().map_or(layout, |p| p.layout);
        let p = NonNull::new(unsafe {
            ml_dxgi_open(
                w.raw().cast(),
                profile.0,
                profile.1.into(),
                pacing.as_ref().map_or(std::ptr::null(), |p| p.table()),
                profile_settings
                    .as_ref()
                    .map_or(std::ptr::null(), |s| s.as_ptr()),
                settings.is_some_and(VrrSettings::fixed_budget).into(),
                mode.width,
                mode.height,
                mode.fps,
                presentation.vsync.into(),
                presentation.pacing.into(),
                ultra_low_latency as i32,
                layout.renderer_bytes().as_ptr(),
                FONT.as_ptr(),
                FONT.len() as u32,
                std::ptr::from_mut(&mut render_policy).cast(),
                select_mode,
            )
        })
        .ok_or(
            "D3D11 presentation unavailable; an interactive Windows graphics session is required",
        )?;
        if let Some(provider) = &hud {
            // Bind before the first draw. Drop joins the DXGI raster thread
            // via ml_dxgi_close before the library is unloaded.
            unsafe { ml_dxgi_bind_hud(p.as_ptr(), provider.formatter()) };
        }
        // Opening the session is where a pacing plugin can still bow out.
        if let Some(pacing) = &mut pacing {
            pacing.check("");
        }
        let mut renderer = Self {
            p,
            render_policy,
            shared: false,
            _pacing: pacing,
            _hud: hud,
            repair: None,
            drawing: None,
            overlay: false,
            stats: false,
            check_upload: false,
            direct_frame: None,
            direct_shown: false,
            sample: Default::default(),
        };
        if let Some(factory) = repair {
            // Borrowed by the module until close, on this viewer thread only.
            let device =
                NonNull::new(unsafe { ml_dxgi_device(p.as_ptr()) }).ok_or("missing DXGI device")?;
            let tolerance_us = VrrSettings::interval_tolerance_us(settings);
            renderer.repair = factory
                .repair(mode, profile, device, tolerance_us)
                .map_err(|e| {
                    crate::incident::warn(
                        "video.repair.open",
                        "FSR Frame Smoothing unavailable",
                        e,
                        "Continuing with the original video",
                    )
                })
                .ok();
        }
        if !draws.is_empty() {
            let device =
                NonNull::new(unsafe { ml_dxgi_device(p.as_ptr()) }).ok_or("missing DXGI device")?;
            renderer.drawing = Some(Drawing::open(draws, sources, mode, profile, device)?);
        }
        Ok(renderer)
    }
}
impl Drop for Dxgi {
    fn drop(&mut self) {
        drop(self.repair.take());
        drop(self.drawing.take());
        unsafe { ml_dxgi_close(self.p.as_ptr()) }
    }
}
impl Renderer for Dxgi {
    fn shared_texture(&mut self, handle: &std::os::windows::io::OwnedHandle, gray: u8) -> bool {
        use std::os::windows::io::AsRawHandle;
        // The presenter imports its own COM reference during this call.
        unsafe { ml_dxgi_shared_open(self.p.as_ptr(), handle.as_raw_handle(), gray) != 0 }
    }
    fn acquire_shared(&mut self) -> bool {
        self.shared = unsafe { ml_dxgi_shared_acquire(self.p.as_ptr()) != 0 };
        self.shared
    }
    fn release_shared(&mut self) -> bool {
        self.shared = false;
        unsafe { ml_dxgi_shared_release(self.p.as_ptr()) != 0 }
    }
    fn timing_snapshot(&self) -> Option<TimingSnapshot> {
        let mut s = NativeSnapshot::default();
        if unsafe { ml_dxgi_timing(self.p.as_ptr(), &mut s, size_of::<NativeSnapshot>()) } == 0 {
            return None;
        }
        let mut graph_frames = vec![GraphFrame::default(); 64];
        let count = unsafe {
            ml_dxgi_points(
                self.p.as_ptr(),
                s.observed_us,
                graph_frames.as_mut_ptr(),
                64,
            )
        };
        graph_frames.truncate(count as usize);
        let presenter = match s.path {
            0 => "dxgi-standard",
            1 => "dxgi-fallback",
            2 => "dxgi-guarded",
            3 => "composition-timed",
            _ => "unknown",
        };
        Some(s.into_snapshot(presenter, graph_frames))
    }
    fn native_stats(&mut self, enabled: bool) -> bool {
        self.stats = enabled;
        true
    }
    fn check_next_upload(&mut self) {
        self.check_upload = true;
    }
    fn composition_active(&self) -> bool {
        unsafe { ml_dxgi_composition_active(self.p.as_ptr()) != 0 }
    }
    fn vrr_active(&self) -> bool {
        unsafe { ml_dxgi_vrr_active(self.p.as_ptr()) != 0 }
    }
    fn ullm_rate_limit_hz(&self) -> Option<i32> {
        let hz = unsafe { ml_dxgi_ullm_rate_limit_hz(self.p.as_ptr()) };
        (hz > 0).then_some(hz)
    }
    fn observation(&self) -> Option<crate::diagnostics::Sample> {
        Some(self.sample)
    }
    fn resolve_trace(&self, id: u64, sample: &mut crate::diagnostics::Sample) -> bool {
        unsafe { ml_dxgi_resolve_trace(self.p.as_ptr(), id, sample) != 0 }
    }
    fn reset_timing(&mut self) {
        if let Some(repair) = &mut self.repair {
            repair.reset();
        }
        if let Some(d) = &mut self.drawing {
            d.reset();
        }
        self.direct_frame = None;
        self.direct_shown = false;
        unsafe { ml_dxgi_reset(self.p.as_ptr()) }
    }
    fn handoff_ready(&mut self) -> Result<bool> {
        match unsafe { ml_dxgi_handoff_ready(self.p.as_ptr()) } {
            0 => Ok(true),
            1 => Ok(false),
            hr => Err(format!("Display handoff failed ({:08x})", hr as u32).into()),
        }
    }
    fn wait_for_handoff(&self) {
        unsafe { ml_dxgi_wait_handoff(self.p.as_ptr()) }
    }
    fn receive_pyro_planes(
        &mut self,
        decoder: NonNull<c_void>,
        id: u64,
        meta: &mut FrameMeta,
        unit: &AccessUnit,
    ) -> i32 {
        if self.check_upload {
            return 0;
        }
        // SAFETY: the linked decoder and D3D context are exclusively held on
        // this thread. All mapped planes are unmapped before the call returns.
        let result = unsafe {
            ml_dxgi_receive_pyro(
                self.p.as_ptr(),
                decoder.as_ptr(),
                id,
                meta,
                unit.pyro_packets.as_ptr(),
                unit.pyro_packets.len(),
                unit.critical_packets,
            )
        };
        if result > 0 {
            self.direct_frame = Some(id);
        }
        result
    }
    fn local_skip(&mut self, frame: &Frame) -> Option<crate::diagnostics::Sample> {
        unsafe { ml_dxgi_local_skip(self.p.as_ptr(), &frame.1, frame.4, &mut self.sample) };
        Some(self.sample)
    }
    fn decoder_output(&mut self, meta: &FrameMeta) -> u64 {
        let decoded = unsafe { ml_dxgi_clock(self.p.as_ptr()) };
        unsafe { ml_stats_decode(decoded, meta.reassembled_us, meta.decode_submit_us) };
        decoded
    }
    fn submit(&mut self, f: &Frame, id: u64, _: Option<&mut Oracle>) -> Result<Submission> {
        let check = !self.shared && std::mem::take(&mut self.check_upload);
        let passes = self.render_policy.passes(
            f,
            layers::PassInputs {
                verify: check,
                repair: self.repair.is_some(),
                overlay: self.overlay,
                stats: self.stats,
                ..Default::default()
            },
        )?;
        let mut repair = self
            .repair
            .as_mut()
            .filter(|_| passes & renderer::REPAIR != 0)
            .map(|instance| {
                let (context, run) = instance.callback();
                RepairInput {
                    context,
                    run,
                    result: 0,
                }
            });
        let (p, sample) = (self.p, &mut self.sample);
        let flags = i32::from(passes & renderer::OVERLAY != 0)
            | (i32::from(passes & renderer::STATS != 0) << 1);
        // Redraw the last accepted picture. The native presenter checks
        // whether newer decode work has already overwritten its planes.
        let direct = !self.shared
            && (self.direct_frame == Some(id) || (f.1.generated() && self.direct_shown));
        let mut submit = |draws: *mut DrawInputs| unsafe {
            ml_dxgi_submit(
                p.as_ptr(),
                if direct || f.0.is_empty() {
                    std::ptr::null()
                } else {
                    f.0.as_ptr()
                },
                id,
                flags,
                check.into(),
                &f.1,
                f.4,
                sample,
                repair.as_mut().map_or(std::ptr::null_mut(), |r| r),
                draws,
            )
        };
        let hr = match &mut self.drawing {
            Some(d) => d.around(submit),
            None => submit(std::ptr::null_mut()),
        };
        if let Some(input) = repair
            && !(0..=1).contains(&input.result)
        {
            self.repair = None;
            crate::incident::warn(
                "video.repair.frame",
                "FSR Frame Smoothing disabled",
                format!("provider returned {}", input.result),
                "Continuing with original frames",
            );
        }
        match hr {
            0 => {
                self.direct_shown = direct;
                Ok(Submission::Accepted)
            }
            n if n > 0 => Ok(Submission::Skipped),
            n => Err(format!("D3D11 presentation failed ({:08x})", n as u32).into()),
        }
    }
    fn viewport(&self) -> Option<Viewport> {
        self.drawing.as_ref()?.viewport
    }
    fn panels(&self) -> &[Panel] {
        self.drawing.as_ref().map_or(&[], |d| &d.panels)
    }
    fn raise(&mut self, panel: String) {
        if let Some(d) = &mut self.drawing {
            d.raise = Some(panel);
        }
    }
    fn can_redraw(&self) -> bool {
        !self.shared && self.drawing.as_ref().is_some_and(Drawing::can_redraw)
    }
    fn redraw(&mut self, now: u64) -> Result<bool> {
        Ok(self.drawing.as_mut().is_some_and(|d| d.redraw(now)))
    }
    fn toggle_overlay(&mut self) {
        self.overlay = !self.overlay;
    }
    fn poll_feedback(&mut self) {
        unsafe { ml_dxgi_poll(self.p.as_ptr()) }
    }
    fn enable_feedback(&mut self) {}
    fn suspend_feedback(&mut self) {}
}
