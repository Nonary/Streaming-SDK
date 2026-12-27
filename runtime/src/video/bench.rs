//! Benchmark only: `bench-video CLIP --variant=... --mode=WxHxFPS --out=FILE`.
//! D/T/Tr/E drive the decoder unpaced with no window. X/F/M are the paced player
//! with a static texture, the shipped upload, or direct Metal import. `hash` is untimed.
use super::*;
use sdl2::rect::Rect;
use serde_json::{Value, json};
use std::cell::Cell;

// Mirrors M7Bench in modules/client/decoder.c.
#[repr(C)]
#[derive(Clone, Copy)]
struct Native {
    stage: i32,
    timers: i32,
    source_format: i32,
    output_format: i32,
    source_stride: [i32; 4],
    alloc: [u64; 2],
    copy: [u64; 2],
    send: [u64; 2],
    receive: [u64; 2],
    download: [u64; 2],
    export: [u64; 2],
    hardware_frames: u64,
    download_buffers: u64,
    download_data: *const u8,
}
const FULL: i32 = 0;
const NO_DOWNLOAD: i32 = 1;
const NO_EXPORT: i32 = 2;
const REUSE: i32 = 3;

unsafe extern "C" {
    static mut ml_bench: Native;
    fn ml_bench_format(format: i32) -> *const c_char;
    fn clock_gettime_nsec_np(clock: i32) -> u64;
    fn proc_listallpids(buffer: *mut c_void, size: i32) -> i32;
    fn proc_name(pid: i32, buffer: *mut c_void, size: u32) -> i32;
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut c_void) -> i32;
    fn mach_timebase_info(info: *mut [u32; 2]) -> i32;
    fn ml_bench_watch_drawables();
    fn ml_bench_drawables(out: *mut *const [u64; 3], handled: *mut u64) -> u64;
    fn ml_bench_schedule(kind: i32, period_ns: u64, work_ns: u64) -> i32;
    fn ml_bench_qos() -> i32;
    fn ml_bench_wait_until(uptime_ns: u64, spin_ns: u64);
    fn _dyld_image_count() -> u32;
    fn _dyld_get_image_name(index: u32) -> *const c_char;
}

fn native() -> Native {
    // SAFETY: only the benchmark thread touches the decoder and this state.
    unsafe { std::ptr::addr_of!(ml_bench).read() }
}
fn edit(change: impl FnOnce(&mut Native)) {
    // SAFETY: as above; no other reference exists during the closure.
    unsafe { change(&mut *std::ptr::addr_of_mut!(ml_bench)) }
}
fn clear_times() {
    edit(|n| {
        for t in [&mut n.alloc, &mut n.copy, &mut n.send, &mut n.receive, &mut n.download, &mut n.export] {
            *t = [0; 2];
        }
    });
}
// {wall, thread CPU} ns, on the same clocks as the C side.
fn now() -> [u64; 2] {
    const UPTIME_RAW: i32 = 8;
    const THREAD_CPUTIME: i32 = 16;
    // SAFETY: both are valid macOS clock IDs.
    unsafe {
        let cpu = if native().timers == 1 { clock_gettime_nsec_np(THREAD_CPUTIME) } else { 0 };
        [clock_gettime_nsec_np(UPTIME_RAW), cpu]
    }
}

const SPIN_NS: u64 = 300_000;
thread_local!(static HOLD_UNTIL: Cell<u64> = const { Cell::new(0) });
fn wait_until(ns: u64, precise: bool) {
    let t = now()[0];
    if t < ns {
        if precise {
            // SAFETY: plain clock wait.
            unsafe { ml_bench_wait_until(ns, SPIN_NS) }
        } else {
            thread::sleep(Duration::from_nanos(ns - t));
        }
    }
}
// {acquired, blocked, shown} ns for each drawable since `from`.
fn drawables(from: usize) -> (Vec<[u64; 3]>, u64) {
    let (mut p, mut handled) = (std::ptr::null(), 0);
    // SAFETY: static storage; the slots read were filled by this thread, `shown` by Metal.
    unsafe {
        let n = ml_bench_drawables(&mut p, &mut handled) as usize;
        (std::slice::from_raw_parts(p, n)[from.min(n)..].to_vec(), handled)
    }
}
pub(super) const UPDATE: usize = 0;
pub(super) const DRAW: usize = 1;
const PRESENT: usize = 2;

