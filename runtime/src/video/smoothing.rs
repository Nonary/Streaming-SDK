//! SDL and Vulkan video-repair/1 host. The plugin draws into SDL's current framebuffer
//! or supplies a motion phase for the Vulkan presenter.
//! Only this presenter waits and swaps. Targets are monotonic, never scanout data.
use super::*;
use crate::plugins::native::VideoRepair;

#[derive(Default)]
#[repr(C)]
struct Schedule {
    decoded_us: u64,
    refresh_us: u32,
    source_period_us: u32,
    target_us: u64,
    // Optional M7VulkanRepairScheduleV1 tail. GL only writes the prefix.
    fraction: f32,
}

// M7RepairFrameV1 in repair_provider.h, with unused DXGI and legacy fields null.
#[repr(C)]
struct Request {
    size: u32,
    epoch: u32,
    id: u64,
    frame: *const FrameMeta,
    next: *const FrameMeta,
    yuv: *const u8,
    next_yuv: *const u8,
    context: *mut c_void,
    back: *mut c_void,
    target: *mut c_void,
    user: *mut c_void,
    draw_next: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32>,
    previous_target_us: u64,
    now_us: u64,
    schedule: *mut Schedule,
}

// Size-checked M7WaylandRepairFrameV1 extension. The base remains usable
// by an older video-repair/1 provider.
#[repr(C)]
struct WaylandRequest {
    base: Request,
    adaptive: u32,
}

#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(super) struct StallPlan {
    pub(super) wait_us: u32,
    pub(super) fraction: f32,
}

// M7GpuRepairFrameV1. Keep the alignment padding after WaylandRequest.
#[repr(C)]
struct GpuRequest {
    wayland: WaylandRequest,
    stall: *mut StallPlan,
    overlap_us: u64,
    gpu_decode_us: u64,
    gpu_draw_us: u64,
    handoff_us: u64,
    earliest_us: *mut u64,
    // M7AdaptiveRepairFrameV1 tail.
    observe_only: u32,
}

pub(super) struct Smoothing {
    pub(super) stall: StallPlan,
    pub(super) gpu_decode_us: u64,
    pub(super) gpu_draw_us: u64,
    pub(super) observe_only: bool,
    pub(super) earliest: u64,
    pub(super) hold: std::ops::Range<u64>,
    pub(super) overlap: u64,
    plugin: Instance<VideoRepair>,
    previous: u64,
    handoff: u64,
    pub(super) target: u64,
    pub(super) period: u32,
    pub(super) phase: u32,
    pub(super) fraction: f32,
    pub(super) lead: u64,
    refresh: u32,
    disabled: bool,
}

impl Smoothing {
    #[cfg(linux_pyrowave)]
    pub(super) fn deadline_swap(&self) -> bool {
        self.plugin.deadline_swap()
    }

    pub(super) fn open(
        factory: Factory<VideoRepair>,
        canvas: &Canvas<Window>,
        mode: Mode,
        profile: Profile,
        tolerance: u32,
    ) -> Result<Self> {
        if !matches!(canvas.info().name, "opengl" | "opengles2") || profile.ten() || profile.full() {
            return Err("SDL Frame Smoothing requires OpenGL or OpenGL ES and 8-bit 4:2:0 video".into());
        }
        let renderer = NonNull::new(canvas.raw().cast()).ok_or("missing SDL renderer")?;
        Ok(Self::new(
            factory.repair(mode, profile, renderer, tolerance)?,
        ))
    }

    #[cfg(linux_pyrowave)]
    pub(super) fn vulkan(
        factory: Factory<VideoRepair>,
        mode: Mode,
        profile: Profile,
        tolerance: u32,
    ) -> Result<Self> {
        Ok(Self::new(factory.vulkan_repair(mode, profile, tolerance)?))
    }

    fn new(plugin: Instance<VideoRepair>) -> Self {
        Self {
            plugin,
            stall: StallPlan::default(),
            gpu_decode_us: 0,
            gpu_draw_us: 0,
            observe_only: false,
            earliest: 0,
            hold: 0..0,
            overlap: 0,
            previous: 0,
            handoff: 0,
            target: 0,
            period: 0,
            phase: 0,
            fraction: 0.,
            lead: 0,
            refresh: 0,
            disabled: false,
        }
    }

    pub(super) fn reset(&mut self) {
        self.plugin.reset();
        self.stall = StallPlan::default();
        self.gpu_decode_us = 0;
        self.gpu_draw_us = 0;
        self.earliest = 0;
        self.hold = 0..0;
        self.overlap = 0;
        self.previous = 0;
        self.handoff = 0;
        self.target = 0;
        self.phase = 0;
        self.fraction = 0.;
        self.period = 0;
    }

