// bash scripts/replay-whole-frame.sh runs the Wayland VRR scheduler.
// Standalone rustc builds are fixed-target controls and cannot score pacing.
// One space-separated row per source frame, times in us on one positive clock.
// name sequence rtp90k first_packet complete ordinary_target real_gpu projection_gpu compositor feedback refresh [nominal_fps]
// Optional nominal_fps is independent ground truth for a fixed-rate test.
// It is never exposed to the playback policy.
// Group rows by recording. A name change starts a new policy. The scheduler
// ignores ordinary_target. GPU samples retire two real frames later. Feedback
// gates the next commit. The simulated compositor adds delay after both GPU and
// WSI readiness and enforces a minimum refresh period. SOOKI_REPLAY_DISPLAY=submit
// instead models a compositor driven by submission plus its usual lead, even
// if WSI accepts an explicit timestamp. Both modes charge late GPU work.
use std::{
    io::{self, BufRead},
    time::Duration,
};
#[derive(Default)]
struct FrameMeta {
    tags: [u32; 4],
    lost_packets: u32,
    decode_submit_us: u64,
    receive_us: u64,
}
#[allow(dead_code)]
#[path = "../runtime/src/video/vulkan/deadline_swap.rs"]
mod deadline_swap;
use deadline_swap::DeadlineSwap;
#[cfg(pacing)]
mod whole_frame_pacing;

#[derive(Default)]
struct Viewer {
    swap: DeadlineSwap,
    core: bool,
    #[cfg(pacing)]
    stream_fps: u64,
    #[cfg(pacing)]
    refresh_us: u64,
    #[cfg(pacing)]
    ordinary: bool,
    #[cfg(pacing)]
    no_swaps: bool,
    trace_flips: bool,
    poll_before: bool,
    poll_overlap: bool,
    poll_after_draw: bool,
    submit_driven: bool,
    now: u64,
    gpu_free: u64,
    flip: u64,
    reported: u64,
    last_packet: (u32, u32),
    last_motion: Option<u32>,
    last_period: u64,
    long_step: Option<u64>,

    // Decode, draw and optional projection in each of the two GPU slots.
    retired: [(u64, u64, u64); 2],
    real_id: u64,
    queued: Option<[u64; 10]>,
    #[cfg(pacing)]
    policy: Option<whole_frame_pacing::Policy>,
    #[cfg(pacing)]
    pending_real: bool,
}
#[derive(Default)]
struct Report {
    frames: u64,
    pairs: u64,
    misses: u64,
    swaps: u64,
    early: u64,
    late: u64,
    error: u64,
    over20: u64,
    min_dt: u64,
    max_dt: u64,
    hitches: u64,
    nominal_fps: Option<u64>,
    nominal_misses: u64,

    interval_error: u64,
    kept: u64,
    #[cfg(not(pacing))]
    unnecessary: u64,
    #[cfg(not(pacing))]
    worse: u64,
    #[cfg(pacing)]
    last_report: u64,
    #[cfg(pacing)]
    hud: Option<[u64; 3]>,
    #[cfg(pacing)]
    motion: [u64; 6],
    #[cfg(pacing)]
    packet_to_flip: Vec<u64>,
    #[cfg(pacing)]
    dropped: u64,
    #[cfg(pacing)]
    worst: Option<u64>,
    #[cfg(pacing)]
    motion_coverage: (u64, u64),
    #[cfg(pacing)]
    errors: Vec<u64>,
    #[cfg(pacing)]
    streak: u64,
    #[cfg(pacing)]
    longest: u64,
    #[cfg(pacing)]
    gaps: u64,
    prepared: u64,
    selected: u64,
}
impl Report {
    #[cfg(pacing)]
    fn checkpoint(&mut self, policy: &whole_frame_pacing::Policy, submit: u64) {
        if self.last_report == 0 {
            self.last_report = submit;
        } else if submit - self.last_report >= 5_000_000 {
            // Wayland reports just before committing the current original.
            let score = policy.score(submit);
            self.hud = (score[1] != 0).then_some(score);
            self.last_report = submit;
        }
    }

