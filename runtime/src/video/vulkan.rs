//! The linked PyroWave decoder and presenter share one device. A frame in the direct
//! path carries metadata only. The renderer submits its draw before the next
//! access unit, so the native two-slot ring never overwrites a held picture.
use super::drawing::{DrawInputs, Drawing};
use super::*;
use crate::desktop::{Panel, provider::Viewport};
use crate::plugins::native::{VideoDraw, VideoSource};
use crate::plugins::sandbox::worker::overlay::{Overlay, SamplePlane};
use crate::plugins::sdk_worker::{Builtin, decoder as codec, renderer};
use crate::session::decode_window::SUCCESSOR;
use std::cell::UnsafeCell;
use std::rc::Rc;
macro_rules! trace_line {
    ($fmt:literal, $($args:tt)*) => {
        {
            let mut line = format!($fmt, $($args)*);
            line.push('\n');
            fsr_trace::record(line.as_bytes());
        }
    };
}
mod deadline_swap;
use deadline_swap::{DeadlineSwap, PairRepair, Preparation, SwapWindow};

// SS_HDR_METADATA in the pinned Limelight.h and StreamingHdr in present.h.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Mastering {
    rgb: [[u16; 2]; 3],
    white: [u16; 2],
    peak: u16,
    black: u16,
    cll: u16,
    fall: u16,
    full_frame: u16,
}
const _: () = assert!(std::mem::size_of::<Mastering>() == 26);

impl Mastering {
    pub(crate) fn from_wire(bytes: [u8; 26]) -> Self {
        let at = |n: usize| u16::from_le_bytes([bytes[2 * n], bytes[2 * n + 1]]);
        Self {
            rgb: [[at(0), at(1)], [at(2), at(3)], [at(4), at(5)]],
            white: [at(6), at(7)],
            peak: at(8),
            black: at(9),
            cll: at(10),
            fall: at(11),
            full_frame: at(12),
        }
    }

    // Safety: only call from a live common-c HDR submit callback.
    pub(crate) unsafe fn from_host() -> Option<Self> {
        let mut metadata = Self::default();
        unsafe { LiGetHdrMetadata(&mut metadata) }.then_some(metadata)
    }
}

// Private presenter ABI, matching StreamingSampler in present.h.
#[repr(C)]
struct Sampler {
    owner: *mut c_void,
    poll: unsafe extern "C" fn(*mut c_void, *const SamplePlane, u32, *mut u32, usize) -> bool,
    color: i32,
}

unsafe extern "C" {
    fn LiGetHdrMetadata(metadata: *mut Mastering) -> bool;
    fn streaming_display_hdr(display: *mut c_void, metadata: *const Mastering);
    #[cfg(test)]
    fn streaming_display_open_input(
        window: *mut c_void,
        profile: i32,
        width: i32,
        height: i32,
        hdr: i32,
        vsync: i32,
        smoothing: i32,
        desaturate: u32,
        luma: *const u32,
        timed_images: i32,
        fps: i32,
        input: Input,
    ) -> *mut c_void;
    fn streaming_display_open_sampled(
        window: *mut c_void,
        profile: i32,
        width: i32,
        height: i32,
        hdr: i32,
        vsync: i32,
        smoothing: i32,
        desaturate: u32,
        luma: *const u32,
        timed_images: i32,
        fps: i32,
        input: Input,
        sampler: *const Sampler,
    ) -> *mut c_void;
    fn streaming_display_readback(
        display: *mut c_void,
        bytes: *const u8,
        length: usize,
        packets: *const PyroPacket,
        count: usize,
        critical: u32,
        planes: *mut u8,
        capacity: usize,
    ) -> i32;
    fn streaming_display_upload(display: *mut c_void, planes: *const u8, length: usize) -> i32;
    fn streaming_display_can_overlap_decode(display: *const c_void) -> i32;
    fn streaming_display_decode(
        display: *mut c_void,
        bytes: *const u8,
        length: usize,
        packets: *const PyroPacket,
        count: usize,
        critical: u32,
    ) -> i32;
    fn streaming_display_hud_scale(display: *mut c_void, percent: u32);
    fn streaming_display_draw_device(display: *mut c_void) -> *mut c_void;
    fn streaming_display_set_draw(display: *mut c_void, inputs: *mut DrawInputs, id: u64, now: u64);
    fn streaming_display_finish_draw(display: *mut c_void);
    fn streaming_display_redraw(display: *mut c_void) -> i32;
    fn streaming_display_draw_frame(
        display: *mut c_void,
        pq: i32,
        fraction: f32,
        pixels: *const u32,
        width: i32,
        height: i32,
        stride: i32,
        revision: u64,
        graph: *const u8,
        count: i32,
        frame: *const FrameMeta,
    ) -> i32;
    fn ml_video_started() -> u64;
    fn ml_feedback_gpu_service(
        tracker: *mut c_void,
        decode: u64,
        draw: u64,
        projection: u64,
        now: u64,
    );
    fn ml_feedback_queue_horizon(tracker: *mut c_void) -> u64;
    fn ml_feedback_visible(tracker: *mut c_void, id: u64) -> u64;
    fn ml_feedback_swap_refresh(tracker: *mut c_void, id: u64, period: u64) -> u32;
    fn ml_feedback_gap_refresh(tracker: *mut c_void) -> u32;
    fn ml_feedback_buffered(tracker: *mut c_void) -> i32;
    fn ml_feedback_swap_release(tracker: *mut c_void, handoff: u64, target: u64) -> u64;
    fn ml_feedback_core_slots(tracker: *mut c_void) -> i32;
    fn ml_feedback_enable_playout(tracker: *mut c_void, images: i32) -> i32;
    fn ml_feedback_ready(tracker: *mut c_void, id: u64, gpu: u64, post_decode: u64);
    fn ml_feedback_ready_lead(tracker: *const c_void) -> u64;
    fn ml_feedback_late_receipt(
        tracker: *mut c_void,
        sequence: u32,
        rtp: u32,
        receive: u64,
        assembled: u64,
        service: u64,
    );
    fn ml_feedback_request_projection(
        tracker: *mut c_void,
        period: u64,
        release: u64,
        sequence: u32,
    );
    fn ml_feedback_preview(tracker: *mut c_void, motion: u64) -> u64;
    fn streaming_display_prepare_projection(display: *mut c_void, phase: f32) -> i32;
    fn streaming_display_prepare_stall(display: *mut c_void, step: u32, phase: f32) -> i32;
    fn streaming_display_prepare_motion(display: *mut c_void) -> i32;
    fn streaming_display_motion_time(display: *const c_void, finish: *mut u64) -> u64;
    fn streaming_display_timed_fifo(display: *const c_void) -> i32;
    fn streaming_display_tag_original(display: *mut c_void, id: u64, decode_call: u64);
    fn streaming_display_retired_ready(
        display: *const c_void,
        id: *mut u64,
        real: *mut u64,
        projection: *mut u64,
    ) -> u64;
    fn streaming_display_start_worker(
        display: *mut c_void,
        clock: unsafe extern "C" fn() -> u64,
        playout: i32,
    ) -> i32;
    fn ml_feedback_pair_target(
        tracker: *const c_void,
        meta: *const FrameMeta,
        now: u64,
        earliest: *mut u64,
    ) -> u64;
    fn ml_feedback_fifo_interval(tracker: *const c_void) -> u64;
    fn ml_feedback_arm(
        tracker: *mut c_void,
        timing: *mut c_void,
        id: u64,
        plan: u64,
        minimum: u64,
        advance_ticks: u32,
        header: extern "C" fn(u32, u32, u64) -> u64,
    );
    fn streaming_display_decode_ready(display: *const c_void, by: u64) -> u64;
    fn streaming_display_interpolation_time(display: *const c_void) -> u64;
    fn ml_feedback_worker_gate(tracker: *mut c_void) -> u64;
    fn streaming_display_enqueue(
        display: *mut c_void,
        target: u64,
        gate: Option<unsafe extern "C" fn(*mut c_void) -> u64>,
        tracker: *mut c_void,
    ) -> i32;
    fn streaming_display_finish(display: *mut c_void, stamp: *mut u64, target: *mut u64) -> i32;
    fn ml_feedback_enable_swaps(tracker: *mut c_void);
    fn ml_feedback_trace_next(tracker: *mut c_void, serial: u64);
    fn streaming_display_end_trace(display: *mut c_void);
    fn streaming_display_trace(
        display: *mut c_void,
        clock: unsafe extern "C" fn() -> u64,
        serial: u64,
    );
    fn ml_feedback_request_swap(tracker: *mut c_void, target: u64);
    fn streaming_display_reset_motion(display: *mut c_void);
    fn streaming_display_predict(display: *mut c_void, fraction: f32) -> i32;
    fn streaming_display_project(display: *mut c_void, step: u32, phase: f32) -> i32;
    fn streaming_display_timed(display: *const c_void) -> i32;
    fn streaming_display_present(display: *mut c_void, lead_us: u64) -> i32;
    #[cfg(test)]
    fn streaming_display_extent(display: *const c_void, width: *mut u32, height: *mut u32);
    fn streaming_display_gpu_time(display: *mut c_void, draw: *mut u64) -> u64;
    fn streaming_display_original_time(display: *const c_void) -> u64;
    fn streaming_display_projection_time(display: *const c_void) -> u64;
    fn streaming_display_changed_pixels(display: *mut c_void, changed: *mut u32) -> u32;
    fn ml_stats_changed_pixels(now: u64, changed: u32, total: u32);
    fn ml_feedback_repair_needed(tracker: *mut c_void) -> i32;
    fn ml_stats_gpu_frame(now: u64, assembled: u64, start: u64, decode_us: u64, draw_us: u64);
    fn streaming_display_close(display: *mut c_void);
}

// STREAMING_INPUT_* in present.h. Only the two provider paths allocate staging buffers.
#[repr(i32)]
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
enum Input {
    #[default]
    Direct = 0,
    Filter = 1,
    Decoder = 2,
}

#[derive(Default)]
pub(super) struct Filters {
    input: Input,
    pub desaturate: u32,
    pub luma: Option<Box<[u32; 1024]>>,
}

impl Filters {
    pub fn select(external: bool, post: &mut Vec<Box<dyn PostProcess>>, profile: Profile) -> Self {
        let mut filters = Self::default();
        if external {
            filters.input = Input::Decoder;
        } else if post.iter().all(|layer| layer.vulkan(&mut filters, profile)) {
            post.clear();
        } else {
            filters = Self {
                input: Input::Filter,
                ..Default::default()
            };
        }
        filters
    }
}

struct Predecoded {
    sequence: u32,
    tags: (u32, u32, u32),
    start: u64,
    result: DecodeOutput,
}

pub(super) struct Display {
    // The presenter polls synchronously on the display thread. Keep the
    // address stable and retain the relays through streaming_display_close.
    _overlay: Option<Box<UnsafeCell<Overlay>>>,
    input: Input,
    ptr: NonNull<c_void>,
    decode_policy: Option<std::cell::RefCell<Builtin>>,
    render_policy: std::cell::RefCell<layers::RenderPolicy>,
    early: std::cell::RefCell<Option<(u64, AccessUnit)>>,
    decoded: std::cell::RefCell<Option<Predecoded>>,
    window: Window,
    sdl: sdl2::Sdl,
}