#[derive(Clone, Copy, Default)]
struct Render {
    active: bool,
    timers: bool,
    upload: bool,
    stages: [[u64; 2]; 3],
    returned: u64,
    geometry_changes: u64,
    output: (u32, u32),
    destination: (i32, i32, u32, u32),
    uploads: u64,
    submits: u64,
}
thread_local!(static RENDER: Cell<Render> = Cell::default());

/// Hook for the SDL renderer. Inert unless bench-video armed it.
pub(super) struct Probe {
    render: Render,
    last: [u64; 2],
}
impl Probe {
    pub(super) fn start() -> Self {
        let render = RENDER.get();
        let last = if render.timers { now() } else { [0; 2] };
        Self { render, last }
    }
    pub(super) fn upload(&mut self) -> bool {
        let upload = !self.render.active || self.render.upload;
        self.render.uploads += u64::from(upload);
        upload
    }
    pub(super) fn resume(&mut self) {
        if self.render.timers {
            self.last = now();
        }
    }
    pub(super) fn lap(&mut self, stage: usize) {
        if self.render.timers {
            let t = now();
            self.render.stages[stage] = [t[0] - self.last[0], t[1] - self.last[1]];
            self.last = t;
        }
    }
    /// Everything but draw and present is done: keep the picture until its slot.
    pub(super) fn hold(&mut self) {
        let until = HOLD_UNTIL.get();
        if self.render.active && until != 0 {
            wait_until(until, true);
            self.resume();
        }
    }
    // Centred 2560x1440 in output pixels, instead of the shipped stretch.
    pub(super) fn destination(&mut self, canvas: &Canvas<Window>) -> Result<Option<Rect>> {
        if !self.render.active {
            return Ok(None);
        }
        let (w, h) = canvas.output_size()?;
        let rect = Rect::new((w as i32 - 2560) / 2, (h as i32 - 1440) / 2, 2560, 1440);
        self.render.geometry_changes += u64::from(self.render.output != (w, h));
        self.render.output = (w, h);
        self.render.destination = (rect.x(), rect.y(), rect.width(), rect.height());
        Ok(Some(rect))
    }
    pub(super) fn presented(&mut self) {
        if self.render.active {
            self.lap(PRESENT);
            self.render.returned = now()[0];
            self.render.submits += 1;
            RENDER.set(self.render);
        }
    }
}

const COLUMNS: [&str; 24] = [
    "release_late_ns", "backlog", "alloc_wall", "alloc_cpu", "memcpy_wall", "memcpy_cpu",
    "send_wall", "send_cpu", "receive_wall", "receive_cpu", "download_wall", "download_cpu",
    "export_wall", "export_cpu", "update_wall", "update_cpu", "draw_wall", "draw_cpu",
    "present_wall", "present_cpu", "frame_wall", "frame_cpu", "present_late_ns", "unit_bytes",
];
const IMPORT_COLUMNS: [&str; 2] = ["import_wall", "import_cpu"];
type Row = [i64; COLUMNS.len() + IMPORT_COLUMNS.len()];

fn row(release_late: i64, backlog: i64, begin: [u64; 2], present_late: i64, bytes: usize) -> Row {
    let end = now();
    let n = native();
    let r = RENDER.get().stages;
    let mut out = [0; COLUMNS.len() + IMPORT_COLUMNS.len()];
    out[0] = release_late;
    out[1] = backlog;
    let pairs = [n.alloc, n.copy, n.send, n.receive, n.download, n.export,
                 r[UPDATE], r[DRAW], r[PRESENT], [end[0] - begin[0], end[1] - begin[1]]];
    for (i, pair) in pairs.iter().enumerate() {
        out[2 + 2 * i] = pair[0] as i64;
        out[3 + 2 * i] = pair[1] as i64;
    }
    out[22] = present_late;
    out[23] = bytes as i64;
    out
}

