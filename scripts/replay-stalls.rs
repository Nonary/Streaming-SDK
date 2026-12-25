// bash scripts/replay-stalls.sh [--busy] [--events] game.time ...
// Add --goals=9900,9950,9995 to sweep adaptive FIFO with repair off and on.
// Input is the render replay timeline (RTP90k, first packet, complete in us),
// optionally followed by a sequence number to retain holes in long captures.
// Model one timed FIFO presenter, with the same 116/120, four-frame and 500 us
// settings as the Deck experiment. Use --costs=FILE for one service duration
// per packet in us. --jitter[=SEED] samples measured LG phase variation.
// --environment=FILE adds per-input CPU time, phase and callback lag.
// --provider=PATH uses the compiled v6, v5 or v4 clock and reports its rolling score.
// --window=SECONDS and --tolerance=US change both planning and scoring.
// --no-smooth disables Smooth VRR timing for the provider and every trial.
// --pending=1 models the ULLM commit gate. Default 3 reproduces the recorded sessions.
// --buffer=1000 --pending=1 requires Core VRR 1.9.6+ with timed_slot.
// --buffer=4000,6000 --jitter=0,1,2 repeats each case with a fresh clock.
// --events with --goals emits individual virtual scanouts for one input file.
// --immediate removes presentation holds and lookahead while retaining the same GPU and gate model.
// Neither future headers nor recorded decisions enter the scheduler.
use std::{collections::VecDeque, env, fs};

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
use deadline_swap::{DeadlineSwap, Preparation, SwapWindow};

unsafe extern "C" {
    fn replay_projection(deadline: u64, motion: u64, shift: u64, sequence: u32);
    fn replay_provider(path: *const std::ffi::c_char) -> i32;
    fn replay_reset(
        goal: u32,
        repair: i32,
        allowance: i32,
        history: u32,
        tolerance: u32,
        smooth: i32,
        immediate: i32,
        pending: i32,
    ) -> i32;
    fn replay_finish(now: u64, score: *mut u64) -> i32;
    fn replay_plan(
        seq: u32,
        rtp: u32,
        first: u64,
        assembled: u64,
        start: u64,
        decoded: u64,
        prepared: u64,
    );
    fn replay_lead() -> u64;
    fn replay_commit(id: u64, receive: u64, target: u64, submit: u64, start: u64);
    fn replay_intended(seq: u32, rtp: u32, step: i32, shifted: i32, flip: u64) -> u32;
    fn replay_flip(id: u64, flip: u64, now: u64, intended: u32);
    fn replay_interval() -> u64;
    fn replay_age() -> u64;
    fn replay_pressure() -> u32;
    fn replay_lookahead(first: u64, due: u64, now: u64) -> u64;
    fn replay_frame(
        seq: u32,
        rtp: u32,
        first: u64,
        end: u64,
        now: u64,
        commit: i32,
        header: u64,
    ) -> u64;
    fn replay_base(delayed: i32) -> u64;
    fn replay_retire(id: u64, gpu: u64, now: u64);
    fn replay_receipt(seq: u32, rtp: u32, receive: u64, assembled: u64, service: u64);
}

const REFRESH: u64 = 8_333;
// The measured Deck 1440p -> 4K pair draw uses both endpoints. It is
// substantially more expensive than shading a prepared motion field.
const PAIR_DRAW: u64 = 11_200;
const CALLBACK_US: u64 = 350;
const HANDOFF_US: u64 = 100;

// Midpoints of 5% bins of LG flip minus target, relative to -1431 us,
// on frames clear of both the refresh floor and GPU cutoff. Index by
// input and step so changing the policy cannot shift the noise stream.
fn phase_offset(seq: u32, step: u32) -> i64 {
    const BINS: [i64; 20] = [
        -62, -49, -41, -35, -30, -26, -22, -18, -14, -11, -7, -3, 1, 4, 8, 13, 18, 24, 33, 47,
    ];
    let index = seq.wrapping_mul(747796405).wrapping_add(2891336453 ^ step);
    let word = ((index >> ((index >> 28) + 4)) ^ index).wrapping_mul(277803737);
    BINS[((word >> 22) ^ word) as usize % BINS.len()]
}
const ORIGIN: u64 = 1_000_000;

// Recorded environment samples are consumed by the simulated device only.
// An unknown phase (GPU or refresh constrained) falls back to --jitter.
#[derive(Clone, Copy)]
struct Environment {
    decode_delay: u64,
    draw_delay: u64,
    phase: Option<i64>,
    ready_lead: u64,
    callback: u64,
}

