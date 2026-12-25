//! Signed Linux workers observing an application's capture metadata.
//!
//! Use [CaptureObservers::observe] directly from your capture loop or attach
//! [CaptureObservers::append] to a host-owned provider. The application keeps
//! its capture devices, frames, encoder and transport. Only the supplied
//! metadata is sent to the observers.

use crate::{
    ConfiguredPackage as Package, Error, PluginSettings,
    interfaces::{CaptureDiagnostics, SessionInterfaces, WorkerAccount},
    read_regular_file,
};
use serde::Deserialize;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};
pub use vibeshine_sdk::interfaces::capture_observer::{
    Color, Event, Frame, Observation, Outcome, Source,
};
use vibeshine_sdk::logging::{FailureAction, Logger, Warning};
use vibeshine_sdk::stream::CaptureHooks;

const MAX_OBSERVERS: usize = 4;
/// Maximum byte length for an operator-supplied observer configuration.
pub const MAX_CONFIG: usize = 256 * 1024;
const PHASE_BUDGET: Duration = Duration::from_millis(2);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    worker_account: Option<WorkerAccount>,
    hooks: Vec<serde_json::Value>,
}

/// Read the bounded list of operator-configured packages for update discovery.
/// This performs no launch, registration or publisher verification.
pub fn packages(path: &Path) -> Result<Vec<Package>, Error> {
    let config: Config = serde_json::from_slice(&read_regular_file(path, MAX_CONFIG)?)?;
    config
        .hooks
        .into_iter()
        .take(MAX_OBSERVERS)
        .map(|value| Ok(serde_json::from_value(value)?))
        .collect()
}

type ObserveHook = dyn FnMut(&Observation, Instant) -> io::Result<()> + Send;

struct Hook {
    module: String,
    observe: Box<ObserveHook>,
}

/// Approved isolated observers, owned by one capture provider instance.
pub struct CaptureObservers {
    hooks: Vec<Option<Hook>>,
}

impl CaptureObservers {
    /// Load the operator's pinned packages. Each unavailable observer warns and
    /// leaves native capture available.
    pub fn load(config: &Path, logger: Logger) -> Self {
        Self::load_configured(
            config,
            &CaptureDiagnostics::with_sink(logger),
            None,
            "capture-observers",
        )
    }

    /// Give each configured observer access to its own settings registration.
    pub fn load_with_settings(config: &Path, logger: Logger, settings: &PluginSettings) -> Self {
        Self::load_configured(
            config,
            &CaptureDiagnostics::with_sink(logger),
            Some(settings),
            "capture-observers",
        )
    }

    /// Load using the capture layer's already-buffered diagnostic logger.
    /// Supply a trusted host label for startup warnings. Workers retain their
    /// verified identities for every diagnostic after admission.
    pub fn load_configured(
        config: &Path,
        diagnostics: &CaptureDiagnostics,
        settings: Option<&PluginSettings>,
        owner: &str,
    ) -> Self {
        let logger = &diagnostics.logger(owner);
        let mut result = Self { hooks: Vec::new() };
        let contents = match read_regular_file(config, MAX_CONFIG) {
            Ok(contents) => contents,
            Err(error) => {
                let reason = if error.kind() == io::ErrorKind::InvalidData {
                    "The observer configuration must be a regular file of at most 256 KiB".into()
                } else {
                    format!(
                        "The host could not read the observer configuration ({})",
                        error.kind()
                    )
                };
                warn(logger, "", &reason);
                return result;
            }
        };
        let Ok(Config {
            worker_account,
            hooks,
        }) = serde_json::from_slice(&contents)
        else {
            warn(
                logger,
                "",
                "The observer configuration has an invalid format",
            );
            return result;
        };
        if hooks.is_empty() {
            return result;
        }
        let Ok(mut registry) = SessionInterfaces::new(worker_account) else {
            warn(
                logger,
                "",
                "The host could not select an unprivileged worker account",
            );
            return result;
        };
        if let Some(settings) = settings {
            registry = registry.with_settings(settings.clone());
        }
        if hooks.len() > MAX_OBSERVERS {
            warn(
                logger,
                "",
                "Only the first four configured observers fit the capture timing budget",
            );
        }
        let directory = config.parent().unwrap_or(Path::new("."));
        for (index, package) in hooks.into_iter().take(MAX_OBSERVERS).enumerate() {
            let Ok(package) = serde_json::from_value::<Package>(package) else {
                warn(
                    logger,
                    "",
                    &format!(
                        "Configured observer package {} has an invalid format",
                        index + 1
                    ),
                );
                continue;
            };
            let Ok(module) = package.verify(directory) else {
                warn(
                    logger,
                    "",
                    &format!(
                        "The host could not read or verify configured observer package {}",
                        index + 1
                    ),
                );
                continue;
            };
            if result
                .hooks
                .iter()
                .flatten()
                .any(|hook| hook.module == package.id)
            {
                warn(
                    logger,
                    &package.id,
                    "This observer was already loaded for the session",
                );
                continue;
            }
            let module = match module.with_configured_drivers(package.drivers) {
                Ok(module) => module,
                Err(error) => {
                    warn(logger, &package.id, &error.to_string());
                    continue;
                }
            };
            let Ok(Some(launch)) =
                module.prepare_launch(settings.map(PluginSettings::database), logger)
            else {
                continue;
            };
            match registry.launch_capture_observer_with_diagnostics(launch, diagnostics) {
                Ok(mut observer) => result.hooks.push(Some(Hook {
                    module: package.id,
                    observe: Box::new(move |event, deadline| observer.observe(event, deadline)),
                })),
                Err(error) => {
                    let reason = match error.downcast_ref::<io::Error>() {
                        Some(error) => format!("The worker startup exchange failed ({})", error.kind()),
                        None => "The worker could not start with the approved capture observer interface".into(),
                    };
                    warn(logger, &package.id, &reason);
                }
            }
        }
        result
    }