// proc_pid_rusage(RUSAGE_INFO_V6) from <sys/resource.h>. CPU times are Mach ticks.
fn usage(pid: i32) -> Option<Value> {
    let mut b = [0_u64; 64];
    // SAFETY: rusage_info_v6 is 464 bytes: a 16-byte UUID then u64 fields.
    if unsafe { proc_pid_rusage(pid, 6, b.as_mut_ptr().cast()) } != 0 {
        return None;
    }
    let f = |i: usize| b[2 + i];
    Some(json!({
        "pid": pid, "user_ticks": f(0), "system_ticks": f(1), "idle_wakeups": f(2),
        "interrupt_wakeups": f(3), "phys_footprint": f(7), "start_abstime": f(8),
        "instructions": f(29), "cycles": f(30), "billed_energy": f(31),
        "runnable_time": f(34), "pinstructions": f(38), "pcycles": f(39),
        "energy_nj": f(40), "penergy_nj": f(41),
    }))
}
fn snapshot() -> Value {
    let mut pids = vec![0_i32; 8192];
    // SAFETY: the buffer size is given in bytes.
    let count = unsafe { proc_listallpids(pids.as_mut_ptr().cast(), (pids.len() * 4) as i32) };
    let mut services = Vec::new();
    let mut denied = 0;
    for &pid in &pids[..count.max(0) as usize] {
        let mut name = [0_u8; 64];
        // SAFETY: proc_name writes at most the stated size.
        let len = unsafe { proc_name(pid, name.as_mut_ptr().cast(), name.len() as u32) };
        if &name[..len.max(0) as usize] == b"VTDecoderXPCService" {
            match usage(pid) {
                Some(v) => services.push(v),
                None => denied += 1,
            }
        }
    }
    json!({ "at_ns": now()[0], "player": usage(std::process::id() as i32),
            "vt_services": services, "vt_services_unreadable": denied })
}
fn images() -> Vec<String> {
    // SAFETY: names stay valid while the image is loaded; copied immediately.
    unsafe {
        (0.._dyld_image_count())
            .filter_map(|i| {
                let p = _dyld_get_image_name(i);
                (!p.is_null()).then(|| std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned())
            })
            .collect()
    }
}
fn format_name(format: i32) -> String {
    // SAFETY: FFmpeg returns a static string or NULL.
    let p = unsafe { ml_bench_format(format) };
    if p.is_null() { "none".into() }
    else { unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy().into_owned() }
}

struct Options<'a> {
    variant: &'a str,
    mode: Mode,
    profile: Profile,
    profile_name: &'a str,
    out: &'a str,
    frames: u32,
    warmup: u32,
    timers: i32,
    policy: DecoderPolicy,
    window: WindowMode,
    sched: i32,
    precise: bool,
    hold_us: u64,
    burn_us: u64,
}

fn options<'a>(flags: &[&'a str]) -> Result<Options<'a>> {
    let mut o = Options {
        variant: "", mode: Mode::default(), profile: Profile::H264, profile_name: "h264",
        out: "", frames: 1200, warmup: 120, timers: 1,
        policy: DecoderPolicy::Hardware, window: WindowMode::Borderless,
        sched: 0, precise: false, hold_us: 0, burn_us: 0,
    };
    for flag in flags {
        let (key, value) = flag.split_once('=').ok_or("bench-video flags are --name=value")?;
        match key {
            "--variant" => o.variant = value,
            "--mode" => o.mode = Mode::parse(value)?,
            "--profile" => {
                o.profile = Profile::parse(value).ok_or("unknown video profile")?;
                o.profile_name = value;
            }
            "--out" => o.out = value,
            "--frames" => o.frames = value.parse()?,
            "--warmup-frames" => o.warmup = value.parse()?,
            "--timers" => o.timers = match value {
                "on" => 1,
                "reduced" => 2,
                "off" => 0,
                _ => return Err("--timers=on|reduced|off".into()),
            },
            "--sched" => o.sched = ["default", "interactive", "utility", "background", "realtime"]
                .iter().position(|n| *n == value).ok_or("unknown --sched")? as i32,
            "--wait" => o.precise = match value { "sleep" => false, "precise" => true, _ => return Err("--wait=sleep|precise".into()) },
            "--burn-us" => o.burn_us = value.parse()?,
            "--hold-us" => o.hold_us = value.parse()?,
            "--decoder" => o.policy = DecoderPolicy::parse(value)?,
            "--window" => o.window = if value == "windowed" { WindowMode::Windowed }
                          else { WindowMode::Borderless },
            _ => return Err(format!("unknown bench-video flag {key}").into()),
        }
    }
    if !["D", "T", "Tr", "E", "P", "Q", "X", "F", "M", "hash"].contains(&o.variant) || o.out.is_empty() {
        return Err("bench-video needs --variant=D|T|Tr|E|X|F|M|hash and --out=FILE".into());
    }
    if o.profile.full() || (o.profile.ten() && matches!(o.variant, "Tr" | "X" | "F" | "M")) {
        return Err("Tr, X, F and M take 8-bit 4:2:0 only".into());
    }
    if matches!(o.variant, "P" | "Q" | "X" | "F" | "M") && o.warmup == 0 {
        return Err("X, F and M measure from the last warm-up frame and need at least one".into());
    }
    if o.variant == "M" {
        if !cfg!(metal_direct) {
            return Err("variant M requires a build with the linked Metal direct path".into());
        }
        if !matches!(o.profile_name, "h264" | "hevc" | "av1") {
            return Err("variant M requires an ordinary 8-bit 4:2:0 SDR profile".into());
        }
        if o.frames == 0 {
            return Err("variant M requires at least one measured frame".into());
        }
    }
    if o.variant != "hash" && o.policy != DecoderPolicy::Hardware {
        return Err("measured variants require the hardware decoder".into());
    }
    Ok(o)
}