    fn print(&self, name: &str) {
        if !name.is_empty() {
            print!(
                "{name},{},{},{},{},{},{},{},{},{},{}",
                self.frames,
                self.pairs,
                self.misses,
                self.swaps,
                self.early,
                self.late,
                self.error,
                self.over20,
                self.interval_error,
                self.kept
            );
            #[cfg(not(pacing))]
            println!(",{},{}", self.unnecessary, self.worse);
            #[cfg(pacing)]
            {
                for count in self.motion {
                    print!(",{count}");
                }
                match self.hud {
                    Some([ppm, us, tolerance]) => print!(",{ppm},{us},{tolerance}"),
                    None => print!(",,,"),
                }
                let mut latency = self.packet_to_flip.clone();
                latency.sort_unstable();
                let n = latency.len();
                print!(
                    ",{n},{},{},{},{},{},{},{},{},{}",
                    latency[(n - 1) / 2],
                    latency[(95 * n).div_ceil(100) - 1],
                    self.dropped,
                    self.worst.map(|v| v.to_string()).unwrap_or_default(),
                    self.min_dt,
                    self.max_dt,
                    self.hitches,
                    self.nominal_fps.map(|v| v.to_string()).unwrap_or_default(),
                    self.nominal_fps
                        .map(|_| self.nominal_misses.to_string())
                        .unwrap_or_default()
                );
                let mut sorted = self.errors.clone();
                sorted.sort_unstable();
                let q = |p: usize| {
                    sorted
                        .get((p * sorted.len()).div_ceil(1000).saturating_sub(1))
                        .copied()
                        .unwrap_or(0)
                };
                println!(
                    ",{},{},{},{},{},{},{},{},{},{}",
                    self.motion_coverage.0,
                    self.motion_coverage.1,
                    self.longest,
                    self.gaps,
                    q(950),
                    q(990),
                    q(999),
                    q(1000), self.prepared, self.selected
                );
            }
        }
    }
}

const LIMIT: Duration = Duration::from_millis(5);
const WAKE: u64 = 80;
const PRESENT: u64 = 1600;
const TOLERANCE: u64 = 500;
fn delta(a: u32, b: u32) -> u64 {
    (u64::from(b.wrapping_sub(a)) * 100 + 4) / 9
}

impl Viewer {
    // Match Queue::pop_for_playback for independent PyroWave pictures. A
    // successor can cause eviction only when it is already complete at pop.
    fn feed(&mut self, report: &mut Report, next: Option<[u64; 10]>) {
        if let Some(row) = self.queued.take() {
            #[cfg(pacing)]
            if let Some(newer) = next
                && newer[3] <= self.now
                && let Some(policy) = &self.policy
            {
                let period = 1_000_000 / self.stream_fps;
                let age = self.now.saturating_sub(row[3]);
                let horizon = policy.horizon(self.now).clamp(period, 25_000);
                if age >= period
                    && (age >= horizon || (row[0] as u32).wrapping_add(1) != newer[0] as u32)
                {
                    report.dropped += 1;
                    report.frames += 1;
                    self.queued = next;
                    return;
                }
            }
            self.frame(report, row);
        }
        self.queued = next;
    }

    fn record(&mut self, report: &mut Report, flip: u64, rtp: u32, callback: u64) {
        #[cfg(pacing)]
        let coverage = self.policy.as_ref().unwrap().motion_coverage();
        if let Some(last) = self.last_motion {
            let dt = flip - self.flip;
            let intended = delta(last, rtp);
            let err = dt.abs_diff(intended);
            if let Some(fps) = report.nominal_fps {
                // A game hitch can move both RTP and the flip by the same
                // amount. Compare to the exact period without rounding.
                report.nominal_misses +=
                    u64::from((dt * fps).abs_diff(1_000_000) > TOLERANCE * fps);
            }
            // Independent of the motion error. A matching 35 ms RTP jump
            // and 35 ms display gap must never pass as a smooth interval.
            report.min_dt = if report.min_dt == 0 {
                dt
            } else {
                report.min_dt.min(dt)
            };
            report.max_dt = report.max_dt.max(dt);
            // A sustained lower FPS is not an isolated hitch. The first
            // interval still counts against the 500 us test above and a
            // long final interval cannot silently drop off the end.
            if let Some(long) = self.long_step.take()
                && intended.abs_diff(long) <= TOLERANCE
                && dt.abs_diff(long) <= TOLERANCE
            {
                report.hitches -= 1;
            }
            if (5_000..=50_000).contains(&self.last_period) && dt * 2 >= self.last_period * 3 {
                report.hitches += 1;
                self.long_step = Some(dt);
            }
            self.last_period = intended;
            report.pairs += 1;
            report.misses += u64::from(err > TOLERANCE);
            report.over20 += u64::from(dt > 20_000);
            report.interval_error += err;
            #[cfg(pacing)]
            {
                report.errors.push(err);
                let nominal_ok = report
                    .nominal_fps
                    .is_none_or(|fps| (dt * fps).abs_diff(1_000_000) <= TOLERANCE * fps);
                // An unmatched pair must break the streak, even if RTP and
                // the modeled presentation advance by the same amount.
                let matched = coverage.0 == report.motion_coverage.0 + dt
                    && coverage.1 == report.motion_coverage.1;
                report.streak = if matched && nominal_ok && err <= TOLERANCE {
                    report.streak + dt
                } else {
                    0
                };
                report.longest = report.longest.max(report.streak);
            }
        }
        #[cfg(pacing)]
        {
            report.motion_coverage = coverage;
        }
        self.last_motion = Some(rtp);
        self.flip = flip;
        self.reported = flip + callback;
    }