impl Drop for Display {
    fn drop(&mut self) {
        // Destroy the surface before SDL releases its native window and loader.
        unsafe { streaming_display_close(self.ptr.as_ptr()) }
    }
}

// The presenter's internal ABI uses four plane-layout tags originally
// defined for PyroWave. Only the upload layout crosses this boundary.
// The decoder, filters, drawing plugins and HUD keep the real codec ID.
fn plane_layout(profile: Profile) -> i32 {
    0x10000 << (2 * i32::from(profile.ten()) + i32::from(profile.full()))
}

impl Display {
    pub fn direct(&self) -> bool {
        self.input == Input::Direct
    }

    pub fn open(
        mode: Mode,
        profile: Profile,
        policy: DecoderPolicy,
        pacing: &wayland_pacing::Request,
        smoothing: bool,
        filters: &Filters,
        overlay: Option<Overlay>,
        initially_hidden: bool,
        display_name: Option<&str>,
        display_origin: Option<(i32, i32)>,
    ) -> Result<Rc<Self>> {
        let sdl = sdl2::init()?;
        let video = sdl.video()?;
        let presentation = pacing.presentation.unwrap_or_default();
        if !matches!(video.current_video_driver(), "wayland" | "x11") {
            return Err("Vulkan playback requires a native desktop window".into());
        }
        // External decoders select their own backend and map their own frames.
        let decode_policy = if filters.input == Input::Decoder {
            None
        } else {
            Some(Decoder::plan(codec::DIRECT, policy)?.0.into())
        };
        let mut render_policy = layers::RenderPolicy::new(SdlRenderer::MODULE.id)?;
        let wayland = video.current_video_driver() == "wayland";
        let vrr = pacing.vrr.is_some_and(|v| v.0[0] == 1);
        let [timed_images] = render_policy.query(&[
            renderer::VULKAN_IMAGES,
            wayland.into(),
            pacing.ullm.into(),
            vrr.into(),
            (std::env::var("SOOKI_CORE_SLOTS").as_deref() == Ok("1")).into(),
            (std::env::var("SOOKI_TIMED_FIFO").as_deref() != Ok("0")).into(),
        ])?;
        if timed_images != 0 && !(matches!(timed_images, 3 | 5) && wayland && pacing.ullm && vrr) {
            return Err("invalid Vulkan swapchain policy".into());
        }
        let title = if profile.0 >= 0x10000 {
            "PyroWave"
        } else {
            "Vulkan"
        };
        let mut builder = video.window(
            &format!("{} · {title}", crate::application().name),
            mode.width,
            mode.height,
        );
        builder.vulkan().allow_highdpi().resizable();
        position_window_on_display(&video, &mut builder, display_name, display_origin);
        if initially_hidden {
            builder.hidden();
        }
        if presentation.window != WindowMode::Windowed {
            builder.fullscreen_desktop();
        }
        let window = builder.build()?;
        let color = overlay.as_ref().is_some_and(Overlay::wants_color);
        let overlay = overlay.map(|o| Box::new(UnsafeCell::new(o)));
        let sampler = overlay.as_ref().map(|state| Sampler {
            owner: state.get().cast(),
            poll: Overlay::sample,
            color: color.into(),
        });
        let ptr = NonNull::new(unsafe {
            streaming_display_open_sampled(
                window.raw().cast(),
                plane_layout(profile),
                mode.width as i32,
                mode.height as i32,
                profile.1.into(),
                presentation.vsync.into(),
                smoothing.into(),
                filters.desaturate,
                filters
                    .luma
                    .as_ref()
                    .map_or(std::ptr::null(), |t| t.as_ptr()),
                timed_images.into(),
                mode.fps,
                filters.input,
                sampler
                    .as_ref()
                    .map_or(std::ptr::null(), std::ptr::from_ref),
            )
        })
        .ok_or_else(|| format!("Vulkan presentation failed: {}", sdl2::get_error()))?;
        Ok(Rc::new(Self {
            input: filters.input,
            _overlay: overlay,
            decode_policy,
            render_policy: render_policy.into(),
            early: Default::default(),
            decoded: Default::default(),
            ptr,
            window,
            sdl,
        }))
    }

    pub fn playback<T>(
        self: Rc<Self>,
        mode: Mode,
        profile: Profile,
        policy: DecoderPolicy,
        decoder: Option<Decoder>,
        pacing: &wayland_pacing::Request,
        repair: Option<smoothing::Smoothing>,
        draws: Factories<VideoDraw>,
        sources: Factories<VideoSource>,
        run: impl FnOnce(&mut Playback<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut events = self.sdl.event_pump()?;
        let drawing = if draws.is_empty() {
            None
        } else if let Some(device) =
            NonNull::new(unsafe { streaming_display_draw_device(self.ptr.as_ptr()) })
        {
            let mut plugins = Drawing::open_backend(
                draws,
                sources,
                mode,
                profile,
                device,
                STREAMING_DRAW_VULKAN,
            )?;
            // A redraw or viewport callback can fail while an older frame is
            // still on the GPU. Retire the borrowed objects before close.
            let display = self.clone();
            plugins.before_close = Some(Box::new(move || unsafe {
                streaming_display_finish_draw(display.ptr.as_ptr());
            }));
            (!plugins.is_empty()).then_some(plugins)
        } else {
            crate::incident::warn(
                "video.draw.load",
                "Vulkan drawing unavailable",
                sdl2::get_error(),
                "Continuing with the plain picture",
            );
            None
        };
        let (feedback, scheduled, adaptive) = pacing.tracker(&self.window, mode)?;
        // A provider may reorder, generate or repaint frames. The speculative
        // worker requires exactly one original per packet and no CPU callbacks.
        let can_swap = repair
            .as_ref()
            .is_some_and(smoothing::Smoothing::deadline_swap);
        let slots = std::env::var("SOOKI_CORE_SLOTS").as_deref() == Ok("1");
        let [swap_enabled, core_enabled] = self.render_policy.borrow_mut().query(&[
            renderer::VULKAN_SLOTS,
            (self.direct() && adaptive).into(),
            scheduled.into(),
            repair.is_some().into(),
            can_swap.into(),
            slots.into(),
        ])?;
        let (replacements, core) = (swap_enabled == 1, core_enabled == 1);
        if swap_enabled > 1
            || core_enabled > 1
            || (core || replacements)
                && (!self.direct() || !adaptive || !scheduled || feedback.is_none())
            || replacements && !can_swap
            || core && (!slots || (repair.is_some() && !replacements))
        {
            return Err("unavailable Vulkan handoff policy".into());
        }
        let swap = replacements
            .then(|| DeadlineSwap::new(VrrSettings::interval_tolerance_us(pacing.vrr), mode.fps));
        if replacements {
            let tracker = feedback.as_ref().expect("adaptive Wayland feedback");
            unsafe { ml_feedback_enable_swaps(tracker.0.as_ptr()) };
            eprintln!("[judder] FSR whole-frame deadline replacement active");
        }
        let mut playout = false;
        let mut predictive = false;
        if core {
            let tracker = feedback.as_ref().expect("adaptive Wayland feedback");
            if unsafe { ml_feedback_core_slots(tracker.0.as_ptr()) } == 0 {
                return Err("Core VRR deadline provider unavailable for this profile".into());
            }
            let images = unsafe { streaming_display_timed_fifo(self.ptr.as_ptr()) };
            if std::env::var("SOOKI_TIMED_FIFO").as_deref() != Ok("0") {
                let clock = unsafe { ml_feedback_enable_playout(tracker.0.as_ptr(), images) };
                playout = clock != 0;
                predictive = clock == 2;
            }
            if unsafe {
                streaming_display_start_worker(self.ptr.as_ptr(), ml_frame_clock, playout.into())
            } != 0
            {
                return Err(sdl2::get_error().into());
            }
            eprintln!(
                "[pacing] Core VRR slots, presentation worker, replacements={replacements}, timed_fifo={playout}"
            );
        }
        let mut decoder =
            decoder.unwrap_or_else(|| Decoder::vulkan(self.clone(), mode, profile, policy));
        let renderer = Presenter {
            drawing,
            mastering: VecDeque::new(),
            last_colour: 0,
            trace: false,
            trace_session: None,
            trace_sample: None,
            fps: mode.fps,
            tolerance: VrrSettings::interval_tolerance_us(pacing.vrr),
            serial: 0,
            anchor: 0,
            display: self.clone(),
            feedback,
            repair,
            auto_feedback: false,
            adaptive,
            scheduled,
            hud: sdl_hud::Hud::new(mode, profile, pacing.vrr),
            graph: Default::default(),
            gpu: [0; 4],
            prediction: None,
            cooldown: 0,
            swap,
            queued_draw: None,
            core,
            playout,
            predictive,
            flight: None,
        };
        println!(
            "SDL window initialized ({}, Vulkan renderer)",
            self.window.subsystem().current_video_driver()
        );
        run(&mut Playback::new(
            self.window.clone(),
            Box::new(renderer),
            &mut events,
            &mut decoder,
        ))
    }

    pub(super) fn take_predecoded(&self) -> Option<(u64, AccessUnit)> {
        self.early.take()
    }

    pub(super) fn frame_tags(&self, unit: &AccessUnit) -> Result<(u32, u32, u32)> {
        if let Some(picture) = self.decoded.borrow().as_ref() {
            if picture.sequence != unit.sequence {
                return Err("unexpected predecoded picture".into());
            }
            return Ok(picture.tags);
        }
        let policy = self
            .decode_policy
            .as_ref()
            .ok_or("external decoder owns frame metadata")?;
        Decoder::query_tags(&mut policy.borrow_mut(), unit)
    }

    pub(super) fn decode(
        &self,
        unit: &AccessUnit,
        planes: &mut [u8],
        start: &mut u64,
    ) -> Result<DecodeOutput> {
        if let Some(picture) = self.decoded.take() {
            if picture.sequence != unit.sequence {
                return Err("unexpected predecoded picture".into());
            }
            *start = picture.start;
            return Ok(picture.result);
        }
        self.decode_now(unit, planes)
    }

    fn decode_now(&self, unit: &AccessUnit, planes: &mut [u8]) -> Result<DecodeOutput> {
        // All packet bytes are consumed during this call, without AVPacket staging.
        let status = if self.input == Input::Filter {
            // SAFETY: mapped packets and the negotiated plane slice remain live
            // for this synchronous decode on the presenter's own Vulkan device.
            let n = unsafe {
                streaming_display_readback(
                    self.ptr.as_ptr(),
                    unit.data.as_ptr(),
                    unit.data.len(),
                    unit.pyro_packets.as_ptr(),
                    unit.pyro_packets.len(),
                    unit.critical_packets,
                    planes.as_mut_ptr(),
                    planes.len(),
                )
            };
            if n == planes.len() as i32 {
                1
            } else if n < 0 {
                n
            } else {
                return Err("incomplete planar PyroWave output".into());
            }
        } else {
            unsafe {
                streaming_display_decode(
                    self.ptr.as_ptr(),
                    unit.data.as_ptr(),
                    unit.data.len(),
                    unit.pyro_packets.as_ptr(),
                    unit.pyro_packets.len(),
                    unit.critical_packets,
                )
            }
        };
        match status {
            1 => {
                // Copies the current picture's description before the next
                // swapchain acquire, including a reset on HDR -> SDR.
                unsafe {
                    streaming_display_hdr(
                        self.ptr.as_ptr(),
                        unit.mastering
                            .as_ref()
                            .map_or(std::ptr::null(), std::ptr::from_ref),
                    )
                }
                Ok(DecodeOutput::Frame)
            }
            -2 if !unit.pyro_packets.is_empty() => Ok(DecodeOutput::Skipped(sdl2::get_error())),
            _ => Err(format!("Vulkan decode failed: {}", sdl2::get_error()).into()),
        }
    }
}

const STREAMING_DRAW_VULKAN: u32 = 3;

// Only borrow a plugin table for the synchronous recording call. The WSI
// worker never executes callbacks or touches plugin-owned memory.
fn with_drawing(
    drawing: &mut Option<Drawing>,
    display: *mut c_void,
    id: u64,
    record: impl FnOnce() -> i32,
) -> i32 {
    let Some(drawing) = drawing.as_mut().filter(|d| !d.is_empty()) else {
        return record();
    };
    drawing.around(|inputs| {
        // SAFETY: Drawing owns all input tables until this closure returns.
        // Clear the borrow before processing results and dropping providers.
        unsafe { streaming_display_set_draw(display, inputs, id, ml_frame_clock()) };
        let status = record();
        unsafe { streaming_display_set_draw(display, std::ptr::null_mut(), 0, 0) };
        status
    })
}

struct Presenter {
    drawing: Option<Drawing>,
    // Associate HDR descriptions with decoder output, even on reordered frames.
    mastering: VecDeque<(u32, u32, Option<Mastering>)>,
    last_colour: i32,
    // A projection reuses both the original GPU slot and the feedback sentinel.
    // Give every attempt its own key, including declined attempts.
    trace: bool,
    serial: u64,
    anchor: u64,
    display: Rc<Display>,
    feedback: Option<WaylandFeedback>,
    repair: Option<smoothing::Smoothing>,
    auto_feedback: bool,
    scheduled: bool,
    adaptive: bool,
    hud: sdl_hud::Hud,
    graph: layers::SubmitGraph,
    gpu: [u64; 4],
    prediction: Option<Prediction>,
    cooldown: u8,
    swap: Option<DeadlineSwap>,
    queued_draw: Option<QueuedDraw>,
    core: bool,
    playout: bool,
    predictive: bool,
    flight: Option<Flight>,
    fps: i32,
    tolerance: u32,
    trace_sample: Option<crate::diagnostics::Sample>,
    // Close after feedback disposal and before Playback seals the export.
    trace_session: Option<fsr_trace::Session>,
}

struct Prediction {
    id: u64,
    sequence: u32,
    plan: smoothing::StallPlan,
}

impl Prediction {
    fn due(&self, shown: u64, started: u32) -> Option<u64> {
        (shown != 0
            && started == self.sequence
            && (9_000..=14_000).contains(&self.plan.wait_us)
            && self.plan.fraction > 1.
            && self.plan.fraction <= 1.75)
            .then(|| shown.saturating_add(self.plan.wait_us.into()))
    }
}

#[cfg(test)]
mod replay_clock {
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };

