use super::FrameMeta;
use std::time::Duration;

pub(super) const COPY_US: u64 = 250;
const SUBMIT_LEAD_US: u64 = 1_600;
const MAX_AGE_US: u64 = 25_000;
// A slow game's frame interval can exceed the age limit for a queued packet.
const MAX_PERIOD_US: u64 = 50_000;
// The FIFO clock treats a discontinuity beyond 100 ms as a new epoch.
const MAX_SOURCE_US: u64 = 100_000;
const MAX_STALL_DRAWS: u32 = 4;
const LONG_HOLD_US: u64 = 20_000;
// A 90 kHz timestamp advances by 11 or 12 whole microseconds per tick.
const RTP_TICK_US: u64 = 12;
const SWAP_FEEDBACK_ID: u64 = u64::MAX - 1;

fn interval(previous: u32, current: u32) -> u64 {
    (u64::from(current.wrapping_sub(previous)) * 100 + 4) / 9
}

#[derive(Clone, Copy)]
struct Original {
    sequence: u32,
    rtp: u32,
    hdr: bool,
}

#[derive(Default, Clone, Copy)]
pub(super) struct PairRepair {
    pub next_rtp: u32,
    pub advance_ticks: u32,
    pub phase: f32,
}

#[derive(Clone, Copy)]
pub(super) struct SwapWindow {
    pub id: u64,
    pub period: u64,
    // The confirmed *source* interval. Period describes just this output step.
    pub gap_us: u64,
    // A silence repair has no endpoint yet. Never invent one for the trace
    // or let it claim an incoming picture's sequence as a replacement.
    pub pending_gap: bool,
    pub(super) pair_period: u64,
    elapsed: u64,
    pub handoff: u64,
    pub display_lead: u64,
    pub step: u32,
    pub(super) sequence: u32,
    steady: bool,
    fifo: bool,
    pub(super) cutoff: u64,
    required_us: u64,
}

impl SwapWindow {
    fn horizon(self, refresh: u64) -> u64 {
        // Six measured displacements is the shader limit. Use at most two
        // for the first sample. Never sustain an extrapolation indefinitely.
        let limit = if self.step == 1 { 2 } else { 6 };
        (limit * self.pair_period).min(8 * refresh).min(80_000)
    }

    pub(super) fn gpu_deadline(self) -> u64 {
        self.handoff.saturating_sub(self.display_lead)
    }

    // The displacement field spans two *decoded originals*. The next RTP
    // step can change after we started waiting. Scale the pixel displacement
    // from the same anchor for every prediction, never from predicted pixels.
    pub(super) fn span(self) -> u64 {
        self.elapsed + self.period
    }

    pub(super) fn projection_phase(self) -> f32 {
        1.0 + self.span() as f32 / self.pair_period as f32
    }

    pub(super) fn due(self, now: u64) -> bool {
        now >= self.cutoff && now < self.gpu_deadline()
    }

    pub(super) fn due_for_packet(self, now: u64, assembled: u64) -> bool {
        // The viewer may be woken late after ingress already won the race.
        self.due(now) && (!self.fifo || assembled == 0 || assembled >= self.cutoff)
    }

    // The cutoff is when to give up waiting for a real picture. It is
    // not permission to acquire an image after the fallback itself expired.
    pub(super) fn fits(self, now: u64) -> bool {
        let by = self.gpu_deadline();
        now < by && by - now >= self.required_us
    }

    pub(super) fn timeout(self, now: u64, limit: Duration) -> Duration {
        if now >= self.gpu_deadline() {
            return limit;
        }
        limit.min(Duration::from_micros(self.cutoff.saturating_sub(now)))
    }

    pub(super) fn present_wait(
        self,
        release: u64,
        now: u64,
        timed_refresh: Option<u64>,
        tolerance: u64,
    ) -> Duration {
        // A timed WSI request can still flip early on a composited display.
        // Use the same submission lead as originals unless the refresh floor
        // already rules out an early miss. Never hold a timed projection for
        // more than half a step, even if an early packet revealed a gap.
        let wait = release.saturating_sub(SUBMIT_LEAD_US).saturating_sub(now);
        Duration::from_micros(match timed_refresh {
            Some(refresh) if self.period <= refresh + tolerance => 0,
            Some(_) => wait.min(self.period / 2),
            None => wait,
        })
    }
}

// Weight recent GPU service more heavily without relearning it on FPS changes.
fn average(old: u64, sample: u64) -> u64 {
    let sample = sample.min(MAX_AGE_US);
    if old == 0 {
        sample
    } else {
        (7 * old + sample + 4) / 8
    }
}

#[derive(Default)]
pub(super) struct DeadlineSwap {
    last: Option<Original>,
    previous_period: u64,
    // Track source cadence even if one completely received picture lost
    // its slot to a replacement. It contributes time, never pixels.
    periods: [u64; 5],
    skipped: Option<Original>,
    gap_only: Option<SwapWindow>,
    gap_search_end: Option<u64>,
    gap_picture: Option<SwapWindow>,
    awaiting_return: Option<SwapWindow>,
    original_ready: u64,
    last_receive: u64,
    interpolation_us: u64,
    matching_periods: u8,
    stream_period: u64,
    slot: Option<SwapWindow>,
    replaced: Option<SwapWindow>,
    pub(super) render_us: u64,
    pub(super) swap_us: u64,
    pub(super) motion_us: u64,
    pub(super) finish_us: u64,
    pub(super) motion_prepared: bool,
    pub(super) display_lead: u64,
    // Nonzero only for a predictive timed FIFO with adjacent originals.
    pub(super) playout_interval: u64,
    swap_sample_at: u64,
    tolerance: u64,
    attempted: bool,
    prepared_period: Option<u64>,
}

impl DeadlineSwap {
    pub(super) fn new(tolerance: u32, fps: i32) -> Self {
        Self {
            tolerance: tolerance.into(),
            stream_period: 1_000_000 / fps.max(1) as u64,
            ..Self::default()
        }
    }

    pub(super) fn observe_elapsed(&mut self, elapsed: u64, projection: u64) {
        if elapsed != 0 {
            self.render_us = average(self.render_us, elapsed);
        }
        if projection != 0 {
            self.swap_us = average(self.swap_us, projection);
            self.swap_sample_at = 0;
        }
    }

    // A discarded search still measures the first pass. Only an actual
    // pixel pass can update the cost of finishing a prepared field.
    pub(super) fn observe_motion(&mut self, motion: u64, finish: u64) {
        if motion != 0 {
            self.motion_us = average(self.motion_us, motion);
        }
        if finish != 0 {
            self.finish_us = average(self.finish_us, finish);
        }
    }

    pub(super) fn observe_interpolation(&mut self, interpolation: u64) {
        if interpolation != 0 {
            self.interpolation_us = average(self.interpolation_us, interpolation);
        }
    }

    // A short, long, short run can contain no late or missing pictures.
    // Sample the long picture between its two real endpoints, then let the
    // next picture land at its unmodified time. Never extrapolate a pixel
    // past the current decode or borrow time from the next real deadline.
    pub(super) fn pair_repair(
        &self,
        frame: &FrameMeta,
        now: u64,
        preview: impl FnOnce() -> (u64, u64),
        look_ahead: impl FnOnce(u64) -> ((u32, u32), u64),
        decode_ready: impl FnOnce(u64, u64) -> u64,
    ) -> Option<PairRepair> {
        let w = self.slot?;
        let last = self.last?;
        let [seq, rtp, valid, hdr] = frame.tags;
        if w.step != 1
            || w.sequence != seq
            || valid == 0
            || last.hdr != (hdr != 0)
            || frame.lost_packets != 0
            || self.attempted
            || self.render_us == 0
            || self.display_lead == 0
            || frame.decode_submit_us == 0
            || frame.decode_submit_us > now
        {
            return None;
        }
        let long = interval(last.rtp, rtp);
        let short = self.periods[4];
        let band = self.tolerance.max(RTP_TICK_US);
        if long < short + 2 * band || long > 2 * short || long > MAX_PERIOD_US {
            return None;
        }
        // Do not compete with gap insertion even when that attempt failed.
        let mut history = self.periods;
        history.sort_unstable();
        if history[0] != 0 && long >= 2 * self.display_lead && 2 * long >= 3 * history[2] {
            return None;
        }
        let (target, earliest) = preview();
        // A long RTP interval can already have been absorbed by the FIFO.
        // Only interpolate residual lateness, never advance the same slot
        // twice or start a second GPU pass for an in-band handoff.
        let residual = if self.playout_interval != 0 {
            let previous = w.handoff.saturating_sub(w.period);
            let remaining = target.saturating_sub(previous + self.playout_interval);
            if remaining < band {
                return None;
            }
            remaining
        } else {
            u64::MAX
        };
        let draw = if self.interpolation_us != 0 {
            self.interpolation_us
        } else {
            // The compositor lead is already reserved below. Charging it
            // twice can permanently prevent the first GPU measurement on
            // a steady stream. Bootstrap from full real-frame service and
            // any measured projection work. Retired pairs replace this.
            self.render_us
                .max(self.swap_us)
                .max(self.motion_us + self.finish_us)
        };
        let by = target.checked_sub(self.display_lead + draw + band)?;
        let latest = by.checked_sub(band)?.min(now + self.stream_period);
        if latest <= now || target < earliest + band {
            return None;
        }

        // Use only a published next header. Even repeated alternation
        // can end on this very picture. Spend slack up to the last safe
        // interpolation start, leaving at least one tolerance of advance.
        let ((next_seq, next_rtp), checked) = look_ahead(latest);
        if next_seq != seq.wrapping_add(1) {
            return None;
        }
        let following = interval(rtp, next_rtp);
        if following < 5_000 || following * 2 < long || following + 2 * band > long {
            return None;
        }
        // An expensive early draw can block the compositor from taking
        // the *previous* image. Decode may overlap that handoff. Admit the
        // extra GPU pass only after the preceding readiness deadline.
        let draw_after = w.handoff.saturating_sub(w.period + self.display_lead) + band;
        let start = checked.max(draw_after);
        if start > latest {
            return None;
        }
        // A quiet frame can decode several ms faster than its neighbor.
        // Only a signalled fence on *this* decode can spend that slack.
        let ready = decode_ready(start, latest);
        if ready < start || ready > latest {
            return None;
        }
        let advance = ((long - following) / 2)
            .min(long / 5)
            .min(residual)
            .min(target - earliest)
            .min(by - ready);
        if advance < band {
            return None;
        }
        let advance_ticks = (advance * 9 / 100) as u32;
        let phase = 1.0 - advance_ticks as f32 / rtp.wrapping_sub(last.rtp) as f32;
        Some(PairRepair {
            next_rtp,
            advance_ticks,
            phase,
        })
    }

    fn finish_cost(&self) -> u64 {
        // Preserve CPU and queue overhead from full projection samples.
        self.finish_us
            .max(self.swap_us.saturating_sub(self.motion_us))
    }

    fn gap_threshold(&self, refresh: u64) -> u64 {
        let mut sorted = self.periods;
        sorted.sort_unstable();
        // The predictive buffer can smooth a short excursion without
        // cutting a normal 60 FPS interval into two refreshes. Keep the
        // cadence-change requirement for a uniformly slow source.
        if self.playout_interval != 0
            && (sorted[2] < LONG_HOLD_US || sorted[4] - sorted[0] > self.tolerance)
        {
            return (2 * refresh).max(LONG_HOLD_US);
        }
        // A cluster of hitches can raise the median within three pictures.
        // Retain the shorter cadence during that cluster, but leave a
        // uniformly slow source alone.
        let clustered = if sorted[4] - sorted[0] > refresh / 2 {
            LONG_HOLD_US
        } else {
            LONG_HOLD_US.max((3 * sorted[0]).div_ceil(2))
        };
        (2 * refresh).max(clustered.min((3 * sorted[2]).div_ceil(2)))
    }