    fn frame(&mut self, report: &mut Report, row: [u64; 10]) {
        let [
            seq,
            rtp,
            first,
            ready,
            _input_target,
            real,
            projection,
            compositor,
            callback,
            refresh,
        ] = row;
        let packet = (seq as u32, rtp as u32);
        assert!(first <= ready && real > 1000 && refresh > 0 && callback < 2_000_000);

        report.frames += 1;
        // Give the real scheduler the sequence gaps. Starting a new controller
        // on every dropped original would erase the rolling score.
        let gap = packet.0 != self.last_packet.0.wrapping_add(1) || ready > self.now + 2_000_000;
        if self.real_id == 0 || (!cfg!(pacing) && gap) {
            *self = Self::default();
            self.now = first;
            self.trace_flips = std::env::var_os("SOOKI_REPLAY_FLIPS").is_some();
            #[cfg(not(pacing))]
            {
                self.swap = DeadlineSwap::new(TOLERANCE as u32, 116);
            }
            #[cfg(pacing)]
            {
                // The display clock is part of the scenario. The requested
                // stream rate is independent of the scoring-only nominal FPS.
                let hz = (1_000_000 + refresh / 2) / refresh;
                assert!((20..=1000).contains(&hz) && 1_000_000 / hz == refresh);
                self.refresh_us = refresh;
                match std::env::var("SOOKI_REPLAY_POLL").as_deref() {
                    Ok("before") => self.poll_before = true,
                    Ok("overlap") => self.poll_overlap = true,
                    Ok("draw") => self.poll_after_draw = true,
                    Err(_) => (),
                    _ => panic!("SOOKI_REPLAY_POLL must be before, overlap or draw"),
                }
                match std::env::var("SOOKI_REPLAY_DISPLAY").as_deref() {
                    Ok("submit") => self.submit_driven = true,
                    Err(_) => (),
                    _ => panic!("SOOKI_REPLAY_DISPLAY must be submit"),
                }
                self.stream_fps =
                    std::env::var("SOOKI_REPLAY_FPS").map_or(116, |v| v.parse().unwrap());
                assert!(
                    (40..hz).contains(&self.stream_fps),
                    "queue model requires 40 <= requested FPS < display Hz"
                );
                self.core = std::env::var("SOOKI_CORE_SLOTS").as_deref() == Ok("1");
                self.ordinary = std::env::var("SOOKI_REPLAY_BASELINE").as_deref() == Ok("ordinary");
                self.no_swaps =
                    std::env::var("SOOKI_REPLAY_BASELINE").as_deref() == Ok("schedule-only");
                self.swap = DeadlineSwap::new(TOLERANCE as u32, self.stream_fps as i32);
                self.policy = Some(whole_frame_pacing::Policy::model(self.stream_fps, hz));
            }
        } else if gap {
            #[cfg(pacing)]
            {
                report.gaps += 1;
                report.streak = 0;
            }
            self.swap.clear_cadence();
            self.last_motion = None;
            self.last_period = 0;
            self.long_step = None;
        }
        #[cfg(pacing)]
        assert_eq!(self.refresh_us, refresh);
        // Optional pressure control. The same 8 ms of CPU work every 100
        // inputs runs before the queue check, between GPU submissions, or
        // after both submissions. The CPU sees the same work in each pass.
        let stall = if report.frames % 100 == 50 { 8000 } else { 0 };
        if self.poll_before {
            self.now += stall;
        }
        let work = if self.poll_overlap || self.poll_after_draw { stall } else { 0 };
        let mut now = self.now;
        loop {
            // The driver pumps feedback again on either wake path.
            let window = |swap: &DeadlineSwap, now, complete: bool| {
                #[cfg(pacing)]
                if self.no_swaps {
                    return None;
                }
                let started = if now >= first { packet } else { self.last_packet };
                #[cfg(pacing)]
                if self.core {
                    return swap.core_slot(started, complete, |motion| {
                        self.policy.as_ref().unwrap().preview(motion)
                    }).filter(|w| w.period >= refresh);
                }
                if complete {
                    swap.slot(started)
                } else {
                    swap.waiting_slot(started)
                }
                .filter(|w| w.period >= refresh)
            };
            let mut accepted = None;
            while now <= ready.max(self.now) {
                let wait = window(&self.swap, now, false).map_or(LIMIT, |w| {
                    if self.core && now < w.cutoff && let Some(at) = self.swap.prepare_at(w) {
                        return LIMIT.min(Duration::from_micros(at.saturating_sub(now)));
                    }
                    w.timeout(now, LIMIT)
                });
                let wake = now + wait.as_micros() as u64 + WAKE;
                let complete = ready <= wake;
                now = if complete { ready.max(now) + 60 } else { wake };
                let candidate = window(&self.swap, now, complete);
                if self.core && !complete && let Some(w) = candidate
                    && now < w.cutoff && self.swap.prepare_at(w).is_some_and(|at| now >= at)
                {
                    let available = self.gpu_free <= now && self.swap.spare_gpu(w, now);
                    self.swap.prepared(w, available);
                    if available {
                        // Speculation occupies the same queue even if discarded.
                        report.prepared += 1;
                        self.gpu_free = now + projection;
                        self.retired[(self.real_id % 2) as usize].2 = projection;
                    }
                }
                if let Some(w) = candidate.filter(|w| w.due(now)) {
                    if (self.swap.has_fallback() || self.gpu_free <= now) && w.fits(now) {
                        accepted = Some(w);
                    } else {
                        self.swap.disarm();
                    }
                    break;
                }
                if complete {
                    break;
                }
                now += 45;
            }
            let Some(w) = accepted else { break };
            let complete = now >= ready;
            let gate = (now + 100).max(self.reported);
            let target = self.flip + w.period;
            #[cfg(pacing)]
            let request = self.policy.as_ref().unwrap().swap_release(w.handoff, target);
            #[cfg(not(pacing))]
            let request = w.handoff;
            let wait = w.present_wait(request, gate, (!self.core).then_some(refresh), TOLERANCE);
            let submit = if wait.is_zero() { gate } else { gate + wait.as_micros() as u64 + WAKE };
            #[cfg(pacing)]
            if self.pending_real {
                self.policy
                    .as_ref()
                    .unwrap()
                    .display(self.real_id, self.flip, gate);
                self.pending_real = false;
            }
            self.swap.disarm();
            let copy = self.swap.has_fallback();
            self.swap.accept(w);
            report.selected += u64::from(copy);
            let end = self.gpu_free.max(now) + if copy { deadline_swap::COPY_US } else { projection };
            // Both real and projected pictures must finish rendering, meet
            // the WSI request and pass through the same compositor and gate.
            let release = if self.submit_driven { submit + PRESENT } else { request };
            let flip = release
                .max(end)
                .max(submit)
                .saturating_add(compositor)
                .max(self.flip + refresh);
            let err = flip.abs_diff(target);
            #[cfg(pacing)]
            self.policy
                .as_ref()
                .unwrap()
                .motion(flip, target, &mut report.motion);
            report.swaps += 1;
            report.error += err;
            report.late += u64::from(flip > target + TOLERANCE);
            report.early += u64::from(flip + TOLERANCE < target);
            let skip = self.swap.superseded(packet.0, packet.1);
            if !skip {
                report.kept += 1;
            }
            #[cfg(not(pacing))]
            if skip {
                // Local counterfactual only. Do not feed the alternative back.
                let unmodified = _input_target
                    .max(ready.max(self.now) + 60 + real)
                    .max(self.reported)
                    + compositor;
                let goal = self.flip + delta(self.last_packet.1, packet.1);
                let ordinary_error = unmodified.max(self.flip + refresh).abs_diff(goal);
                report.unnecessary += u64::from(ordinary_error <= TOLERANCE);
                report.worse += u64::from(flip.abs_diff(goal) > ordinary_error + TOLERANCE);
            }
            self.gpu_free = end;
            self.retired[(self.real_id % 2) as usize].2 = projection;
            // Score the step actually predicted, including wrong guesses
            // when a source-rate change is learned after the cutoff.
            let motion = self
                .last_motion
                .unwrap_or(self.last_packet.1)
                .wrapping_add((((target - self.flip) * 9 + 50) / 100) as u32);
            if self.trace_flips {
                eprintln!(
                    "swap {seq} {rtp} {first} {ready} {now} {request} {submit} {end} {flip} {} {} {} {}",
                    self.flip, w.period, w.step, self.reported
                );
            }
            self.record(report, flip, motion, callback);
            now = submit + 100;
            if skip {
                self.swap.disarm();
                now = ready.max(submit) + 60;
                self.now = now;
                self.last_packet = packet;
                return;
            }
            if complete {
                break;
            }
        }
        now = now.max(ready);
        let wait = self.swap.recovery_wait(packet.0, packet.1, first, now);
        if !wait.is_zero() {
            now += wait.as_micros() as u64 + WAKE;
        }
        let frame = FrameMeta {
            tags: [packet.0, packet.1, 1, 1],
            lost_packets: 0,
            decode_submit_us: now,
            receive_us: first,
        };
        let retired = self.retired[((self.real_id + 1) % 2) as usize];
        // Modeled decode and draw run sequentially without an acquire gap.
        self.swap.observe_elapsed(retired.0 + retired.1, retired.2);
        let decode_cost = real - 1000;
        let draw_cost = 1000;
        let minimum = self.swap.recovery_target(packet.0, first);
        #[cfg(not(pacing))]
        let (target, gate) = (_input_target.max(minimum), (now + 150).max(self.reported));
        #[cfg(pacing)]
        let (target, gate) = {
            let policy = self.policy.as_ref().unwrap();
            if self.pending_real && self.reported <= now {
                policy.display(self.real_id, self.flip, now);
                self.pending_real = false;
            }
            // CPU command submission and asynchronous GPU service are
            // distinct. These CPU times are assumptions in synthetic runs.
            let decoded = now + 150;
            // A worker can finish this handoff during input polling. The
            // next decode still waits for both, including an 8 ms stall.
            let prepared = decoded + if self.core && self.poll_after_draw { 0 } else { work } + 300;
            if retired.0 > 0 {
                policy.gpu(retired.0, retired.1, decoded);
            }
            let plan = policy.plan([
                seq, rtp, 1, 1, first, ready, now, 0, decoded, decoded, prepared,
            ]);
            let gate = prepared.max(self.reported);
            if self.pending_real {
                policy.display(self.real_id, self.flip, gate);
            }
            (policy.release(plan, gate, minimum), gate)
        };
        let submit = gate.max(target.saturating_sub(PRESENT) + WAKE);
        let start = now.max(self.gpu_free);
        let draw_start = if work == 0 || self.poll_after_draw {
            start + decode_cost
        } else {
            (start + decode_cost).max(now + 150 + work)
        };
        self.gpu_free = draw_start + draw_cost;
        let release = if self.submit_driven { submit + PRESENT } else { target };
        let flip = (submit.max(release).max(self.gpu_free) + compositor).max(self.flip + refresh);
        self.real_id += 1;
        #[cfg(not(pacing))]
        self.swap.observe(self.real_id, &frame, submit, target);
        #[cfg(pacing)]
        {
            let policy = self.policy.as_ref().unwrap();
            report.checkpoint(policy, submit);
            let forecast = if self.ordinary {
                0
            } else {
                self.swap.observe(self.real_id, &frame, submit, target)
            };
            policy.commit(self.real_id, submit, target, forecast);
            // Catch losses even if they roll out before the last report,
            // including the tail after the last five-second checkpoint.
            let [ppm, evaluated, _] = policy.score(submit);
            if evaluated != 0 {
                report.worst = Some(report.worst.unwrap_or(ppm).min(ppm));
            }
            policy.motion(flip, 0, &mut report.motion);
            report.packet_to_flip.push(flip - first);
            self.pending_real = true;
        }
        self.retired[(self.real_id % 2) as usize] = (decode_cost, self.gpu_free - start - decode_cost, 0);
        if self.trace_flips {
            let intended = self.last_motion.map_or(0, |a| delta(a, packet.1));
            eprintln!(
                "real {seq} {rtp} {first} {ready} {now} {target} {submit} {} {flip} {} {intended} {minimum} {}",
                self.gpu_free, self.flip, self.reported
            );
        }
        self.record(report, flip, packet.1, callback);
        self.now = submit + 100;
        if self.core && self.poll_after_draw {
            self.now = self.now.max(now + 450 + work);
        }
        self.last_packet = packet;
    }
}