fn read_environment(path: &str) -> Vec<Environment> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| {
            let mut f = line.split_whitespace();
            let decode_delay = f.next().unwrap().parse().unwrap();
            let draw_delay = f.next().unwrap().parse().unwrap();
            let phase = match f.next().unwrap() {
                "-" => None,
                n => Some(n.parse().unwrap()),
            };
            let callback = f.next().unwrap().parse().unwrap();
            // Four-column profiles have only the nominal readiness floor.
            let ready_lead = f.next().map_or(5300, |v| v.parse::<u64>().unwrap());
            assert!(ready_lead >= 5300 && f.next().is_none() && draw_delay >= 150);
            Environment {
                decode_delay,
                draw_delay,
                phase,
                ready_lead,
                callback,
            }
        })
        .collect()
}

#[derive(Clone, Copy, Default)]
struct Packet {
    seq: u32,
    rtp: u32,
    first: u64,
    end: u64,
    environment: Option<Environment>,
}

impl Packet {
    fn tag(self) -> (u32, u32) {
        (self.seq, self.rtp)
    }
    fn target(self, now: u64, commit: bool, header: u64) -> u64 {
        unsafe {
            replay_frame(
                self.seq,
                self.rtp,
                self.first,
                self.end,
                now,
                commit.into(),
                header,
            )
        }
    }
}

// The transport publishes one atomic sequence/RTP pair. During a burst
// the newest visible header can be ahead of the next assembled picture.
fn published(p: Packet, rest: &[Packet], now: u64) -> (u32, u32) {
    rest.iter()
        .take_while(|q| q.first <= now)
        .last()
        .copied()
        .unwrap_or(p)
        .tag()
}

fn ticks(us: u64) -> u32 {
    ((us * 9 + 50) / 100) as u32
}
fn delta(a: u32, b: u32) -> u64 {
    (u64::from(b.wrapping_sub(a)) * 100 + 4) / 9
}
fn preview(span: u64) -> u64 {
    let base = unsafe { replay_base(1) };
    if base != 0 && span >= REFRESH {
        base + span
    } else {
        0
    }
}

#[derive(Default)]
struct Severity {
    duration: u64,
    loss: f64,
}

impl Severity {
    fn percent(&self) -> f64 {
        100. * (1. - self.loss / self.duration as f64)
    }
    fn score(&self) -> String {
        if self.duration == 0 {
            String::new()
        } else {
            format!("{:.5}", self.percent())
        }
    }
}

#[derive(Default)]
struct Pacing {
    interval: u64,
    misses: usize,
    total: usize,
    recent: VecDeque<(u64, bool, u64, f64)>,
    severity: Severity,
    window: Severity,
    failures: usize,
    exact: usize,
    met: usize,
}

impl Pacing {
    // The HUD uses intended motion. The separate raw series uses the
    // previous display interval as its reference.
    fn record(
        &mut self,
        flip: u64,
        interval: u64,
        reference: u64,
        goal: u32,
        history: u32,
        band: u32,
    ) {
        while self
            .recent
            .front()
            .is_some_and(|&(at, ..)| at + u64::from(history) * 1_000_000 <= flip)
        {
            let (_, miss, duration, loss) = self.recent.pop_front().unwrap();
            self.failures -= usize::from(miss);
            self.window.duration -= duration;
            self.window.loss -= loss;
        }
        if reference != 0 {
            let miss = interval.abs_diff(reference) > u64::from(band);
            self.total += 1;
            self.misses += usize::from(miss);
            let excess = interval.abs_diff(reference).saturating_sub(u64::from(band));
            let loss = interval as f64 * (excess as f64 / reference as f64).min(1.);
            for totals in [&mut self.severity, &mut self.window] {
                totals.duration += interval;
                totals.loss += loss;
            }
            self.recent.push_back((flip, miss, interval, loss));
            self.failures += usize::from(miss);
            let n = self.recent.len();
            let score = (10000. * (n - self.failures) as f64 / n as f64).round_ties_even();
            self.exact += usize::from(score as u32 == goal);
            self.met += usize::from(10_000 * (n - self.failures) >= goal as usize * n);
        }
        self.interval = interval;
    }

    fn percentage(misses: usize, total: usize) -> String {
        if total == 0 {
            return String::new();
        }
        format!("{:.5}", 100. * (total - misses) as f64 / total as f64)
    }

    fn score(&self) -> String {
        Self::percentage(self.misses, self.total)
    }

    fn rolling_score(&self) -> String {
        Self::percentage(self.failures, self.recent.len())
    }
}

#[derive(Default)]
struct Stats {
    pacing: Pacing,
    motion_accuracy: Pacing,
    added: Vec<u64>,
    real: usize,
    advances: usize,
    skipped: usize,
    projected: usize,
    blind: usize,
    late_header: usize,
    collided: usize,
    reverse: usize,
    unmatched: usize,
    misses: usize,
    holds: [usize; 4],
    worst: u64,
    exposure: u64,
    lost: f64,
    duration: u64,
    latency: Vec<u64>,
    ages: Vec<u64>,
    queued: u64,
    stale: usize,
}