    fn can_stage(&self, w: SwapWindow) -> bool {
        w.fifo
            && w.step == 1
            && w.gap_us == 0
            && self.motion_us != 0
            && self.finish_us != 0
            && self.finish_cost() < self.render_us
            && self.finish_cost() < w.period
    }

    pub(super) fn slot(&self, started: (u32, u32)) -> Option<SwapWindow> {
        if self.swap_us > self.render_us + self.tolerance {
            return None;
        }
        self.motion_slot(started)
    }

    fn motion_slot(&self, started: (u32, u32)) -> Option<SwapWindow> {
        let mut w = self.slot?;
        let last = self.last?;
        let budget =
            self.tolerance
                .saturating_sub(if self.swap_us == 0 { 200 } else { self.swap_us });
        if started.0 == w.sequence {
            let next = interval(last.rtp, started.1);
            if !(5_000..=2_000_000).contains(&next) {
                return None;
            }
            // The next packet gives the current game interval before decode.
            // Keep a distinct missing slot if this picture depicts a later one.
            if next + self.tolerance < (u64::from(w.step) + 1) * w.period {
                if w.step != 1 || next > MAX_PERIOD_US {
                    return None;
                }
                // A small spike can move both the packet and its timestamp.
                // Near the stream cap, returning to cadence would require
                // exceeding the negotiated rate. Below it, require twice as
                // much stable history. Only protect a two-interval excursion:
                // leave smaller offsets to normal slewing (a quarter tolerance
                // per interval), and follow larger rate changes immediately.
                // A replacement breaks the run of adjacent originals.
                let at_cap = next + self.stream_period > 2 * w.period;
                let spike = self.matching_periods >= 7
                    && next > w.period + self.tolerance + self.tolerance / 2
                    && next <= w.period + 2 * self.tolerance + RTP_TICK_US;
                if self.matching_periods >= 3
                    && (at_cap || spike)
                    && next > w.period
                    && next + RTP_TICK_US > w.period + self.tolerance
                    && next <= w.period + w.period / 8
                {
                    w.cutoff = 0;
                    return Some(w);
                }
                w.handoff = w.handoff - w.period + next;
                w.period = next;
            } else if w.steady {
                // The packet is for a later slot, so this slot is missing.
                w.cutoff = 0;
                return Some(w);
            } else {
                return None;
            }
        } else if !w.steady || (started.0 != last.sequence && started != (0, 0)) {
            return None;
        }
        // Reserve the swap cost up to the entire tolerance. A more expensive
        // swap must never trigger just because both draws were charged.
        // Compare on the OS handoff clock. The buffer is already in handoff.
        // 500 us allowed minus a 200 us swap leaves 300 us for a late real.
        let render = if self.render_us == 0 {
            2800
        } else {
            self.render_us
        };
        // The fallback must still fit when projection is slightly more
        // expensive than a real frame. Don't add the two GPU durations.
        w.cutoff = (w.handoff + budget + 1)
            .saturating_sub(render)
            .min(w.handoff.saturating_sub(self.swap_us));
        Some(w)
    }

    // Only advance the wakeup while waiting for input. A packet that wins
    // the race still gets the normal real-frame admission test.
    pub(super) fn waiting_slot(&self, started: (u32, u32)) -> Option<SwapWindow> {
        let mut w = self.slot(started)?;
        if self.swap_us != 0 {
            let wake_margin = (self.tolerance / 2).min(250);
            w.cutoff = w
                .cutoff
                .min(w.handoff.saturating_sub(self.swap_us + wake_margin));
        }
        Some(w)
    }

    // Core VRR owns the slot even when the complete packet changes the
    // expected cadence. The fallback can only compete for that same slot.
    pub(super) fn core_slot(
        &self,
        packet: (u32, u32),
        complete: bool,
        preview: impl FnOnce(u64) -> u64,
    ) -> Option<SwapWindow> {
        // A replacement can cost more than a real draw and still be
        // ready on time if started while the packet is missing.
        let w = self.motion_slot(packet)?;
        self.reserve(w, complete, w.cutoff == 0, preview)
    }

    // When a game goes quiet the endpoint and displacement are still
    // unknown. The field between the two *real* pictures is independent
    // of both. Do only that work, leaving room for an ordinary successor
    // even if the next packet arrives on the shortest display interval.
    pub(super) fn gap_search(
        &self,
        packet: (u32, u32),
        now: u64,
        refresh: u64,
        preview: impl FnOnce(u64) -> u64,
    ) -> Option<(u64, u64)> {
        let last = self.last?;
        let w = self.slot.or(self.gap_only)?;
        if self.gap_search_end.is_some()
            || self.attempted
            || self.last_receive == 0
            || packet != (last.sequence, last.rtp)
            || w.step != 1
            || self.periods[0] == 0
            || refresh == 0
            || self.render_us == 0
            || self.display_lead == 0
            || self.motion_us == 0
            || self.finish_us == 0
        {
            return None;
        }
        let threshold = self.gap_threshold(refresh);
        let at =
            (self.last_receive + threshold.saturating_sub(self.motion_us)).max(self.original_ready);
        let budget = self.motion_us + self.render_us + self.display_lead + self.tolerance;
        (at.max(now) + budget <= preview(refresh)).then_some((at, w.id))
    }

    pub(super) fn searched_gap(&mut self, now: u64, success: bool) {
        self.gap_search_end = Some(now + self.motion_us);
        if success {
            self.prepared_motion(true);
        }
    }

    pub(super) fn stage_gap(&self, w: SwapWindow) -> bool {
        w.pending_gap && self.gap_picture.is_none()
    }

    pub(super) fn staged_gap(&mut self, mut w: SwapWindow, success: bool) {
        if !success {
            self.disarm();
            return;
        }
        self.prepared(w, true);
        w.required_us = COPY_US;
        w.cutoff = w.gpu_deadline().saturating_sub(COPY_US + self.tolerance);
        self.gap_picture = Some(w);
    }

    // A stall is a hole in source time, not a train of missing packets.
    // Keep a separate cursor for motion already shown inside it. The FIFO
    // cursor and both input planes stay on the last decoded original.
    pub(super) fn gap_slot(
        &self,
        packet: (u32, u32),
        now: u64,
        refresh: u64,
        preview: impl FnOnce(u64) -> u64,
    ) -> Option<SwapWindow> {
        let mut w = self.slot.or(self.gap_only)?;
        if refresh == 0
            || self.render_us == 0
            || self.periods[0] == 0
            || (w.step == 1
                && self.attempted
                && !self.motion_prepared
                && self.gap_picture.is_none())
        {
            return None;
        }
        let last = self.last?;
        let source = self.skipped.unwrap_or(last);
        let waiting = packet == (source.sequence, source.rtp);
        if (!waiting && packet.0 != w.sequence) || w.sequence != source.sequence.wrapping_add(1) {
            return None;
        }
        let threshold = self.gap_threshold(refresh);
        let base = preview(refresh).checked_sub(refresh)?;
        if !waiting
            && w.step == 1
            && self.playout_interval >= refresh
            && self.skipped.is_none()
            && self.gap_picture.is_none()
            && self.periods.iter().filter(|&&d| d < LONG_HOLD_US).count() >= 4
        {
            // An isolated source spike can be entirely inside the FIFO.
            // Preserve the original if even one more refresh of assembly
            // leaves enough time to draw it. Recheck at packet completion.
            let work = self.render_us + self.display_lead + self.tolerance;
            if (base + self.playout_interval).saturating_sub(now) >= work + refresh {
                return None;
            }
        }
        if let Some(mut image) = self.gap_picture {
            // Don't acquire a swapchain image at the start of the pixel
            // pass. Give the header the entire pass to veto a bad guess.
            if !waiting {
                let span = interval(source.rtp, packet.1);
                if span < threshold
                    || span > MAX_SOURCE_US
                    || interval(last.rtp, packet.1) + self.tolerance < image.span() + refresh
                {
                    return None;
                }
                image.gap_us = span;
                image.pending_gap = false;
                image.cutoff = now;
            }
            return image.fits(now).then_some(image);
        }
        let lead = if self.display_lead == 0 {
            refresh
        } else {
            self.display_lead
        };
        let cost = if w.step > 1 {
            self.finish_cost()
        } else if self.motion_prepared {
            self.finish_cost() + self.gap_search_end.unwrap_or(0).saturating_sub(now)
        } else if self.swap_us == 0 {
            refresh.max(self.render_us)
        } else if self.playout_interval != 0 {
            self.projection_cost()
        } else {
            self.swap_us
        };
        let budget = cost + lead + self.tolerance;
        // Anchor follow-up steps to the committed handoff even if
        // the preview has moved since the first prediction.
        let cursor = if self.playout_interval != 0 && w.step > 1 {
            w.handoff.max(base + w.elapsed)
        } else {
            base + w.elapsed
        };
        let horizon = w.horizon(refresh);
        let floor = (refresh * 9).div_ceil(100);
        let remaining = horizon.checked_sub(w.elapsed)? * 9 / 100;
        let ticks = if waiting {
            // Let normal jitter use the entire buffered deadline of the
            // preceding sample. Only arm when there is *still* no header
            // at the last viable start. Every wake rechecks the header.
            if self.last_receive == 0
                || self.display_lead == 0
                || self.swap_us == 0
                || self.finish_us == 0
                || w.gap_us != 0
            {
                return None;
            }
            // A slow delivery can look like a source stall. After one
            // prediction, require a new timestamp if the last real draw
            // already needed the packet-age budget, or a replacement has
            // moved more than a refresh beyond the last known source.
            if self.playout_interval != 0
                && w.step > 1
                && (self.original_ready.saturating_sub(self.last_receive) >= MAX_AGE_US
                    || (self.skipped.is_some()
                        && w.elapsed > interval(last.rtp, source.rtp) + refresh))
            {
                return None;
            }
            // Wait longer for a late header after an actual replacement.
            // In a run of long frames leave a little more room on return.
            let cadence = if self.skipped.is_some() {
                2 * refresh + 3 * self.tolerance
            } else if w.pair_period >= 2 * refresh {
                refresh + 3 * refresh / 4
            } else {
                (2 * refresh)
                    .saturating_sub(2 * self.tolerance)
                    .max(refresh)
            };
            // After two similar long source intervals we can aim for a
            // midpoint, provided the last real draw was on time. Keep a
            // refresh for the return, even if the source speeds up.
            let first = self.playout_interval >= refresh && w.step == 1 && self.skipped.is_none();
            let midpoint = first
                && self.original_ready + lead <= cursor
                && w.pair_period >= LONG_HOLD_US.max(2 * refresh)
                && self.periods[3] >= LONG_HOLD_US.max(2 * refresh)
                && self.periods[3].abs_diff(w.pair_period) <= refresh;
            let period = if midpoint {
                (w.pair_period / 2).min(LONG_HOLD_US.saturating_sub(self.tolerance))
            } else {
                self.playout_interval
            };
            // With a deep FIFO the previous image may still be pending.
            // Stage the private draw in its spare time, retaining the
            // header veto until just before the copy to the swapchain.
            let at = if first {
                (cursor + period)
                    .saturating_sub(budget)
                    .max(cursor.saturating_sub(refresh))
                    .max(self.original_ready)
                    .max(self.last_receive + threshold)
            } else {
                (cursor + cadence)
                    .saturating_sub(budget)
                    .max(cursor)
                    .max(self.last_receive + threshold)
            };
            let want = (at.max(now) + budget - cursor) * 9;
            let ticks = want.div_ceil(100).max(floor);
            if ticks > remaining || ticks > MAX_PERIOD_US * 9 / 100 {
                return None;
            }
            // Never clip the motion to a shorter step than the display
            // slot. If the entire step is unsafe, wait for the header.
            if self.playout_interval != 0 {
                let limit = if midpoint {
                    period + self.tolerance
                } else {
                    3 * refresh / 2
                };
                if ticks > limit * 9 / 100 {
                    return None;
                }
            }
            w.cutoff = at;
            w.pending_gap = true;
            w.required_us = cost;
            ticks
        } else {
            let span = interval(source.rtp, packet.1);
            if span < threshold || span > MAX_SOURCE_US {
                return None;
            }
            let used = (w.elapsed * 9 + 50) / 100;
            let ticks = u64::from(packet.1.wrapping_sub(last.rtp)).checked_sub(used)?;
            if ticks < 2 * floor || (w.step > 1 && ticks * 100 <= LONG_HOLD_US * 9) {
                return None;
            }
            // Later samples reuse the first field. Allow that draw's fence
            // to signal before acquiring another image, never block decode.
            let at = if w.step == 1 {
                now.max(self.original_ready)
            } else {
                now.max(cursor.saturating_sub(lead))
            };
            let ready = at + budget;
            let left = (ticks * 100 + 4) / 9;
            if ready + self.render_us > cursor + left {
                return None;
            }
            let lo = floor.max((ready.saturating_sub(cursor) * 9).div_ceil(100));
            let hi = (ticks - floor).min(remaining);
            if lo > hi {
                return None;
            }
            let parts = left.div_ceil(LONG_HOLD_US).max(2);
            let mut sample = (ticks / parts).clamp(lo, hi);
            if self.playout_interval >= refresh {
                // Place the prediction on the same trajectory as the
                // returning original. Both GPU budgets and the motion
                // horizon still take precedence over the cadence.
                let prior = if w.step == 1 {
                    self.playout_interval
                } else {
                    w.period
                };
                let step = 11 * self.tolerance / 20;
                let period =
                    ((sample * 100 + 4) / 9).clamp(prior.saturating_sub(step), prior + step);
                sample = ((period * 9 + 50) / 100).clamp(lo, hi);
                // The predictive clock slews from this interval on return.
                // A late start or a previous stall can consume most of the
                // gap, forcing the original to repeat an overlong step.
                if sample * parts > ticks + self.tolerance * 9 / 100 {
                    return None;
                }
            }
            w.cutoff = at;
            w.pending_gap = false;
            w.gap_us = span;
            w.required_us = cost + self.render_us.saturating_sub(left - (sample * 100 + 4) / 9);
            sample
        };
        w.period = (ticks * 100 + 4) / 9;
        w.handoff = cursor + w.period;
        w.display_lead = lead;
        w.fifo = true;
        Some(w)
    }