// Derived from a 0.3.19 session. Each tuple holds cumulative presentations
// and swaps at a five-second report. The second series holds average real
// decode plus draw in us for blocks of 600 pictures. The log contains no
// per-picture arrival times or projection cost. Synthesize evenly spaced
// delivery stalls inside the bins and vary the unknown timing components.
fn deck_model(projection: u64, compositor: u64, slip: u64) -> Report {
    let bins: &[(u64, u64)] = &[
        (361, 0),
        (769, 1),
        (1194, 2),
        (1595, 2),
        (1958, 3),
        (2320, 3),
        (2606, 5),
        (2941, 5),
        (3265, 7),
        (3506, 7),
        (3803, 7),
        (4163, 7),
        (4495, 8),
        (4789, 8),
        (5090, 8),
        (5391, 8),
        (5692, 8),
        (5993, 8),
        (6293, 8),
        (6594, 8),
        (6894, 9),
        (7195, 10),
        (7496, 10),
        (7812, 10),
        (8211, 12),
        (8640, 12),
        (9062, 12),
        (9501, 12),
        (9951, 12),
        (10398, 13),
        (10823, 13),
        (11249, 13),
        (11670, 13),
        (12078, 14),
        (12494, 14),
        (12915, 14),
        (13338, 14),
        (13749, 14),
        (14172, 14),
        (14608, 14),
        (15037, 14),
        (15485, 14),
        (15922, 14),
        (16384, 14),
        (16836, 15),
        (17276, 16),
        (17715, 16),
        (18157, 17),
        (18580, 18),
        (19015, 19),
        (19448, 19),
        (19887, 19),
        (20316, 19),
        (20757, 19),
        (21185, 20),
        (21616, 20),
        (22062, 21),
        (22557, 21),
        (23052, 21),
        (23475, 21),
        (23901, 21),
        (24309, 21),
        (24699, 21),
        (25057, 21),
        (25486, 22),
        (25865, 22),
        (26261, 23),
    ];
    let real_us = [
        2740, 3510, 3030, 2770, 2670, 3360, 3650, 3360, 2340, 2350, 2270, 2260, 2280, 3120, 3470,
        3660, 3590, 3340, 3370, 3410, 3320, 3320, 3400, 3460, 3520, 3430, 3600, 3590, 3400, 3470,
        3580, 3480, 3490, 3530, 3420, 3610, 3800, 4350, 3300, 3540, 3410, 3180, 3010, 3220,
    ];
    let mut viewer = Viewer::default();
    let mut report = Report::default();
    let (mut total, mut count, mut rtp, mut ready) = (0, 0, 0, 0);
    for &(end, swaps) in bins {
        let frames = end - total;
        let spikes = swaps - count;
        let ticks = (450000 + frames / 2) / frames;
        for j in 0..frames {
            let stalled = (1..=spikes)
                .any(|k| (frames * k + spikes / 2) / spikes - frames / (2 * spikes) == j);
            rtp += ticks;
            let target = 1000000 + (rtp * 100 + 4) / 9;
            let first = (target - 8500).max(ready + 50);
            ready = (first + 60).max(target - 7100 + if stalled { slip } else { 0 });
            let real = real_us[total as usize / 600];
            total += 1;
            viewer.feed(
                &mut report,
                Some([
                    total, rtp, first, ready, target, real, projection, compositor, 300, 8333,
                ]),
            );
        }
        count = swaps;
    }
    viewer.feed(&mut report, None);
    report
}

