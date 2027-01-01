//! The console and the host timer share one update queue through the C API.
mod provider;

use super::{Pairing, wire::Fault};
use crate::{Error, logging};
use serde::Deserialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use streaming_host_services::NetworkHost;
use streaming_sdk::{Endpoint, Shared, catalog as api, sys};

#[derive(Deserialize, Default)]
pub(super) struct Notices {
    pub(super) available: usize,
    pub(super) failed: bool,
    pub(super) restart: bool,
    #[serde(default)]
    busy: bool,
}

/// A process-wide queue shared across management listener rebinds.
#[derive(Clone)]
pub struct PackageUpdates(Shared, std::sync::Arc<std::sync::Mutex<bool>>);

impl PackageUpdates {
    pub fn new(
        pairing: &Pairing,
        host: NetworkHost,
        bundle: Option<&Path>,
        sessions: &[PathBuf],
        capture: Option<&Path>,
    ) -> Result<Self, Error> {
        provider::publish(pairing, host, bundle, sessions, capture)
            .map(|queue| Self(queue, Default::default()))
    }

    // Endpoints are thread-affine. The grant keeps the same queue and active
    // job alive between opens on the console and timer threads.
    fn endpoint(&self) -> Result<Endpoint, Fault> {
        Endpoint::open_shared(api::DOMAIN_MANAGERS, br#"{"kind":"queue"}"#, &[&self.0])
            .map_err(|_| Fault::Unavailable)
    }

    pub(super) fn notices(&self) -> Notices {
        self.endpoint()
            .and_then(|mut queue| {
                queue
                    .call_json_empty(api::METHOD_MANAGERS_UPDATES_NOTICES)
                    .map_err(fault)
            })
            .unwrap_or_default()
    }

    /// Serialize a process handoff against both queued installs and the
    /// admission of a new manual request. The service timer shares the caller.
    pub fn activate(&self, apply: impl FnOnce(bool) -> bool) -> bool {
        let Ok(mut retiring) = self.1.try_lock() else {
            return false;
        };
        if *retiring {
            return false;
        }
        let Some(status) = self.endpoint().ok().and_then(|mut queue| {
            queue
                .call_json_empty::<Notices>(api::METHOD_MANAGERS_UPDATES_NOTICES)
                .ok()
        }) else {
            return false;
        };
        if status.busy {
            return false;
        }
        *retiring = apply(status.restart);
        *retiring
    }

    pub(super) fn status(&self) -> Result<Value, Fault> {
        self.endpoint()?
            .call_json_empty(api::METHOD_MANAGERS_UPDATES_STATUS)
            .map_err(fault)
    }

    pub(super) fn save(&self, body: Value) -> Result<Value, Fault> {
        self.endpoint()?
            .call_json(api::METHOD_MANAGERS_UPDATES_SET_MODE, &body)
            .map_err(fault)
    }

    pub(super) fn request(&self, body: Value) -> Result<Value, Fault> {
        let retiring = self.1.lock().map_err(|_| Fault::Unavailable)?;
        if *retiring {
            return Err(Fault::Conflict);
        }
        self.endpoint()?
            .call_json(api::METHOD_MANAGERS_UPDATES_REQUEST, &body)
            .map_err(fault)
    }

    /// Called from the distribution's existing one-minute service tick.
    pub fn tick(&self) {
        if self
            .endpoint()
            .and_then(|mut queue| {
                queue
                    .call(api::METHOD_MANAGERS_UPDATES_TICK, b"")
                    .map_err(fault)
            })
            .is_err()
            && let Ok(logger) = logging::diagnostic_logger("package-updates")
        {
            let _ = logger.log_warning(
                "Could not confirm the automatic update status",
                "The package update queue is unavailable",
                "The host will check again at the next service tick.",
            );
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn tick_at(&self, time: u64) {
        self.endpoint()
            .unwrap()
            .call_json::<Value>(api::METHOD_MANAGERS_UPDATES_TICK_AT, &time)
            .unwrap();
    }
}

// Translate only documented categories. Never echo SDK diagnostics to HTTP.
fn fault(error: streaming_sdk::Error) -> Fault {
    if error.code == sys::STREAMING_INVALID as i32 {
        return Fault::Invalid;
    }
    if error.code == sys::STREAMING_FAILED as i32 {
        match error.message.split_once(':') {
            Some(("conflict", _)) => return Fault::Conflict,
            Some(("invalid_value" | "invalid_argument", _)) => return Fault::Invalid,
            _ => {}
        }
    }
    Fault::Unavailable
}