// Independent feasibility check for a fixed sequence of original jobs.
// If all steps pass, flip[i]-flip[j] <= sum(intended+band, j+1..=i).
// In a clock ending at that sum, each earlier flip is therefore at least
// its own cumulative sum. Propagate those lower bounds through the worker
// and GPU. A conflict costs at least one miss. Restart at that flip so
// witnesses never overlap. No recorded deadlines or future work are used.
#[derive(Default)]
struct GateBound {
    latest: u64,
    callback: u64,
    submit: Option<u64>,
    gpu: Option<u64>,
    forced: usize,
}

impl GateBound {
    fn record(&mut self, max_step: Option<u64>, lag: u64, cpu: u64, service: u64, lead: u64) {
        if let Some(step) = max_step {
            self.latest += step;
            // Job i may start after submission i-1. Submission i must
            // wait for the callback for i-1, even if job i finished early.
            if let Some(previous) = self.submit {
                self.gpu = Some(self.gpu.unwrap_or(0).max(previous + HANDOFF_US + cpu) + service);
            }
            self.submit = Some(self.callback);
            if self.callback.max(self.gpu.unwrap_or(0)) + lead <= self.latest {
                self.callback = self.latest + lag;
                return;
            }
            self.forced += 1;
        }
        self.latest = 0;
        self.callback = lag;
        self.submit = None;
        self.gpu = None;
    }
}

#[derive(Default)]
struct Model {
    bound: GateBound,
    direct: bool,
    swap: DeadlineSwap,
    now: u64,
    gpu: u64,
    flip: u64,
    motion: u32,
    anchor: Packet,
    goal: u32,
    history: u32,
    band: u32,
    allowance: i32,
    pending_limit: usize,
    repair: bool,
    callbacks: VecDeque<(u64, u64, u64, u32)>,
    immediate: u64,
    retire: VecDeque<(u64, u64, u64, bool)>,
    stats: Stats,
    busy: bool,
    jitter: Option<u32>,
    events: bool,
    no_hold: bool,
    search: u64,
    shade: u64,
    wake: u64,
}

impl Model {
    fn gate(&mut self) {
        while self.callbacks.front().is_some_and(|&(f, ..)| f <= self.now) {
            let (_, flip, id, intended) = self.callbacks.pop_front().unwrap();
            unsafe { replay_flip(id, flip, self.now, intended) };
        }
    }

    fn show(&mut self, p: Packet, step: u32, sample: u32, due: u64, start: u64) -> u32 {
        // LG 120 Hz timing model. A timed request can be early by 1.43 ms,
        // but still needs a ready image, a submitted commit and a free scan.
        let ready_lead = p
            .environment
            .filter(|_| step == 0)
            .map_or(5300, |e| e.ready_lead);
        let earliest = if self.goal != 0 {
            // Each original gets its own measurement. A projection has no
            // matching recorded instant and uses the common noise stream.
            let phase = p
                .environment
                .filter(|_| step == 0)
                .and_then(|e| e.phase)
                .unwrap_or_else(|| self.jitter.map_or(0, |s| phase_offset(p.seq ^ s, step)) - 1431);
            due.saturating_add_signed(phase)
                .max(self.gpu.max(self.now) + ready_lead)
        } else {
            due.max(self.gpu + REFRESH)
        };
        let flip = (self.flip + REFRESH).max(earliest);
        let dt = if self.flip == 0 { 0 } else { flip - self.flip };
        let motion = delta(self.motion, sample);
        // Resolve at commit, before a later plan can replace the reference.
        let intended =
            unsafe { replay_intended(p.seq, sample, step as i32, (sample != p.rtp).into(), flip) };
        let s = &mut self.stats;
        if dt > 0 {
            if self.goal != 0 {
                s.motion_accuracy.record(
                    flip,
                    dt,
                    u64::from(intended),
                    self.goal,
                    self.history,
                    self.band,
                );
                s.pacing.record(
                    flip,
                    dt,
                    s.pacing.interval,
                    self.goal,
                    self.history,
                    self.band,
                );
            }
            s.worst = s.worst.max(dt);
            s.exposure += dt.saturating_sub(20_000);
            for (count, limit) in s.holds.iter_mut().zip([20_000, 25_000, 30_000, 50_000]) {
                *count += usize::from(dt > limit);
            }
            if motion == 0 || motion > 100_000 {
                s.unmatched += 1;
                s.reverse += usize::from(motion == 0 || motion > 1_000_000);
            } else {
                let err = dt.abs_diff(motion).saturating_sub(u64::from(self.band));
                s.misses += usize::from(err > 0);
                s.lost += dt as f64 * (err as f64 / motion as f64).min(1.);
                s.duration += dt;
            }
        }
        if step == 0 {
            s.real += 1;
            s.latency.push(flip - p.first);
            if self.goal != 0 {
                s.ages.push(unsafe { replay_age() });
                // Fixed-work immediate comparison, same GPU, submit and 120 Hz floor.
                self.immediate =
                    (self.immediate + REFRESH).max(self.gpu.max(self.now) + ready_lead);
                s.added.push(flip - self.immediate);
            }
            self.anchor = p;
        } else {
            self.immediate = flip;
            s.projected += 1;
            if start < p.first {
                s.blind += 1;
                let source = delta(self.anchor.rtp, p.rtp);
                let ahead = delta(self.anchor.rtp, sample);
                s.late_header += usize::from(source < ahead + REFRESH);
                s.collided += usize::from(source <= ahead);
            }
        }
        if self.events {
            if self.goal != 0 {
                print!(
                    "{},{},{},{},{},{},{},{},{},",
                    self.allowance,
                    u8::from(self.repair),
                    self.goal,
                    self.jitter.map_or(-1, i64::from),
                    self.gpu,
                    self.now,
                    unsafe { replay_age() },
                    unsafe { replay_pressure() },
                    self.callbacks.len(),
                );
            }
            println!(
                "{},{},{},{},{},{},{},{},{},{},{}{}",
                p.seq,
                step,
                p.rtp,
                sample,
                p.first,
                p.end,
                start,
                due,
                flip,
                dt,
                motion,
                if self.goal != 0 {
                    format!(",{intended},{ready_lead}")
                } else {
                    String::new()
                }
            );
        }
        self.motion = sample;
        self.flip = flip;
        let id = if step == 0 { s.real as u64 } else { 0 };
        let lag = p
            .environment
            .filter(|_| step == 0)
            .map_or(CALLBACK_US, |e| e.callback);
        self.callbacks.push_back((flip + lag, flip, id, intended));
        self.now += HANDOFF_US;
        intended
    }

