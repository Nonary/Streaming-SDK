//! Same-adapter admission for code that may enter the AMD driver lifecycle.
//! The caller supplies a verified adapter identity. Healthy encoder sessions
//! and regular encode operations do not hold lifecycle entries.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use vibeshine_sdk::lifecycle::Cancellation;

pub(super) type DeviceId = u64;
const VENDOR_LIMIT: Duration = Duration::from_secs(5);
const CANCELLATION_POLL: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Operation {
    NativeStartup,
    NativeRetirement,
    #[cfg(any(test, vibeshine_ffmpeg))]
    FfmpegStartup,
    #[cfg(any(test, vibeshine_ffmpeg))]
    FfmpegRetirement,
}

impl Operation {
    fn is_retirement(self) -> bool {
        match self {
            Self::NativeRetirement => true,
            #[cfg(any(test, vibeshine_ffmpeg))]
            Self::FfmpegRetirement => true,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Refusal {
    /// A peer still holds the fence or this attempt's preflight bound has
    /// expired. Neither case supplies watchdog evidence.
    Contended,
    Quarantined,
}

pub(super) struct Gate {
    devices: Mutex<BTreeMap<DeviceId, Arc<Device>>>,
}

impl Gate {
    pub(super) const fn new() -> Self {
        Self {
            devices: Mutex::new(BTreeMap::new()),
        }
    }

    pub(super) fn begin(
        &self,
        device: DeviceId,
        operation: Operation,
        wait: Duration,
    ) -> Result<Entry, Refusal> {
        let device = self.device(device);
        let now = Instant::now();
        let deadline = now.checked_add(wait).unwrap_or(now);
        let mut state = lock(&device.state);
        if operation.is_retirement() {
            state.pending_retirements += 1;
        }

        let mut first = true;
        let result = loop {
            let now = Instant::now();
            if state.observe_deadlines(now) {
                device.changed.notify_all();
            }
            if state.quarantined {
                break Err(Refusal::Quarantined);
            }
            if !state.occupied
                && (operation.is_retirement() || state.pending_retirements == 0)
                && !state.vendor_calls.iter().any(|call| call.is_retiring())
                && (first || now < deadline)
            {
                state.occupied = true;
                break Ok(());
            }
            if now >= deadline {
                break Err(Refusal::Contended);
            }

            // Reassess the driver deadline while it is still executing. The
            // SDK cancellation flag is shared with the session helper and has
            // no Condvar notification of its own.
            let mut wake = state
                .lifecycle_deadline
                .map_or(deadline, |vendor| deadline.min(vendor));
            if !state.vendor_calls.is_empty() {
                wake = wake.min(now + CANCELLATION_POLL);
            }
            (state, _) = device
                .changed
                .wait_timeout(state, wake.saturating_duration_since(now))
                .unwrap_or_else(|poison| poison.into_inner());
            first = false;
        };

        if operation.is_retirement() {
            state.pending_retirements -= 1;
            device.changed.notify_all();
        }
        drop(state);
        result.map(|()| Entry { device })
    }

    pub(super) fn quarantined(&self, device: DeviceId) -> bool {
        let device = lock(&self.devices).get(&device).cloned();
        device.is_some_and(|device| device.quarantined())
    }

    /// Track a call already entering the native driver, without acquiring any
    /// lifecycle permit. SubmitInput and QueryOutput remain concurrent.
    pub(super) fn vendor_call(
        &self,
        device: DeviceId,
        cancel: Cancellation,
        retiring: Arc<AtomicBool>,
    ) -> VendorCall {
        self.vendor_call_until(device, cancel, retiring, Instant::now() + VENDOR_LIMIT)
    }

    fn vendor_call_until(
        &self,
        device: DeviceId,
        cancel: Cancellation,
        retiring: Arc<AtomicBool>,
        deadline: Instant,
    ) -> VendorCall {
        let device = self.device(device);
        let call = Arc::new(Call {
            cancel,
            retiring,
            deadline,
        });
        lock(&device.state).vendor_calls.push(call.clone());
        VendorCall { device, call }
    }

    fn device(&self, id: DeviceId) -> Arc<Device> {
        lock(&self.devices).entry(id).or_default().clone()
    }
}

#[derive(Default)]
struct Device {
    state: Mutex<State>,
    changed: Condvar,
}

impl Device {
    fn quarantined(&self) -> bool {
        let mut state = lock(&self.state);
        if state.observe_deadlines(Instant::now()) {
            self.changed.notify_all();
        }
        state.quarantined
    }
}

#[derive(Default)]
struct State {
    occupied: bool,
    pending_retirements: usize,
    lifecycle_deadline: Option<Instant>,
    vendor_calls: Vec<Arc<Call>>,
    quarantined: bool,
}

impl State {
    /// Return whether this observation changed the result of future admission.
    fn observe_deadlines(&mut self, now: Instant) -> bool {
        if self.quarantined {
            return false;
        }
        let lifecycle_timed_out = self
            .lifecycle_deadline
            .is_some_and(|deadline| now >= deadline);
        let retiring_call_timed_out = self
            .vendor_calls
            .iter()
            .any(|call| now >= call.deadline && call.is_retiring());
        self.quarantined = lifecycle_timed_out || retiring_call_timed_out;
        self.quarantined
    }
}

pub(crate) struct Entry {
    device: Arc<Device>,
}

impl Entry {
    /// Arm only around trusted, entered AMD startup or retirement work. The
    /// acquisition budget and ordinary live frame calls do not arm this watchdog.
    pub(super) fn vendor_lifecycle(
        &self,
        deadline: Instant,
    ) -> Result<VendorLifecycle<'_>, Refusal> {
        let mut state = lock(&self.device.state);
        let now = Instant::now();
        if state.observe_deadlines(now) {
            self.device.changed.notify_all();
        }
        if state.quarantined {
            return Err(Refusal::Quarantined);
        }
        if deadline <= now
            || state.lifecycle_deadline.is_some()
            || state.vendor_calls.iter().any(|call| call.is_retiring())
        {
            return Err(Refusal::Contended);
        }
        state.lifecycle_deadline = Some(deadline);
        self.device.changed.notify_all();
        Ok(VendorLifecycle { entry: self })
    }

    pub(super) fn quarantined(&self) -> bool {
        self.device.quarantined()
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        let mut state = lock(&self.device.state);
        state.observe_deadlines(Instant::now());
        state.lifecycle_deadline = None;
        state.occupied = false;
        self.device.changed.notify_all();
    }
}

/// The hardware operation still owns the fence while its watchdog is armed.
/// Once a timeout is observed, late cleanup can release ownership but cannot
/// make another operation re-enter the quarantined driver on this adapter.
pub(super) struct VendorLifecycle<'a> {
    entry: &'a Entry,
}

impl Drop for VendorLifecycle<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.entry.device.state);
        state.observe_deadlines(Instant::now());
        state.lifecycle_deadline = None;
        self.entry.device.changed.notify_all();
    }
}

