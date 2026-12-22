//! Portable ownership, wakeup and packet settlement for the AMF output pump.
use super::{
    pipeline::MAX_SURFACES,
    pump_policy::{PumpAction, PumpPolicy, QueryOutcome, QueryTicket},
};
use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::{self, Thread},
    time::{Duration, Instant},
};
use vibeshine_sdk::lifecycle::Cancellation;
const QUERY_BACKOFF: Duration = Duration::from_millis(1);

pub(super) struct Packet {
    pub(super) bytes: Vec<u8>,
    pub(super) pts: i64,
    pub(super) keyframe: bool,
}

pub(super) enum Event {
    Packet(Packet),
    Eof,
    Failure(&'static str),
}

pub(super) enum Observation {
    Packet(Packet),
    NoOutput { immediate: bool },
    Retry,
    Eof,
    Failure(&'static str),
}

struct State {
    policy: PumpPolicy,
    packets: VecDeque<Packet>,
    terminal_event: Option<Event>,
    consecutive_errors: u64,
    max_failures: u64,
    worker: Option<Thread>,
    settled: bool,
}

impl State {
    fn begin_query(&mut self) -> Option<QueryTicket> {
        self.policy.begin_query(self.packets.len() < MAX_SURFACES)
    }

    fn next_event(&mut self) -> Option<Event> {
        let event = self
            .packets
            .pop_front()
            .map(Event::Packet)
            .or_else(|| self.terminal_event.take());
        if matches!(event, Some(Event::Packet(_))) && self.policy.is_requested() {
            self.wake_worker();
        }
        event
    }

    fn finish_query(
        &mut self,
        ticket: QueryTicket,
        observation: Observation,
        query_timeout_supported: bool,
    ) -> PumpAction {
        if self.policy.is_terminal() {
            return self.policy.finish_query(
                ticket,
                QueryOutcome::Failed { fatal: true },
                query_timeout_supported,
            );
        }
        let outcome = match observation {
            Observation::Packet(packet) => {
                self.consecutive_errors = 0;
                // The sole query reserved this slot before calling the driver.
                self.packets.push_back(packet);
                QueryOutcome::Output
            }
            Observation::NoOutput { immediate } => {
                self.consecutive_errors = 0;
                QueryOutcome::NoOutput { immediate }
            }
            Observation::Retry => {
                self.consecutive_errors += 1;
                let fatal = self.consecutive_errors >= self.max_failures;
                if fatal {
                    self.terminal_event = Some(Event::Failure(
                        "AMF repeatedly failed to read encoded output",
                    ));
                }
                QueryOutcome::Failed { fatal }
            }
            Observation::Eof => QueryOutcome::Eof,
            Observation::Failure(reason) => {
                self.terminal_event = Some(Event::Failure(reason));
                QueryOutcome::Failed { fatal: true }
            }
        };
        let action = self
            .policy
            .finish_query(ticket, outcome, query_timeout_supported);
        if outcome == QueryOutcome::Eof {
            self.terminal_event = Some(if action == PumpAction::UnexpectedEof {
                Event::Failure("AMF ended output before all accepted frames could be delivered")
            } else {
                Event::Eof
            });
        }
        action
    }

    fn wake_worker(&self) {
        if let Some(worker) = &self.worker {
            worker.unpark();
        }
    }
}

pub(super) struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    query_timeout_supported: bool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn query(&self, ticket: QueryTicket, observe: impl FnOnce() -> Observation) -> PumpAction {
        let observation = observe();
        let mut state = self.lock();
        let action = state.finish_query(ticket, observation, self.query_timeout_supported);
        self.changed.notify_all();
        action
    }
}

/// This guard also runs if the SDK cancels the helper before dispatching its
/// single job. The acquired AMF component is dropped first.
pub(super) struct Settlement(pub(super) Arc<Shared>);

impl Drop for Settlement {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        if !state.policy.is_terminal() {
            state.terminal_event = Some(Event::Failure(
                "The AMD AMF output helper stopped before the provider retired",
            ));
        }
        state.policy.stop();
        state.settled = true;
        state.worker = None;
        self.0.changed.notify_all();
    }
}