    fn project(&mut self, p: Packet, w: SwapWindow) {
        let cost = if self.swap.has_fallback() {
            deadline_swap::COPY_US
        } else if self.swap.motion_prepared || w.step > 1 {
            self.shade
        } else {
            self.search + self.shade
        };
        self.swap.disarm();
        if w.period < REFRESH
            || !w.fits(self.now)
            || (self.gpu > self.now && !self.swap.motion_prepared && !self.swap.has_fallback())
        {
            return;
        }
        let start = self.now;
        self.gpu = self.gpu.max(start) + cost;
        self.now += 150;
        if self.goal != 0 {
            self.wait_for_commit();
        }
        let shift = if w.step == 1 {
            delta(self.motion, self.anchor.rtp)
        } else {
            0
        };
        unsafe { replay_projection(w.handoff, w.period, shift, w.sequence) };
        self.show(
            p,
            w.step,
            self.anchor.rtp.wrapping_add(ticks(w.span())),
            w.handoff,
            start,
        );
        self.swap.accept(w);
        if self.goal != 0 {
            self.swap.observe_motion(self.search, self.shade);
            // Full measured service also includes queue and submit overhead.
            self.swap.observe_elapsed(0, 8062);
        }
    }

    fn wait_for_commit(&mut self) {
        if self.callbacks.len() >= self.pending_limit {
            self.now = self.now.max(self.callbacks[0].0);
        }
        self.gate();
    }

    fn wait_for_packet(&mut self, prev: Packet, p: Packet, rest: &[Packet]) {
        let end = p.end + self.wake;
        if !self.repair {
            self.now = self.now.max(end);
            return;
        }
        for attempt in 0..100 {
            assert!(attempt < 99, "idle loop at packet {}", p.seq);
            self.gate();
            let complete = self.now >= end;
            let header = if self.now < p.first {
                prev.tag()
            } else if self.goal != 0 && !complete {
                published(p, rest, self.now)
            } else {
                // before_decode uses this access unit's tag.
                p.tag()
            };
            let now = self.now;
            let mut wake = if now < p.first { p.first } else { p.end };
            let hz = if self.callbacks.len() >= self.pending_limit {
                wake = wake.min(self.callbacks[0].0);
                0
            } else {
                REFRESH
            };
            let gap = self.swap.gap_slot(header, now, hz, preview);
            if let Some(w) = gap {
                if w.due(now) {
                    if self.swap.stage_gap(w) {
                        let ok = self.gpu <= now && w.fits(now);
                        if ok {
                            self.gpu = now
                                + self.shade
                                + if self.swap.motion_prepared || w.step > 1 {
                                    0
                                } else {
                                    self.search
                                };
                        }
                        self.swap.staged_gap(w, ok);
                        continue;
                    }
                    self.project(p, w);
                    // before_decode considers one confirmed gap and then
                    // proceeds with this packet. Only idle wakes can repeat.
                    if complete {
                        break;
                    }
                    continue;
                }
                if now < w.cutoff {
                    wake = wake.min(w.cutoff);
                }
            }
            if !complete && let Some((at, _)) = self.swap.gap_search(header, now, hz, preview) {
                if now >= at {
                    let ok = self.gpu <= now;
                    if ok {
                        self.gpu = now + self.search;
                    }
                    self.swap.searched_gap(now, ok);
                    continue;
                }
                wake = wake.min(at);
            }
            let rescue = if !complete && gap.is_none() {
                self.swap
                    .overdue_slot(header, hz, preview)
                    .filter(|w| w.fits(now))
            } else {
                None
            };
            if let Some(w) = rescue.or_else(|| self.swap.playout_slot(header, complete, preview)) {
                if w.due_for_packet(now, if complete { p.end } else { 0 }) {
                    self.project(p, w);
                    continue;
                }
                if !complete && now < w.cutoff {
                    wake = wake.min(w.cutoff);
                    if let Some(plan) = self.swap.preparation(w, now) {
                        if now >= plan.at() {
                            let ok = self.gpu <= now;
                            match plan {
                                Preparation::Motion(_) => {
                                    self.swap.prepared_motion(ok);
                                    if ok {
                                        self.gpu = now + self.search;
                                    }
                                }
                                Preparation::Picture(_) => {
                                    self.swap.prepared(w, ok);
                                    if ok {
                                        self.gpu = now + self.search + self.shade;
                                    }
                                }
                            }
                            continue;
                        }
                        wake = wake.min(plan.at());
                    }
                }
            }
            if complete {
                break;
            }
            self.now = now.max(wake) + self.wake;
        }
    }