struct Call {
    cancel: Cancellation,
    retiring: Arc<AtomicBool>,
    deadline: Instant,
}

impl Call {
    fn is_retiring(&self) -> bool {
        self.cancel.is_cancelled() || self.retiring.load(Ordering::Acquire)
    }
}

pub(super) struct VendorCall {
    device: Arc<Device>,
    call: Arc<Call>,
}

impl Drop for VendorCall {
    fn drop(&mut self) {
        let mut state = lock(&self.device.state);
        state.observe_deadlines(Instant::now());
        state
            .vendor_calls
            .retain(|call| !Arc::ptr_eq(call, &self.call));
        self.device.changed.notify_all();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread};
    use vibeshine_sdk::{lifecycle::ProviderScope, logging::Logger};

    const NO_WAIT: Duration = Duration::ZERO;
    const WAIT: Duration = Duration::from_secs(2);
    const SHORT_WATCHDOG: Duration = Duration::from_millis(100);
    // Same low word, different high word. A DXGI LUID is a 64-bit identity.
    const FIRST: DeviceId = 0x7654_3210;
    const OTHER: DeviceId = 0x0010_0000_7654_3210;

    fn refused(gate: &Gate, device: DeviceId, operation: Operation, why: Refusal) {
        assert!(matches!(gate.begin(device, operation, NO_WAIT), Err(result) if result == why));
    }

    fn wait_until(deadline: Instant) {
        while let Some(wait) = deadline.checked_duration_since(Instant::now()) {
            thread::sleep(wait);
        }
    }