    // RTP, first packet, assembly, optional recorded capture-to-packet delay.
    pub(super) type Sample = (u32, u64, u64, u32);
    // The private presentation worker and the simulated ingress share one clock.
    static TIMELINE: Mutex<Option<(Instant, Vec<Sample>)>> = Mutex::new(None);

    pub(super) struct Replay;
    impl Drop for Replay {
        fn drop(&mut self) {
            *TIMELINE.lock().unwrap() = None;
        }
    }

    pub(super) fn install(start: Instant, times: &[Sample]) -> Replay {
        *TIMELINE.lock().unwrap() = Some((start, times.to_vec()));
        Replay
    }

    // Publish the same header and assembly events for both test builds.
    pub(super) fn current() -> Option<((u32, u32), Duration)> {
        let data = TIMELINE.lock().ok()?;
        let (start, times) = data.as_ref()?;
        let us = start.elapsed().as_micros() as u64;
        let n = times.partition_point(|s| s.1 <= us);
        let header = n.checked_sub(1).map_or((0, 0), |i| (i as u32, times[i].0));
        let wait = times
            .get(n)
            .map_or(Duration::MAX, |s| Duration::from_micros(s.1 - us));
        Some((header, wait))
    }
}

fn video_started() -> (u32, u32) {
    #[cfg(test)]
    if let Some((header, _)) = replay_clock::current() {
        return header;
    }
    let packet = unsafe { ml_video_started() };
    ((packet >> 32) as u32, packet as u32)
}

// The first fragment publishes both fields atomically. A deadline in the
// past permits only a snapshot. Never block ingress or wait for a payload.
fn next_header(current: (u32, u32), deadline: u64) -> ((u32, u32), u64) {
    if video_started() == current {
        let remaining = deadline.saturating_sub(unsafe { ml_frame_clock() });
        let limit = Duration::from_micros(remaining.min(5_000));
        #[cfg(test)]
        if let Some((_, wait)) = replay_clock::current() {
            thread::sleep(limit.min(wait));
            return (video_started(), unsafe { ml_frame_clock() });
        }
        crate::session::wait_video_header(limit, || video_started() == current);
    }
    (video_started(), unsafe { ml_frame_clock() })
}

extern "C" fn playout_header(sequence: u32, rtp: u32, deadline: u64) -> u64 {
    let ((seq, timestamp), _) = next_header((sequence, rtp), deadline);
    (u64::from(seq) << 32) | u64::from(timestamp)
}

struct Flight {
    pair: PairRepair,
    minimum: u64,
    target: u64,
    finished: Option<(u64, i32)>,
    successor: Option<(u32, u64)>,
}

// Wake the viewer as soon as the previous flip frees the worker. Neither
// an absent successor nor a slow packet copy may delay this presentation.
unsafe extern "C" fn overlap_gate(tracker: *mut c_void) -> u64 {
    let deadline = unsafe { ml_feedback_worker_gate(tracker) };
    SUCCESSOR.close();
    deadline
}

struct QueuedDraw {
    id: u64,
    start: u64,
    drawn: u64,
}

impl Presenter {
    fn pending_gap_search(&self, packet: (u32, u32), now: u64) -> Option<(u64, u64, u32)> {
        if !self.playout || self.flight.is_some() {
            return None;
        }
        let tracker = self.feedback.as_ref()?.0.as_ptr();
        let refresh = unsafe { ml_feedback_gap_refresh(tracker) };
        let (at, id) =
            self.swap
                .as_ref()?
                .gap_search(packet, now, refresh.into(), |span| unsafe {
                    ml_feedback_preview(tracker, span)
                })?;
        Some((at, id, refresh))
    }

    fn gap_window(&self, packet: (u32, u32), now: u64, idle: bool) -> Option<SwapWindow> {
        if !self.playout || self.flight.is_some() {
            return None;
        }
        let tracker = self.feedback.as_ref()?.0.as_ptr();
        let refresh = unsafe { ml_feedback_gap_refresh(tracker) };
        let swap = self.swap.as_ref()?;
        let preview = |span| unsafe { ml_feedback_preview(tracker, span) };
        swap.gap_slot(packet, now, refresh.into(), preview)
            .or_else(|| {
                if idle {
                    swap.overdue_slot(packet, refresh.into(), preview)
                        .filter(|w| w.fits(now))
                } else {
                    None
                }
            })
    }

    fn window(&self, packet: (u32, u32), complete: bool) -> Option<SwapWindow> {
        if self.flight.is_some() {
            return None;
        }
        let swap = self.swap.as_ref()?;
        if self.core {
            let tracker = self.feedback.as_ref()?.0.as_ptr();
            let preview = |motion| unsafe { ml_feedback_preview(tracker, motion) };
            if self.playout {
                swap.playout_slot(packet, complete, preview)
            } else {
                swap.core_slot(packet, complete, preview)
            }
        } else if complete {
            swap.slot(packet)
        } else {
            swap.waiting_slot(packet)
        }
    }

    // The worker exclusively borrows the Vulkan queue from enqueue until
    // finish. SDL input stays on the viewer. Never dispatch a flip for an
    // in-flight original before committing its actual submission timestamp.
    fn drain(&mut self) {
        if let Some(flight) = &mut self.flight
            && flight.finished.is_none()
        {
            let mut stamp = 0;
            let status = unsafe {
                streaming_display_finish(self.display.ptr.as_ptr(), &mut stamp, &mut flight.target)
            };
            flight.finished = Some((stamp, status));
        }
    }

    fn smooth_pair(&self, frame: &FrameMeta, now: u64) -> PairRepair {
        let (Some(swap), Some(feedback)) = (&self.swap, &self.feedback) else {
            return PairRepair::default();
        };
        if !self.core || !self.playout || self.flight.is_some() {
            return PairRepair::default();
        }
        swap.pair_repair(
            frame,
            now,
            || {
                // The presenter still owns the tracker. Preview on a copy of
                // the FIFO clock so only the worker gate advances its cursor.
                let mut floor = 0;
                let target =
                    unsafe { ml_feedback_pair_target(feedback.0.as_ptr(), frame, now, &mut floor) };
                (target, floor)
            },
            |deadline| next_header((frame.tags[0], frame.tags[1]), deadline),
            |after, by| {
                let delay = after.saturating_sub(unsafe { ml_frame_clock() });
                if delay > 0 {
                    thread::sleep(Duration::from_micros(delay));
                }
                unsafe { streaming_display_decode_ready(self.display.ptr.as_ptr(), by) }
            },
        )
        .unwrap_or_default()
    }