    fn handle(&mut self, prev: Packet, p: Packet, rest: &[Packet], service: u64) {
        let next = rest.first().copied().unwrap_or(Packet {
            first: u64::MAX,
            end: u64::MAX,
            ..Packet::default()
        });
        // Count possible stale admission separately. Do not quietly remove
        // a late picture from the score or the common workload.
        if self.goal != 0 {
            let queued = self.now.saturating_sub(p.end);
            self.stats.queued = self.stats.queued.max(queued);
            self.stats.stale += usize::from(queued >= 25_000 && next.end <= self.now);
        }
        self.wait_for_packet(prev, p, rest);
        if self.repair && self.swap.superseded(p.seq, p.rtp) {
            self.stats.skipped += 1;
            unsafe { replay_receipt(p.seq, p.rtp, p.first, p.end, self.swap.render_us) };
            self.swap.disarm();
            self.swap.skipped_source(p.seq, p.rtp, false);
            return;
        }
        if self.repair {
            self.swap.recovery_target(p.seq, p.first);
        }
        let cpu = p
            .environment
            .map_or(200, |e| e.decode_delay.saturating_sub(self.wake));
        let start = self.now + cpu;
        let frame = FrameMeta {
            tags: [p.seq, p.rtp, 1, 0],
            lost_packets: 0,
            decode_submit_us: start,
            receive_us: p.first,
        };
        if self.retire.len() == 2 {
            let (id, gpu, cost, pair) = self.retire.pop_front().unwrap();
            if self.goal != 0 {
                self.now = self.now.max(gpu);
                self.gate();
                if pair {
                    self.swap.observe_interpolation(PAIR_DRAW);
                } else {
                    self.swap.observe_elapsed(cost, 0);
                }
            } else {
                self.swap.observe_elapsed(cost, self.search + self.shade);
                self.swap.observe_motion(self.search, self.shade);
                self.swap.observe_interpolation(self.search + self.shade);
            }
            unsafe { replay_retire(id, gpu, self.now) };
        }
        self.swap.display_lead = unsafe { replay_lead() };
        let decode = self.gpu.max(start) + service - 1_000;
        self.now = self
            .now
            .max(start + p.environment.map_or(400, |e| e.draw_delay - 150));
        let decoded = self.now;
        let mut checked = self.now;
        let mut ready = 0;
        let pair = if self.repair {
            self.swap.pair_repair(
                &frame,
                self.now,
                || (p.target(self.now, false, 0), preview(REFRESH)),
                |by| {
                    let stop = by.min(self.now + 5_000);
                    checked = checked.max(next.first.min(stop));
                    (
                        if self.goal != 0 {
                            published(p, rest, checked)
                        } else if next.first <= checked {
                            next.tag()
                        } else {
                            p.tag()
                        },
                        checked,
                    )
                },
                |after, by| {
                    ready = after.max(decode).min(by);
                    if decode <= by { ready } else { 0 }
                },
            )
        } else {
            None
        };
        self.now = checked.max(ready);
        let advance = pair.map_or(0, |q| q.advance_ticks);
        self.stats.advances += usize::from(advance > 0);
        self.gpu = decode.max(self.now)
            + if advance > 0 && self.goal != 0 {
                PAIR_DRAW
            } else if advance > 0 {
                self.search + self.shade
            } else {
                1_000
            };
        self.now += 150;
        unsafe { replay_plan(p.seq, p.rtp, p.first, p.end, start, decoded, self.now) };
        // The worker samples the header before the commit gate. Its
        // eventual wait for a FIFO slot cannot supply a hint.
        let mut header = 0;
        if self.goal != 0 && advance == 0 {
            if next.first > self.now {
                let due = p.target(self.now, false, 0);
                let by = unsafe { replay_lookahead(p.first, due, self.now) };
                if by > self.now {
                    self.now = by.min(next.first) + self.wake;
                }
            }
            let (seq, rtp) = published(p, rest, self.now);
            header = (u64::from(seq) << 32) | u64::from(rtp);
        }
        self.wait_for_commit();
        let due = p
            .target(self.now, true, header)
            .saturating_sub(delta(0, advance));
        let id = self.stats.real as u64 + 1;
        let target = if due > self.now { due } else { 0 };
        unsafe {
            replay_commit(
                id,
                p.first,
                target,
                self.now,
                if advance == 0 { start } else { 0 },
            )
        };
        self.retire
            .push_back((id, self.gpu, self.gpu - start, advance != 0));
        if self.repair {
            if self.goal != 0 {
                self.swap.playout_interval = unsafe { replay_interval() };
            }
            self.swap.observe(id, &frame, self.now, due);
        }
        let intended = self.show(p, 0, p.rtp.wrapping_sub(advance), due, start);
        if self.goal != 0 && self.pending_limit == 1 && !self.repair {
            self.bound.record(
                (intended != 0).then_some(u64::from(intended) + u64::from(self.band)),
                p.environment.map_or(CALLBACK_US, |e| e.callback),
                cpu,
                service,
                p.environment.map_or(5300, |e| e.ready_lead),
            );
            assert!(self.bound.forced <= self.stats.motion_accuracy.misses);
        }
    }

