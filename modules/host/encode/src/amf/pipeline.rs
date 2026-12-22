//! Driver-independent accounting for AMF's accepted inputs and release observers.
use std::time::{Duration, Instant};

const STALL: Duration = Duration::from_secs(2);
pub(super) const DEFAULT_QUEUE: usize = 16;
pub(super) const MAX_QUEUE: usize = 32;
pub(super) const MAX_SURFACES: usize = MAX_QUEUE + 2;

pub(super) struct Pipeline {
    lookahead: usize,
    queue: usize,
    learned_depth: Option<usize>,
    due_since: Option<Instant>,
    coalesce_until: Option<Instant>,
    pressure: Option<Pressure>,
    max_failures: u64,
    coalesce_budget: Duration,
}

struct Pressure {
    since: Instant,
    last_frame: u64,
    frames: u64,
}

impl Pipeline {
    pub fn new(lookahead: usize, queue: usize, rate_numerator: u32, rate_denominator: u32) -> Self {
        let period_ms = (1_000 * u64::from(rate_denominator)).div_ceil(u64::from(rate_numerator));
        Self {
            lookahead,
            queue,
            learned_depth: None,
            due_since: None,
            coalesce_until: None,
            pressure: None,
            max_failures: failure_limit(rate_numerator, rate_denominator),
            coalesce_budget: Duration::from_millis((2 * period_ms - 1).clamp(2, 50)),
        }
    }

    pub fn may_submit(&self, pending: usize, in_flight: usize) -> bool {
        // AMF can retain one wrapper beyond its configured queue. Do not enter
        // SubmitInput after ownership has crossed this boundary.
        if self.driver_saturated(in_flight) || pending >= MAX_SURFACES {
            return false;
        }
        match self.learned_depth {
            Some(depth) => pending <= depth,
            None => pending < (4 + 2 * self.lookahead).clamp(4, MAX_SURFACES),
        }
    }

    pub fn driver_saturated(&self, in_flight: usize) -> bool {
        in_flight > self.queue
    }

    pub fn accepted(&mut self, now: Instant, pending: usize) {
        self.pressure = None;
        if pending > self.lookahead {
            self.due_since.get_or_insert(now);
            self.coalesce_until = Some(now + self.coalesce_budget);
        }
    }

    pub fn output(&mut self, now: Instant, pending: usize, draining: bool) {
        self.pressure = None;
        let observed = pending.max(self.lookahead);
        self.learned_depth = Some(
            self.learned_depth
                .map_or(observed, |depth| depth.min(observed)),
        );
        self.due_since = (draining || pending > self.lookahead).then_some(now);
        self.coalesce_until = None;
    }

    pub fn released(&mut self) {
        self.pressure = None;
    }

    pub fn start_drain(&mut self, now: Instant) {
        self.due_since.get_or_insert(now);
        self.coalesce_until = None;
    }

    pub fn output_stalled(&self, now: Instant) -> bool {
        self.due_since
            .is_some_and(|due| now.duration_since(due) >= STALL)
    }

    pub fn coalesce_deadline(&self, now: Instant) -> Option<Instant> {
        self.coalesce_until.filter(|deadline| now < *deadline)
    }

    /// The host can retry the same frame repeatedly before its deadline. Count
    /// distinct frames for the frame-rate watchdog and retain the absolute bound.
    pub fn backpressure(&mut self, now: Instant, frame: u64) -> bool {
        let pressure = self.pressure.get_or_insert(Pressure {
            since: now,
            last_frame: frame,
            frames: 1,
        });
        if pressure.last_frame != frame {
            pressure.last_frame = frame;
            pressure.frames += 1;
        }
        pressure.frames >= self.max_failures || now.duration_since(pressure.since) >= STALL
    }
}

pub(super) fn failure_limit(rate_numerator: u32, rate_denominator: u32) -> u64 {
    u64::from(rate_numerator.div_ceil(rate_denominator)).max(30)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookahead_does_not_start_the_watchdog_until_output_is_due() {
        let now = Instant::now();
        let mut pipe = Pipeline::new(2, DEFAULT_QUEUE, 1, 1);
        pipe.accepted(now, 1);
        pipe.accepted(now + STALL, 2);
        assert!(!pipe.output_stalled(now + STALL * 2));
        assert!(pipe.coalesce_deadline(now + STALL * 2).is_none());
        let due = now + STALL * 2;
        pipe.accepted(due, 3);
        assert!(pipe.coalesce_deadline(due).is_some());
        assert!(!pipe.output_stalled(due + Duration::from_millis(1999)));
        assert!(pipe.output_stalled(due + STALL));
        pipe.output(due + STALL, 2, false);
        assert!(!pipe.output_stalled(due + STALL * 2));
    }

    #[test]
    fn watchdog_starts_when_draining_a_retained_tail() {
        let now = Instant::now();
        let mut pipe = Pipeline::new(3, DEFAULT_QUEUE, 60, 1);
        pipe.accepted(now, 2);
        let drain = now + STALL * 2;
        pipe.start_drain(drain);
        assert!(pipe.coalesce_deadline(drain).is_none());
        assert!(!pipe.output_stalled(drain));
        pipe.start_drain(drain + Duration::from_millis(50));
        assert!(pipe.output_stalled(drain + STALL));
    }

    #[test]
    fn queue_ownership_is_independent_of_completed_output() {
        let mut pipe = Pipeline::new(0, 2, 60, 1);
        assert!(pipe.may_submit(2, 2));
        assert!(!pipe.may_submit(0, 3));
        assert!(!pipe.may_submit(4, 0));
        pipe.output(Instant::now(), 0, false);
        assert!(pipe.may_submit(0, 2));
        assert!(!pipe.may_submit(1, 0));
        assert!(!pipe.may_submit(0, 3));
    }

    #[test]
    fn backpressure_uses_distinct_frames_or_elapsed_time_and_resets_on_progress() {
        let now = Instant::now();
        let mut pipe = Pipeline::new(0, DEFAULT_QUEUE, 30, 1);
        for _ in 0..100 {
            assert!(!pipe.backpressure(now, 1));
        }
        for frame in 2..30 {
            assert!(!pipe.backpressure(now, frame));
        }
        assert!(pipe.backpressure(now, 30));
        pipe.released();
        assert!(!pipe.backpressure(now, 31));
        assert!(pipe.backpressure(now + STALL, 31));
        pipe.accepted(now + STALL, 1);
        assert!(!pipe.backpressure(now + STALL, 32));
    }

    #[test]
    fn query_failure_threshold_uses_negotiated_cadence() {
        assert_eq!(failure_limit(60_000, 1001), 60);
        assert_eq!(failure_limit(1, 1), 30);
    }
}
