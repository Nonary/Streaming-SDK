//! Driver-independent decisions for one AMF QueryOutput owner. The caller
//! holds its state lock when reserving a query, publishing an accepted input,
//! or settling a result. Native calls run outside that lock.

#[derive(Debug)]
pub(super) struct QueryTicket {
    request: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum QueryOutcome {
    Output,
    NoOutput { immediate: bool },
    Failed { fatal: bool },
    Eof,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PumpAction {
    Park,
    PollAgain,
    Yield,
    /// Wait up to one millisecond, interruptible by an output request or stop.
    Wait,
    Stop,
    UnexpectedEof,
}

pub(super) struct PumpPolicy {
    lookahead: u64,
    accepted: u64,
    completed: u64,
    request: u64,
    requested: bool,
    query_in_flight: bool,
    waiters: usize,
    draining: bool,
    terminal: bool,
}

impl PumpPolicy {
    pub fn new(lookahead: usize) -> Self {
        Self {
            lookahead: lookahead as u64,
            accepted: 0,
            completed: 0,
            request: 0,
            requested: false,
            query_in_flight: false,
            waiters: 0,
            draining: false,
            terminal: false,
        }
    }

    /// Publish only after AMF accepted the input and its identity was recorded.
    pub fn accepted(&mut self) {
        if !self.terminal {
            self.accepted = self.accepted.saturating_add(1);
            self.request_output();
        }
    }

    /// Rearm the pump even if the accepted count did not change, such as when
    /// the submit side needs the runtime to release a retained surface.
    pub fn request_output(&mut self) {
        if !self.terminal {
            self.request = self.request.wrapping_add(1);
            self.requested = true;
        }
    }

    /// Keep a request alive while the caller owns a bounded output wait.
    /// A successful registration must be balanced even after stop or EOF.
    pub fn begin_wait(&mut self) -> bool {
        if self.terminal {
            return false;
        }
        self.waiters += 1;
        self.request_output();
        true
    }

    pub fn end_wait(&mut self) {
        self.waiters = self
            .waiters
            .checked_sub(1)
            .expect("AMF pump output wait was not registered");
    }

    pub fn start_drain(&mut self) {
        if !self.terminal && !self.draining {
            self.draining = true;
            self.request_output();
        }
    }

    pub fn stop(&mut self) {
        self.terminal = true;
        self.requested = false;
    }

    pub fn is_terminal(&self) -> bool {
        self.terminal
    }

    pub fn is_requested(&self) -> bool {
        !self.terminal && (self.requested || self.draining)
    }

    pub fn output_due(&self) -> bool {
        !self.terminal && self.completed < self.accepted.saturating_sub(self.lookahead)
    }

    pub fn begin_query(&mut self, has_queue_capacity: bool) -> Option<QueryTicket> {
        if !self.is_requested() || self.query_in_flight || !has_queue_capacity {
            return None;
        }
        self.query_in_flight = true;
        Some(QueryTicket {
            request: self.request,
        })
    }

    /// Finish only after the caller published a produced packet. This lets the
    /// caller wake encode waiters without them racing the packet queue.
    pub fn finish_query(
        &mut self,
        ticket: QueryTicket,
        outcome: QueryOutcome,
        query_timeout_supported: bool,
    ) -> PumpAction {
        self.query_in_flight = false;
        if self.terminal {
            return PumpAction::Stop;
        }

        let latest_request = ticket.request == self.request;
        match outcome {
            QueryOutcome::Output => {
                self.completed = self.completed.saturating_add(1);
                // With no lookahead, the final completed packet is enough.
                // Older completions cannot withdraw a fresh request.
                if latest_request
                    && !self.draining
                    && self.lookahead == 0
                    && self.completed >= self.accepted
                {
                    self.requested = false;
                    return PumpAction::Park;
                }
                PumpAction::PollAgain
            }
            QueryOutcome::NoOutput { immediate } => {
                if latest_request && !self.draining && self.waiters == 0 {
                    self.requested = false;
                    PumpAction::Park
                } else if immediate || !query_timeout_supported {
                    if self.waiters == 0 {
                        PumpAction::Wait
                    } else {
                        PumpAction::Yield
                    }
                } else {
                    PumpAction::PollAgain
                }
            }
            QueryOutcome::Failed { fatal: false } => PumpAction::Wait,
            QueryOutcome::Failed { fatal: true } => {
                self.stop();
                PumpAction::Stop
            }
            QueryOutcome::Eof => {
                let drained = self.draining && self.completed == self.accepted;
                self.stop();
                if drained {
                    PumpAction::Stop
                } else {
                    PumpAction::UnexpectedEof
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_data_cannot_disarm_input_accepted_during_query() {
        let mut pump = PumpPolicy::new(0);
        pump.accepted();
        let query = pump.begin_query(true).unwrap();
        pump.accepted();
        assert_eq!(
            pump.finish_query(query, QueryOutcome::NoOutput { immediate: true }, true),
            PumpAction::Wait
        );
        assert!(pump.is_requested());
        assert!(pump.begin_query(true).is_some());
    }

    #[test]
    fn no_data_cannot_disarm_new_saturation_request_without_accepted_input() {
        let mut pump = PumpPolicy::new(0);
        pump.request_output();
        let query = pump.begin_query(true).unwrap();
        pump.request_output();
        assert_eq!(
            pump.finish_query(query, QueryOutcome::NoOutput { immediate: false }, true),
            PumpAction::PollAgain
        );
        let query = pump.begin_query(true).unwrap();
        assert_eq!(
            pump.finish_query(query, QueryOutcome::NoOutput { immediate: false }, true),
            PumpAction::Park
        );
        assert!(!pump.is_requested());
    }

    #[test]
    fn active_waiters_hold_polling_until_released() {
        let mut pump = PumpPolicy::new(1);
        pump.accepted();
        assert!(!pump.output_due());
        pump.accepted();
        assert!(pump.output_due());
        assert!(pump.begin_wait());
        assert!(pump.begin_wait());
        let query = pump.begin_query(true).unwrap();
        pump.end_wait();
        assert_eq!(
            pump.finish_query(query, QueryOutcome::NoOutput { immediate: true }, true),
            PumpAction::Yield
        );
        let query = pump.begin_query(true).unwrap();
        pump.end_wait();
        assert_eq!(
            pump.finish_query(query, QueryOutcome::NoOutput { immediate: true }, true),
            PumpAction::Park
        );
        assert!(!pump.is_requested());
    }

    #[test]
    fn queue_capacity_and_ownership_prevent_parallel_native_queries() {
        let mut pump = PumpPolicy::new(0);
        assert!(pump.begin_query(true).is_none());
        pump.accepted();
        assert!(pump.begin_query(false).is_none());
        let query = pump.begin_query(true).unwrap();
        assert!(pump.begin_query(true).is_none());
        assert_eq!(
            pump.finish_query(query, QueryOutcome::Output, true),
            PumpAction::Park
        );
        assert!(!pump.output_due());
        assert!(pump.begin_query(true).is_none());
    }

    #[test]
    fn final_output_never_withdraws_an_explicitly_rearmed_request() {
        let mut pump = PumpPolicy::new(0);
        pump.accepted();
        let query = pump.begin_query(true).unwrap();
        pump.request_output();
        assert_eq!(
            pump.finish_query(query, QueryOutcome::Output, true),
            PumpAction::PollAgain
        );
        assert!(!pump.output_due());
        assert!(pump.begin_query(true).is_some());
    }

    #[test]
    fn drain_keeps_lookahead_tail_and_polling_through_eof() {
        let mut pump = PumpPolicy::new(2);
        pump.accepted();
        pump.accepted();
        assert!(!pump.output_due());
        let query_before_drain = pump.begin_query(true).unwrap();
        pump.start_drain();
        assert_eq!(
            pump.finish_query(
                query_before_drain,
                QueryOutcome::NoOutput { immediate: true },
                false
            ),
            PumpAction::Wait
        );
        for _ in 0..2 {
            let query = pump.begin_query(true).unwrap();
            assert_eq!(
                pump.finish_query(query, QueryOutcome::Output, true),
                PumpAction::PollAgain
            );
        }
        let query = pump.begin_query(true).unwrap();
        assert_eq!(
            pump.finish_query(query, QueryOutcome::Eof, true),
            PumpAction::Stop
        );
        assert!(pump.is_terminal());
        assert!(!pump.is_requested());
    }

    #[test]
    fn eof_requires_a_drain_and_every_accepted_packet() {
        for drain in [false, true] {
            let mut pump = PumpPolicy::new(0);
            pump.accepted();
            if drain {
                pump.start_drain();
            }
            let query = pump.begin_query(true).unwrap();
            assert_eq!(
                pump.finish_query(query, QueryOutcome::Eof, false),
                PumpAction::UnexpectedEof
            );
            assert!(pump.is_terminal());
        }
    }

    #[test]
    fn cancel_wins_over_in_flight_queries_and_all_waiters_can_leave() {
        let mut pump = PumpPolicy::new(0);
        pump.accepted();
        assert!(pump.begin_wait());
        let query = pump.begin_query(true).unwrap();
        pump.stop();
        pump.end_wait();
        assert_eq!(
            pump.finish_query(query, QueryOutcome::Output, true),
            PumpAction::Stop
        );
        pump.accepted();
        pump.request_output();
        pump.start_drain();
        assert!(!pump.begin_wait());
        assert!(pump.begin_query(true).is_none());
        assert!(!pump.is_requested());
    }

    #[test]
    fn transient_query_failure_backs_off_and_fatal_failure_stops() {
        let mut pump = PumpPolicy::new(0);
        pump.accepted();
        let query = pump.begin_query(true).unwrap();
        assert_eq!(
            pump.finish_query(query, QueryOutcome::Failed { fatal: false }, true),
            PumpAction::Wait
        );
        let query = pump.begin_query(true).unwrap();
        assert_eq!(
            pump.finish_query(query, QueryOutcome::Failed { fatal: true }, true),
            PumpAction::Stop
        );
        assert!(pump.is_terminal());
    }
}