    fn run(&mut self, path: &str, packets: &[Packet], costs: &[u64]) {
        assert_ne!(
            unsafe {
                replay_reset(
                    self.goal,
                    self.repair.into(),
                    self.allowance,
                    self.history,
                    self.band,
                    (!self.direct).into(),
                    self.no_hold.into(),
                    self.pending_limit as i32,
                )
            },
            0,
            "failed to open provider"
        );
        self.swap = DeadlineSwap::new(self.band, 116);
        assert!(
            costs.is_empty() || costs.len() == packets.len(),
            "need one service duration per packet"
        );
        // Median search and finish estimates for 1440p HDR playback on
        // the Deck, or the original synthetic profiles for v3 replay.
        (self.search, self.shade) = if self.goal != 0 {
            (2172, 5368)
        } else if self.busy {
            (1600, 4100)
        } else {
            (1300, 3800)
        };
        self.wake = if self.busy { 180 } else { 70 };
        let mut prev = Packet::default();
        for (i, &p) in packets.iter().enumerate() {
            // Deterministic, input-indexed workload. Never depend on how many
            // frames either arm chose to replace or retime.
            let cost = if !costs.is_empty() {
                costs[i]
            } else if self.busy {
                [
                    3100, 4300, 6400, 7500, 5600, 4000, 4900, 5800, 8400, 3900, 4700,
                ][i % 11]
            } else {
                5000
            };
            self.handle(prev, p, &packets[i + 1..], cost);
            prev = p;
        }
        // Deliver the pending original callbacks without adding a clean tail.
        while let Some(&(at, ..)) = self.callbacks.front() {
            self.now = self.now.max(at);
            self.gate();
        }
        let mut score = [0_u64; 10];
        let measured_path = unsafe { replay_finish(self.now, score.as_mut_ptr()) } != 0;
        let [
            failed,
            eligible,
            excluded,
            display,
            exact,
            hud_misses,
            hud_total,
            quality_ppm,
            evaluated_us,
            measured_ppm,
        ] = score;
        if measured_path {
            let p = &self.stats.motion_accuracy;
            if p.window.duration > 0 {
                let ppm = (p.window.percent() * 10000.).round() as u64;
                assert!(
                    ppm.abs_diff(measured_ppm) <= 1,
                    "display severity disagrees with the replay"
                );
            }
            assert_eq!(
                (hud_misses, hud_total),
                (p.failures as u64, p.recent.len() as u64),
                "timed FIFO pacing counts must count the same scanouts as the replay"
            );
        }
        if self.events && self.goal != 0 {
            return;
        }
        let s = &mut self.stats;
        s.latency.sort_unstable();
        let q = |n| s.latency[s.real * n / 100];
        if self.goal != 0 {
            s.ages.sort_unstable();
            s.added.sort_unstable();
            let p = &s.pacing;
            let forced = if self.pending_limit == 1 && !self.repair {
                self.bound.forced.to_string()
            } else {
                String::new()
            };
            let provider = if eligible != 0 {
                let pct = 100. * (eligible - failed) as f64 / eligible as f64;
                format!("{pct:.5},{failed},{eligible},{excluded},{display},{exact}")
            } else {
                ",,,,,".to_owned()
            };
            let quality = if evaluated_us != 0 {
                format!("{:.4},{evaluated_us}", quality_ppm as f64 / 10000.)
            } else {
                ",".to_owned()
            };
            let path = path.replace('"', "\"\"");
            println!(
                "\"{path}\",{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{provider},{},{},{},{},{},{},{},{},{},{},{},{},{},{quality},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{forced}",
                u8::from(self.repair),
                self.goal,
                p.score(),
                p.misses,
                p.total,
                p.exact,
                q(50),
                q(95),
                s.holds[0],
                s.worst,
                s.real,
                s.projected,
                s.skipped,
                s.advances,
                s.reverse,
                s.misses,
                self.allowance,
                s.ages[s.real / 2],
                s.ages[s.real - 1],
                s.queued,
                s.stale,
                s.blind,
                s.late_header,
                s.collided,
                self.jitter.map_or(-1, i64::from),
                p.rolling_score(),
                p.failures,
                p.recent.len(),
                p.met,
                s.motion_accuracy.severity.score(),
                s.motion_accuracy.misses,
                s.motion_accuracy.total,
                s.motion_accuracy.window.score(),
                s.motion_accuracy.failures,
                s.motion_accuracy.recent.len(),
                s.motion_accuracy.score(),
                s.motion_accuracy.misses,
                s.motion_accuracy.total,
                s.motion_accuracy.rolling_score(),
                s.motion_accuracy.failures,
                s.motion_accuracy.recent.len(),
                s.added[s.real / 2],
                s.added[s.real * 95 / 100],
            );
            return;
        }
        eprintln!(
            "{path} input={} real={} retimed={} skipped={} projections={} before_header={} short_return={} overshot={} nonforward={} unmatched={} misses={} modeled={:.5}% holds_20_25_30_50={:?} worst_us={} excess_us={} median_us={} p95_us={}",
            packets.len(),
            s.real,
            s.advances,
            s.skipped,
            s.projected,
            s.blind,
            s.late_header,
            s.collided,
            s.reverse,
            s.unmatched,
            s.misses,
            100. - 100. * s.lost / s.duration.max(1) as f64,
            s.holds,
            s.worst,
            s.exposure,
            q(50),
            q(95)
        );
    }
}

