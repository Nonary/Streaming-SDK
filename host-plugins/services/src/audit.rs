use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::panic::Location;
use std::sync::Mutex;
use std::time::SystemTime;

use vibeshine_network_reporting::{Classification, Condition};

use crate::{AuditId, Decision, Evidence, Origin, TargetId};

#[derive(Clone, Debug)]
pub struct AuditEvent {
    pub id: AuditId,
    pub timestamp: SystemTime,
    pub target: TargetId,
    pub origin: Origin,
    pub condition: Condition,
    pub evidence: Evidence,
    pub location: &'static Location<'static>,
    pub policy_version: u32,
    pub classification: Classification,
    pub decision: Decision,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordError(String);

impl RecordError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for RecordError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for RecordError {}

pub trait AuditRecorder: Send + Sync {
    /// Reports an unsuccessful write as an error. Enforcement waits for this
    /// call to return so the decision is recorded before it reaches the adapter.
    fn record(&self, event: &AuditEvent) -> Result<(), RecordError>;
}

pub trait EmergencyLogger: Send + Sync {
    /// Best-effort logging when the primary recorder fails.
    fn record_failure(&self, event: &AuditEvent, error: &RecordError);
}

#[derive(Default)]
pub struct StderrEmergencyLog;

impl EmergencyLogger for StderrEmergencyLog {
    fn record_failure(&self, event: &AuditEvent, error: &RecordError) {
        let _ = writeln!(
            io::stderr().lock(),
            "network decision audit failed ({error:?}), reason={}: {event:?}",
            event.condition.reason.as_str()
        );
    }
}

/// Keeps the most recent events in insertion order.
pub struct MemoryAuditRecorder {
    capacity: NonZeroUsize,
    events: Mutex<VecDeque<AuditEvent>>,
}

impl MemoryAuditRecorder {
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            capacity,
            events: Mutex::new(VecDeque::new()),
        }
    }

    pub fn snapshot(&self) -> Result<Vec<AuditEvent>, RecordError> {
        let events = self
            .events
            .lock()
            .map_err(|_| RecordError::new("audit buffer lock poisoned"))?;
        Ok(events.iter().cloned().collect())
    }
}

impl AuditRecorder for MemoryAuditRecorder {
    fn record(&self, event: &AuditEvent) -> Result<(), RecordError> {
        let mut events = self
            .events
            .lock()
            .map_err(|_| RecordError::new("audit buffer lock poisoned"))?;
        if events.len() == self.capacity.get() {
            events.pop_front();
        }
        events.push_back(event.clone());
        Ok(())
    }
}