struct Waiter<'a>(&'a Shared);

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.policy.end_wait();
        state.wake_worker();
    }
}

impl Shared {
    pub(super) fn new(
        lookahead: usize,
        max_failures: u64,
        query_timeout_supported: bool,
    ) -> Arc<Self> {
        Arc::new(Shared {
            state: Mutex::new(State {
                policy: PumpPolicy::new(lookahead),
                packets: VecDeque::new(),
                terminal_event: None,
                consecutive_errors: 0,
                max_failures,
                worker: None,
                settled: false,
            }),
            changed: Condvar::new(),
            query_timeout_supported,
        })
    }

    pub(super) fn run(&self, cancel: &Cancellation, mut observe: impl FnMut() -> Observation) {
        self.lock().worker = Some(thread::current());
        loop {
            let ticket = {
                let mut state = self.lock();
                if cancel.is_cancelled() {
                    state.policy.stop();
                }
                if state.policy.is_terminal() {
                    break;
                }
                state.begin_query()
            };
            let Some(ticket) = ticket else {
                // Unpark preserves a permit when input arrives before park.
                // ProviderScope cancellation also unparks this SDK helper.
                thread::park();
                continue;
            };
            match self.query(ticket, &mut observe) {
                PumpAction::Stop | PumpAction::UnexpectedEof => break,
                PumpAction::Yield => thread::yield_now(),
                PumpAction::Wait => thread::park_timeout(QUERY_BACKOFF),
                PumpAction::Park | PumpAction::PollAgain => (),
            }
        }
    }

    pub(super) fn accepted(&self, wake: bool) {
        let mut state = self.lock();
        state.policy.accepted();
        if wake {
            state.wake_worker();
        }
    }

    pub(super) fn request(&self) {
        let mut state = self.lock();
        state.policy.request_output();
        state.wake_worker();
    }

    pub(super) fn start_drain(&self) {
        let mut state = self.lock();
        state.policy.start_drain();
        state.wake_worker();
    }

    pub(super) fn take_ready(&self) -> Option<Event> {
        self.lock().next_event()
    }

    pub(super) fn has_ready(&self) -> bool {
        let state = self.lock();
        !state.packets.is_empty() || state.terminal_event.is_some()
    }