    #[test]
    fn expired_native_startup_is_shared_with_ffmpeg_only_on_its_adapter() {
        let gate = Gate::new();
        let init = gate
            .begin(FIRST, Operation::NativeStartup, NO_WAIT)
            .unwrap();
        let deadline = Instant::now() + SHORT_WATCHDOG;
        let native = init.vendor_lifecycle(deadline).unwrap();
        wait_until(deadline);

        assert!(gate.quarantined(FIRST));
        assert!(init.quarantined());
        refused(&gate, FIRST, Operation::NativeStartup, Refusal::Quarantined);
        refused(&gate, FIRST, Operation::FfmpegStartup, Refusal::Quarantined);
        assert!(!gate.quarantined(OTHER));
        assert!(gate.begin(OTHER, Operation::FfmpegStartup, NO_WAIT).is_ok());
        assert!(gate.begin(OTHER, Operation::NativeStartup, NO_WAIT).is_ok());

        drop(native);
        drop(init);
        refused(
            &gate,
            FIRST,
            Operation::NativeRetirement,
            Refusal::Quarantined,
        );
        assert!(
            gate.begin(OTHER, Operation::NativeRetirement, NO_WAIT)
                .is_ok()
        );
    }

    #[test]
    fn late_retirement_records_timeout_even_when_no_peer_checks_during_the_call() {
        let gate = Gate::new();
        let retire = gate
            .begin(FIRST, Operation::NativeRetirement, NO_WAIT)
            .unwrap();
        let deadline = Instant::now() + SHORT_WATCHDOG;
        let lifecycle = retire.vendor_lifecycle(deadline).unwrap();
        wait_until(deadline);
        drop(lifecycle);
        drop(retire);
        refused(&gate, FIRST, Operation::FfmpegStartup, Refusal::Quarantined);
    }

    #[test]
    fn ordinary_startup_and_retirement_leave_both_routes_available() {
        let gate = Gate::new();
        for kind in [Operation::NativeStartup, Operation::NativeRetirement] {
            let entry = gate.begin(FIRST, kind, NO_WAIT).unwrap();
            let native = entry.vendor_lifecycle(Instant::now() + WAIT).unwrap();
            refused(&gate, FIRST, Operation::FfmpegStartup, Refusal::Contended);
            assert!(!entry.quarantined());
            drop(native);
            drop(entry);
            assert!(!gate.quarantined(FIRST));
            assert!(gate.begin(FIRST, Operation::FfmpegStartup, NO_WAIT).is_ok());
        }
    }

    #[test]
    fn gate_contention_does_not_start_a_vendor_watchdog() {
        let gate = Gate::new();
        let ffmpeg = gate
            .begin(FIRST, Operation::FfmpegStartup, NO_WAIT)
            .unwrap();
        refused(&gate, FIRST, Operation::NativeStartup, Refusal::Contended);
        refused(
            &gate,
            FIRST,
            Operation::NativeRetirement,
            Refusal::Contended,
        );
        assert!(!gate.quarantined(FIRST));
        assert!(gate.begin(OTHER, Operation::FfmpegStartup, NO_WAIT).is_ok());
        drop(ffmpeg);
        assert!(gate.begin(FIRST, Operation::NativeStartup, NO_WAIT).is_ok());
    }