    fn enqueue_original(
        &mut self,
        frame: &Frame,
        id: u64,
        start: u64,
        pair: PairRepair,
    ) -> Result<()> {
        let minimum = self.swap.as_mut().map_or(0, |swap| {
            swap.recovery_target(frame.1.tags[0], frame.1.receive_us)
        });
        let tracker = self.feedback.as_ref().unwrap();
        let ptr = tracker.0.as_ptr();
        if self.playout {
            // Bind the sample before the worker borrows the renderer. GPU
            // timestamps retire when the decoder reuses this exact slot.
            unsafe {
                streaming_display_tag_original(
                    self.display.ptr.as_ptr(),
                    id,
                    frame.1.decode_submit_us,
                )
            };
        }
        let plan = unsafe {
            wayland_pacing::ml_feedback_plan(ptr, &frame.1, frame.4, start, 0, 0, 0, 0, 0)
        };
        if self.trace {
            self.serial += 1;
            self.anchor = self.serial;
            unsafe {
                streaming_display_trace(self.display.ptr.as_ptr(), ml_frame_clock, self.serial);
                ml_feedback_trace_next(tracker.0.as_ptr(), self.serial);
            }
        }
        // The HUD handle, tracker and display live until drain(). Polling,
        // resets and subsequent queue operations cannot race this borrow.
        unsafe {
            ml_feedback_arm(
                ptr,
                self.hud.timing_ptr(),
                id,
                plan,
                minimum,
                pair.advance_ticks,
                playout_header,
            )
        };
        // Sample the policy before transferring it to the worker. Arm
        // before enqueue so even an immediately open gate ends the wait.
        let horizon = if self.playout
            && self.drawing.is_none()
            && self.swap.is_none()
            && self.repair.is_none()
            && unsafe { streaming_display_can_overlap_decode(self.display.ptr.as_ptr()) } != 0
        {
            unsafe { ml_feedback_queue_horizon(ptr) }
        } else {
            0
        };
        let gate: unsafe extern "C" fn(*mut c_void) -> u64 = if horizon > 0 {
            SUCCESSOR.arm();
            overlap_gate
        } else {
            ml_feedback_worker_gate
        };
        if unsafe { streaming_display_enqueue(self.display.ptr.as_ptr(), 0, Some(gate), ptr) } != 0
        {
            if horizon > 0 {
                SUCCESSOR.close();
            }
            return Err(sdl2::get_error().into());
        }
        self.flight = Some(Flight {
            pair,
            minimum,
            target: 0,
            finished: None,
            successor: None,
        });
        let sequence = frame.1.tags[0];
        if horizon > 0 && !self.try_decode_successor(sequence, horizon)? {
            self.flight.as_mut().unwrap().successor = Some((sequence, horizon));
        }
        Ok(())
    }

    fn try_decode_successor(&self, sequence: u32, horizon: u64) -> Result<bool> {
        if let Some((epoch, unit)) = crate::session::take_video_successor(sequence, horizon) {
            // No tracker or graphics work until drain(). The compute slot's
            // fence protects reuse and the usual draw consumes its semaphore.
            // Qualify the map before submitting work even on this early path.
            // Reuse the same worker result when the decoder dequeues the unit.
            let tags = self.display.frame_tags(&unit)?;
            let start = unsafe { ml_frame_clock() };
            let result = self.display.decode_now(&unit, &mut [])?;
            self.display.decoded.replace(Some(Predecoded {
                sequence: unit.sequence,
                tags,
                start,
                result,
            }));
            self.display.early.replace(Some((epoch, unit)));
            return Ok(true);
        }
        Ok(false)
    }

    fn try_swap(&mut self, window: SwapWindow, trigger: &str) -> Result<()> {
        if self.trace {
            self.serial += 1;
        }
        let decision = unsafe { ml_frame_clock() };
        let tracker = self.feedback.as_ref().unwrap();
        let swap = self.swap.as_mut().unwrap();
        let serial = if self.trace { self.serial } else { 0 };
        let anchor = self.anchor;
        let render = swap.render_us;
        let projection = swap.swap_us;
        let prepared = swap.has_fallback();
        let staged = u8::from(swap.motion_prepared);
        let (motion, finish) = (swap.motion_us, swap.finish_us);
        let phase = if self.core {
            window.projection_phase()
        } else {
            1.0 + window.step as f32
        };
        let phase_ppm = (phase * 1_000_000.0).round() as u32;
        let log = |outcome: &str, drawn: u64, visible: u64, target: u64, release: u64| {
            if serial != 0 {
                trace_line!(
                    "[fsr-v1] id={serial} kind=swap anchor={anchor} seq={} step={} span={} pair_us={} gap_us={} pending_gap={} fifo={} staged={staged} motion_est={motion} finish_est={finish} phase_ppm={phase_ppm} trigger={trigger} decision={decision} cutoff={} render_est={render} projection_est={projection} period={} handoff={} gpu_deadline={} display_lead={} drawn={drawn} visible={visible} target={target} swap_release={release} decision_result={outcome}",
                    window.sequence,
                    window.step,
                    window.span(),
                    window.pair_period,
                    window.gap_us,
                    u8::from(window.pending_gap),
                    u8::from(self.playout),
                    window.cutoff,
                    window.period,
                    window.handoff,
                    window.gpu_deadline(),
                    window.display_lead
                );
            }
        };
        swap.disarm();
        if !window.fits(decision) {
            log("expired", 0, 0, 0, 0);
            return Ok(());
        }
        let refresh =
            unsafe { ml_feedback_swap_refresh(tracker.0.as_ptr(), window.id, window.period) };
        if refresh == 0 {
            log("gate", 0, 0, 0, 0);
            return Ok(());
        }
        let display = self.display.ptr.as_ptr();
        match with_drawing(&mut self.drawing, display, u64::MAX, || unsafe {
            streaming_display_project(display, window.step, phase)
        }) {
            0 => {
                log("unavailable", 0, 0, 0, 0);
                return Ok(());
            }
            1 => (),
            _ => return Err(format!("Vulkan FSR draw failed: {}", sdl2::get_error()).into()),
        }
        let drawn = if self.trace {
            unsafe { ml_frame_clock() }
        } else {
            0
        };
        // A projection uses the same one-presentation gate as an original.
        self.hud.poll(tracker, true);
        let visible = unsafe { ml_feedback_visible(tracker.0.as_ptr(), window.id) };
        let target = if visible != 0 {
            visible + window.period
        } else {
            0
        };
        let timed = unsafe { streaming_display_timed(display) } != 0;
        let release =
            unsafe { ml_feedback_swap_release(tracker.0.as_ptr(), window.handoff, target) };
        let wait = window.present_wait(
            release,
            unsafe { ml_frame_clock() },
            timed.then_some(u64::from(refresh)),
            u64::from(self.tolerance),
        );
        if !self.core && !wait.is_zero() && (!timed || visible != 0) {
            thread::sleep(wait);
        }
        if self.trace {
            unsafe {
                streaming_display_trace(display, ml_frame_clock, serial);
                ml_feedback_trace_next(tracker.0.as_ptr(), serial);
            }
        }
        if self.playout {
            unsafe {
                ml_feedback_request_projection(
                    tracker.0.as_ptr(),
                    window.period,
                    release,
                    window.sequence,
                )
            };
        } else {
            unsafe { ml_feedback_request_swap(tracker.0.as_ptr(), target) };
        }
        let result = if self.core {
            // Same worker and lead as the real path. A replacement must
            // retire before its original planes can be reused for decode.
            if unsafe { streaming_display_enqueue(display, release, None, std::ptr::null_mut()) }
                != 0
            {
                return Err(sdl2::get_error().into());
            }
            let (mut stamp, mut deadline) = (0, 0);
            unsafe { streaming_display_finish(display, &mut stamp, &mut deadline) }
        } else {
            let lead = release.saturating_sub(unsafe { ml_frame_clock() });
            unsafe { streaming_display_present(display, lead) }
        };
        log(
            if result == 0 { "queued" } else { "failed" },
            drawn,
            visible,
            target,
            release,
        );
        match result {
            0 => {
                if self.trace && prepared {
                    trace_line!("[core-slot] selected={} step={}", serial, window.step);
                }
                swap.accept(window);
            }
            1 => self.suspend_feedback(),
            _ => return Err(format!("Vulkan FSR present failed: {}", sdl2::get_error()).into()),
        }
        Ok(())
    }

    fn draw(&mut self, frame: &Frame, id: u64, fraction: f32) -> Result<u64> {
        if !frame.0.is_empty() {
            let display = self.display.ptr.as_ptr();
            if self.display.input == Input::Decoder && !frame.1.generated() {
                let metadata = self
                    .mastering
                    .iter()
                    .rev()
                    .find(|(seq, rtp, _)| (*seq, *rtp) == (frame.1.tags[0], frame.1.tags[1]))
                    .and_then(|(_, _, m)| m.as_ref());
                unsafe {
                    streaming_display_hdr(
                        display,
                        metadata.map_or(std::ptr::null(), std::ptr::from_ref),
                    )
                };
            }
            // SAFETY: the SDK copies planes before returning, after retiring
            // this slot's fence. No plugin-owned storage enters the GPU queue.
            if unsafe { streaming_display_upload(display, frame.0.as_ptr(), frame.0.len()) } != 1 {
                return Err(format!("Vulkan upload failed: {}", sdl2::get_error()).into());
            }
        }
        let (pixels, w, h, stride, revision) = self.hud.pixels(self.feedback.as_ref());
        let (graph, count) = self
            .graph
            .record(&mut self.display.render_policy.borrow_mut())?
            .map_or((std::ptr::null(), -1), |g| (g.as_ptr(), g.len() as i32));
        // HUD and graph remain borrowed only until the per-slot copy returns.
        let display = self.display.ptr.as_ptr();
        // Generated pictures carry all-zero timing. Their planes still use
        // the last real picture's HDR and quantization range.
        if !frame.1.generated() {
            self.last_colour = (frame.1.tags[3] | (frame.1.tags[2] & 2)) as i32;
        }
        let redraw = self.drawing.as_ref().is_some_and(|d| !d.is_empty())
            && frame.0.is_empty()
            && frame.1.generated();
        if with_drawing(&mut self.drawing, display, id, || unsafe {
            if redraw {
                return streaming_display_redraw(display);
            }
            streaming_display_draw_frame(
                display,
                self.last_colour,
                fraction,
                pixels,
                w,
                h,
                stride,
                revision,
                graph,
                count,
                &frame.1,
            )
        }) != 0
        {
            return Err(format!("Vulkan draw failed: {}", sdl2::get_error()).into());
        }
        let drawn = if self.trace || self.hud.observing() {
            unsafe { ml_frame_clock() }
        } else {
            0
        };
        Ok(drawn)
    }

    fn prediction_deadline(&self) -> Option<u64> {
        let p = self.prediction.as_ref()?;
        let f = self.feedback.as_ref()?;
        // Wait for the real Wayland flip. A pending or missing flip is
        // never treated as spare time. The receive thread can veto work.
        unsafe { p.due(ml_feedback_visible(f.0.as_ptr(), p.id), video_started().0) }
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        self.drain();
        if self.drawing.is_some() {
            unsafe { streaming_display_finish_draw(self.display.ptr.as_ptr()) };
            self.drawing = None;
        }
        if self.trace {
            unsafe { streaming_display_end_trace(self.display.ptr.as_ptr()) };
        }
    }
}