    pub(super) fn wait_ready(
        &self,
        deadline: Instant,
        cancel: &Cancellation,
        mut inline_observe: Option<impl FnMut() -> Observation>,
    ) -> Option<Event> {
        let mut state = self.lock();
        if let Some(event) = state.next_event() {
            return Some(event);
        }
        if !state.policy.begin_wait() {
            return None;
        }
        let waiter = Waiter(self);
        loop {
            if let Some(event) = state.next_event() {
                drop(state);
                drop(waiter);
                return Some(event);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || cancel.is_cancelled() || state.policy.is_terminal() {
                drop(state);
                drop(waiter);
                return None;
            }
            if let Some(observe) = &mut inline_observe
                && state.policy.output_due()
                && let Some(ticket) = state.begin_query()
            {
                drop(state);
                match self.query(ticket, observe) {
                    PumpAction::Yield => thread::yield_now(),
                    PumpAction::Wait => thread::park_timeout(QUERY_BACKOFF.min(remaining)),
                    _ => (),
                }
                state = self.lock();
            } else {
                state.wake_worker();
                (state, _) = self
                    .changed
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
        }
    }

    pub(super) fn stop(&self) {
        let mut state = self.lock();
        state.policy.stop();
        state.wake_worker();
        self.changed.notify_all();
    }

    pub(super) fn wait_for_settlement(&self) {
        let mut state = self.lock();
        while !state.settled {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|poison| poison.into_inner());
        }
        state.packets.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        num::NonZeroUsize,
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
    };
    use vibeshine_sdk::{lifecycle::ProviderScope, logging::Logger};

    const LIMIT: Duration = Duration::from_secs(2);

    fn packet(pts: i64) -> Observation {
        Observation::Packet(Packet {
            pts,
            bytes: vec![0x12, 0x34],
            keyframe: pts == 0,
        })
    }

    #[test]
    fn ready_output_remains_ordered_and_a_full_queue_prevents_a_driver_call() {
        let pump = Shared::new(0, 30, true);
        for sequence in 0..=MAX_SURFACES {
            pump.accepted(false);
            let ticket = pump.lock().begin_query();
            if sequence < MAX_SURFACES {
                pump.query(ticket.unwrap(), || packet(sequence as i64));
            } else {
                assert!(ticket.is_none());
            }
        }
        assert!(pump.has_ready());
        for sequence in 0..MAX_SURFACES {
            let ready = pump.wait_ready(
                Instant::now(),
                &Cancellation::default(),
                Some(|| panic!("older output must be taken before querying the driver")),
            );
            let Some(Event::Packet(packet)) = ready else {
                panic!("expected a queued AMF packet");
            };
            assert_eq!(packet.pts, sequence as i64);
            assert_eq!(packet.bytes, [0x12, 0x34]);
            assert_eq!(packet.keyframe, sequence == 0);
        }
        assert!(!pump.has_ready());
    }

    #[test]
    fn drain_queues_delayed_output_before_eof() {
        let pump = Shared::new(1, 30, true);
        pump.accepted(false);
        pump.start_drain();
        let packet_ticket = pump.lock().begin_query().unwrap();
        pump.query(packet_ticket, || packet(0));
        let eof_ticket = pump.lock().begin_query().unwrap();
        assert_eq!(
            pump.query(eof_ticket, || Observation::Eof),
            PumpAction::Stop
        );
        assert!(matches!(pump.take_ready(), Some(Event::Packet(_))));
        assert!(matches!(pump.take_ready(), Some(Event::Eof)));
        assert!(pump.take_ready().is_none());
    }

    #[test]
    fn a_terminal_error_keeps_ready_output_ahead_of_the_failure() {
        let pump = Shared::new(0, 2, true);
        pump.accepted(false);
        let packet_ticket = pump.lock().begin_query().unwrap();
        pump.query(packet_ticket, || packet(0));
        pump.request();
        let retry_ticket = pump.lock().begin_query().unwrap();
        assert_eq!(
            pump.query(retry_ticket, || Observation::Retry),
            PumpAction::Wait
        );
        let failed_ticket = pump.lock().begin_query().unwrap();
        assert_eq!(
            pump.query(failed_ticket, || Observation::Failure(
                "invalid native output"
            )),
            PumpAction::Stop
        );
        assert!(matches!(pump.take_ready(), Some(Event::Packet(_))));
        assert!(matches!(
            pump.take_ready(),
            Some(Event::Failure("invalid native output"))
        ));
    }

    #[test]
    fn a_hung_query_owns_its_native_handle_until_the_sdk_helper_settles() {
        struct NativeOwner(Arc<AtomicBool>);
        impl Drop for NativeOwner {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let pump = Shared::new(0, 30, true);
        let scope = ProviderScope::new(Logger::stderr("amf-pump-test"));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let helper = scope
            .context()
            .spawn_helper(
                NonZeroUsize::MIN,
                move |(native, settlement): (NativeOwner, Settlement), cancel| {
                    settlement.0.run(cancel, || {
                        entered_tx.send(()).unwrap();
                        release_rx.recv_timeout(LIMIT).unwrap();
                        Observation::NoOutput { immediate: true }
                    });
                    drop(native);
                    drop(settlement);
                },
            )
            .unwrap();
        let released = Arc::new(AtomicBool::new(false));
        assert!(
            helper
                .try_send((NativeOwner(released.clone()), Settlement(pump.clone())))
                .is_ok()
        );
        pump.accepted(true);
        entered_rx.recv_timeout(LIMIT).unwrap();
        assert!(
            pump.wait_ready(
                Instant::now() + Duration::from_millis(1),
                &scope.context().cancellation(),
                Some(|| panic!("inline output must not enter the blocked native query")),
            )
            .is_none()
        );
        pump.stop();
        drop(helper);
        assert!(!released.load(Ordering::Acquire));
        release_tx.send(()).unwrap();
        pump.wait_for_settlement();
        assert!(released.load(Ordering::Acquire));
    }
}