// The clip is preloaded; only this metadata changes between loops.
struct Clip {
    units: Vec<AccessUnit>,
    sent: u32,
    fps: u64,
}
impl Clip {
    fn load(path: &Path, o: &Options) -> Result<Self> {
        let bytes = std::fs::read(path)?;
        let mut input = bytes.as_slice();
        let mut units = Vec::new();
        while let Some(mut unit) = read_fixture_unit(&mut input, units.len() as u32)? {
            unit.hdr = o.profile.1;
            units.push(unit);
        }
        units.first_mut().ok_or("empty clip")?.idr = true;
        Ok(Self { units, sent: 0, fps: o.mode.fps as u64 })
    }
    fn next(&mut self) -> &AccessUnit {
        let sequence = self.sent;
        self.sent += 1;
        let index = sequence as usize % self.units.len();
        let unit = &mut self.units[index];
        unit.sequence = sequence;
        unit.rtp = (u64::from(sequence) * 90_000 / self.fps) as u32;
        unit.source_us = u64::from(sequence) * 1_000_000 / self.fps;
        // SAFETY: monotonic clock with no preconditions.
        unit.reassembled_us = unsafe { ml_frame_clock() };
        unit
    }
}

struct Measured {
    rows: Vec<Row>,
    start: Value,
    end: Value,
    elapsed_ns: u64,
    units: u64,
    decoded: u64,
    submitted: u64,
    leases: (u64, u64),
    extra: Value,
}

fn unpaced(o: &Options, clip: &mut Clip, signal: &AtomicBool) -> Result<Measured> {
    let preference = DecodePreference::Explicit(o.profile);
    let mut decoder = Decoder::open(&preference, o.mode, o.policy)?;
    let mut frame = decoder.frame();
    edit(|n| n.stage = match o.variant {
        "D" => NO_DOWNLOAD,
        "T" => NO_EXPORT,
        "Tr" => REUSE,
        _ => FULL,
    });
    let mut rows = Vec::with_capacity(o.frames as usize);
    let (mut start, mut begun, mut decoded) = (Value::Null, 0, 0);
    let mut before = native();
    for i in 0..o.warmup + o.frames {
        if signal.load(Ordering::Acquire) {
            return Err("interrupted".into());
        }
        if i == o.warmup {
            before = native();
            start = snapshot();
            begun = now()[0];
            decoded = 0;
        }
        clear_times();
        let unit = clip.next();
        let bytes = unit.data.len();
        let t = now();
        decoder.send(unit)?;
        if matches!(decoder.receive(&mut frame, Some(unit))?, DecodeOutput::Frame) {
            decoded += 1;
        }
        if i >= o.warmup {
            rows.push(row(0, 0, t, 0, bytes));
        }
    }
    let elapsed_ns = now()[0] - begun;
    let end = snapshot();
    let after = native();
    Ok(Measured {
        rows, start, end, elapsed_ns, units: o.frames.into(), decoded, submitted: 0,
        leases: decoder.surface_counts(),
        extra: json!({
            "hardware_frames": after.hardware_frames - before.hardware_frames,
            "download_buffer_changes_total": after.download_buffers,
            "frame_bytes": frame.0.len(),
        }),
    })
}