    pub(super) fn prepare(
        &mut self,
        frame: &Frame,
        id: u64,
        window: &Window,
        adaptive: bool,
        can_predict: bool,
    ) -> bool {
        if self.disabled {
            return false;
        }
        // Recheck after display moves and refresh changes. An unknown display
        // period leaves the clock unarmed.
        let hz = window
            .display_index()
            .ok()
            .and_then(|i| window.subsystem().current_display_mode(i).ok())
            .map_or(0, |m| m.refresh_rate);
        let refresh = if (20..=1000).contains(&hz) {
            (1_000_000 + hz as u32 / 2) / hz as u32
        } else {
            0
        };
        if self.refresh != refresh {
            self.reset();
            self.refresh = refresh;
            self.lead = u64::from(refresh / 5).min(1600);
        }
        let mut schedule = Schedule {
            decoded_us: frame.4,
            refresh_us: refresh,
            ..Default::default()
        };
        let now = unsafe { ml_frame_clock() };
        let base = Request {
            size: size_of::<GpuRequest>() as u32,
            epoch: 1,
            id,
            frame: &frame.1,
            next: std::ptr::null(),
            yuv: std::ptr::null(),
            next_yuv: std::ptr::null(),
            context: std::ptr::null_mut(),
            back: std::ptr::null_mut(),
            target: std::ptr::null_mut(),
            user: std::ptr::null_mut(),
            draw_next: None,
            previous_target_us: self.previous,
            now_us: now,
            schedule: &mut schedule,
        };
        self.stall = StallPlan::default();
        self.earliest = 0;
        self.overlap = hold_overlap(&self.hold, &frame.1);
        self.hold = 0..0;
        let request = GpuRequest {
            wayland: WaylandRequest {
                base,
                adaptive: adaptive.into(),
            },
            stall: if can_predict {
                &mut self.stall
            } else {
                std::ptr::null_mut()
            },
            overlap_us: self.overlap,
            gpu_decode_us: std::mem::take(&mut self.gpu_decode_us),
            gpu_draw_us: std::mem::take(&mut self.gpu_draw_us),
            handoff_us: self.handoff,
            earliest_us: &mut self.earliest,
            observe_only: self.observe_only.into(),
        };
        let (context, repair) = self.plugin.callback();
        let mut phase = 0;
        // SAFETY: the session and flushed renderer remain on this thread;
        // the packet metadata and schedule live for the entire synchronous call.
        let code = unsafe { repair(context, std::ptr::from_ref(&request).cast(), &mut phase) };
        if !(0..=1).contains(&code) {
            eprintln!("[judder] frame repair failed, continuing with original frames");
            self.disabled = true;
            self.reset();
            return false;
        }
        self.phase = phase;
        self.fraction = schedule.fraction;
        self.period = schedule.source_period_us;
        self.target = match schedule.target_us {
            t if t > now && t - now <= 25_000 => t,
            _ => 0,
        };
        code == 1
    }

    pub(super) fn submitted(&mut self, submitted: u64, present: u64) {
        if self.disabled {
            return;
        }
        self.handoff = submitted.max(present);
        // A deliberate display hold can exceed the submission lead. It isn't
        // a missed FSR deadline; keep the provider on its own source clock.
        self.previous = if submitted <= self.target.max(present) {
            self.target
        } else {
            submitted + self.lead
        };
    }
}

// A completed packet can wait for the preceding picture on the same
// thread. Count just the intersection, excluding late wakes and GPU work.
fn hold_overlap(hold: &std::ops::Range<u64>, frame: &FrameMeta) -> u64 {
    if frame.reassembled_us == 0 {
        return 0;
    }
    hold.end
        .min(frame.decode_submit_us)
        .saturating_sub(hold.start.max(frame.reassembled_us))
}

#[cfg(test)]
#[test]
fn only_the_previous_hold_inside_the_decode_queue_counts() {
    let frame = FrameMeta {
        reassembled_us: 10_000,
        decode_submit_us: 18_500,
        ..Default::default()
    };
    assert_eq!(hold_overlap(&(8_000..17_000), &frame), 7_000);
    assert_eq!(hold_overlap(&(12_000..21_000), &frame), 6_500);
    assert_eq!(hold_overlap(&(8_000..10_000), &frame), 0);
    assert_eq!(hold_overlap(&(19_000..21_000), &frame), 0);
    assert_eq!(hold_overlap(&(0..0), &frame), 0);
    let invalid = FrameMeta { reassembled_us: 0, ..frame };
    assert_eq!(hold_overlap(&(8_000..17_000), &invalid), 0);
}