fn main() {
    let mode = std::env::args().nth(1);
    #[cfg(pacing)]
    if mode.as_deref() == Some("--verify") {
        if let Err(err) = whole_frame_pacing::verify() {
            eprintln!("{err}");
            std::process::exit(1);
        }
        return;
    }
    if mode.is_some() && mode.as_deref() != Some("--deck-model") {
        eprintln!(
            "Use --deck-model or supply rows on stdin. Use replay-whole-frame.sh for --verify."
        );
        std::process::exit(2);
    }
    print!("name,frames,pairs,misses,swaps,early,late,swap_abs_us,over20,interval_abs_us,retained");
    #[cfg(not(pacing))]
    println!(",unnecessary,worse");
    #[cfg(pacing)]
    println!(
        ",ordinary_pairs,ordinary_misses,into_swap_pairs,into_swap_misses,recovery_pairs,recovery_misses,modeled_hud_ppm,evaluated_us,tolerance_us,originals,packet_to_flip_median_us,packet_to_flip_p95_us,queue_drops,worst_scored_hud_ppm,min_us,max_us,hitches,nominal_fps,nominal_misses,flip_evaluated_us,flip_motion_misses,longest_clean_us,gaps,p95_us,p99_us,p999_us,max_error_us,prepared,selected"
    );
    if mode.is_some() {
        for (name, gpu, lag) in [
            ("compositor", 2600, 8763),
            ("mixed", 4800, 4260),
            ("gpu", 13500, 0),
            ("combined", 9200, 4400),
        ] {
            for slip in [0, 6000, 13000] {
                deck_model(gpu, lag, slip).print(&format!("{name}-{slip}"));
            }
        }
        return;
    }
    let mut name = String::new();
    let mut report = Report::default();
    let mut viewer = Viewer::default();
    for line in io::stdin().lock().lines() {
        let line = line.unwrap();
        let mut fields = line.split_whitespace();
        let group = fields.next().unwrap();
        if name != group {
            viewer.feed(&mut report, None);
            report.print(&name);
            report = Report::default();
            viewer = Viewer::default();
            name = group.to_string();
        }
        let row = std::array::from_fn(|_| fields.next().unwrap().parse().unwrap());
        let fps = fields.next().map(|v| v.parse::<u32>().unwrap() as u64);
        assert_ne!(fps, Some(0));
        if viewer.queued.is_none() {
            report.nominal_fps = fps;
        }
        assert_eq!(
            report.nominal_fps, fps,
            "nominal FPS changed within a group"
        );
        assert!(fields.next().is_none());
        viewer.feed(&mut report, Some(row));
    }
    viewer.feed(&mut report, None);
    report.print(&name);
}