fn schedule(o: &Options) -> Result<()> {
    let period = 1_000_000_000 / o.mode.fps as u64;
    // SAFETY: changes only the calling thread.
    let status = unsafe { ml_bench_schedule(o.sched, period, period / 2) };
    if status == 0 { Ok(()) } else { Err(format!("--sched failed: {status}").into()) }
}

/// P and Q: the paced loop with no window. P only decodes, like X and M. Q also
/// downloads and exports, like F without its upload.
fn windowless(o: &Options, clip: &mut Clip, signal: &AtomicBool) -> Result<Measured> {
    let preference = DecodePreference::Explicit(o.profile);
    let mut decoder = Decoder::open(&preference, o.mode, o.policy)?;
    let mut frame = decoder.frame();
    edit(|n| n.stage = if o.variant == "P" { NO_DOWNLOAD } else { FULL });
    schedule(o)?;
    let period = 1_000_000_000_u64 / o.mode.fps as u64;
    let first = now()[0] + 20_000_000;
    let mut rows = Vec::with_capacity(o.frames as usize);
    let (mut start, mut last, mut before, mut decoded) = (Value::Null, 0, 0, 0);
    for i in 0..u64::from(o.warmup + o.frames) {
        if signal.load(Ordering::Acquire) {
            return Err("interrupted".into());
        }
        if i == u64::from(o.warmup) {
            before = last;
            decoded = 0;
            start = snapshot();
        }
        let due = first + i * 1_000_000_000 / o.mode.fps as u64;
        wait_until(due, o.precise);
        let release = now()[0] as i64 - due as i64;
        clear_times();
        let unit = clip.next();
        let bytes = unit.data.len();
        let begin = now();
        decoder.send(unit)?;
        if matches!(decoder.receive(&mut frame, Some(unit))?, DecodeOutput::Frame) {
            decoded += 1;
        }
        if o.hold_us != 0 {
            wait_until(due + o.hold_us * 1000, true);
        }
        last = now()[0];
        if i >= u64::from(o.warmup) {
            rows.push(row(release, release.max(0) / period as i64, begin, last as i64 - due as i64, bytes));
        }
    }
    let end = snapshot();
    Ok(Measured {
        rows, start, end, elapsed_ns: last - before, units: o.frames.into(), decoded,
        submitted: 0, leases: decoder.surface_counts(),
        extra: json!({ "period_ns": period }),
    })
}

