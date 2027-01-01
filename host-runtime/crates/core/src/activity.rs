//! One admission gate for the whole host, including independent desktop workers.
//! The last clone leaves with the resource, not with the last network packet.
//! Never invoke a provider or wait for a stream while holding this mutex.
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub(crate) struct Activity(Arc<Mutex<Option<Lease>>>);

#[derive(Clone, Default)]
pub(crate) struct Lease(Arc<()>);

impl Default for Activity {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Some(Lease::default()))))
    }
}

impl Activity {
    pub(crate) fn begin_trial(&self) -> bool {
        self.retire_if_idle()
    }

    pub(crate) fn end_trial(&self) {
        let mut gate = self.0.lock().unwrap_or_else(|e| e.into_inner());
        *gate = Some(Lease::default());
    }

    pub(crate) fn enter(&self) -> Option<Lease> {
        self.0.lock().ok()?.clone()
    }

    pub(crate) fn publish_if_idle(&self, publish: impl FnOnce()) -> bool {
        let Ok(gate) = self.0.try_lock() else {
            return false;
        };
        if !gate
            .as_ref()
            .is_some_and(|owner| Arc::strong_count(&owner.0) == 1)
        {
            return false;
        }
        publish();
        true
    }

    pub(crate) fn retire_if_idle(&self) -> bool {
        let Ok(mut gate) = self.0.try_lock() else {
            return false;
        };
        if gate
            .as_ref()
            .is_some_and(|owner| Arc::strong_count(&owner.0) == 1)
        {
            *gate = None;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retirement_and_admission_are_mutually_exclusive() {
        for _ in 0..64 {
            let gate = Activity::default();
            let other = gate.clone();
            let thread = std::thread::spawn(move || other.enter());
            let retired = gate.retire_if_idle();
            let lease = thread.join().unwrap();
            if retired {
                assert!(lease.is_none());
            } else {
                let retained = lease.as_ref().unwrap().clone();
                drop(lease);
                assert!(!gate.retire_if_idle());
                drop(retained);
                assert!(gate.retire_if_idle());
            }
            assert!(gate.enter().is_none());
        }
    }
}