    #[test]
    fn a_waiting_retirement_precedes_another_startup_on_the_same_adapter() {
        let gate = Gate::new();
        let held = gate
            .begin(FIRST, Operation::NativeStartup, NO_WAIT)
            .unwrap();
        let (entered, retired) = mpsc::sync_channel(0);
        let (release, done) = mpsc::sync_channel(0);
        thread::scope(|scope| {
            let gate_ref = &gate;
            scope.spawn(move || {
                let retiring = gate_ref
                    .begin(FIRST, Operation::NativeRetirement, WAIT)
                    .unwrap();
                entered.send(()).unwrap();
                done.recv_timeout(WAIT).unwrap();
                drop(retiring);
            });
            let deadline = Instant::now() + WAIT;
            while lock(&held.device.state).pending_retirements == 0 {
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
            refused(&gate, FIRST, Operation::FfmpegStartup, Refusal::Contended);
            assert!(gate.begin(OTHER, Operation::NativeStartup, NO_WAIT).is_ok());
            drop(held);
            retired.recv_timeout(WAIT).unwrap();
            refused(&gate, FIRST, Operation::NativeStartup, Refusal::Contended);
            release.send(()).unwrap();
        });
        assert!(gate.begin(FIRST, Operation::FfmpegStartup, NO_WAIT).is_ok());
    }

    #[test]
    fn a_vendor_deadline_wakes_waiters_without_requiring_driver_return() {
        let gate = Gate::new();
        let init = gate
            .begin(FIRST, Operation::NativeStartup, NO_WAIT)
            .unwrap();
        let native = init
            .vendor_lifecycle(Instant::now() + SHORT_WATCHDOG)
            .unwrap();
        assert!(matches!(
            gate.begin(FIRST, Operation::FfmpegStartup, WAIT),
            Err(Refusal::Quarantined)
        ));
        drop(native);
        drop(init);
        assert!(gate.quarantined(FIRST));
    }

    #[test]
    fn a_proven_ffmpeg_lifecycle_timeout_is_shared_with_native_amf() {
        let gate = Gate::new();
        let entry = gate
            .begin(FIRST, Operation::FfmpegRetirement, NO_WAIT)
            .unwrap();
        let deadline = Instant::now() + SHORT_WATCHDOG;
        let lifecycle = entry.vendor_lifecycle(deadline).unwrap();
        wait_until(deadline);
        drop(lifecycle);
        drop(entry);
        refused(&gate, FIRST, Operation::NativeStartup, Refusal::Quarantined);
        assert!(gate.begin(OTHER, Operation::NativeStartup, NO_WAIT).is_ok());
    }

    #[test]
    fn a_previously_expired_budget_is_not_a_vendor_timeout() {
        let gate = Gate::new();
        let init = gate
            .begin(FIRST, Operation::NativeStartup, NO_WAIT)
            .unwrap();
        assert!(matches!(
            init.vendor_lifecycle(Instant::now()),
            Err(Refusal::Contended)
        ));
        assert!(!init.quarantined());
        drop(init);
        assert!(gate.begin(FIRST, Operation::FfmpegStartup, NO_WAIT).is_ok());
    }

    #[test]
    fn live_native_calls_are_concurrent_and_cannot_quarantine_an_adapter() {
        let gate = Gate::new();
        let retiring = Arc::new(AtomicBool::new(false));
        let submit = gate.vendor_call_until(
            FIRST,
            Cancellation::default(),
            retiring.clone(),
            Instant::now(),
        );
        let output = gate.vendor_call(FIRST, Cancellation::default(), retiring);
        let init = gate
            .begin(FIRST, Operation::FfmpegStartup, NO_WAIT)
            .unwrap();
        assert!(!init.quarantined());
        drop(submit);
        drop(output);
        drop(init);
        assert!(gate.begin(FIRST, Operation::NativeStartup, NO_WAIT).is_ok());
    }

    #[test]
    fn cancelling_a_healthy_call_temporarily_fences_an_action_already_admitted() {
        let gate = Gate::new();
        let retiring = Arc::new(AtomicBool::new(false));
        let call = gate.vendor_call(FIRST, Cancellation::default(), retiring.clone());
        let entry = gate
            .begin(FIRST, Operation::FfmpegStartup, NO_WAIT)
            .unwrap();
        retiring.store(true, Ordering::Release);
        assert!(matches!(
            entry.vendor_lifecycle(Instant::now() + WAIT),
            Err(Refusal::Contended)
        ));
        drop(entry);
        refused(&gate, FIRST, Operation::NativeStartup, Refusal::Contended);
        assert!(!gate.quarantined(FIRST));
        assert!(gate.begin(OTHER, Operation::NativeStartup, NO_WAIT).is_ok());
        drop(call);
        assert!(gate.begin(FIRST, Operation::NativeStartup, NO_WAIT).is_ok());
    }

    #[test]
    fn sdk_cancellation_and_an_expired_vendor_call_latch_without_driver_return() {
        let gate = Gate::new();
        let scope = ProviderScope::new(Logger::stderr("amf-gate-test"));
        let call = gate.vendor_call_until(
            FIRST,
            scope.context().cancellation(),
            Arc::new(AtomicBool::new(false)),
            Instant::now(),
        );
        scope.stop_handle().cancel();
        refused(&gate, FIRST, Operation::FfmpegStartup, Refusal::Quarantined);
        drop(call);
        refused(&gate, FIRST, Operation::NativeStartup, Refusal::Quarantined);
        assert!(gate.begin(OTHER, Operation::FfmpegStartup, NO_WAIT).is_ok());
    }

    #[test]
    fn release_keeps_timeout_evidence_from_a_manually_retired_call() {
        let gate = Gate::new();
        let retiring = Arc::new(AtomicBool::new(true));
        let call = gate.vendor_call_until(FIRST, Cancellation::default(), retiring, Instant::now());
        drop(call);
        assert!(gate.quarantined(FIRST));
        assert!(!gate.quarantined(OTHER));
    }
}