fn paced(o: &Options, clip: &mut Clip, signal: &AtomicBool) -> Result<Measured> {
    let preference = DecodePreference::Explicit(o.profile);
    // A Spaces fullscreen window stops below the menu bar when macOS is set to
    // keep it visible, which would clip the 2560x1440 picture. Cover the display.
    sdl2::hint::set("SDL_VIDEO_MAC_FULLSCREEN_SPACES", "0");
    let mut output = Output::open(
        true, &preference, o.mode, o.policy, None, o.window,
        wayland_pacing::Request {
            presentation: None, vrr: None, ullm: false, plugin: None, loaded: Default::default(),
        },
        None, Default::default(), Default::default(),
    )?;
    #[cfg(metal_direct)]
    {
        output.metal = if o.variant == "M" { metal::Policy::Required } else { metal::Policy::Off };
    }
    // SAFETY: installed once, before the first measured drawable.
    unsafe { ml_bench_watch_drawables() };
    let renderer = output.canvas.info().name;
    let driver = output.driver;
    RENDER.set(Render { active: true, timers: o.timers != 0, upload: true, ..Default::default() });
    let result = output.playback(|playback| {
        let video = playback.window.subsystem().clone();
        #[cfg(metal_direct)]
        let mut direct_before = metal::Counts::default();
        #[cfg(metal_direct)]
        if o.variant == "M" {
            let direct = playback.renderer.direct().ok_or("variant M requires a direct renderer")?;
            direct.timer.set((o.timers != 0).then_some(now as fn() -> [u64; 2]));
        }
        // Prime the same path as the run. X needs one upload before it can redraw.
        playback.window.raise();
        playback.decode_unit(0, clip.next())?;
        if o.variant == "X" {
            edit(|n| n.stage = NO_DOWNLOAD);
            let mut render = RENDER.get();
            render.upload = false;
            RENDER.set(render);
        }
        schedule(o)?;
        let mut drawn_before = 0;
        let period = 1_000_000_000_u64 / o.mode.fps as u64;
        let deadline = |first: u64, i: u64| first + i * 1_000_000_000 / o.mode.fps as u64;
        let first = now()[0] + 20_000_000;
        let mut rows = Vec::with_capacity(o.frames as usize);
        let mut start = Value::Null;
        let mut before = (native(), RENDER.get(), 0, 0);
        let mut flags = 0;
        let mut hidden = 0_u32;
        for i in 0..u64::from(o.warmup + o.frames) {
            if playback.quit_requested(signal) {
                return Err("benchmark window was closed or interrupted".into());
            }
            playback.service_handoff()?;
            if i == u64::from(o.warmup) {
                before = (native(), RENDER.get(), playback.stats.decoded, playback.stats.presented);
                flags = playback.window.window_flags();
                start = snapshot();
                drawn_before = drawables(0).0.len();
                #[cfg(metal_direct)]
                if o.variant == "M" {
                    direct_before = metal::Direct::counts();
                }
            }
            // Absolute deadlines. A late frame goes at once and is never skipped.
            let due = deadline(first, i);
            wait_until(due, o.precise);
            let t = now()[0];
            HOLD_UNTIL.set(if o.hold_us == 0 { 0 } else { due + o.hold_us * 1000 });
            let release_late = t as i64 - due as i64;
            let backlog = (release_late.max(0) as u64 / period) as i64;
            clear_times();
            let unit = clip.next();
            let bytes = unit.data.len();
            let begin = now();
            let shown = RENDER.get().submits;
            #[cfg(metal_direct)]
            if let Some(direct) = playback.renderer.direct() {
                direct.import_ns.set([0; 2]);
            }
            playback.decode_unit(0, unit)?;
            let render = RENDER.get();
            if render.submits != shown + 1 {
                return Err(format!("frame {i} was not submitted exactly once").into());
            }
            if i >= u64::from(o.warmup) {
                const HIDDEN_OR_MINIMIZED: u32 = 0x8 | 0x40;
                hidden += u32::from(playback.window.window_flags() & HIDDEN_OR_MINIMIZED != 0);
                let mut sample = row(release_late, backlog, begin, render.returned as i64 - due as i64, bytes);
                #[cfg(metal_direct)]
                if let Some(direct) = playback.renderer.direct() {
                    let [wall, cpu] = direct.import_ns.get();
                    sample[COLUMNS.len()..].copy_from_slice(&[wall as i64, cpu as i64]);
                }
                rows.push(sample);
            }
            // Cause test: CPU work after present, outside every timed stage.
            let burn = now()[0] + o.burn_us * 1000;
            while now()[0] < burn {}
        }
        #[cfg(metal_direct)]
        let direct_after = playback.renderer.direct().map(|_| metal::Direct::counts());
        let end = snapshot();
        let render = RENDER.get();
        let after = native();
        // N intervals between the last warm-up return and the last return, so
        // the latency of one frame cannot change the rate.
        let elapsed_ns = render.returned - before.1.returned;
        // Presented handlers trail the last frame by a few refreshes.
        thread::sleep(Duration::from_millis(150));
        let (shown, handled) = drawables(drawn_before);
        let display = playback.window.display_index()?;
        let mode = video.current_display_mode(display)?;
        let mut measured = Measured {
            rows, start, end, elapsed_ns,
            units: o.frames.into(),
            decoded: playback.stats.decoded - before.2,
            submitted: playback.stats.presented - before.3,
            leases: playback.decoder.surface_counts(),
            extra: json!({
                "renderer": renderer,
                "video_driver": driver,
                "output_size": render.output,
                "destination": render.destination,
                "display": { "index": display, "width": mode.w, "height": mode.h,
                             "refresh": mode.refresh_rate },
                "window_flags_start": flags,
                "window_flags_end": playback.window.window_flags(),
                "uploads": render.uploads - before.1.uploads,
                "geometry_changes": render.geometry_changes - before.1.geometry_changes,
                "hidden_frames": hidden,
                "hardware_frames": after.hardware_frames - before.0.hardware_frames,
                "frame_bytes": o.profile.size(o.mode),
                "period_ns": period,
                "first_due_ns": deadline(first, u64::from(o.warmup)),
                "drawables": shown, "drawables_handled_total": handled,
                "metal_direct": if o.variant == "M" { "required" } else { "off" },
            }),
        };
        #[cfg(metal_direct)]
        if let Some((direct, after)) = playback.renderer.direct().zip(direct_after) {
            measured.extra["direct"] = direct_details(direct, direct_before, after);
        }
        Ok(measured)
    });
    RENDER.set(Render::default());
    result
}

