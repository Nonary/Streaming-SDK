//! Per-DXGI-adapter arbitration before a capture keyed mutex is acquired.
use std::{
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

type Result<T> = std::result::Result<T, &'static str>;

// Leave the first caller room to finish its bounded D3D/Vulkan operations.
// An unretired or poisoned adapter wakes waiters immediately when reported.
const ARBITRATION_WAIT: Duration = Duration::from_secs(1);

#[derive(Default)]
struct State {
    active_frame: bool,
    conversion_reserved: bool,
    retirements: usize,
    poisoned: bool,
}

#[derive(Default)]
pub(super) struct Adapter {
    state: Mutex<State>,
    changed: Condvar,
}

impl Adapter {
    #[cfg(windows)]
    pub(super) fn for_luid(luid: [u8; 8]) -> Arc<Self> {
        // Poison and outstanding retirement state live for this process. An
        // old provider cannot hand off ambiguous resource ownership by drop.
        use std::{collections::BTreeMap, sync::LazyLock};
        static ADAPTERS: LazyLock<Mutex<BTreeMap<[u8; 8], Arc<Adapter>>>> =
            LazyLock::new(|| Mutex::new(BTreeMap::new()));
        let mut adapters = ADAPTERS.lock().unwrap_or_else(|error| error.into_inner());
        Arc::clone(adapters.entry(luid).or_default())
    }

    #[cfg(windows)]
    pub(super) fn check_available(&self) -> Result<()> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.poisoned || state.retirements != 0 {
            Err("The DXGI adapter has outstanding or unverified conversion ownership")
        } else {
            Ok(())
        }
    }

    pub(super) fn enter(self: &Arc<Self>) -> Result<Option<FramePermit>> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let (mut state, _) = self
            .changed
            .wait_timeout_while(state, ARBITRATION_WAIT, |state| {
                state.active_frame && !state.poisoned && state.retirements == 0
            })
            .unwrap_or_else(|error| error.into_inner());
        if state.poisoned || state.retirements != 0 {
            return Err("The DXGI adapter has outstanding or unverified conversion ownership");
        }
        if state.active_frame {
            return Ok(None);
        }
        state.active_frame = true;
        Ok(Some(FramePermit(Arc::clone(self))))
    }

    pub(super) fn reserve_conversion(self: &Arc<Self>) -> Result<ConversionPermit> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.poisoned || state.retirements != 0 || state.conversion_reserved {
            return Err(
                "This DXGI adapter already owns a D3D12 conversion or a pending retirement",
            );
        }
        state.conversion_reserved = true;
        Ok(ConversionPermit(Arc::clone(self)))
    }

    /// Keep independent sessions eligible after a timeout on private resources.
    pub(super) fn guard_unretired_work(&self, shared_lease: bool, device_removed: bool) -> bool {
        if shared_lease || device_removed {
            self.poison();
            return true;
        }
        false
    }

    pub(super) fn poison(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.poisoned = true;
        self.changed.notify_all();
    }

    pub(super) fn finish_retirement(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.retirements = state.retirements.saturating_sub(1);
        self.changed.notify_all();
    }
}

pub(super) struct FramePermit(Arc<Adapter>);

impl Drop for FramePermit {
    fn drop(&mut self) {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.active_frame = false;
        self.0.changed.notify_all();
    }
}

pub(super) struct ConversionPermit(Arc<Adapter>);

impl ConversionPermit {
    #[cfg(windows)]
    pub(super) fn adapter(&self) -> &Arc<Adapter> {
        &self.0
    }

    pub(super) fn block_adapter(&self) {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.retirements = state.retirements.saturating_add(1);
        self.0.changed.notify_all();
    }
}

impl Drop for ConversionPermit {
    fn drop(&mut self) {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.conversion_reserved = false;
        self.0.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unverified_private_work_leaves_the_same_adapter_available() {
        for (shared_lease, device_removed) in [(false, false), (true, false), (false, true)] {
            let adapter = Arc::new(Adapter::default());
            let independent = Arc::clone(&adapter);
            assert_eq!(
                adapter.guard_unretired_work(shared_lease, device_removed),
                shared_lease || device_removed
            );
            let permit = independent.enter();
            if shared_lease || device_removed {
                assert!(permit.is_err());
            } else {
                assert!(permit.unwrap().is_some());
            }
        }
    }

    #[test]
    fn contending_sessions_receive_the_gate_after_normal_completion() {
        use std::sync::mpsc;
        let adapter = Arc::new(Adapter::default());
        let first = adapter.enter().unwrap().unwrap();
        let (started, observed_start) = mpsc::channel();
        let (finished, observed_finish) = mpsc::channel();
        let second = Arc::clone(&adapter);
        let thread = std::thread::spawn(move || {
            started.send(()).unwrap();
            finished.send(second.enter().unwrap().is_some()).unwrap();
        });
        observed_start.recv().unwrap();
        assert!(
            observed_finish
                .recv_timeout(Duration::from_millis(10))
                .is_err()
        );
        drop(first);
        assert!(observed_finish.recv().unwrap());
        thread.join().unwrap();
    }

    #[test]
    fn adapter_waits_before_capture_and_checks_ownership_after_waking() {
        use std::sync::mpsc;
        let adapter = Arc::new(Adapter::default());
        let first = adapter.enter().unwrap().unwrap();
        let reserve = adapter.reserve_conversion().unwrap();
        let (send, receive) = mpsc::channel();
        let waiting = Arc::clone(&adapter);
        let thread = std::thread::spawn(move || {
            send.send(waiting.enter().is_err()).unwrap();
        });
        assert!(receive.try_recv().is_err());
        reserve.block_adapter();
        drop(first);
        assert!(receive.recv().unwrap());
        thread.join().unwrap();
        drop(reserve);
        assert!(adapter.reserve_conversion().is_err());
        adapter.finish_retirement();
        assert!(adapter.enter().unwrap().is_some());
        assert!(adapter.reserve_conversion().is_ok());
    }
}