fn read_packets(path: &str) -> Vec<Packet> {
    let packets: Vec<_> = fs::read_to_string(path)
        .unwrap()
        .lines()
        .enumerate()
        .map(|(i, row)| {
            let mut f = row.split_whitespace();
            let rtp = f.next().unwrap().parse().unwrap();
            let first = f.next().unwrap().parse::<u64>().unwrap() + ORIGIN;
            let end = f.next().unwrap().parse::<u64>().unwrap() + ORIGIN;
            let seq = f.next().map_or(i as u32, |s| s.parse().unwrap());
            assert!(end >= first && f.next().is_none());
            Packet {
                rtp,
                first,
                end,
                seq,
                environment: None,
            }
        })
        .collect();
    assert!(!packets.is_empty());
    assert!(
        packets
            .windows(2)
            .all(|p| p[1].first >= p[0].first && p[1].end >= p[0].end),
        "packet timestamps must be in arrival order"
    );
    packets
}

fn main() {
    let mut goals = Vec::new();
    let mut history = 120;
    let mut band = 500;
    let mut paths = Vec::new();
    let mut costs = Vec::new();
    let mut events = false;
    let mut no_hold = false;
    let mut busy = false;
    let mut seeds = Vec::new();
    let mut provider = None;
    let mut environment = None;
    let mut buffers = Vec::new();
    let mut direct = false;
    let mut pending_limit = 3;
    for arg in env::args().skip(1) {
        if let Some(list) = arg.strip_prefix("--goals=") {
            for value in list.split(',') {
                let goal: u32 = value.parse().expect("expected goals in basis points");
                assert!((9000..=9999).contains(&goal), "goal outside 9000..9999");
                goals.push(goal);
            }
        } else if arg == "--no-smooth" {
            direct = true;
        } else if let Some(value) = arg.strip_prefix("--pending=") {
            pending_limit = value.parse().expect("expected presentation limit");
            assert!(matches!(pending_limit, 1 | 3), "expected --pending=1 or 3");
        } else if let Some(value) = arg.strip_prefix("--window=") {
            history = value.parse::<u32>().expect("expected a window in seconds");
            assert!((10..=300).contains(&history), "window outside 10..300 s");
        } else if let Some(value) = arg.strip_prefix("--tolerance=") {
            band = value
                .parse::<u32>()
                .expect("expected tolerance in microseconds");
            assert!(
                (250..=2000).contains(&band) && band % 50 == 0,
                "expected 250..2000 us in 50 us steps"
            );
        } else if let Some(list) = arg.strip_prefix("--buffer=") {
            for value in list.split(',') {
                let value = value
                    .parse::<i32>()
                    .expect("expected buffer in thousandths of a frame");
                assert!(
                    (250..=6000).contains(&value),
                    "expected 0.25 to six frames in thousandths"
                );
                buffers.push(value);
            }
        } else if let Some(list) = arg.strip_prefix("--jitter=") {
            for seed in list.split(',') {
                seeds.push(Some(
                    seed.parse::<u32>().expect("expected an unsigned seed"),
                ));
            }
        } else if let Some(path) = arg.strip_prefix("--provider=") {
            provider = Some(std::ffi::CString::new(path).unwrap());
        } else if let Some(path) = arg.strip_prefix("--environment=") {
            environment = Some(read_environment(path));
        } else if let Some(path) = arg.strip_prefix("--costs=") {
            costs = fs::read_to_string(path)
                .unwrap()
                .split_whitespace()
                .map(|s| {
                    let cost: u64 = s.parse().unwrap();
                    assert!(cost >= 1000, "service must include the 1000 us draw");
                    cost
                })
                .collect();
            assert!(!costs.is_empty());
        } else {
            match arg.as_str() {
                "--busy" => busy = true,
                "--jitter" => seeds.push(Some(0)),
                "--immediate" => no_hold = true,
                "--events" => events = true,
                _ if arg.starts_with("--") => panic!("unknown argument {arg}"),
                _ => paths.push(arg),
            }
        }
    }
    assert!(!paths.is_empty(), "supply a .time packet trace");
    assert!(!busy || costs.is_empty(), "choose --busy or --costs");
    if goals.is_empty() {
        assert!(
            history == 120 && band == 500 && !direct,
            "--window, --tolerance and --no-smooth require --goals"
        );
        assert!(
            seeds.is_empty() && provider.is_none() && buffers.is_empty() && environment.is_none(),
            "--jitter, --buffer, --provider and --environment require --goals"
        );
        if events {
            println!("seq,step,rtp,sample,first,end,start,due,flip,interval,motion");
        }
        for path in paths {
            Model {
                busy,
                history,
                band,
                pending_limit,
                events,
                repair: true,
                ..Default::default()
            }
            .run(&path, &read_packets(&path), &costs);
        }
    } else {
        if seeds.is_empty() {
            seeds.push(None);
        }
        if buffers.is_empty() {
            buffers.push(4000);
        }
        if buffers.iter().any(|&b| b <= 2900) {
            assert!(
                provider.is_some() && pending_limit == 1,
                "shallow timed slots require --provider and --pending=1"
            );
        }
        if let Some(path) = provider {
            assert_ne!(
                unsafe { replay_provider(path.as_ptr()) },
                0,
                "cannot load compatible v6, v5 or v4 provider {path:?}"
            );
        }
        if events {
            assert_eq!(paths.len(), 1, "supply one trace for a per-flip report");
            println!(
                "buffer_per_mille,repair,goal_bp,jitter_seed,gpu_end,submit,age_us,pressure,pending,seq,step,rtp,sample,first,end,start,due,flip,interval,motion,intended_us,ready_lead_us"
            );
        } else {
            println!(
                "trace,repair,goal_bp,raw_pct,misses,comparisons,exact_{history}s,p50_us,p95_us,holds_20ms,worst_us,originals,projections,skipped,retimed,nonforward,motion_misses,provider_pct,provider_failed,provider_eligible,provider_excluded,provider_display,provider_exact,buffer_per_mille,age_p50_us,age_max_us,max_queue_us,stale_25ms,before_header,short_return,overshot,jitter_seed,last_{history}s_pct,last_{history}s_misses,last_{history}s_comparisons,met_{history}s,provider_quality_pct,provider_evaluated_us,pacing_pct,pacing_misses,pacing_pairs,pacing_window_pct,pacing_window_misses,pacing_window_pairs,motion_accuracy_pct,motion_accuracy_misses,motion_accuracy_pairs,motion_window_pct,motion_window_misses,motion_window_pairs,added_p50_us,added_p95_us,gate_forced_misses"
            );
        }
        for path in paths {
            let mut packets = read_packets(&path);
            if let Some(samples) = &environment {
                assert_eq!(
                    samples.len(),
                    packets.len(),
                    "need one environment row per packet"
                );
                for (p, &sample) in packets.iter_mut().zip(samples) {
                    p.environment = Some(sample);
                }
            }
            assert!(packets.len() >= 3, "need three or more packets for pacing");
            for &allowance in &buffers {
                for &jitter in &seeds {
                    for repair in [false, true] {
                        for &goal in &goals {
                            Model {
                                busy,
                                jitter,
                                repair,
                                direct,
                                goal,
                                history,
                                band,
                                allowance,
                                pending_limit,
                                events,
                                no_hold,
                                ..Default::default()
                            }
                            .run(&path, &packets, &costs);
                        }
                    }
                }
            }
        }
    }
}