#[cfg(metal_direct)]
fn direct_details(direct: &metal::Direct, before: metal::Counts, after: metal::Counts) -> Value {
    let drain_start = std::time::Instant::now();
    let live = metal::Direct::drain(Duration::from_secs(1));
    let drain_ms = drain_start.elapsed().as_secs_f64() * 1000.0;
    let session = metal::Direct::counts();
    json!({
        "imports": after.imported - before.imported,
        "draws": after.drawn - before.drawn,
        "no_pass": after.no_pass - before.no_pass,
        "import_failed": after.import_failed - before.import_failed,
        "cap_timeouts": after.cap_timeouts - before.cap_timeouts,
        "owners_created": after.owners_created - before.owners_created,
        "owners_destroyed": after.owners_destroyed - before.owners_destroyed,
        "peak_live": session.peak_live,
        "live_after_drain": live,
        "drain_ms": drain_ms,
        "pixel_format": direct.pixel_format(),
        "filter": direct.filter(),
        "session": {
            "imported": session.imported, "drawn": session.drawn, "no_pass": session.no_pass,
            "import_failed": session.import_failed, "cap_timeouts": session.cap_timeouts,
            "owners_created": session.owners_created, "owners_destroyed": session.owners_destroyed,
            "peak_live": session.peak_live,
        },
    })
}

#[cfg(metal_direct)]
fn direct_failures(m: &Measured) -> Vec<String> {
    let mut failures = Vec::new();
    let direct = &m.extra["direct"];
    for (name, count) in [
        ("decoded", Some(m.decoded)), ("submitted", Some(m.submitted)),
        ("hardware_frames", m.extra["hardware_frames"].as_u64()),
        ("imports", direct["imports"].as_u64()), ("draws", direct["draws"].as_u64()),
    ] {
        if count != Some(m.units) {
            failures.push(format!("{name}: expected {}, got {count:?}", m.units));
        }
    }
    for (name, value) in [
        ("uploads", &m.extra["uploads"]), ("no_pass", &direct["no_pass"]),
        ("import_failed", &direct["import_failed"]), ("cap_timeouts", &direct["cap_timeouts"]),
        ("live_after_drain", &direct["live_after_drain"]),
        ("session.no_pass", &direct["session"]["no_pass"]),
        ("session.import_failed", &direct["session"]["import_failed"]),
        ("session.cap_timeouts", &direct["session"]["cap_timeouts"]),
    ] {
        if value.as_u64() != Some(0) {
            failures.push(format!("{name}: expected zero, got {value}"));
        }
    }
    if !direct["peak_live"].as_u64().is_some_and(|peak| (1..=4).contains(&peak)) {
        failures.push(format!("peak_live: expected 1 to 4, got {}", direct["peak_live"]));
    }
    let session = &direct["session"];
    if !session["owners_created"].as_u64().is_some_and(|created|
        Some(created) == session["owners_destroyed"].as_u64())
    {
        failures.push("session Metal owners are unbalanced".into());
    }
    if m.leases.0 != m.leases.1 {
        failures.push("decoder surface leases are unbalanced".into());
    }
    if m.extra["renderer"] != "metal" {
        failures.push(format!("expected metal renderer, got {}", m.extra["renderer"]));
    }
    for (stage, columns) in [("download", 10..12), ("export", 12..14), ("update", 14..16)] {
        if let Some(i) = m.rows.iter().position(|row| row[columns.clone()] != [0, 0]) {
            failures.push(format!("{stage} timing must be zero, first nonzero row {i}"));
        }
    }
    failures
}