    // Only idle waits can spend this slot. A complete real packet wins,
    // even after a run of late packets. A short timestamp is not a reason
    // to race through a stale picture immediately after an insertion.
    pub(super) fn overdue_slot(
        &self,
        packet: (u32, u32),
        refresh: u64,
        preview: impl FnOnce(u64) -> u64,
    ) -> Option<SwapWindow> {
        let mut w = self.gap_only?;
        let last = self.last?;
        if refresh == 0
            || self.periods[0] == 0
            || w.step < 2
            || w.sequence != packet.0
            || self.finish_us == 0
            || self.render_us == 0
            || self.display_lead == 0
        {
            return None;
        }
        let waiting_body = self
            .replaced
            .is_some_and(|old| old.fifo && old.sequence == packet.0);
        let following = self.skipped.is_some() && w.sequence == last.sequence.wrapping_add(2);
        if w.gap_us == 0 && !w.pending_gap && !waiting_body && !following {
            return None;
        }
        let span = interval(last.rtp, packet.1);
        let horizon = w.horizon(refresh);
        if span < 5_000 || span > horizon || w.elapsed >= horizon {
            return None;
        }
        if let Some(mut image) = self.gap_picture {
            // The timestamp was too short for a new gap. Keep a speculative
            // image only if a known late sample has already run out of time.
            if !following || span > image.span() {
                return None;
            }
            image.pending_gap = false;
            return Some(image);
        }
        // The source cursor can now be behind the last display sample.
        // Advance *from the two real planes* to the next viable display
        // time. Reserve two refreshes for the original before covering it.
        w.period = span
            .saturating_sub(w.elapsed)
            .max((2 * refresh).min(horizon - w.elapsed));
        if w.period < refresh || w.period > MAX_PERIOD_US {
            return None;
        }
        w.handoff = preview(w.span());
        w.pending_gap = false;
        w.gap_us = 0;
        w.display_lead = self.display_lead;
        w.required_us = self.finish_cost();
        w.cutoff = w
            .gpu_deadline()
            .saturating_sub((w.required_us + self.tolerance).min(self.render_us.saturating_sub(1)));
        (w.handoff != 0 && w.required_us < self.render_us).then_some(w)
    }

    // A variable-rate source can slow down without losing a frame. Only
    // predict a known sample, once, from two adjacent decoded originals.
    pub(super) fn playout_slot(
        &self,
        packet: (u32, u32),
        complete: bool,
        preview: impl FnOnce(u64) -> u64,
    ) -> Option<SwapWindow> {
        let mut w = self.slot?;
        if self.gap_picture.is_some() {
            return None;
        }
        let last = self.last?;
        if packet.0 != w.sequence || w.step != 1 {
            return None;
        }
        let span = interval(last.rtp, packet.1);
        if !(5_000..=MAX_PERIOD_US).contains(&span) || span > 2 * w.pair_period {
            return None;
        }
        w.period = span;
        w.fifo = true;
        w.display_lead = self.display_lead;
        // Keep the displacement in source time, but give the real picture
        // its full smoothed display slot. A long sample belongs to the gap
        // path, where a projection can leave the endpoint intact.
        if self.playout_interval != 0 {
            if span > self.playout_interval + self.tolerance {
                return None;
            }
            w.required_us = self.projection_cost().saturating_sub(self.tolerance);
        }
        self.reserve(w, complete, false, |motion| {
            let step = motion.max(self.playout_interval);
            let handoff = preview(step);
            // A late original shifts the earliest possible scan. Replacing
            // its successor against the old deadline would compress the
            // displayed motion and leave the next original to catch up.
            if self.playout_interval != 0
                && self.original_ready != 0
                && self.original_ready + self.display_lead > handoff.saturating_sub(step)
            {
                return 0;
            }
            handoff
        })
    }

    fn projection_cost(&self) -> u64 {
        // A quiet interval ages out the full-draw estimate. Never assume
        // the two measured passes became cheaper just because we were idle.
        let passes = self.motion_us + self.finish_us;
        self.swap_us
            .max(if passes != 0 { passes } else { self.render_us })
    }

    fn reserve(
        &self,
        mut w: SwapWindow,
        complete: bool,
        missing: bool,
        preview: impl FnOnce(u64) -> u64,
    ) -> Option<SwapWindow> {
        // A speculative image is already shaded for a particular instant.
        // A different RTP step invalidates it. Keep the incoming original
        // rather than budgeting a copy and submitting the wrong pixels.
        if self
            .prepared_period
            .is_some_and(|period| period != w.period)
            || w.projection_phase() > 7.0
            || (!self.has_fallback() && !self.can_stage(w) && self.swap_us >= w.period)
        {
            return None;
        }
        let handoff = preview(w.span());
        if handoff == 0 {
            return None;
        }
        w.handoff = handoff;
        let ready = w.gpu_deadline();
        // Prefer a real packet up to the last viable decode start. Once
        // prepared, the projection only needs the final image transfer.
        if self.has_fallback() {
            w.required_us = COPY_US;
        } else if self.motion_prepared {
            w.required_us = self.finish_cost();
        }
        if !missing {
            let render = if self.render_us == 0 {
                2800
            } else {
                self.render_us
            };
            let original = ready.saturating_sub(render);
            let fallback = if self.has_fallback() || self.motion_prepared {
                w.required_us
            } else if w.fifo && self.playout_interval != 0 {
                self.projection_cost()
            } else {
                self.swap_us
            };
            // Timed FIFO can prepare early, but cannot commit early. The
            // same real-frame deadline applies on either side of packet
            // assembly. If a full projection no longer fits, keep decoding.
            if w.fifo && complete && fallback >= render {
                return None;
            }
            w.cutoff = if self.motion_prepared {
                // Give a late real picture the remaining slack, retaining
                // enough time to shade the field if the packet never wins.
                (original + 1).max(ready.saturating_sub(fallback + self.tolerance))
            } else if w.fifo || complete {
                original + 1
            } else {
                original.min(ready.saturating_sub(fallback + self.tolerance / 2))
            };
        }
        Some(w)
    }

    // FIFO has the actual sample timestamp. Only a forecast needs steady
    // cadence. Never prepare a second step from the same pair.
    pub(super) fn prepare_at(&self, w: SwapWindow) -> Option<u64> {
        if self.attempted
            || (!w.fifo && !w.steady)
            || w.step != 1
            || w.cutoff == 0
            || self.render_us == 0
            || self.swap_us == 0
            || self.swap_us + COPY_US >= w.period
        {
            return None;
        }
        // A predictive slot can be inside a long source interval. Even
        // if both draws fit the deadline, a speculative pixel pass can
        // block an earlier real packet on the shared GPU queue. Only
        // prepare motion until the packet loses its slot.
        if self.playout_interval != 0 && w.fifo {
            return None;
        }
        let cost = self.render_us + self.swap_us + self.tolerance;
        (cost < w.period).then(|| w.gpu_deadline().saturating_sub(cost))
    }

    pub(super) fn spare_gpu(&self, w: SwapWindow, now: u64) -> bool {
        w.gpu_deadline().saturating_sub(now) >= self.render_us + self.swap_us
    }

    // For a short interval the full fallback and the real draw may not
    // both fit. Spend only the measured search cost before the real-frame
    // cutoff. The expensive pixel pass then competes with decode, once.
    pub(super) fn preparation(&self, w: SwapWindow, now: u64) -> Option<Preparation> {
        if self.attempted || now >= w.cutoff {
            return None;
        }
        if let Some(at) = self.prepare_at(w)
            && self.spare_gpu(w, now)
        {
            return Some(Preparation::Picture(at));
        }
        if !self.can_stage(w) {
            return None;
        }
        let by = w
            .gpu_deadline()
            .saturating_sub(self.render_us + self.motion_us);
        (now <= by).then(|| Preparation::Motion(by.saturating_sub(self.tolerance)))
    }

    pub(super) fn prepared_motion(&mut self, success: bool) {
        self.attempted = true;
        self.motion_prepared = success;
    }

    pub(super) fn prepared(&mut self, window: SwapWindow, success: bool) {
        self.attempted = true;
        self.prepared_period = success.then_some(window.period);
    }

    pub(super) fn has_fallback(&self) -> bool {
        self.prepared_period.is_some()
    }

    pub(super) fn same_format(&self, hdr: bool) -> bool {
        self.last.is_none_or(|last| last.hdr == hdr)
    }