impl Renderer for Presenter {
    fn measured_drawing(&mut self) -> Option<&mut Drawing> {
        self.drawing.as_mut()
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
        self.drawing.as_ref().is_some_and(Drawing::can_redraw)
    }
    fn redraw(&mut self, now: u64) -> Result<bool> {
        Ok(self.drawing.as_mut().is_some_and(|d| d.redraw(now)))
    }
    fn start_trace(&mut self, trace: &crate::diagnostics::Trace) {
        match fsr_trace::Session::open(&trace.directory) {
            Ok(session) => self.trace_session = Some(session),
            Err(e) => {
                eprintln!("[fsr] cannot start GPU trace: {e}");
                return;
            }
        }
        self.trace = true;
        unsafe { streaming_display_trace(self.display.ptr.as_ptr(), ml_frame_clock, 0) };
        trace_line!(
            "[fsr-v1] session=begin fps={} tolerance={} units=us",
            self.fps,
            self.tolerance
        );
    }
    fn observation(&self) -> Option<crate::diagnostics::Sample> {
        self.trace_sample
    }
    #[cfg(target_os = "linux")]
    fn resolve_trace(&self, _: u64, sample: &mut crate::diagnostics::Sample) -> bool {
        // The Vulkan worker owns the private Wayland queue until handoff.
        if self.flight.is_some() {
            return false;
        }
        self.feedback.as_ref().is_none_or(|f| f.resolve(sample))
    }
    fn overlap_input_with_decode(&self) -> bool {
        self.core || self.swap.is_some()
    }
    fn handoff_ready(&mut self) -> Result<bool> {
        // Input has been serviced. During what would otherwise be a
        // blocking finish(), take at most one newly assembled original.
        // Resize, cancellation and teardown drain without starting work.
        if let Some(flight) = &mut self.flight
            && flight.finished.is_none()
            && let Some((sequence, horizon)) = flight.successor.take()
            && SUCCESSOR.wait(Duration::from_micros(horizon.min(25_000)))
        {
            self.try_decode_successor(sequence, horizon)?;
        }
        Ok(true)
    }
    fn prepare_handoff(&mut self, frame: &Frame, id: u64, show_stats: bool) -> Result<()> {
        // Queue both GPU stages before polling input. In Core mode also
        // hand off the private feedback queue and WSI image to the worker.
        debug_assert!(self.overlap_input_with_decode() && self.queued_draw.is_none());
        self.native_stats(show_stats);
        let start = unsafe { ml_frame_clock() };
        let pair = self.smooth_pair(&frame.1, start);
        let drawn = self.draw(frame, id, pair.phase)?;
        if self.core {
            self.enqueue_original(frame, id, start, pair)?;
        }
        self.queued_draw = Some(QueuedDraw { id, start, drawn });
        Ok(())
    }
    fn composition_active(&self) -> bool {
        self.scheduled
    }
    fn vrr_active(&self) -> bool {
        self.adaptive
    }
    fn queue_horizon_us(&self) -> u64 {
        if self.flight.is_some() {
            return 0;
        }
        if self.adaptive
            && self.scheduled
            && let Some(f) = &self.feedback
        {
            // SAFETY: same presenter thread and live Wayland tracker as submission.
            unsafe { ml_feedback_queue_horizon(f.0.as_ptr()) }
        } else {
            0
        }
    }
    fn decoder_output(&mut self, meta: &FrameMeta, _: Option<u64>) -> u64 {
        let now = unsafe { ml_frame_clock() };
        if !self.display.direct() {
            // The first GPU query measures upload, not the plugin's decode.
            unsafe { sdl_hud::ml_stats_decode(now, meta.reassembled_us, meta.decode_submit_us) };
            return now;
        }
        // Keep the queue sample on the CPU clock. GPU execution comes from
        // the last completed slot, without a blocking wait on this picture.
        let mut draw = 0;
        let decode = unsafe { streaming_display_gpu_time(self.display.ptr.as_ptr(), &mut draw) };
        let mut changed = 0;
        // Same retired slot as the GPU times. No extra wait or image readback.
        let total =
            unsafe { streaming_display_changed_pixels(self.display.ptr.as_ptr(), &mut changed) };
        if total != 0 {
            unsafe { ml_stats_changed_pixels(now, changed, total) };
        }
        let mut projection = 0;
        let elapsed = unsafe { streaming_display_original_time(self.display.ptr.as_ptr()) };
        let mut pacing_draw = draw;
        let (mut id, mut real_service, mut projection_service) = (0, 0, 0);
        if self.playout
            && let Some(f) = &self.feedback
        {
            // Timestamps 0..3 and 0..1 belong to this same retired image.
            // Their difference includes the gap before drawing, not decode.
            let ready = unsafe {
                streaming_display_retired_ready(
                    self.display.ptr.as_ptr(),
                    &mut id,
                    &mut real_service,
                    &mut projection_service,
                )
            };
            let post_decode = if decode == 0 {
                0
            } else {
                elapsed.saturating_sub(decode)
            };
            unsafe { ml_feedback_ready(f.0.as_ptr(), id, ready, post_decode) };
        }
        if let Some(swap) = &mut self.swap {
            projection = unsafe { streaming_display_projection_time(self.display.ptr.as_ptr()) };
            if self.playout
                && let Some(f) = &self.feedback
            {
                let tracker = f.0.as_ptr();
                swap.display_lead = unsafe { ml_feedback_ready_lead(tracker) };
                let mut finish = 0;
                let motion = unsafe {
                    streaming_display_motion_time(self.display.ptr.as_ptr(), &mut finish)
                };
                if motion != 0 && unsafe { ml_feedback_buffered(tracker) } != 0 {
                    swap.observe_motion(motion, finish);
                }
            }
            let interpolation =
                unsafe { streaming_display_interpolation_time(self.display.ptr.as_ptr()) };
            swap.observe_interpolation(interpolation);
            let ordinary = if interpolation == 0 {
                real_service.max(elapsed)
            } else {
                0
            };
            swap.observe_elapsed(ordinary, projection_service.max(projection));
            // Core VRR sums these fields. Keep the actual per-stage timings
            // for stats, but give both schedulers the same elapsed cost.
            pacing_draw = elapsed.saturating_sub(decode);
        } else if let Some(repair) = &mut self.repair {
            repair.gpu_decode_us = decode;
            repair.gpu_draw_us = draw;
        }
        unsafe {
            ml_stats_gpu_frame(
                now,
                meta.reassembled_us,
                meta.decode_submit_us,
                decode,
                draw,
            )
        };
        if self.adaptive
            && self.scheduled
            && let Some(f) = &self.feedback
        {
            // Query results are from a retired slot, not a wait on this submission.
            unsafe { ml_feedback_gpu_service(f.0.as_ptr(), decode, pacing_draw, projection, now) };
        }
        if decode > 0 {
            self.gpu[0] += decode;
            self.gpu[1] += draw;
            self.gpu[2] += 1;
            self.gpu[3] += elapsed;
            if self.gpu[2] == 600 {
                eprintln!(
                    "[vulkan] 600 completed GPU samples: decode={:.2}ms draw={:.2}ms decode_to_draw_end={:.3}ms",
                    self.gpu[0] as f64 / 600000.,
                    self.gpu[1] as f64 / 600000.,
                    self.gpu[3] as f64 / 600000.
                );
                self.gpu = [0; 4];
            }
        }
        now
    }
    fn configure_stats(
        &mut self,
        layout: streaming_client_sdk::timing_feed::StatsLayout,
        feed: bool,
    ) -> Result<()> {
        self.hud.configure(layout, feed)?;
        unsafe {
            streaming_display_hud_scale(self.display.ptr.as_ptr(), self.hud.scale_percent().into())
        };
        if feed {
            sdl_hud::Hud::open_tracker(
                &self.display.window,
                &mut self.feedback,
                &mut self.auto_feedback,
            );
        }
        Ok(())
    }
    fn timing_snapshot(&self) -> Option<streaming_client_sdk::timing_feed::TimingSnapshot> {
        if self.flight.is_some() {
            return None;
        }
        self.hud.snapshot(
            &self.display.window,
            "pyrowave-vulkan",
            self.feedback.as_ref(),
        )
    }
    fn native_stats(&mut self, enabled: bool) -> bool {
        self.drain();
        self.hud.visibility(
            enabled,
            &self.display.window,
            &mut self.feedback,
            &mut self.auto_feedback,
        );
        true
    }
    fn toggle_overlay(&mut self) {
        let enabled = !self.graph.enabled;
        self.graph = Default::default();
        self.graph.enabled = enabled;
    }
    fn packet_header(&self) -> Option<u64> {
        (self.playout && (self.predictive || self.swap.is_some()))
            .then(|| unsafe { ml_video_started() })
    }
    fn idle_timeout(&self, limit: Duration) -> Duration {
        if let Some(swap) = &self.swap {
            let now = unsafe { ml_frame_clock() };
            let packet = video_started();
            let limit = self
                .gap_window(packet, now, true)
                .map_or(limit, |window| window.timeout(now, limit));
            if let Some((at, _, _)) = self.pending_gap_search(packet, now) {
                return limit.min(Duration::from_micros(at.saturating_sub(now)));
            }
            let Some(window) = self.window(packet, false) else {
                return limit;
            };
            if self.core
                && let Some(plan) = swap.preparation(window, now)
            {
                return limit.min(Duration::from_micros(plan.at().saturating_sub(now)));
            }
            return window.timeout(now, limit);
        }
        self.prediction_deadline().map_or(limit, |due| {
            let now = unsafe { ml_frame_clock() };
            if now > due.saturating_add(2_000) {
                return limit;
            }
            Duration::from_micros(due.saturating_sub(now)).min(limit)
        })
    }
    fn on_idle(&mut self) -> Result<()> {
        if let Some(swap) = &self.swap {
            let packet = video_started();
            let now = unsafe { ml_frame_clock() };
            if let Some(window) = self.gap_window(packet, now, true)
                && window.due(now)
                && video_started() == packet
            {
                if swap.stage_gap(window) {
                    let tracker = self.feedback.as_ref().unwrap().0.as_ptr();
                    let status = unsafe {
                        if !window.fits(ml_frame_clock())
                            || ml_feedback_swap_refresh(tracker, window.id, window.period) == 0
                        {
                            0
                        } else {
                            let display = self.display.ptr.as_ptr();
                            with_drawing(&mut self.drawing, display, u64::MAX, || {
                                streaming_display_prepare_stall(
                                    display,
                                    window.step,
                                    window.projection_phase(),
                                )
                            })
                        }
                    };
                    if status < 0 {
                        return Err(sdl2::get_error().into());
                    }
                    if self.trace && status == 1 {
                        trace_line!(
                            "[fsr-v1] id={} stall_prepare_{}={now}",
                            self.anchor,
                            window.step
                        );
                    }
                    self.swap.as_mut().unwrap().staged_gap(window, status == 1);
                    return Ok(());
                }
                let trigger = if window.pending_gap {
                    "gap_silence"
                } else if window.gap_us != 0 {
                    "gap_header"
                } else {
                    "stall_recovery"
                };
                return self.try_swap(window, trigger);
            }
            if let Some((at, id, refresh)) = self.pending_gap_search(packet, now)
                && now >= at
                && video_started() == packet
            {
                let tracker = self.feedback.as_ref().unwrap().0.as_ptr();
                let status = unsafe {
                    if ml_feedback_swap_refresh(tracker, id, refresh.into()) == 0 {
                        0
                    } else {
                        streaming_display_prepare_motion(self.display.ptr.as_ptr())
                    }
                };
                if status < 0 {
                    return Err(sdl2::get_error().into());
                }
                if self.trace && status == 1 {
                    trace_line!(
                        "[fsr-v1] id={} motion_start={now} gap_search=1",
                        self.anchor
                    );
                }
                self.swap.as_mut().unwrap().searched_gap(now, status == 1);
                return Ok(());
            }
            if let Some(window) = self.window(packet, false) {
                if window.due(now) {
                    self.try_swap(window, "idle")?;
                } else if self.core
                    && let Some(plan) = swap.preparation(window, now)
                    && now >= plan.at()
                {
                    let tracker = self.feedback.as_ref().unwrap().0.as_ptr();
                    let display = self.display.ptr.as_ptr();
                    let status = unsafe {
                        if ml_feedback_swap_refresh(tracker, window.id, window.period) == 0 {
                            0
                        } else {
                            match plan {
                                Preparation::Picture(_) => {
                                    with_drawing(&mut self.drawing, display, u64::MAX, || {
                                        streaming_display_prepare_projection(
                                            display,
                                            window.projection_phase(),
                                        )
                                    })
                                }
                                Preparation::Motion(_) => streaming_display_prepare_motion(display),
                            }
                        }
                    };
                    if status < 0 {
                        return Err(sdl2::get_error().into());
                    }
                    let swap = self.swap.as_mut().unwrap();
                    match plan {
                        Preparation::Picture(_) => {
                            if self.trace && status == 1 {
                                trace_line!(
                                    "[core-slot] prepared_after={} start={} cutoff={}",
                                    self.anchor,
                                    now,
                                    window.cutoff
                                );
                            }
                            swap.prepared(window, status == 1);
                        }
                        Preparation::Motion(_) => {
                            if self.trace && status == 1 {
                                trace_line!(
                                    "[fsr-v1] id={} motion_start={now} motion_cutoff={}",
                                    self.anchor,
                                    window.cutoff
                                );
                            }
                            swap.prepared_motion(status == 1);
                        }
                    }
                }
            }
            return Ok(());
        }
        let Some(due) = self.prediction_deadline() else {
            return Ok(());
        };
        let now = unsafe { ml_frame_clock() };
        if now < due {
            return Ok(());
        }
        let Some(p) = self.prediction.take() else {
            return Ok(());
        };
        if now - due > 2_000 || video_started().0 != p.sequence {
            return Ok(());
        }
        let display = self.display.ptr.as_ptr();
        match with_drawing(&mut self.drawing, display, u64::MAX, || unsafe {
            streaming_display_predict(display, p.plan.fraction)
        }) {
            0 => return Ok(()),
            1 => (),
            _ => return Err(format!("Vulkan prediction failed: {}", sdl2::get_error()).into()),
        }
        // A successful acquire must be presented. The feedback gate uses
        // a reserved ID that cannot collide with an ordinary source sample.
        let tracker = self.feedback.as_ref().expect("matched Wayland flip");
        unsafe { ml_feedback_request(tracker.0.as_ptr(), u64::MAX) };
        match unsafe { streaming_display_present(display, 0) } {
            0 => self.cooldown = 6,
            1 => self.suspend_feedback(),
            _ => {
                return Err(format!("Vulkan predict present failed: {}", sdl2::get_error()).into());
            }
        }
        Ok(())
    }
    fn before_decode(&mut self, unit: &AccessUnit) -> Result<bool> {
        if self.display.input == Input::Decoder {
            if self.mastering.len() == 16 {
                self.mastering.pop_front();
            }
            self.mastering
                .push_back((unit.sequence, unit.rtp, unit.mastering));
        }
        let Some(swap) = &mut self.swap else {
            return Ok(false);
        };
        // PyroWave pictures are independently decodable. Use the incoming
        // picture if it still has time to reach the same slot.
        if !swap.same_format(unit.hdr) {
            swap.clear_cadence();
            return Ok(false);
        }
        let packet = (unit.sequence, unit.rtp);
        // Assembly can win the race with the first-fragment wakeup.
        let now = unsafe { ml_frame_clock() };
        if self.playout
            && let Some(window) = self.gap_window(packet, now, false)
            && !window.pending_gap
            && window.due(now)
            && !unit.pyro_packets.iter().any(|p| p.flags & 1 != 0)
        {
            self.try_swap(window, "gap_packet")?;
        }
        let candidate = self.window(packet, true);
        let checked = if candidate.is_some() || self.trace {
            unsafe { ml_frame_clock() }
        } else {
            0
        };
        if let Some(window) = candidate
            && window.due_for_packet(checked, unit.reassembled_us)
        {
            self.try_swap(window, "packet")?;
        }
        let discard = self
            .swap
            .as_ref()
            .unwrap()
            .superseded(unit.sequence, unit.rtp);
        if self.trace {
            let action = if discard { "superseded" } else { "decode" };
            trace_line!(
                "[fsr-v1] packet={} rtp={} receive={} assembled={} checked={checked} cutoff={} handoff={} action={action} preceding_id={}",
                unit.sequence,
                unit.rtp,
                unit.receive_us,
                unit.reassembled_us,
                candidate.map_or(0, |w| w.cutoff),
                candidate.map_or(0, |w| w.handoff),
                self.serial
            );
        }
        if discard {
            let swap = self.swap.as_mut().unwrap();
            swap.disarm();
            if self.playout && !unit.pyro_packets.iter().any(|p| p.flags & 1 != 0) {
                swap.skipped_source(unit.sequence, unit.rtp, unit.hdr);
                let tracker = self.feedback.as_ref().unwrap().0.as_ptr();
                unsafe {
                    ml_feedback_late_receipt(
                        tracker,
                        unit.sequence,
                        unit.rtp,
                        unit.receive_us,
                        unit.reassembled_us,
                        swap.render_us,
                    );
                }
            }
            unsafe { sdl_hud::ml_stats_render(ml_frame_clock(), 0, 0, 0, 0, -1) };
        } else if !self.playout
            && let Some(swap) = &self.swap
        {
            let wait = swap.recovery_wait(unit.sequence, unit.rtp, unit.receive_us, unsafe {
                ml_frame_clock()
            });
            if !wait.is_zero() {
                thread::sleep(wait);
            }
        }
        Ok(discard)
    }
    fn reset_timing(&mut self) {
        self.mastering.clear();
        self.last_colour = 0;
        self.drain();
        self.prediction = None;
        self.cooldown = 0;
        if let Some(swap) = &mut self.swap {
            swap.clear_cadence();
        }
        self.hud.reset();
        if let Some(draw) = &mut self.drawing {
            unsafe { streaming_display_finish_draw(self.display.ptr.as_ptr()) };
            draw.reset();
        }
        if let Some(repair) = &mut self.repair {
            repair.reset();
        }
        if self.repair.is_some() || self.drawing.is_some() {
            // SAFETY: the presenter owns this live display on the render thread.
            unsafe { streaming_display_reset_motion(self.display.ptr.as_ptr()) };
        }
    }
    fn enable_feedback(&mut self) {
        WaylandFeedback::enable_logging(&self.display.window, &mut self.feedback);
    }
    fn suspend_feedback(&mut self) {
        self.reset_timing();
        if let Some(f) = &self.feedback {
            unsafe { ml_feedback_suspend(f.0.as_ptr()) }
        }
    }
    fn poll_feedback(&mut self) {
        if self.flight.is_some() {
            return;
        }
        if let Some(f) = &self.feedback {
            self.hud.poll(f, false);
        }
    }
    fn submit(&mut self, frame: &Frame, id: u64, _: Option<&mut Oracle>) -> Result<Submission> {
        self.prediction = None;
        self.trace_sample = None;
        let whole_frame = self.overlap_input_with_decode();
        let generated = frame.1.generated();
        // Uploaded filter extras take a plane slot and break the pair used
        // for motion estimation. A draw-only redraw leaves both slots intact.
        if generated
            && !frame.0.is_empty()
            && let Some(repair) = &mut self.repair
        {
            repair.reset();
        }
        let can_predict =
            !generated && !whole_frame && self.adaptive && self.scheduled && !self.auto_feedback;
        self.drain();
        let flight = self.flight.take();
        let pair = flight.as_ref().map_or(PairRepair::default(), |p| p.pair);
        let (repair, minimum) = if let Some(pending) = &flight {
            (None, pending.minimum)
        } else if let Some(swap) = &mut self.swap {
            (
                None,
                swap.recovery_target(frame.1.tags[0], frame.1.receive_us),
            )
        } else {
            (self.repair.as_mut().filter(|_| !generated), 0)
        };
        let mut start = unsafe { ml_frame_clock() };
        let fraction = repair
            .and_then(|r| {
                r.observe_only = can_predict
                    && self.feedback.as_ref().is_some_and(|f| {
                        // The policy owns a separate ordinary VRR timing history.
                        unsafe { ml_feedback_repair_needed(f.0.as_ptr()) == 0 }
                    });
                r.prepare(frame, id, &self.display.window, self.adaptive, can_predict)
                    .then_some(r.fraction)
            })
            .unwrap_or(pair.phase);
        let drawn = if let Some(queued) = self.queued_draw.take() {
            if queued.id != id || !whole_frame {
                return Err("queued Vulkan draw does not match the submitted frame".into());
            }
            start = queued.start;
            queued.drawn
        } else {
            self.draw(frame, id, fraction)?
        };
        // wait_for_slot advances start by the wait duration for stream stats.
        // The feed instead measures the original start through the queued draw.
        let draw_start = start;
        let (target, submit, result) = if let Some(pending) = flight {
            let (stamp, status) = pending.finished.unwrap();
            (pending.target, stamp, status)
        } else {
            let target = wayland_pacing::wait_for_slot(
                self.feedback.as_ref().filter(|_| !self.auto_feedback),
                self.scheduled,
                wayland_pacing::SUBMIT_LEAD_US,
                &mut self.hud,
                self.repair.as_mut().filter(|_| !generated && !whole_frame),
                frame,
                fraction != 0.,
                minimum,
                &mut start,
            );
            if let Some(f) = &self.feedback {
                if self.trace {
                    self.serial += 1;
                    self.anchor = self.serial;
                    unsafe {
                        streaming_display_trace(
                            self.display.ptr.as_ptr(),
                            ml_frame_clock,
                            self.serial,
                        );
                        ml_feedback_trace_next(f.0.as_ptr(), self.serial);
                    }
                }
                unsafe { ml_feedback_request(f.0.as_ptr(), id) };
            }
            let submit = unsafe { ml_frame_clock() };
            let lead = if self.adaptive && self.scheduled {
                target.saturating_sub(submit)
            } else {
                0
            };
            let result = unsafe { streaming_display_present(self.display.ptr.as_ptr(), lead) };
            (target, submit, result)
        };
        if self.trace {
            let m = &frame.1;
            self.trace_sample = Some(crate::diagnostics::Sample {
                target_us: target,
                submitted_us: submit,
                prepared_us: drawn,
                adaptive_eligible: self.adaptive.into(),
                interpolated: (fraction != 0.).into(),
                ..frame.trace_sample(id)
            });
            trace_line!(
                "[fsr-v1] id={} kind=original advance_ticks={} pair_next_rtp={} frame={id} seq={} rtp={} receive={} assembled={} decode_call={} decoded={} drawn={drawn} minimum={minimum} target={target} submit={submit} lost={} decision_result={}",
                self.serial,
                pair.advance_ticks,
                pair.next_rtp,
                m.tags[0],
                m.tags[1],
                m.receive_us,
                m.reassembled_us,
                m.decode_submit_us,
                frame.4,
                m.lost_packets,
                if result == 0 { "queued" } else { "failed" }
            );
        }
        match result {
            0 => (),
            1 => {
                // Surface changed after acquire. Do not attribute the next
                // successful commit to the abandoned picture.
                self.suspend_feedback();
                unsafe {
                    sdl_hud::ml_stats_render(ml_frame_clock(), frame.4, start, submit, 0, -1)
                };
                return Ok(Submission::Skipped);
            }
            _ => return Err(format!("Vulkan present failed: {}", sdl2::get_error()).into()),
        }
        let ready = if let Some(swap) = &mut self.swap {
            if self.predictive {
                // The worker has returned the tracker. Use the committed
                // interval for repair admission until the next original.
                swap.playout_interval = unsafe {
                    ml_feedback_fifo_interval(self.feedback.as_ref().unwrap().0.as_ptr())
                };
            }
            swap.observe(id, &frame.1, submit, target)
        } else {
            if !generated && let Some(repair) = &mut self.repair {
                repair.submitted(submit, target);
            }
            0
        };
        if let Some(f) = &self.feedback
            && !self.auto_feedback
        {
            unsafe { wayland_pacing::ml_feedback_commit(f.0.as_ptr(), id, submit, ready) };
        }
        let repair = self
            .repair
            .as_ref()
            .filter(|_| !generated && !whole_frame)
            .map_or(-1, |_| i32::from(fraction != 0.));
        unsafe { sdl_hud::ml_stats_render(ml_frame_clock(), frame.4, start, submit, 1, repair) };
        self.hud.record(id, submit, target, draw_start, drawn);
        let capture = self
            .hud
            .sample(id, submit, (fraction == 0.).then_some(&frame.1), self.trace);
        if self.trace && capture.client_us != 0 {
            trace_line!(
                "[fsr-v1] id={} capture_client={} capture_uncertainty_us={}",
                self.serial,
                capture.client_us,
                capture.uncertainty_us
            );
        }
        #[cfg(test)]
        if self.trace && fraction == 0. && frame.1.modeled_lead_us != 0 {
            // Keep replay timestamps separate from live host clock measurements.
            trace_line!(
                "[fsr-v1] id={} replay_capture={}",
                self.serial,
                frame
                    .1
                    .receive_us
                    .saturating_sub(u64::from(frame.1.modeled_lead_us))
            );
        }
        if self.cooldown > 0 {
            self.cooldown -= 1;
        } else if can_predict
            && let Some(r) = &self.repair
            && r.stall.wait_us != 0
        {
            self.prediction = Some(Prediction {
                id,
                sequence: frame.1.tags[0],
                plan: r.stall,
            });
        }
        Ok(Submission::Accepted)
    }
}

