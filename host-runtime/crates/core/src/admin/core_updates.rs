//! The distribution supplies its own approved inventory and SDK entry point.
//! Manual requests and service ticks share one job across listener restarts.
use super::wire::{Fault, Request};
use crate::Error;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use streaming_host_module_state::diagnostic_logger;

type Runner = dyn Fn(&str, Option<&str>) -> Result<Value, Error> + Send + Sync;

#[derive(Clone)]
pub struct CoreUpdates {
    run: Arc<Runner>,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    busy: bool,
    retiring: bool,
    report: Value,
    error: Option<&'static str>,
}

impl State {
    fn snapshot(&self) -> Value {
        json!({"busy":self.busy, "report":self.report, "error":self.error})
    }

    fn modules(&self) -> impl Iterator<Item = &Value> {
        self.report["modules"].as_array().into_iter().flatten()
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Check {
        #[serde(default, deserialize_with = "module_id")]
        id: Option<String>,
    },
    Update {
        #[serde(default, deserialize_with = "module_id")]
        id: Option<String>,
    },
    Rollback {
        id: String,
    },
    Policy {
        mode: String,
    },
    Channel {
        channel: String,
    },
}

// Only an omitted ID means all modules. A null or malformed ID never does.
fn module_id<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<String>, D::Error> {
    String::deserialize(value).map(Some)
}

fn warn(reason: &'static str) {
    let _ = diagnostic_logger("core-updates").log_warning(
        "Core module update did not complete",
        reason,
        "Running streams continue. Review the console before retrying.",
    );
}

impl CoreUpdates {
    pub fn new(
        run: impl Fn(&str, Option<&str>) -> Result<Value, Error> + Send + Sync + 'static,
    ) -> Self {
        Self {
            run: Arc::new(run),
            state: Arc::default(),
        }
    }

    /// The SDK owns due times and persisted policy. This never waits for a feed.
    pub fn tick(&self) {
        if let Err(Fault::Unavailable) = self.start("tick", None) {
            warn("The background worker could not start");
        }
    }

    /// Check the selected feeds without requesting an install. Busy checks
    /// share the existing job, whose status is visible in the console.
    pub fn check(&self) {
        if let Err(Fault::Unavailable) = self.start("check", None) {
            warn("The manual check could not start");
        }
    }

    /// Serialize the final admission decision with update and rollback jobs.
    /// Only in-memory decisions and prepared pointer swaps belong here.
    pub fn activate(
        &self,
        pairing: &crate::Pairing,
        restart: impl FnOnce(&Value) -> bool,
        publish: impl FnOnce(),
    ) -> bool {
        let Ok(mut state) = self.state.try_lock() else {
            return false;
        };
        if state.busy || state.retiring || state.error.is_some() || state.report.is_null() {
            return false;
        }
        if restart(&state.report) {
            state.retiring = pairing.retire_for_update();
        } else {
            pairing.activity.publish_if_idle(publish);
        }
        state.retiring
    }

    pub fn notices(&self) -> (usize, bool) {
        let Ok(state) = self.state.lock() else {
            return (0, true);
        };
        let count = state
            .modules()
            .filter(|m| m["available"].is_string())
            .count();
        (
            count,
            state.error.is_some() || state.modules().any(|m| !m["error"].is_null()),
        )
    }

    pub(super) fn status(&self) -> Result<Value, Fault> {
        Ok(self
            .state
            .lock()
            .map_err(|_| Fault::Unavailable)?
            .snapshot())
    }

    pub(super) fn request(&self, request: &Request) -> Result<Value, Fault> {
        let (action, id) = match request.json_as()? {
            Command::Check { id } => ("check", id),
            Command::Update { id } => ("update", id),
            Command::Rollback { id } => ("rollback", Some(id)),
            Command::Policy { mode } if matches!(mode.as_str(), "off" | "check" | "install") => {
                return self.start("policy", Some(mode));
            }
            Command::Channel { channel }
                if matches!(channel.as_str(), "stable" | "pre-release") =>
            {
                return self.start("channel", Some(channel));
            }
            Command::Policy { .. } | Command::Channel { .. } => return Err(Fault::Invalid),
        };
        self.start(action, id)
    }

    fn start(&self, action: &'static str, argument: Option<String>) -> Result<Value, Fault> {
        let mut state = self.state.lock().map_err(|_| Fault::Unavailable)?;
        if state.busy
            || state.retiring
            || (action == "channel" && state.report["channel"].is_null())
        {
            return Err(Fault::Conflict);
        }
        // Only accept IDs advertised by this installation. The SDK checks the
        // current inventory and trusted publisher again before every operation.
        if !matches!(action, "policy" | "channel")
            && let Some(id) = &argument
            && !state
                .modules()
                .any(|m| m["id"] == *id && m["configured"] == true)
        {
            return Err(Fault::Invalid);
        }
        let queue = self.clone();
        std::thread::Builder::new()
            .name("core-updates".into())
            .spawn(move || {
                // Never expose an I/O diagnostic, file path or source URL to
                // the browser. The SDK report has sanitized per-module errors.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    (queue.run)(action, argument.as_deref())
                }));
                let result = match result {
                    Ok(Ok(report)) => Ok(report),
                    Ok(Err(_)) => Err("The SDK could not complete the operation. Check the module configuration and store."),
                    Err(_) => Err("The module updater stopped unexpectedly."),
                };
                let mut failure = result.as_ref().err().copied();
                if let Ok(mut state) = queue.state.lock() {
                    state.busy = false;
                    match result {
                        Ok(report) => {
                            if report["modules"].as_array().is_some_and(|modules| {
                                modules.iter().any(|m| !m["error"].is_null() && !state.modules()
                                    .any(|old| old["id"] == m["id"] && old["error"] == m["error"]))
                            }) {
                                failure = Some("One or more modules reported an update error. See the core update report.");
                            }
                            state.report = report;
                            state.error = None;
                        }
                        Err(reason) => state.error = Some(reason),
                    }
                }
                if let Some(reason) = failure {
                    warn(reason);
                }
            })
            .map_err(|_| Fault::Unavailable)?;
        state.error = None;
        state.busy = true;
        Ok(state.snapshot())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_jobs_only_and_rollback_cancels_retirement() {
        let db = crate::tests::Database::new();
        let pairing = db.capture_pairing();
        let queue = CoreUpdates::new(|_, _| unreachable!());
        let poll = || queue.activate(&pairing, |report| report["restart"] == true, || {});
        assert!(!poll());
        pairing.start_trial().unwrap();
        assert!(pairing.activity.enter().is_none());
        pairing.confirm_trial();
        let seat = pairing.activity.enter().unwrap();
        let paused = seat.clone();
        queue.state.lock().unwrap().report = json!({"restart":true});
        assert!(!poll());
        drop(seat);
        assert!(!poll());
        queue.state.lock().unwrap().report = json!({"restart":false});
        drop(paused);
        assert!(!poll());
        let mut published = false;
        assert!(!queue.activate(&pairing, |_| false, || published = true));
        assert!(published);
        {
            let mut state = queue.state.lock().unwrap();
            state.report = json!({"restart":true});
            state.busy = true;
        }
        assert!(!poll());
        queue.state.lock().unwrap().busy = false;
        assert!(poll());
        assert!(queue.start("update", None).is_err());
        assert!(pairing.activity.enter().is_none());
    }
}