    pub(super) fn clear_cadence(&mut self) {
        self.attempted = false;
        self.motion_prepared = false;
        self.prepared_period = None;
        self.last = None;
        self.skipped = None;
        self.gap_only = None;
        self.gap_search_end = None;
        self.gap_picture = None;
        self.awaiting_return = None;
        self.last_receive = 0;
        self.original_ready = 0;
        self.slot = None;
        self.replaced = None;
        self.previous_period = 0;
        self.periods = [0; 5];
        self.matching_periods = 0;
        self.display_lead = 0;
        self.playout_interval = 0;
    }

    pub(super) fn skipped_source(&mut self, sequence: u32, rtp: u32, hdr: bool) {
        let Some(w) = self.replaced.or(self.awaiting_return) else {
            return;
        };
        let Some(prev) = self.skipped.or(self.last) else {
            return;
        };
        if !w.fifo || sequence != prev.sequence.wrapping_add(1) || hdr != prev.hdr {
            return;
        }
        // Each received original advances the source history exactly once.
        // Its pixels never replace either decoded plane.
        self.record_period(interval(prev.rtp, rtp));
        self.skipped = Some(Original { sequence, rtp, hdr });
        if w.step < MAX_STALL_DRAWS
            && self.replaced.is_some()
            && self.finish_us != 0
            && w.sequence == sequence
            && self
                .last
                .is_some_and(|last| interval(last.rtp, rtp) <= w.span() + RTP_TICK_US)
        {
            self.gap_only = Some(SwapWindow {
                sequence: sequence.wrapping_add(1),
                ..Self::continue_gap(w)
            });
        }
    }

    fn record_period(&mut self, period: u64) {
        if (5_000..=MAX_SOURCE_US).contains(&period) {
            self.periods.rotate_left(1);
            self.periods[4] = period;
        } else {
            self.periods = [0; 5];
        }
    }

    pub(super) fn observe(
        &mut self,
        id: u64,
        frame: &FrameMeta,
        submitted: u64,
        target: u64,
    ) -> u64 {
        if frame.tags[2] == 0 || frame.lost_packets != 0 {
            self.clear_cadence();
            return 0;
        }
        self.attempted = false;
        self.motion_prepared = false;
        self.prepared_period = None;
        let original = Original {
            sequence: frame.tags[0],
            rtp: frame.tags[1],
            hdr: frame.tags[3] != 0,
        };
        self.gap_search_end = None;
        self.gap_picture = None;
        self.awaiting_return = None;
        self.last_receive = frame.receive_us;
        let previous = self.last.replace(original);
        let period = previous
            .filter(|last| {
                original.sequence == last.sequence.wrapping_add(1) && original.hdr == last.hdr
            })
            .map_or(0, |last| interval(last.rtp, original.rtp));
        if self.swap_sample_at == 0 {
            self.swap_sample_at = submitted;
        } else if submitted.saturating_sub(self.swap_sample_at) >= 30_000_000 {
            // Retry a previously disarmed slow projection, but don't throw
            // away the last useful measurement after a quiet stretch.
            self.swap_us = self.swap_us.min(self.render_us + self.tolerance);
        }
        // Submission is asynchronous. A late real draw cannot be displayed
        // at the original WSI deadline. Anchor BOTH possible successors to
        // the same estimate, without rewriting the measured handoff.
        let ready = if frame.decode_submit_us != 0 && frame.decode_submit_us <= submitted {
            frame.decode_submit_us.saturating_add(self.render_us)
        } else {
            0
        };
        self.original_ready = ready;
        let adjacent = (5_000..=MAX_PERIOD_US).contains(&period);
        // A replacement ends the normal prediction run. After the next
        // real draw only, a confirmed game hitch can use the two decoded
        // endpoints spanning the skipped picture. Scale motion across
        // their full separation. No projection ever becomes a reference.
        let mut pair_period = period;
        if let (Some(prev), Some(mid)) = (previous, self.skipped.take())
            && (1..=MAX_STALL_DRAWS).contains(&mid.sequence.wrapping_sub(prev.sequence))
            && original.sequence == mid.sequence.wrapping_add(1)
            && mid.hdr == prev.hdr
            && original.hdr == mid.hdr
        {
            self.record_period(interval(mid.rtp, original.rtp));
            pair_period = interval(prev.rtp, original.rtp);
        } else {
            self.record_period(period);
        }
        let pair = (5_000..=MAX_SOURCE_US)
            .contains(&pair_period)
            .then_some(SwapWindow {
                id,
                period,
                gap_us: 0,
                pending_gap: false,
                pair_period,
                elapsed: 0,
                sequence: original.sequence.wrapping_add(1),
                handoff: target.max(submitted).max(ready) + period,
                display_lead: 0,
                fifo: false,
                steady: period.abs_diff(self.previous_period) <= self.tolerance,
                step: 1,
                cutoff: 0,
                required_us: self.swap_us.saturating_sub(self.tolerance),
            });
        self.slot = pair.filter(|_| adjacent);
        self.gap_only = pair.filter(|_| !adjacent);
        self.matching_periods =
            if period != 0 && period.abs_diff(self.previous_period) <= RTP_TICK_US {
                self.matching_periods.saturating_add(1)
            } else {
                0
            };
        self.previous_period = period;
        ready
    }

    pub(super) fn disarm(&mut self) {
        self.slot = None;
        self.gap_only = None;
        self.gap_picture = None;
    }

    fn continue_gap(w: SwapWindow) -> SwapWindow {
        SwapWindow {
            id: SWAP_FEEDBACK_ID,
            step: w.step + 1,
            elapsed: w.span(),
            ..w
        }
    }

    pub(super) fn accept(&mut self, w: SwapWindow) {
        self.prepared_period = None;
        self.motion_prepared = false;
        if w.gap_us != 0 || w.pending_gap {
            // A confirmed insertion never consumes the end of the interval.
            // For an unknown endpoint, remember how far motion advanced.
            self.replaced = None;
            self.awaiting_return = w.pending_gap.then_some(w);
            self.disarm();
            // Independent samples from one immutable pair, never from
            // previous output. A new decode retires the entire run.
            if w.step < MAX_STALL_DRAWS && self.finish_us != 0 {
                self.gap_only = Some(Self::continue_gap(w));
            }
            return;
        }
        self.replaced = Some(w);
        self.awaiting_return = None;
        // A payload can keep stalling even after its header was replaced.
        // Preserve only a bounded rescue window, never a second normal slot.
        if w.fifo && w.step < MAX_STALL_DRAWS && self.finish_us != 0 {
            self.gap_only = Some(Self::continue_gap(w));
        }
        let step = w.step + 1;
        self.slot = (!w.fifo && w.steady && step <= 6 && w.span() + w.period <= 52_000).then_some(
            SwapWindow {
                id: SWAP_FEEDBACK_ID,
                handoff: w.handoff + w.period,
                elapsed: w.span(),
                step,
                ..w
            },
        );
    }

    pub(super) fn superseded(&self, sequence: u32, rtp: u32) -> bool {
        if let (Some(w), Some(last)) = (self.awaiting_return, self.last)
            && sequence.wrapping_sub(w.sequence) < MAX_STALL_DRAWS
            && interval(last.rtp, rtp) <= w.span() + RTP_TICK_US
        {
            return true;
        }
        self.replaced.zip(self.last).is_some_and(|(w, last)| {
            let time = interval(last.rtp, rtp);
            (sequence == w.sequence && time < w.span() + w.period / 2)
                || (w.fifo
                    && w.step > 1
                    && sequence.wrapping_sub(w.sequence) < MAX_STALL_DRAWS
                    && time <= w.span() + RTP_TICK_US)
        })
    }

    // A queued projection is still using the originals, and the compositor
    // must read its output. Don't immediately put another decode in front of
    // that read. Spend only existing slack, never the next draw or its lead.
    pub(super) fn recovery_wait(
        &self,
        sequence: u32,
        rtp: u32,
        receive: u64,
        now: u64,
    ) -> Duration {
        let (Some(w), Some(last)) = (self.replaced, self.last) else {
            return Duration::ZERO;
        };
        if !w.steady
            || w.step != 1
            || sequence != w.sequence.wrapping_add(1)
            || self.render_us == 0
            || receive == 0
            || receive > now
        {
            return Duration::ZERO;
        }
        let span = interval(last.rtp, rtp);
        if span.abs_diff(2 * w.period) > self.tolerance {
            return Duration::ZERO;
        }
        // Keep the earlier deadline if the returning RTP shortened the step.
        let period = span.saturating_sub(w.period).min(w.period);
        let cost = self.render_us + SUBMIT_LEAD_US;
        if cost >= period || w.handoff + w.period > receive.saturating_add(MAX_AGE_US) {
            return Duration::ZERO;
        }
        let until = w.handoff + (period - cost).min(SUBMIT_LEAD_US);
        Duration::from_micros(until.saturating_sub(now).min(period / 2))
    }