#[cfg(test)]
mod effects;

#[cfg(test)]
mod tests {
    use super::*;

    // Run in isolation with Vulkan 1.3 (Lavapipe works). test_present plugins
    // checks the pixels. Here the same native stage calls real SDK libraries.
    #[test]
    #[ignore = "requires a Vulkan ICD and development headers"]
    fn vulkan_draw_loads_sdk_examples() -> Result<()> {
        use crate::plugins::packaged::Slot;
        use std::{fs, path::Path, process::Command};

        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let client = Path::new(env!("CARGO_MANIFEST_DIR")).join("../client");
        for (id, subdir, name) in [
            ("video-draw.inset", "vulkan", "inset"),
            ("video-source.pattern", "", "pattern"),
            ("video-draw.zoom", "", "zoom"),
        ] {
            let examples = client.join("examples/draw").join(subdir);
            let binding = format!("{id}.json");
            fs::copy(examples.join(&binding), root.join(&binding))?;
            assert!(Command::new("cc")
                .args(["-std=c11", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-I"])
                .arg(client.join("include"))
                .arg("-Ivendor/pyro/pyrowave/pyrowave/Granite/third_party/khronos/vulkan-headers/include")
                .arg(examples.join(format!("{name}.c")))
                .arg("-o").arg(root.join(format!("core.{id}.so"))).status()?.success());
        }
        let profile = Profile::parse("pyrowave").unwrap();
        let mode = Mode {
            width: 256,
            height: 256,
            fps: 60,
        };
        let display = unsafe {
            streaming_display_open_input(
                std::ptr::null_mut(),
                profile.0,
                256,
                256,
                0,
                1,
                0,
                0,
                std::ptr::null(),
                0,
                0,
                Input::Decoder,
            )
        };
        assert!(!display.is_null(), "{}", sdl2::get_error());
        let device = NonNull::new(unsafe { streaming_display_draw_device(display) })
            .ok_or_else(sdl2::get_error)?;
        let mut drawing = Some(Drawing::open_backend(
            Factories::load(Slot::VideoDraw, Slot::VideoDraw.arranged(root, &[])?)?,
            Factories::load(Slot::VideoSource, Slot::VideoSource.arranged(root, &[])?)?,
            mode,
            profile,
            device,
            STREAMING_DRAW_VULKAN,
        )?);
        let planes = vec![128; profile.size(mode)];
        for id in 1..=4 {
            assert_eq!(
                unsafe { streaming_display_upload(display, planes.as_ptr(), planes.len()) },
                1
            );
            let frame = FrameMeta {
                tags: [id, id * 1500, 1, 0],
                ..Default::default()
            };
            assert_eq!(
                with_drawing(&mut drawing, display, id.into(), || unsafe {
                    streaming_display_draw_frame(
                        display,
                        0,
                        0.,
                        std::ptr::null(),
                        0,
                        0,
                        0,
                        0,
                        std::ptr::null(),
                        -1,
                        &frame,
                    )
                }),
                0,
                "{}",
                sdl2::get_error()
            );
            let d = drawing.as_ref().unwrap();
            assert_eq!(
                d.viewport,
                Some(Viewport::default().crop([0.25, 0.25, 0.5, 0.5]))
            );
            assert_eq!(d.panels.len(), 1);
            assert_eq!(d.panels[0].area, [0.75, 0.75, 0.25, 0.25]);
        }
        unsafe { streaming_display_finish_draw(display) };
        drop(drawing);
        unsafe { streaming_display_close(display) };
        Ok(())
    }

    #[test]
    fn prediction_requires_confirmed_flip_and_no_new_packet() {
        let mut p = Prediction {
            id: 1,
            sequence: u32::MAX,
            plan: smoothing::StallPlan {
                wait_us: 10500,
                fraction: 1.5,
            },
        };
        assert_eq!(p.due(0, u32::MAX), None);
        assert_eq!(p.due(9000, u32::MAX), Some(19500));
        assert_eq!(p.due(9000, 0), None);
        p.plan.fraction = f32::NAN;
        assert_eq!(p.due(9000, u32::MAX), None);
    }

    #[test]
    fn planar_providers_preserve_layer_order_and_the_fast_path() {
        struct Builtin;
        impl PostProcess for Builtin {
            fn apply(&mut self, _: &mut Frame) -> Result<()> {
                Ok(())
            }
            fn vulkan(&self, filters: &mut Filters, _: Profile) -> bool {
                filters.desaturate = 80;
                true
            }
        }
        struct Cpu;
        impl PostProcess for Cpu {
            fn apply(&mut self, _: &mut Frame) -> Result<()> {
                Ok(())
            }
        }
        let profile = Profile::parse("pyrowave10-444-hdr").unwrap();
        let mut layers: Vec<Box<dyn PostProcess>> = vec![Box::new(Builtin)];
        let direct = Filters::select(false, &mut layers, profile);
        assert_eq!(direct.input, Input::Direct);
        assert_eq!(direct.desaturate, 80);
        assert!(layers.is_empty());

        layers.push(Box::new(Builtin));
        layers.push(Box::new(Cpu));
        for (external, expected) in [(false, Input::Filter), (true, Input::Decoder)] {
            let filters = Filters::select(external, &mut layers, profile);
            assert_eq!(filters.input, expected);
            assert_eq!(filters.desaturate, 0);
            assert!(filters.luma.is_none());
            assert_eq!(layers.len(), 2);
        }
    }

    #[test]
    fn rejects_incompatible_consumers_before_window_creation() {
        let signal = Arc::new(AtomicBool::new(false));
        for codec in [
            "pyrowave",
            "pyrowave-444",
            "pyrowave10-hdr",
            "pyrowave10-444-hdr",
        ] {
            let preference = DecodePreference::explicit(codec).unwrap();
            let config = OutputConfig {
                verify_rgb: true,
                ..Default::default()
            };
            let source = OutputSource::Stream;
            let error = with_output(source, &signal, &preference, config, |_| Ok(())).unwrap_err();
            assert!(error.to_string().contains("Vulkan output"));
        }
    }

    #[test]
    fn planar_upload_preserves_depth_and_chroma_for_all_codecs() {
        for (names, layout) in [
            (&["h264", "hevc", "av1", "pyrowave"][..], 0x10000),
            (
                &["h264-444", "hevc-444", "av1-444", "pyrowave-444"][..],
                0x20000,
            ),
            (&["hevc10", "av110-hdr", "pyrowave10"][..], 0x40000),
            (
                &["hevc10-444-hdr", "av110-444", "pyrowave10-444"][..],
                0x80000,
            ),
        ] {
            for name in names {
                let profile = Profile::parse(name).unwrap();
                assert_eq!(plane_layout(profile), layout, "{name}");
                assert_eq!(
                    profile.size(Mode::default()),
                    Profile(layout, profile.1).size(Mode::default())
                );
            }
        }
    }

    // Requires an available 4K HDR test output. Uses the live viewer path
    // without contacting a host or selecting a paired profile.
    #[test]
    #[ignore = "fullscreen test requiring 4K Wayland output and encoded PyroWave input"]
    fn direct_wayland_replay() -> Result<()> {
        let deck = std::env::var_os("SOOKI_TEST_PYROWAVE_1440P_420");
        let data = std::fs::read(match &deck {
            Some(path) => path.clone(),
            None => std::env::var("SOOKI_TEST_PYROWAVE_444")?.into(),
        })?;
        let mut pictures = Vec::new();
        if let Ok(motion) = std::env::var("SOOKI_TEST_MOTION") {
            let mut clip = data.as_slice();
            while !clip.is_empty() && (motion == "all" || pictures.len() < 2) {
                let len =
                    u32::from_be_bytes(clip.get(..4).ok_or("short length")?.try_into()?) as usize;
                assert!((1..=MAX_PYRO_BYTES).contains(&len));
                pictures.push(clip.get(4..4 + len).ok_or("short picture")?);
                clip = &clip[4 + len..];
            }
            assert!(pictures.len() >= 2);
        } else {
            pictures.push(data.as_slice());
        }
        let signal = Arc::new(AtomicBool::new(false));
        let sdr = std::env::var_os("SOOKI_TEST_SDR").is_some();
        let (codec, size) = match (deck.is_some(), sdr) {
            (true, false) => ("pyrowave10-hdr", "2560x1440"),
            (true, true) => ("pyrowave", "2560x1440"),
            (false, false) => ("pyrowave10-444-hdr", "3840x2160"),
            (false, true) => ("pyrowave-444", "3840x2160"),
        };
        let preference = DecodePreference::explicit(codec)?;
        let repair = std::env::var_os("SOOKI_TEST_REPAIR_ROOT");
        let fps: u32 = std::env::var("SOOKI_TEST_FPS")
            .map_or(Ok(if repair.is_some() { 50 } else { 120 }), |s| s.parse())?;
        let frames: u32 = std::env::var("SOOKI_TEST_FRAMES").map_or(Ok(150), |s| s.parse())?;
        assert!((40..=120).contains(&fps) && (1..=fps * 305).contains(&frames));
        let mut timeline = Vec::<replay_clock::Sample>::new();
        if let Some(path) = std::env::var_os("SOOKI_TEST_TIMELINE") {
            for row in std::fs::read_to_string(path)?.lines() {
                let mut fields = row.split_whitespace();
                let rtp = fields.next().ok_or("missing RTP")?.parse()?;
                let first = fields.next().ok_or("missing header")?.parse()?;
                let assembled = fields.next().ok_or("missing assembly")?.parse()?;
                let lead = fields
                    .next()
                    .map(str::parse::<u32>)
                    .transpose()?
                    .unwrap_or(0);
                assert!(lead < 5_000_000);
                assert!(fields.next().is_none() && first <= assembled && assembled < 310_000_000);
                assert!(
                    timeline
                        .last()
                        .is_none_or(|p| p.1 <= first && p.2 <= assembled)
                );
                timeline.push((rtp, first, assembled, lead));
            }
            assert_eq!(timeline.len(), frames as usize);
            // An offline timing-only run may repeat a short encoded clip.
            // Preserve all packet times, including those dropped before decode.
            if std::env::var_os("SOOKI_TEST_LOOP_CLIP").is_none() {
                assert_eq!(timeline.len(), pictures.len());
            } else {
                assert!(!pictures.is_empty());
            }
        }
        let ullm = std::env::var_os("SOOKI_TEST_DISABLE_ULLM").is_none();
        let mut config = OutputConfig {
            mode: Mode::parse(&format!("{size}x{fps}"))?,
            presentation: Some(Presentation {
                pacing: std::env::var_os("SOOKI_TEST_FIXED_PACING").is_some(),
                ..Default::default()
            }),
            ultra_low_latency: if ullm { Ullm::Scheduled } else { Ullm::Off },
            ..Default::default()
        };
        if let Ok(settings) = std::env::var("SOOKI_TEST_VRR") {
            config.vrr = Some(VrrSettings::parse(&settings)?);
        }
        let steady = std::env::var_os("SOOKI_TEST_STEADY").is_some();
        let delay_us = match std::env::var("SOOKI_TEST_DELAY_US") {
            Ok(value) => value.parse::<u64>()?,
            Err(_) if std::env::var_os("SOOKI_TEST_MISSED_DEADLINE").is_some() => 6_000,
            Err(_) => 0,
        };
        assert!(delay_us <= 1_000_000 / u64::from(fps));
        // Explicitly synthetic mastering metadata, never used for live playback.
        let mastering = if let Ok(peak) = std::env::var("SOOKI_TEST_MASTERING") {
            Some(Mastering {
                rgb: [[35400, 14600], [8500, 39850], [6550, 2300]],
                white: [15635, 16450],
                peak: peak.parse()?,
                black: 50,
                ..Default::default()
            })
        } else {
            None
        };
        let jitter = repair.is_some() && !steady;
        let avg = pictures.iter().map(|p| p.len()).sum::<usize>() as f64 / pictures.len() as f64;
        eprintln!(
            "[replay] {} pictures, {:.1} Mbps, synthetic_jitter={jitter}, recorded_times={}, mastering={:?}",
            pictures.len(),
            avg * 8e-6 * f64::from(fps),
            timeline.len(),
            mastering.map(|m| m.peak)
        );
        if let Some(root) = &repair {
            config.providers.pacing = Some(
                crate::plugins::packaged::Slot::Pacing.arranged(std::path::Path::new(root), &[])?,
            );
            if std::env::var_os("SOOKI_TEST_DISABLE_REPAIR").is_none() {
                config.providers.repair =
                    Some(Factory::<crate::plugins::native::VideoRepair>::fixture(
                        std::path::Path::new(root),
                    )?);
            }
        }
        let handoff = std::env::var_os("SOOKI_TEST_CONNECT_MS").is_some();
        config.hide_until_connected = handoff;
        let source = OutputSource::Stream;
        with_output(source, &signal, &preference, config, |player| {
            if let Some(dir) = std::env::var_os("SOOKI_TEST_TRACE_DIR") {
                player.start_trace(std::path::Path::new(&dir), "Wayland replay".into());
            }
            if std::env::var_os("SOOKI_TEST_WAYLAND_FEEDBACK").is_some() {
                player.enable_wayland_feedback();
            }
            assert_eq!(player.composition_active(), ullm);
            assert!(player.frames[0].0.is_empty());
            // Match the normal relative-input session without grabbing any
            // devices or sending input to a host.
            player.window.subsystem().sdl().mouse().show_cursor(false);
            let overlays = std::env::var_os("SOOKI_TEST_NO_HUD").is_none();
            if overlays {
                player.start_overlay();
            }
            if let Ok(ms) = std::env::var("SOOKI_TEST_CONNECT_MS") {
                // Simulated time spent connecting before picture zero arrives.
                let ms = ms.parse::<u64>()?;
                assert!(ms <= 3000);
                let until = Instant::now() + Duration::from_millis(ms);
                while Instant::now() < until {
                    assert!(!player.quit_requested(&signal));
                    thread::sleep(Duration::from_millis(5));
                }
            }
            if handoff {
                let hidden = sdl2::sys::SDL_WindowFlags::SDL_WINDOW_HIDDEN as u32;
                assert_ne!(player.window.window_flags() & hidden, 0);
                player.reveal();
                assert_eq!(player.window.window_flags() & hidden, 0);
            }
            player.enable_input_overlap();
            let start = Instant::now();
            let _replay = (!timeline.is_empty()).then(|| replay_clock::install(start, &timeline));
            let mut queue = Queue::default();
            let mut next = 0;
            let mut startup_drops = 0;
            while next < frames || !queue.empty() {
                // Queue every arrival due before the next decode, including
                // bursts during shader compilation. Exercise the live bounds
                // and account for stale pictures instead of hiding backlog.
                while next < frames {
                    let i = next;
                    let skew = if jitter && i % 8 == 4 { 9000 / fps } else { 0 };
                    let recording = timeline.get(i as usize);
                    let rtp = recording.map_or((i * 90000 + fps / 2) / fps + skew, |s| s.0);
                    let source_us = u64::from(rtp) * 100 / 9;
                    // Delay delivery without changing the intended motion clock.
                    let delay = if i % 20 == 16 { delay_us } else { 0 };
                    let arrival =
                        start + Duration::from_micros(recording.map_or(source_us + delay, |s| s.2));
                    if arrival > Instant::now() {
                        if !queue.empty() {
                            break;
                        }
                        while arrival > Instant::now() {
                            assert!(!player.quit_requested(&signal));
                            player.on_idle()?;
                            let until = arrival.saturating_duration_since(Instant::now());
                            let header = replay_clock::current().map_or(Duration::MAX, |s| s.1);
                            thread::sleep(
                                player
                                    .idle_timeout(until.min(header).min(Duration::from_millis(5))),
                            );
                        }
                    }
                    let assembled = unsafe { ml_frame_clock() }
                        .saturating_sub(arrival.elapsed().as_micros() as u64);
                    let data = pictures[i as usize % pictures.len()];
                    unsafe { ml_stats_input(ml_frame_clock(), i, rtp, 0, 0, 0, 0, 0, 0, 0) };
                    let chunks = data.chunks(1024);
                    assert!(queue.accepts_live(data.len(), true, chunks.len()));
                    queue.push(AccessUnit {
                        data: data.to_vec(),
                        sequence: i,
                        idr: true,
                        rtp,
                        source_us,
                        receive_us: assembled.saturating_sub(recording.map_or(500, |s| s.2 - s.1)),
                        reassembled_us: assembled,
                        capture_host_us: 0,
                        modeled_lead_us: recording.map_or(0, |s| s.3),
                        full_range: false,
                        hdr: !sdr && (steady || i != 5),
                        mastering: if !sdr && (steady || i != 5) {
                            mastering
                        } else {
                            None
                        },
                        arrived: arrival,
                        // Exercise the segment map with intact payloads. The
                        // record walker accepts splits across packet boundaries.
                        pyro_packets: chunks
                            .enumerate()
                            .map(|(i, p)| PyroPacket {
                                size: p.len() as u32,
                                flags: if i == 0 { 2 } else { 0 },
                            })
                            .collect(),
                        critical_packets: 1,
                    });
                    next += 1;
                }
                assert!(!player.quit_requested(&signal));
                let (epoch, unit) = queue
                    .pop_for_playback(true, fps as i32, player.queue_horizon_us(None))
                    .unwrap();
                if unit.sequence < fps {
                    startup_drops = queue.dropped;
                }
                player
                    .viewer
                    .set(overlays && (steady || !(105..120).contains(&unit.sequence)));
                assert_eq!(player.process(epoch, unit)?, DecodeProgress::Normal);
                if player.awaiting_handoff() {
                    assert!(!player.quit_requested(&signal));
                    player.service_handoff()?;
                    assert!(!player.awaiting_handoff());
                }
                let DecoderHandle::Vulkan(display, _) = &player.decoder.handle else {
                    panic!("replay left the Vulkan path");
                };
                let (mut w, mut h) = (0, 0);
                unsafe { streaming_display_extent(display.ptr.as_ptr(), &mut w, &mut h) };
                assert_eq!((w, h), (3840, 2160), "replay requires a true 4K swapchain");
            }
            eprintln!(
                "[replay] {frames} source frames, {} stale before decode ({} in first second), {} submitted in {:.3}s",
                queue.dropped,
                startup_drops,
                player.stats.presented,
                start.elapsed().as_secs_f64()
            );
            // Allow the compositor to respond to the final commit before
            // destroying the tracker. No new frames are submitted here.
            for _ in 0..12 {
                thread::sleep(Duration::from_millis(5));
                assert!(!player.quit_requested(&signal));
            }
            player.report();
            assert!(player.stats.presented > 0);
            assert_eq!(
                player.stats.decoded + queue.dropped + player.stats.superseded,
                u64::from(frames)
            );
            assert_eq!(player.stats.presented, player.stats.decoded);
            Ok(())
        })
    }
}
