//! Trusted writer for the session query. Only the read operation is routed.
use super::SessionInterfaces;
use crate::Error;
use std::sync::{Arc, Mutex};
use vibeshine_sdk::session::{Phase, SessionEvent, SessionSnapshot};

#[derive(Clone, Default)]
pub struct SessionMonitor(Arc<Mutex<SessionSnapshot>>);

impl SessionMonitor {
    pub fn snapshot(&self) -> SessionSnapshot {
        *self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Record a transition on the trusted owner thread. This is independent
    /// of the listener queues. Late retirement only clears its own generation.
    pub fn record(&self, event: SessionEvent) {
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let stream = event.stream;
        let current = state
            .active
            .is_some_and(|active| active.stream.generation == stream.generation);
        let retained = state
            .paused
            .is_some_and(|paused| paused.generation == stream.generation);
        match event.phase {
            Phase::Preparing => {
                if !stream.resuming {
                    state.application = None;
                }
                state.active = Some(event);
            }
            Phase::Application(phase)
                if state
                    .active
                    .is_some_and(|active| active.stream.session_id == stream.session_id)
                    || state
                        .paused
                        .is_some_and(|paused| paused.session_id == stream.session_id) =>
            {
                state.application = Some(phase);
            }
            Phase::Activated if current => state.active = Some(event),
            Phase::Connected if current => {
                state.active = Some(event);
                if state
                    .paused
                    .is_some_and(|paused| paused.session_id == stream.session_id)
                {
                    state.paused = None;
                }
            }
            Phase::Paused if current => {
                state.active = None;
                state.paused = Some(stream);
            }
            Phase::Ended if retained => state.paused = None,
            Phase::Ended | Phase::Aborted if current => state.active = None,
            _ => return,
        }
        if state.active.is_none() && state.paused.is_none() {
            state.application = None;
        }
        state.revision = state.revision.saturating_add(1);
    }
}

impl SessionInterfaces {
    /// Attach a read-only view of the host's session transitions. A worker
    /// still needs a separate grant to read the snapshot.
    pub fn register_session_monitor(&mut self, monitor: SessionMonitor) -> Result<(), Error> {
        let slot = &mut self.configuring()?.extensions.monitor;
        if slot.is_some() {
            return Err("A session monitor is already registered".into());
        }
        *slot = Some(monitor);
        Ok(())
    }
}