    pub(super) fn recovery_target(&mut self, sequence: u32, receive: u64) -> u64 {
        let Some(w) = self.replaced.take() else {
            return 0;
        };
        let target = w.handoff + w.period;
        if (sequence == w.sequence.wrapping_add(1) || (sequence == w.sequence && target > receive))
            && receive != 0
            && target <= receive.saturating_add(MAX_AGE_US)
        {
            target
        } else {
            0
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Preparation {
    Picture(u64),
    Motion(u64),
}

impl Preparation {
    pub(super) fn at(self) -> u64 {
        match self {
            Self::Picture(at) | Self::Motion(at) => at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observe(swap: &mut DeadlineSwap, seq: u32, rtp: u32) {
        swap.observe(
            42,
            &FrameMeta {
                tags: [seq, rtp, 1, 0],
                ..Default::default()
            },
            80_000,
            81_600,
        );
    }

    fn ready(cost: u64) -> DeadlineSwap {
        let mut swap = DeadlineSwap::new(500, 100);
        swap.observe_elapsed(3000, cost);
        for i in 0..3 {
            observe(&mut swap, i, 900 * i);
        }
        swap
    }

    fn history(ticks: u32) -> DeadlineSwap {
        let mut swap = DeadlineSwap::new(500, 116);
        swap.observe_elapsed(3000, 6000);
        swap.display_lead = 8333;
        for i in 0..=5 {
            observe(&mut swap, i, ticks * i);
        }
        swap
    }

    fn stalled() -> DeadlineSwap {
        let mut swap = history(1080);
        swap.render_us = 5200;
        swap.swap_us = 5300;
        swap.observe_motion(1500, 3800);
        swap.last_receive = 75_000;
        swap
    }

    #[test]
    fn header_wins_during_shading_or_confirms_the_exact_prepared_sample() {
        let mut swap = stalled();
        let base = |dt| 100_000 + dt;
        let header = (5, 5400);
        assert!(swap.gap_slot(header, 99_000, 0, base).is_none());
        let plan = swap.gap_slot(header, 99_000, 8333, base).unwrap();
        assert!(plan.cutoff >= 100_000 && swap.stage_gap(plan));
        swap.staged_gap(plan, true);
        let copy = swap.gap_slot(header, plan.cutoff, 8333, base).unwrap();
        assert!(copy.cutoff > plan.cutoff && !swap.stage_gap(copy));
        assert!(swap.gap_slot((6, 6300), copy.cutoff, 8333, base).is_none());
        assert!(swap.gap_slot((7, 8100), copy.cutoff, 8333, base).is_none());
        assert!(
            swap.gap_slot(header, copy.gpu_deadline(), 8333, base)
                .is_none()
        );
        let known = swap
            .gap_slot((6, 8100), copy.cutoff - 1, 8333, base)
            .unwrap();
        assert!(!known.pending_gap);
        assert_eq!(known.gap_us, 30_000);
        assert_eq!(known.projection_phase(), copy.projection_phase());
        swap.accept(known);
        assert!(!swap.superseded(6, 8100));
        observe(&mut swap, 6, 8100);
        assert!(!swap.has_fallback() && swap.awaiting_return.is_none());
    }

    #[test]
    fn silence_has_a_finite_horizon_and_never_advances_either_original() {
        let mut swap = stalled();
        let header = (5, 5400);
        let base = |dt| 100_000 + dt;
        let mut now = 100_000;
        let mut elapsed = 0;
        for step in 1..=MAX_STALL_DRAWS {
            let plan = swap.gap_slot(header, now, 8333, base).unwrap();
            assert!(swap.stage_gap(plan));
            swap.staged_gap(plan, true);
            let w = swap.gap_slot(header, plan.cutoff, 8333, base).unwrap();
            assert_eq!(w.step, step);
            assert!(w.pending_gap && w.gap_us == 0);
            assert!(w.due(w.cutoff) && w.fits(w.cutoff));
            elapsed += w.period;
            assert_eq!(w.handoff, base(elapsed));
            assert!(w.projection_phase() <= 7.);
            assert_eq!(w.projection_phase(), 1. + elapsed as f32 / 12_000.);
            assert_eq!(swap.last.unwrap().rtp, header.1);
            now = w.cutoff;
            swap.accept(w);
        }
        assert!(swap.gap_slot(header, now, 8333, base).is_none());
        assert!(swap.gap_slot(header, now + 1_000_000, 8333, base).is_none());
        assert!(!swap.superseded(6, 5400 + 7200));
        assert!(swap.superseded(6, 5400 + 3000));
        swap.clear_cadence();
        assert!(!swap.superseded(6, 5400 + 3000));
        assert!(swap.gap_slot(header, now, 8333, base).is_none());
    }

    #[test]
    fn late_burst_preserves_original_time_and_recovers_with_fresh_pixels() {
        let mut swap = stalled();
        let base = |dt| 100_000 + dt;
        let arrival = (6, 5400 + 2177);
        let mid = swap.gap_slot(arrival, 95_000, 8333, base).unwrap();
        swap.accept(mid);
        let end = swap.overdue_slot(arrival, 8333, base).unwrap();
        assert_eq!(end.step, 2);
        assert!(end.cutoff >= end.gpu_deadline() - swap.render_us);
        assert!(!swap.superseded(arrival.0, arrival.1));
        assert!(!end.due(end.cutoff - 1));
        swap.accept(end);
        assert!(swap.superseded(arrival.0, arrival.1));
        swap.disarm();
        swap.skipped_source(arrival.0, arrival.1, false);
        let next = (7, arrival.1 + 971);
        let cover = swap.overdue_slot(next, 8333, base).unwrap();
        assert_eq!(cover.step, 3);
        assert!(!swap.superseded(next.0, next.1));
        swap.accept(cover);
        swap.disarm();
        swap.skipped_source(next.0, next.1, false);
        assert_eq!(swap.last.unwrap().rtp, 5400);
        observe(&mut swap, 8, next.1 + 3020);
        let next_pair = swap.gap_only.unwrap();
        assert_eq!(next_pair.step, 1);
        assert_eq!(next_pair.pair_period, interval(5400, next.1 + 3020));
        assert_eq!(swap.periods[3], interval(arrival.1, next.1));
        assert_eq!(swap.periods[4], interval(next.1, next.1 + 3020));
    }

    #[test]
    fn retime_only_when_the_next_interval_will_be_short_and_there_is_gpu_budget() {
        let mut swap = history(810);
        swap.observe_interpolation(6000);
        let mut frame = FrameMeta {
            tags: [6, 5130, 1, 0],
            decode_submit_us: 88000,
            ..Default::default()
        };
        let preview = || (112000, 108333);
        let short = |_| ((7, 5940), 92000);
        let pair = swap
            .pair_repair(&frame, 88500, preview, short, |at, _| at)
            .unwrap();
        assert_eq!((pair.advance_ticks, pair.phase), (135, 0.875));
        assert!(
            swap.pair_repair(&frame, 88500, preview, |t| ((7, 6210), t), |at, _| at)
                .is_none()
        );
        assert!(
            swap.pair_repair(&frame, 88500, preview, |t| ((6, 5130), t), |at, _| at)
                .is_none()
        );
        assert!(
            swap.pair_repair(&frame, 88500, preview, |_| ((7, 5940), 98000), |at, _| at)
                .is_none()
        );
        assert!(
            swap.pair_repair(
                &frame,
                88500,
                || (102000, 98333),
                |_| unreachable!(),
                |at, _| at
            )
            .is_none()
        );
        assert!(
            swap.pair_repair(
                &frame,
                88500,
                || (112000, 111700),
                |_| unreachable!(),
                |at, _| at
            )
            .is_none()
        );
        frame.tags[1] = 4860;
        assert!(
            swap.pair_repair(&frame, 88500, || unreachable!(), short, |at, _| at)
                .is_none()
        );
    }

    #[test]
    fn interpolation_yields_to_the_previous_flip_and_rechecks_the_budget() {
        let mut swap = history(810);
        swap.observe_interpolation(6000);
        // An early packet from the 120 Hz Deck trace. The preceding
        // target is still 12.4 ms away when decode starts.
        swap.slot.as_mut().unwrap().handoff = 109400;
        let frame = FrameMeta {
            tags: [6, 5130, 1, 0],
            decode_submit_us: 88000,
            ..Default::default()
        };
        let preview = || (112400, 108733);
        let next = |_| ((7, 5940), 88900);
        let accepted = swap
            .pair_repair(&frame, 88500, preview, next, |after, by| {
                assert_eq!(after, 92567);
                assert!(by > after);
                92600
            })
            .unwrap();
        assert_eq!(accepted.advance_ticks, 135);
        assert!(
            swap.pair_repair(&frame, 88500, preview, next, |_, _| 0)
                .is_none()
        );
        assert!(
            swap.pair_repair(&frame, 88500, preview, next, |_, by| by + 1)
                .is_none()
        );
    }

    #[test]
    fn first_pair_can_bootstrap_without_charging_display_lead_twice() {
        let mut swap = history(810);
        swap.render_us = 5444;
        swap.swap_us = 0;
        let frame = FrameMeta {
            tags: [6, 5130, 1, 0],
            decode_submit_us: 88000,
            ..Default::default()
        };
        let preview = || (108480, 104813);
        let next = |_| ((7, 5940), 92000);
        assert_eq!(
            swap.pair_repair(&frame, 88500, preview, next, |_, _| 92434)
                .unwrap()
                .advance_ticks,
            135
        );
        swap.observe_interpolation(5900);
        assert!(
            swap.pair_repair(&frame, 88500, preview, next, |_, _| 93400)
                .is_none()
        );
        assert!(
            swap.pair_repair(&frame, 88500, preview, next, |_, _| 92434)
                .is_some()
        );
    }

    #[test]
    fn even_repeated_alternation_requires_the_next_header_across_wrap() {
        let mut swap = history(810);
        swap.observe_interpolation(6000);
        let base = u32::MAX - 2700;
        for (seq, offset) in [(6, 0), (7, 810), (8, 1890), (9, 2700)] {
            observe(&mut swap, seq, base + offset);
        }
        let mut frame = FrameMeta {
            tags: [10, 1079, 1, 0],
            decode_submit_us: 88000,
            ..Default::default()
        };
        let preview = || (112000, 108333);
        let unknown = |t| ((10, 1079), t);
        assert!(
            swap.pair_repair(&frame, 88500, preview, unknown, |at, _| at)
                .is_none()
        );
        let short = |by| {
            assert!(by >= 93500);
            ((11, 1889), 93500)
        };
        let pair = swap
            .pair_repair(&frame, 88500, preview, short, |at, _| at)
            .unwrap();
        assert_eq!(pair.advance_ticks, 135);
        assert!(
            swap.pair_repair(&frame, 88500, preview, |t| ((11, 2159), t), |at, _| at)
                .is_none()
        );
        assert!(
            swap.pair_repair(&frame, 88500, preview, |t| ((12, 2969), t), |at, _| at)
                .is_none()
        );
        frame.lost_packets = 1;
        assert!(
            swap.pair_repair(&frame, 88500, preview, short, |at, _| at)
                .is_none()
        );
    }

    #[test]
    fn a_skipped_picture_preserves_source_time_but_never_supplies_pixels() {
        let mut swap = history(900);
        let first = swap.playout_slot((6, 5400), false, |d| 100000 + d).unwrap();
        swap.accept(first);
        swap.skipped_source(6, 5400, false);
        assert!(
            swap.gap_slot((7, 8100), 100000, 8333, |d| 110000 + d)
                .is_none()
        );
        observe(&mut swap, 7, 6300);
        assert!(
            swap.playout_slot((8, 7200), false, |d| 120000 + d)
                .is_none()
        );
        let gap = swap
            .gap_slot((8, 8820), 114000, 8333, |d| 120000 + d)
            .unwrap();
        assert_eq!(
            (gap.period, gap.gap_us, gap.pair_period),
            (14000, 28000, 20000)
        );
        assert!((gap.projection_phase() - 1.7).abs() < 0.0001);
        swap.accept(gap);
        assert!(
            swap.gap_slot((8, 8820), 115000, 8333, |d| 120000 + d)
                .is_none()
        );
        assert!(!swap.superseded(8, 8820));
    }

    #[test]
    fn quiet_source_prepares_motion_and_gives_a_header_time_to_veto_the_picture() {
        let mut swap = history(1050);
        swap.last_receive = 76000;
        swap.observe_motion(1800, 3900);
        let preview = |d| 100000 + d;
        assert!(swap.gap_search((6, 8100), 90000, 8333, preview).is_none());
        assert!(swap.gap_search((5, 5250), 96000, 8333, preview).is_none());
        let (at, _) = swap.gap_search((5, 5250), 90000, 8333, preview).unwrap();
        assert!(swap.gap_slot((6, 8145), 109000, 8333, preview).is_none());
        swap.searched_gap(at, true);
        assert!(swap.gap_search((5, 5250), at, 8333, preview).is_none());
        let possible = swap.gap_slot((5, 5250), 96000, 8333, preview).unwrap();
        assert!(swap.stage_gap(possible) && possible.cutoff >= 100000);
        assert!(!possible.due(96000));
        assert!(swap.gap_slot((6, 6300), 98000, 8333, preview).is_none());
        let gap = swap.gap_slot((6, 8145), 109000, 8333, preview).unwrap();
        assert!(gap.fits(109000));
        assert!(gap.period > gap.gap_us * 2 / 3 && gap.gap_us - gap.period >= 8333);
        assert!(swap.gap_slot((6, 8145), 111000, 8333, preview).is_none());
    }

    #[test]
    fn gap_insertion_keeps_the_same_sequence_real_and_its_deadline() {
        let mut swap = history(900);
        let preview = |span| 100_000 + span;
        let w = swap.gap_slot((6, 6300), 94_000, 8333, preview).unwrap();
        assert_eq!((w.period, w.gap_us, w.handoff), (10_000, 20_000, 110_000));
        assert_eq!(w.projection_phase(), 2.0);
        assert!(w.fits(94_000));
        assert!(!w.fits(96_000));
        swap.accept(w);
        assert!(!swap.superseded(6, 6300));
        assert_eq!(swap.recovery_target(6, 98_000), 0);
        assert!(swap.gap_slot((6, 6300), 94_001, 8333, preview).is_none());
        assert!(swap.playout_slot((6, 6300), false, preview).is_none());
        observe(&mut swap, 6, 6300);
        assert!(swap.gap_slot((7, 7200), 111_000, 8333, preview).is_none());
        assert_eq!(
            swap.playout_slot((7, 7200), false, |span| 120_000 + span)
                .unwrap()
                .handoff,
            130_000
        );
    }

    #[test]
    fn gap_decision_on_recorded_deck_hitches() {
        // V4, 116 FPS at 120 Hz. Freeze the last recorded projection and
        // render estimates. These are admission checks, not measured flips.
        let mut swap = DeadlineSwap::new(500, 116);
        swap.observe_elapsed(7800, 8076);
        swap.display_lead = 8333;
        let stamps = [3156655, 3157643, 3158655, 3159484, 3160745, 3162248];
        for (seq, rtp) in (3514..).zip(stamps) {
            observe(&mut swap, seq, rtp);
        }
        let preview = |span| 35_901_018 + 9482 + span;
        let packet = (3520, 3164840);
        let w = swap.gap_slot(packet, 35_905_263, 8333, preview).unwrap();
        assert_eq!(
            (w.period, w.handoff, w.gap_us),
            (14_400, 35_924_900, 28_800)
        );
        assert_eq!(preview(w.gap_us), 35_939_300);
        swap.accept(w);
        assert!(!swap.superseded(packet.0, packet.1));

        // For 8638 the only feasible split would extrapolate past two
        // measured displacements. Never extend the deadline.
        let mut late = history(900);
        late.render_us = 6779;
        late.swap_us = 7741;
        let preview = |span| 97_896_262 + 9482 + span;
        assert!(
            late.gap_slot((6, 4500 + 3856), 97_925_724, 8333, preview)
                .is_none()
        );
    }

    #[test]
    fn gap_admission_requires_two_viable_steps_and_both_draws() {
        let mut swap = history(900);
        let preview = |span| 100_000 + span;
        let gap = (6, 6750);
        let w = swap.gap_slot(gap, 99_000, 8333, preview).unwrap();
        assert_eq!((w.period, w.gap_us), (13_833, 25_000));
        assert!(w.fits(99_000));
        assert!(swap.gap_slot(gap, 106_000, 8333, preview).is_none());
        assert!(swap.gap_slot(gap, 94_000, 0, preview).is_none());
        assert!(swap.gap_slot(gap, 94_000, 8333, |_| 0).is_none());
        assert!(swap.gap_slot((6, 5940), 94_000, 8333, preview).is_none());
        assert_eq!(
            swap.gap_slot((6, 9090), 94_000, 8333, preview)
                .unwrap()
                .gap_us,
            51_000
        );
        assert!(swap.gap_slot((6, 13501), 94_000, 8333, preview).is_none());
        swap.render_us = 12_000;
        assert!(swap.gap_slot(gap, 99_000, 8333, preview).is_none());
        swap.render_us = 3000;
        swap.prepared(w, true);
        assert!(swap.gap_slot(gap, 94_000, 8333, preview).is_none());
    }

    #[test]
    fn gap_repair_requires_adjacent_history_and_a_confirmed_change_in_cadence() {
        let preview = |span| 100_000 + span;
        for ticks in [1500, 1875, 3000] {
            assert!(
                history(ticks)
                    .gap_slot((6, 6 * ticks), 90_000, 8333, preview)
                    .is_none()
            );
        }
        let mut swap = history(900);
        for packet in [(0, 0), (5, 4500), (7, 6300), (6, 4499)] {
            assert!(swap.gap_slot(packet, 90_000, 8333, preview).is_none());
        }
        swap.clear_cadence();
        for i in 0..5 {
            observe(&mut swap, i, u32::MAX - 5000 + 900 * i);
        }
        assert!(swap.gap_slot((5, 399), 90_000, 8333, preview).is_none());
        observe(&mut swap, 5, u32::MAX - 500);
        let w = swap.gap_slot((6, 1300), 90_000, 8333, preview).unwrap();
        assert_eq!((w.period, w.gap_us), (10_000, 20_011));
        observe(&mut swap, 7, 1300);
        observe(&mut swap, 8, 2200);
        assert!(swap.gap_slot((9, 4000), 90_000, 8333, preview).is_none());
    }

    #[test]
    fn provider_owns_the_slot_and_an_early_original_wins() {
        let mut swap = ready(2_000);
        let preview = |motion| 82_000 + motion;
        let w = swap.core_slot((2, 1800), false, preview).unwrap();
        assert_eq!(w.handoff, 92_000);
        assert_eq!(swap.prepare_at(w), Some(86_500));
        assert!(swap.spare_gpu(w, 86_580));
        assert!(!swap.spare_gpu(w, 87_001));
        swap.prepared(w, true);
        assert_eq!(swap.prepare_at(w), None);
        let packet = swap.core_slot((3, 2700), true, preview).unwrap();
        assert!(!packet.due(89_000));
        assert!(packet.due(89_001));
        assert!(!swap.superseded(3, 2700));
        observe(&mut swap, 3, 2700);
        assert!(!swap.has_fallback());
        assert!(swap.core_slot((4, 3600), true, |_| 0).is_none());
    }

    #[test]
    fn staged_motion_keeps_the_real_packet_eligible_on_deck_frame_6305() {
        // V5 committed 554 us before assembly, then flipped 1512 us late.
        // The v5 trace has the combined cost only. Exercise a 2 ms search
        // and a 4189 us finish against its exact packet and FIFO timestamps.
        let mut swap = DeadlineSwap::new(500, 116);
        swap.observe_elapsed(6126, 6189);
        swap.display_lead = 8333;
        observe(&mut swap, 6303, 5898023);
        observe(&mut swap, 6304, 5898907);
        let packet = (6305, 5900182);
        let preview = |span| 66_335_248 + span;
        let header = 66_328_994;
        let w = swap.playout_slot(packet, false, preview).unwrap();
        assert_eq!((w.cutoff, w.handoff), (66_334_957, 66_349_415));
        assert!(swap.preparation(w, header).is_none());
        swap.observe_motion(2000, 4189);
        assert_eq!(
            swap.preparation(w, header),
            Some(Preparation::Motion(66_332_456))
        );
        assert!(swap.preparation(w, 66_332_957).is_none());
        swap.prepared_motion(true);
        let staged = swap.playout_slot(packet, true, preview).unwrap();
        assert_eq!(staged.handoff, w.handoff);
        assert_eq!(staged.cutoff, 66_336_393);
        assert!(!staged.due_for_packet(66_336_900, 66_335_573));
        assert!(swap.preparation(staged, header).is_none());
        assert!(!swap.superseded(packet.0, packet.1));
        observe(&mut swap, packet.0, packet.1);
        assert!(!swap.motion_prepared);
        assert!(!swap.has_fallback());
    }

    #[test]
    fn staged_search_can_cover_an_expired_fallback_without_retiming_the_slot() {
        // Frame 1506 took 26 ms to assemble. Use the recorded cost and test
        // both a viable split and a finish pass too slow to beat decode.
        let mut swap = DeadlineSwap::new(500, 116);
        swap.observe_elapsed(6610, 7255);
        swap.display_lead = 8333;
        observe(&mut swap, 1504, 1467436);
        observe(&mut swap, 1505, 1468187);
        let packet = (1506, 1468937);
        let preview = |span| 17_105_936 + span;
        let w = swap.playout_slot(packet, false, preview).unwrap();
        assert_eq!(w.cutoff, 17_099_327);
        assert!(!w.fits(17_099_386));
        swap.observe_motion(500, 6755);
        assert!(swap.preparation(w, 17_092_607).is_none());
        swap.motion_us = 2000;
        swap.finish_us = 5255;
        assert_eq!(
            swap.preparation(w, 17_092_607),
            Some(Preparation::Motion(17_096_826))
        );
        swap.prepared_motion(true);
        let staged = swap.playout_slot(packet, false, preview).unwrap();
        assert_eq!(staged.handoff, 17_114_269);
        assert_eq!(staged.cutoff, 17_100_181);
        assert!(staged.fits(staged.cutoff));
        assert!(!staged.fits(staged.cutoff + 501));
        assert!(staged.due_for_packet(staged.cutoff, 17_118_763));
        swap.accept(staged);
        assert!(swap.superseded(packet.0, packet.1));
        assert!(!swap.motion_prepared);
        assert!(swap.playout_slot(packet, false, preview).is_none());
    }

    #[test]
    fn staged_search_is_optional_and_only_for_timed_replacements() {
        let mut swap = ready(6000);
        swap.render_us = 5000;
        swap.observe_motion(2000, 4000);
        swap.observe_motion(1600, 0);
        assert_eq!((swap.motion_us, swap.finish_us), (1950, 4000));
        let preview = |span| 90_000 + span;
        let legacy = swap.core_slot((3, 2700), false, preview).unwrap();
        assert!(swap.preparation(legacy, 84_000).is_none());
        let w = swap.playout_slot((3, 2700), false, preview).unwrap();
        assert_eq!(
            swap.preparation(w, 84_000),
            Some(Preparation::Motion(92_550))
        );
        swap.prepared_motion(false);
        assert!(swap.preparation(w, 92_560).is_none());
        assert!(!swap.motion_prepared);
        assert!(!swap.superseded(3, 2700));
        swap.clear_cadence();
        assert!(swap.playout_slot((3, 2700), false, preview).is_none());
    }

    #[test]
    fn fifo_reserves_composition_before_either_gpu_job() {
        let mut swap = ready(7_500);
        swap.render_us = 5_000;
        swap.display_lead = 6_700;
        let preview = |span| 82_000 + span;
        let waiting = swap.playout_slot((3, 2700), false, preview).unwrap();
        assert_eq!(waiting.handoff, 92_000);
        assert_eq!(waiting.gpu_deadline(), 85_300);
        assert_eq!(waiting.cutoff, 80_301);
        assert!(!waiting.due(77_550) && waiting.fits(77_550));
        assert!(waiting.due(80_301) && !waiting.fits(80_301));
        assert!(swap.prepare_at(waiting).is_none());
        assert!(!waiting.due(85_300));
        assert!(swap.playout_slot((3, 2700), true, preview).is_none());
        swap.prepared(waiting, true);
        let copy = swap.playout_slot((3, 2700), true, preview).unwrap();
        assert_eq!(copy.cutoff, 80_301);
        assert!(copy.fits(85_050) && !copy.fits(85_051));
        assert_eq!(copy.handoff, waiting.handoff);
        swap.clear_cadence();
        assert_eq!(swap.display_lead, 0);
    }

    #[test]
    fn predictive_pair_repairs_only_the_remaining_display_error() {
        let mut swap = history(810);
        swap.observe_interpolation(6000);
        swap.slot.as_mut().unwrap().handoff = 109000;
        swap.playout_interval = 11000;
        let frame = FrameMeta {
            tags: [6, 5130, 1, 0],
            decode_submit_us: 88000,
            ..Default::default()
        };
        for target in [110000, 111000, 111499] {
            assert!(
                swap.pair_repair(
                    &frame,
                    88500,
                    || (target, 108333),
                    |_| unreachable!(),
                    |_, _| unreachable!()
                )
                .is_none()
            );
        }
        let pair = swap
            .pair_repair(
                &frame,
                88500,
                || (112000, 108333),
                |_| ((7, 5940), 92000),
                |at, _| at,
            )
            .unwrap();
        assert_eq!(pair.advance_ticks, 90); // One ms left, even though RTP suggests 1.5 ms.
    }

    #[test]
    fn predictive_replacement_keeps_source_motion_and_the_smoothed_slot() {
        let mut swap = ready(2500);
        swap.playout_interval = 11000;
        swap.display_lead = 6700;
        swap.render_us = 5000;
        swap.observe_motion(2000, 5300);
        let preview = |span| 82000 + span;
        let w = swap.playout_slot((3, 2700), false, preview).unwrap();
        assert_eq!((w.handoff, w.period, w.span()), (93000, 10000, 10000));
        assert_eq!(w.projection_phase(), 2.0);
        assert!(!w.fits(w.cutoff));
        assert!(swap.playout_slot((3, 2700), true, preview).is_none());
        assert!(swap.playout_slot((3, 2880), false, preview).is_none());
        assert!(swap.prepare_at(w).is_none());
        assert!(swap.preparation(w, 73000).is_none());
        swap.finish_us = 3000;
        assert!(matches!(
            swap.preparation(w, 73000),
            Some(Preparation::Motion(_))
        ));
        swap.prepared_motion(true);
        let staged = swap.playout_slot((3, 2700), true, preview).unwrap();
        assert_eq!(staged.handoff, w.handoff);
        assert!(!staged.due_for_packet(staged.cutoff, staged.cutoff - 1));
        assert!(staged.fits(staged.cutoff));
        swap.clear_cadence();
        assert_eq!(swap.playout_interval, 0);
    }

    #[test]
    fn predictive_replacement_needs_an_on_time_anchor() {
        let mut swap = ready(2500);
        swap.playout_interval = 10_000;
        swap.display_lead = 5300;
        let preview = |step| 82_000 + step;
        swap.original_ready = 76_701;
        assert!(swap.playout_slot((3, 2700), false, preview).is_none());
        swap.original_ready -= 1;
        assert!(swap.playout_slot((3, 2700), false, preview).is_some());
    }

    #[test]
    fn predictive_replacement_does_not_queue_pixels_ahead_of_decode() {
        let mut swap = history(3150);
        swap.playout_interval = 35_000;
        swap.render_us = 7100;
        swap.swap_us = 8062;
        swap.observe_motion(2172, 5368);
        let w = swap
            .playout_slot((6, 18_900), false, |step| 100_000 + step)
            .unwrap();
        assert!(matches!(
            swap.preparation(w, 100_000),
            Some(Preparation::Motion(_))
        ));
    }

    #[test]
    fn predictive_buffer_can_absorb_an_isolated_gap_before_decode() {
        let mut swap = stalled();
        swap.playout_interval = 12000;
        let preview = |span| 100000 + span;
        let packet = (6, 8100);
        assert!(swap.gap_slot(packet, 85000, 8333, preview).is_none());
        let gap = swap.gap_slot(packet, 95000, 8333, preview).unwrap();
        assert_eq!(gap.gap_us, 30000);
        assert!(gap.period.abs_diff(swap.playout_interval) <= 300);
        swap.accept(gap);
        assert!(!swap.superseded(packet.0, packet.1));
    }

    #[test]
    fn predictive_silence_requires_motion_to_cover_the_whole_slot() {
        let mut swap = stalled();
        let preview = |span| 100_000 + span;
        let header = (5, 5400);
        // 1124 RTP ticks fit 1.5 refreshes at 120 Hz. Tick 1125 does not.
        swap.playout_interval = 12_488;
        let plan = swap.gap_slot(header, 98_000, 8333, preview).unwrap();
        assert!(plan.pending_gap);
        assert_eq!(plan.period, 12_489);
        assert_eq!(plan.handoff, 100_000 + plan.period);
        assert!(
            swap.gap_slot(header, plan.cutoff + 1, 8333, preview)
                .is_none()
        );
        swap.staged_gap(plan, true);
        let copy = swap.gap_slot(header, plan.cutoff, 8333, preview).unwrap();
        assert_eq!(copy.handoff, plan.handoff);
        assert_eq!(copy.projection_phase(), plan.projection_phase());
        swap.accept(copy);
        assert!(!swap.superseded(6, 6900));
    }

    #[test]
    fn predictive_slow_run_can_stage_a_midpoint_but_a_single_hitch_cannot() {
        let mut swap = history(3240);
        // Variable cadence. A uniform 36 ms source has a longer silence threshold.
        swap.periods[3] = 35_000;
        swap.observe_motion(1500, 3800);
        swap.last_receive = 75_000;
        swap.playout_interval = 36_000;
        let header = (5, 16_200);
        let base = |span| 100_000 + span;
        let plan = swap.gap_slot(header, 100_000, 8333, base).unwrap();
        assert!(plan.pending_gap);
        assert_eq!((plan.period, plan.handoff), (18_000, 118_000));
        assert!(
            swap.gap_slot(header, plan.cutoff + 501, 8333, base)
                .is_none()
        );
        swap.periods[3] = 8600;
        assert!(swap.gap_slot(header, 100_000, 8333, base).is_none());
    }

    #[test]
    fn predictive_gap_preserves_the_return_after_a_long_frame() {
        let mut swap = stalled();
        swap.playout_interval = 19_000;
        let base = |span| 100_000 + span;
        assert!(swap.gap_slot((5, 5400), 100_000, 8333, base).is_none());
        // A 30 ms gap cannot sustain another 19 ms step on return.
        assert!(swap.gap_slot((6, 8100), 100_000, 8333, base).is_none());
        // A longer confirmed gap still admits a real midpoint.
        let confirmed = swap.gap_slot((6, 8820), 100_000, 8333, base).unwrap();
        assert!(!confirmed.pending_gap);
        assert_eq!(confirmed.period, 19_000);
        assert_eq!(confirmed.handoff, 119_000);
    }

    #[test]
    fn late_delivery_needs_a_header_before_extending_blind_motion() {
        let mut swap = stalled();
        swap.playout_interval = 12_000;
        swap.last_receive = 72_000;
        swap.original_ready = swap.last_receive + MAX_AGE_US;
        let base = |dt| 100_000 + dt;
        let header = (5, 5400);
        let plan = swap.gap_slot(header, 97_000, 8333, base).unwrap();
        swap.staged_gap(plan, true);
        let copy = swap.gap_slot(header, plan.cutoff, 8333, base).unwrap();
        swap.accept(copy);
        assert!(swap.gap_slot(header, copy.cutoff, 8333, base).is_none());
        // A short return is still ahead of the one picture we committed.
        assert!(!swap.superseded(6, 5400 + 1682));
        let confirmed = swap
            .gap_slot((6, 5400 + 5400), copy.cutoff, 8333, base)
            .unwrap();
        assert_eq!(confirmed.step, 2);
        assert!(!confirmed.pending_gap);
    }

    #[test]
    fn a_skipped_timestamp_cannot_restart_an_already_advanced_prediction() {
        let mut swap = stalled();
        swap.playout_interval = 12_000;
        let base = |dt| 100_000 + dt;
        let packet = (6, 5400 + 2177);
        let mid = swap.gap_slot(packet, 95_000, 8333, base).unwrap();
        swap.accept(mid);
        let end = swap.overdue_slot(packet, 8333, base).unwrap();
        swap.accept(end);
        let late = swap.overdue_slot(packet, 8333, base).unwrap();
        assert!(late.span() > interval(5400, packet.1) + 8333);
        swap.accept(late);
        swap.disarm();
        swap.skipped_source(packet.0, packet.1, false);
        assert_eq!(swap.gap_only.unwrap().step, 4);
        assert!(swap.gap_slot(packet, late.handoff, 8333, base).is_none());
        assert!(
            swap.overdue_slot((7, packet.1 + 2000), 8333, base)
                .is_some()
        );
    }

    #[test]
    fn fifo_requires_a_header_and_retires_the_pair_after_one_projection() {
        let mut swap = ready(2_000);
        let preview = |span| 82_000 + span;
        assert!(swap.playout_slot((2, 1800), false, preview).is_none());
        assert!(swap.playout_slot((0, 0), false, preview).is_none());
        assert!(swap.playout_slot((3, 4050), true, preview).is_none());
        let first = swap.playout_slot((3, 2700), false, preview).unwrap();
        assert!(first.due(first.cutoff) && first.fits(first.cutoff));
        swap.accept(first);
        assert!(swap.superseded(3, 2700));
        assert!(!swap.superseded(4, 4050));
        assert!(swap.playout_slot((3, 2700), false, preview).is_none());
        assert!(swap.playout_slot((4, 4050), false, preview).is_none());
        observe(&mut swap, 4, 4050);
        assert!(swap.playout_slot((5, 4950), false, preview).is_none());
        observe(&mut swap, 5, 4950);
        assert!(swap.playout_slot((6, 5850), false, preview).is_some());
    }

    #[test]
    fn fifo_deck_packet_322_can_win_even_after_preparation() {
        // A 13.522 ms sample following an 11.411 ms pair. The old idle
        // path discarded this picture 1.036 ms before assembly finished.
        let mut swap = DeadlineSwap::new(500, 116);
        swap.observe_elapsed(5_118, 7_152);
        observe(&mut swap, 320, 394728);
        observe(&mut swap, 321, 395755);
        swap.display_lead = 6_839;
        let preview = |span| 5_158_922 + span;
        let packet = (322, 396972);
        let waiting = swap.playout_slot(packet, false, preview).unwrap();
        assert_eq!(waiting.gpu_deadline(), 5_165_605);
        assert_eq!(swap.prepare_at(waiting), Some(5_152_835));
        assert!(!waiting.due(5_158_281));
        assert!(!waiting.fits(waiting.cutoff));
        swap.prepared(waiting, true);
        let assembled = swap.playout_slot(packet, true, preview).unwrap();
        assert_eq!(assembled.cutoff, 5_160_488);
        assert_eq!(waiting.cutoff, assembled.cutoff);
        assert!(!assembled.due(5_159_464));
        assert!(!assembled.due_for_packet(5_161_000, 5_159_317));
        assert!(assembled.due_for_packet(5_161_000, 5_160_600));
        assert!(assembled.due(assembled.cutoff) && assembled.fits(assembled.cutoff));
        observe(&mut swap, packet.0, packet.1);
        assert!(!swap.has_fallback() && !swap.superseded(packet.0, packet.1));
    }

    #[test]
    fn source_time_controls_displacement_and_invalidates_stale_pixels() {
        let mut swap = ready(2_000);
        let preview = |span| 82_000 + span;
        let waiting = swap.core_slot((2, 1800), false, preview).unwrap();
        assert_eq!(waiting.projection_phase(), 2.0);
        // A 10 ms pair followed by 8.333 ms or 15 ms of motion.
        let short = swap.core_slot((3, 2550), true, preview).unwrap();
        assert!((short.projection_phase() - 1.8333).abs() < 0.0001);
        let long = swap.core_slot((3, 3150), false, preview).unwrap();
        assert_eq!(long.projection_phase(), 2.5);
        swap.prepared(waiting, true);
        assert!(swap.core_slot((3, 2550), true, preview).is_none());
        assert!(swap.core_slot((3, 3150), false, preview).is_none());
        assert!(!swap.superseded(3, 3150));
        observe(&mut swap, 3, 3150);
        assert!(!swap.has_fallback());
        let next = swap.core_slot((4, 3960), true, preview).unwrap();
        assert_eq!(next.projection_phase(), 1.6);
    }

    #[test]
    fn no_speculation_when_both_gpu_jobs_cannot_fit() {
        let mut swap = ready(5_000);
        assert!(swap.slot((2, 1800)).is_none());
        swap.render_us = 6_000;
        let w = swap
            .core_slot((2, 1800), false, |span| 82_000 + span)
            .unwrap();
        assert!(swap.prepare_at(w).is_none());
        swap.prepared(w, true);
        swap.clear_cadence();
        assert!(!swap.has_fallback());
    }

    #[test]
    fn predicted_gap_includes_buffer_and_reserves_swap_cost() {
        let swap = ready(200);
        let w = swap.slot((2, 1800)).unwrap();
        // 81.6 ms last buffered handoff, 10 ms game step, 3 ms real draw.
        // A 0.2 ms swap leaves exactly 0.3 ms of the 0.5 ms tolerance.
        assert_eq!(w.handoff, 91_600);
        assert!(!w.due(88_900));
        assert!(w.due(88_901));
        assert_eq!(
            w.timeout(88_600, Duration::from_millis(5)),
            Duration::from_micros(301)
        );
        assert_eq!(
            w.present_wait(w.handoff, 88_901, None, 500),
            Duration::from_micros(1099)
        );
        assert_eq!(
            w.present_wait(w.handoff, 88_901, Some(8333), 500),
            Duration::from_micros(1099)
        );
        assert_eq!(
            w.present_wait(w.handoff, 88_901, Some(9500), 500),
            Duration::ZERO
        );
        assert_eq!(
            w.present_wait(w.handoff, 90_001, Some(8333), 500),
            Duration::ZERO
        );
        assert_eq!(
            w.present_wait(w.handoff, 80_000, Some(8333), 500),
            Duration::from_micros(5000)
        );
        assert!(!w.due(91_600));
        assert!(swap.slot((3, 2700)).unwrap().due(88_901));
        let full = ready(700).slot((3, 2700)).unwrap();
        assert!(!full.due(88_600));
        assert!(full.due(88_601));
    }

    #[test]
    fn latest_packet_tracks_changing_fps_before_the_picture_is_ready() {
        let swap = ready(200);
        for ticks in [776, 900, 1000, 1200, 1500] {
            let w = swap.slot((3, 1800 + ticks)).unwrap();
            assert_eq!(w.period, interval(0, ticks));
            assert_eq!(w.handoff, 81_600 + w.period);
            assert!(!w.due(w.handoff - 2700));
            assert!(w.due(w.handoff - 2699));
        }
    }

    #[test]
    fn a_short_game_spike_cannot_move_its_own_deadline() {
        let mut swap = ready(200);
        observe(&mut swap, 3, 2700);
        observe(&mut swap, 4, 3600);
        for late in [45, 90] {
            let w = swap.slot((5, 4500 + late)).unwrap();
            assert!(w.due(85_000));
            assert_eq!(w.handoff, 91_600);
        }
        // A larger rate change, or the next sample after a discontinuity,
        // must not stay locked to the earlier clock.
        assert_eq!(swap.slot((5, 5100)).unwrap().period, 16_667);
        swap.stream_period = 8333;
        assert_eq!(swap.slot((5, 4590)).unwrap().period, 11_000);
        swap.clear_cadence();
        observe(&mut swap, 6, 5400);
        observe(&mut swap, 7, 6300);
        assert_eq!(swap.slot((8, 7290)).unwrap().period, 11_000);
    }

    #[test]
    fn below_cap_only_protects_a_stable_two_interval_excursion() {
        let mut swap = ready(200);
        swap.stream_period = 8333;
        for i in 3..=8 {
            observe(&mut swap, i, i * 900);
        }
        assert_eq!(swap.slot((9, 8154)).unwrap().period, 10_600);
        assert_eq!(swap.slot((9, 8190)).unwrap().period, 10_000);
        assert_eq!(swap.slot((9, 8208)).unwrap().period, 11_200);
        assert_eq!(swap.slot((9, 8280)).unwrap().period, 12_000);
        let frame = FrameMeta {
            tags: [9, 8100, 1, 0],
            decode_submit_us: 79_900,
            ..Default::default()
        };
        let ready = swap.observe(43, &frame, 80_000, 81_600);
        assert_eq!(ready, 82_900);
        assert_eq!(swap.slot((9, 8100)).unwrap().handoff, ready + 10_000);
    }

    #[test]
    fn expired_projection_keeps_the_original_even_after_a_late_wakeup() {
        let mut swap = ready(3000);
        let w = swap.slot((3, 2700)).unwrap();
        assert!(w.due(89_101));
        assert!(w.fits(89_100));
        assert!(!w.fits(89_101));
        swap.disarm();
        assert!(!swap.superseded(3, 2700));
        assert_eq!(swap.recovery_target(4, 91_000), 0);
        let mut swap = ready(200);
        swap.render_us = 5801;
        swap.swap_us = 4840;
        observe(&mut swap, 3, 2700);
        let w = swap.slot((4, 3450)).unwrap();
        // Deck attempt 1323 had 1503 us left for a 4840 us draw.
        assert!(!w.fits(w.handoff - 1503));
    }

    #[test]
    fn projection_cost_can_move_the_cutoff_but_not_the_deadline() {
        let w = ready(3400).slot((2, 1800)).unwrap();
        assert_eq!(w.handoff, 91_600);
        assert!(!w.due(88_199));
        assert!(w.due(88_200));
    }

    #[test]
    fn slow_projection_wakes_early_without_preempting_a_ready_original() {
        let swap = ready(3000);
        let waiting = swap.waiting_slot((3, 2700)).unwrap();
        let packet = swap.slot((3, 2700)).unwrap();
        assert_eq!(waiting.handoff, packet.handoff);
        assert_eq!(waiting.cutoff, 88_350);
        assert!(waiting.due(88_430) && waiting.fits(88_430));
        assert!(!packet.due(88_430));
        let cheap = ready(200);
        assert_eq!(cheap.waiting_slot((3, 2700)).unwrap().cutoff, 88_901);
    }

    #[test]
    fn averages_gpu_service_without_counting_swaps_as_decodes() {
        let mut swap = ready(200);
        swap.observe_elapsed(3800, 0);
        assert_eq!((swap.render_us, swap.swap_us), (3100, 200));
        swap.observe_elapsed(0, 600);
        assert_eq!((swap.render_us, swap.swap_us), (3100, 250));
        assert_eq!(swap.slot((2, 1800)).unwrap().cutoff, 88_751);
    }

    #[test]
    fn declined_swap_keeps_original_and_accepted_swap_keeps_later_motion() {
        let mut swap = ready(200);
        let w = swap.slot((2, 1800)).unwrap();
        swap.disarm();
        assert!(!swap.superseded(3, 2700));
        swap.accept(w);
        assert!(swap.superseded(3, 2700));
        assert!(!swap.superseded(3, 3600));
        assert!(!swap.superseded(4, 3600));
        assert_eq!(swap.recovery_target(4, 91_000), 101_600);
        assert_eq!(swap.recovery_target(4, 91_000), 0);
        swap.accept(w);
        assert_eq!(swap.recovery_target(4, 70_000), 0);
    }

    #[test]
    fn recovery_spends_only_spare_gpu_time_after_an_accepted_swap() {
        let mut swap = ready(3000);
        swap.render_us = 7400;
        let w = swap.slot((2, 1800)).unwrap();
        let wait = |s: &DeadlineSwap| s.recovery_wait(4, 3600, 90_000, 90_000);
        assert_eq!(wait(&swap), Duration::ZERO);
        swap.accept(w);
        // The 101600 us release needs 7400 us to render and 1600 us lead.
        assert_eq!(wait(&swap), Duration::from_micros(2600));
        assert_eq!(swap.recovery_wait(4, 3600, 90_000, 92_600), Duration::ZERO);
        // Neither the projected original nor a rate change can inherit a hold.
        assert_eq!(swap.recovery_wait(3, 2700, 90_000, 90_000), Duration::ZERO);
        assert_eq!(swap.recovery_wait(4, 3375, 90_000, 90_000), Duration::ZERO);
        assert_eq!(swap.recovery_wait(4, 3600, 76_599, 90_000), Duration::ZERO);
        // The last step is 500 us shorter than predicted.
        assert_eq!(
            swap.recovery_wait(4, 3555, 90_000, 90_000),
            Duration::from_micros(2100)
        );
        // No slack beyond the draw and lead: don't delay a GPU-bound return.
        swap.render_us = 8400;
        assert_eq!(wait(&swap), Duration::ZERO);
        swap.render_us = 9000;
        assert_eq!(wait(&swap), Duration::ZERO);
        assert_eq!(swap.recovery_target(4, 90_000), 101_600);
        swap.render_us = 7400;
        assert_eq!(wait(&swap), Duration::ZERO);
    }

    #[test]
    fn recovery_does_not_delay_stalls_resets_or_missing_service_samples() {
        let mut swap = ready(200);
        let w = swap.slot((2, 1800)).unwrap();
        swap.accept(w);
        let wait = |s: &DeadlineSwap| s.recovery_wait(4, 3600, 80_000, 80_000);
        // Even a very early decode cannot be held for more than half a step.
        assert_eq!(wait(&swap), Duration::from_micros(5000));
        assert_eq!(swap.recovery_wait(4, 3600, 0, 90_000), Duration::ZERO);
        assert_eq!(swap.recovery_wait(4, 3600, 91_000, 90_000), Duration::ZERO);
        swap.render_us = 0;
        assert_eq!(wait(&swap), Duration::ZERO);
        swap.render_us = 3000;
        swap.accept(SwapWindow { steady: false, ..w });
        assert_eq!(wait(&swap), Duration::ZERO);
        swap.accept(SwapWindow { step: 2, ..w });
        assert_eq!(wait(&swap), Duration::ZERO);
        swap.accept(w);
        swap.clear_cadence();
        assert_eq!(wait(&swap), Duration::ZERO);
    }

    #[test]
    fn source_stall_advances_original_pair_until_the_bounded_horizon() {
        let mut swap = ready(200);
        for step in 1..=5 {
            let w = swap.slot((3, 7200)).unwrap();
            assert_eq!(w.id, if step == 1 { 42 } else { SWAP_FEEDBACK_ID });
            assert_eq!(w.step, step);
            assert_eq!(w.handoff, 81_600 + u64::from(step) * 10_000);
            swap.accept(w);
            assert!(swap.slot((3, 2700)).is_none());
            assert!(!swap.superseded(3, 7200));
        }
        assert!(swap.slot((2, 1800)).is_none());
        assert_eq!(swap.recovery_target(3, 135_000), 141_600);
    }

    #[test]
    fn wrap_loss_and_rate_change_do_not_invent_history() {
        let mut swap = DeadlineSwap::new(500, 116);
        observe(&mut swap, u32::MAX - 1, u32::MAX - 2999);
        observe(&mut swap, u32::MAX, u32::MAX - 1499);
        observe(&mut swap, 0, 0);
        assert_eq!(swap.slot((0, 0)).unwrap().period, 16667);
        observe(&mut swap, 2, 3000);
        assert!(swap.slot((2, 3000)).is_none());
        observe(&mut swap, 3, 3776);
        assert!(swap.slot((3, 3776)).is_none());
        assert!(swap.slot((4, 4552)).is_some());
        assert!(!swap.same_format(true));
        swap.observe(
            43,
            &FrameMeta {
                tags: [4, 4552, 1, 0],
                lost_packets: 1,
                ..Default::default()
            },
            80_000,
            0,
        );
        assert!(swap.slot((4, 4552)).is_none());
    }

    #[test]
    fn slow_swap_measurement_expires() {
        let mut swap = ready(8000);
        assert!(swap.slot((2, 1800)).is_none());
        swap.observe(
            43,
            &FrameMeta {
                tags: [3, 2700, 1, 0],
                ..Default::default()
            },
            30_080_000,
            0,
        );
        assert!(swap.slot((3, 2700)).is_some());
    }
}