fn hash(o: &Options, clip: &mut Clip) -> Result<Value> {
    let preference = DecodePreference::Explicit(o.profile);
    let mut decoder = Decoder::open(&preference, o.mode, o.policy)?;
    let mut frame = decoder.frame();
    let mut digest = openssl::sha::Sha256::new();
    let mut decoded = 0;
    let units = clip.units.len() as u64;
    for _ in 0..units {
        let unit = clip.next();
        decoder.send(unit)?;
        while matches!(decoder.receive(&mut frame, Some(unit))?, DecodeOutput::Frame) {
            digest.update(&frame.0);
            decoded += 1;
        }
    }
    let n = native();
    let (acquired, released) = decoder.surface_counts();
    Ok(json!({
        "variant": "hash", "hardware": decoder.hardware, "profile": o.profile_name,
        "units": units, "decoded": decoded, "sha256": hex::encode(digest.finish()),
        "hardware_frames": n.hardware_frames,
        "leases": { "acquired": acquired, "released": released },
        "source_format": if decoder.hardware { format_name(n.source_format) } else { "none".into() },
        "output_format": if decoder.hardware { format_name(n.output_format) } else { "none".into() },
        "images": images(),
    }))
}

pub(crate) fn run(path: &Path, flags: &[&str], signal: &Arc<AtomicBool>) -> Result<()> {
    let o = options(flags)?;
    let mut clip = Clip::load(path, &o)?;
    edit(|n| n.timers = o.timers);
    #[cfg(metal_direct)]
    let mut failures = Vec::new();
    let report = if o.variant == "hash" {
        hash(&o, &mut clip)?
    } else {
        let m = match o.variant {
            "P" | "Q" => windowless(&o, &mut clip, signal)?,
            "X" | "F" | "M" => paced(&o, &mut clip, signal)?,
            _ => unpaced(&o, &mut clip, signal)?,
        };
        #[cfg(metal_direct)]
        if o.variant == "M" {
            failures = direct_failures(&m);
        }
        let mut columns = COLUMNS.to_vec();
        if o.variant == "M" {
            columns.extend(IMPORT_COLUMNS);
        }
        let rows: Vec<_> = m.rows.iter().map(|row| &row[..columns.len()]).collect();
        let n = native();
        let downloads = matches!(o.variant, "T" | "Tr" | "E" | "F");
        let mut timebase = [0; 2];
        // SAFETY: writable {numer, denom} pair.
        unsafe { mach_timebase_info(&mut timebase) };
        json!({
            "variant": o.variant, "profile": o.profile_name,
            "mode": [o.mode.width, o.mode.height, o.mode.fps],
            "clip": path.display().to_string(), "clip_units": clip.units.len(),
            "warmup_frames": o.warmup, "frames": o.frames, "timers": o.timers,
            "units": m.units, "decoded": m.decoded, "submitted": m.submitted,
            "elapsed_ns": m.elapsed_ns,
            "leases": { "acquired": m.leases.0, "released": m.leases.1 },
            "source": if downloads { json!({
                "format": format_name(n.source_format),
                "strides": n.source_stride,
                "output_format": format_name(n.output_format),
                "export": if !matches!(o.variant, "E" | "F") { "skipped" }
                          else if n.source_format == n.output_format { "copy" }
                          else { "swscale conversion" },
            }) } else { Value::Null },
            "timebase": timebase,
            "usage_start": m.start, "usage_end": m.end,
            "details": m.extra,
            // SAFETY: reads the calling thread's class.
            "pacing": { "sched": o.sched, "precise": o.precise, "hold_us": o.hold_us, "burn_us": o.burn_us,
                        "qos": unsafe { ml_bench_qos() } },
            "images": images(),
            "columns": columns, "rows": rows,
        })
    };
    std::fs::write(o.out, serde_json::to_vec(&report)?)?;
    #[cfg(metal_direct)]
    if !failures.is_empty() {
        return Err(format!("INVALID variant M ({}): {}", o.out, failures.join("; ")).into());
    }
    println!("bench-video wrote {}", o.out);
    Ok(())
}