    /// Count the observers still active for this capture session.
    pub fn len(&self) -> usize {
        self.hooks.iter().flatten().count()
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.iter().all(Option::is_none)
    }

    /// Deliver one phase from a host-owned capture loop. Use the same source
    /// and attempt ID before and after a capture, including idle or failed
    /// captures. After notifications unwind in reverse registration order.
    /// A failed observer is retired independently of the capture operation.
    pub fn observe(&mut self, observation: &Observation) {
        let active = self.len();
        match observation.event {
            Event::Before => notify(self.hooks.iter_mut(), active, observation),
            Event::After(_) => notify(self.hooks.iter_mut().rev(), active, observation),
        }
    }

    /// Attach notifications around a single host capture call. The host
    /// projects a completed frame to metadata without giving up ownership.
    /// Idle results and original errors pass through unchanged.
    pub fn append<F>(
        mut self,
        hooks: &mut CaptureHooks<F>,
        source: Source,
        describe: impl Fn(&F) -> Frame + 'static,
    ) {
        if self.is_empty() {
            return;
        }
        let mut attempt = 0u64;
        hooks.push_named("capture-observers", move |(), next, _decision| {
            if self.is_empty() {
                return next.call(());
            }
            attempt = attempt.wrapping_add(1);
            let mut observation = Observation {
                attempt,
                source,
                event: Event::Before,
            };
            self.observe(&observation);
            let result = next.call(());
            if !self.is_empty() {
                observation.event = Event::After(match &result {
                    Ok(Some(frame)) => Outcome::Frame(describe(frame)),
                    Ok(None) => Outcome::NoFrame,
                    Err(_) => Outcome::Failed,
                });
                self.observe(&observation);
            }
            result
        });
    }
}

fn notify<'a>(
    slots: impl Iterator<Item = &'a mut Option<Hook>>,
    active: usize,
    observation: &Observation,
) {
    if active == 0 {
        return;
    }
    let budget = PHASE_BUDGET / active as u32;
    for slot in slots {
        let Some(hook) = slot else { continue };
        if (hook.observe)(observation, Instant::now() + budget).is_err() {
            *slot = None;
        }
    }
}

fn warn(logger: &Logger, module: &str, reason: &str) {
    let mut summary = "Skipped a Virtual Screen capture observer".to_owned();
    if !module.is_empty() {
        summary.push(' ');
        summary.push_str(module);
    }
    let warning = Warning::new(
        &summary,
        reason,
        "Virtual Screen capture continues with the selected native source.",
    )
    .for_operation("virtual_screen.observe", FailureAction::Degrade);
    let _ = logger.record_warning(warning);
}

#[cfg(test)]
mod tests;