#[cfg(all(test, not(pacing)))]
mod tests {
    use super::*;
    fn simulate(fps: u64, gpu: u64, delay: u64, slip: u64) -> Report {
        let mut viewer = Viewer::default();
        let mut report = Report::default();
        for i in 0..3600 {
            let rtp = (i * 90_000 + fps / 2) / fps;
            let target = 1_000_000 + (rtp * 100 + 4) / 9;
            let late = if i % 20 == 16 { slip } else { 0 };
            viewer.frame(
                &mut report,
                [
                    i,
                    rtp,
                    target - 8500,
                    target - 7100 + late,
                    target,
                    3000,
                    gpu,
                    delay,
                    300,
                    8333,
                ],
            );
        }
        report
    }
    #[test]
    fn compositor_model_must_replace_delayed_frames_and_improve_all_intervals() {
        let r = deck_model(2600, 8763, 13000);
        assert_eq!(r.pairs, 26260);
        assert!(r.swaps - r.early - r.late >= 18);
        assert!(r.unnecessary <= 1 && r.misses < 15);
    }
    #[test]
    fn clean_stream_keeps_every_original() {
        for fps in [60, 75, 90, 116] {
            let r = simulate(fps, 2600, 3600, 0);
            assert_eq!((r.pairs, r.misses, r.swaps), (3599, 0, 0));
        }
    }
    #[test]
    fn delayed_delivery_recovers_without_a_second_long_interval() {
        for (fps, delay) in [(60, 8763), (75, 8763), (90, 4000), (116, 4000), (116, 0)] {
            let r = simulate(fps, 2600, delay, 6000);
            assert_eq!((r.pairs, r.swaps, r.unnecessary), (3599, 180, 0));
            assert_eq!((r.misses, r.early, r.late), (0, 0, 0));
        }
    }
    #[test]
    fn slow_gpu_retries_are_bounded_and_misses_are_still_counted() {
        let r = simulate(60, 12900, 0, 6000);
        assert!(r.swaps > 0 && r.swaps <= 3);
        assert_eq!(r.late, r.swaps);
        assert!(r.misses >= 360);
    }
}
