//! Optional in-process hooks on a host's own buffers and events.
//!
//! Register trusted factories at startup. Open a new stack on the thread that
//! owns the provider. Only opening reads storage. Capture, codec, pacing,
//! transport, and the decision to use or discard the result belong to the host.
use crate::{Manager, diagnostic_logger};
use std::panic::{AssertUnwindSafe, catch_unwind};
use vibeshine_sdk::{
    lifecycle::{ProviderContext, ProviderScope},
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
    settings::{Error, Field, FieldKind, Reader, Schema, Snapshot},
    stream::ProviderResult,
};

type Process<T> = dyn FnMut(&mut T, &mut Decision) -> ProviderResult<()>;
type Open<T> = dyn Fn(&Snapshot, &ProviderContext) -> ProviderResult<Box<Process<T>>> + Send + Sync;

struct Plugin<T: ?Sized> {
    id: String,
    settings: Reader,
    open: Box<Open<T>>,
}

/// Ordered set of trusted, optional hooks for one application-defined type.
/// `T` can be a slice, frame, packet or application event.
pub struct Stage<T: ?Sized> {
    manager: Manager,
    plugins: Vec<Plugin<T>>,
}

impl Manager {
    pub fn stage<T: ?Sized>(&self) -> Stage<T> {
        Stage {
            manager: self.clone(),
            plugins: Vec::new(),
        }
    }
}

impl<T: ?Sized> Stage<T> {
    /// Register a settings page and its hook together. The manager supplies
    /// an `enabled` switch that defaults to false. The factory receives a
    /// validated snapshot and a fresh cleanup scope only when enabled.
    pub fn register<F>(
        &mut self,
        id: &str,
        title: &str,
        fields: impl IntoIterator<Item = Field>,
        open: impl Fn(&Snapshot, &ProviderContext) -> ProviderResult<F> + Send + Sync + 'static,
    ) -> Result<(), Error>
    where
        F: FnMut(&mut T, &mut Decision) -> ProviderResult<()> + 'static,
    {
        let enabled = Field::new("enabled", "Enabled", FieldKind::Boolean { default: false });
        let schema = Schema::from_fields(title, std::iter::once(enabled).chain(fields))?;
        let settings = self.manager.register_builtin(id, schema)?;
        self.plugins.push(Plugin {
            id: id.into(),
            settings,
            open: Box::new(move |snapshot, context| Ok(Box::new(open(snapshot, context)?))),
        });
        Ok(())
    }

    /// Open on the processing thread. An unavailable optional plugin does
    /// not prevent other hooks from starting. See [`ActiveStage::skipped`].
    pub fn open(&self) -> ActiveStage<T> {
        self.open_with(diagnostic_logger)
    }

    fn open_with(&self, logger: impl Fn(&str) -> Logger) -> ActiveStage<T> {
        let mut stage = ActiveStage {
            active: Vec::new(),
            skipped: Vec::new(),
        };
        for plugin in &self.plugins {
            let snapshot = match plugin.settings.snapshot() {
                Ok(snapshot) if snapshot.get::<bool>("enabled") == Ok(true) => snapshot,
                Ok(_) => continue,
                Err(_) => {
                    stage.skipped.push(skipped(
                        &plugin.id,
                        &logger(&plugin.id),
                        "Plugin settings could not be read or validated",
                    ));
                    continue;
                }
            };
            let scope = ProviderScope::new(logger(&plugin.id));
            let context = scope.context();
            match catch_unwind(AssertUnwindSafe(|| (plugin.open)(&snapshot, &context))) {
                Ok(Ok(process)) => {
                    scope.started();
                    stage.active.push(Instance {
                        id: plugin.id.clone(),
                        revision: snapshot.revision,
                        process: Some(process),
                        scope,
                    });
                }
                result => {
                    let reason = if result.is_err() {
                        "The plugin factory panicked"
                    } else {
                        "The plugin could not initialize"
                    };
                    stage
                        .skipped
                        .push(skipped(&plugin.id, context.logger(), reason));
                }
            }
        }
        stage
    }
}

fn skipped(id: &str, logger: &Logger, reason: &'static str) -> Failure {
    Failure {
        id: id.into(),
        decision: Decision::explained(
            logger,
            Warning::new(
                "Could not start an optional plugin",
                reason,
                "This stack will continue without this plugin",
            )
            .for_operation("stage.open", FailureAction::Degrade),
        ),
        violation: None,
    }
}

struct Instance<T: ?Sized> {
    id: String,
    revision: u64,
    process: Option<Box<Process<T>>>,
    scope: ProviderScope,
}

impl<T: ?Sized> Drop for Instance<T> {
    fn drop(&mut self) {
        self.scope.finish();
        self.scope.drop_owner(self.process.take());
    }
}

/// A failed operation retains its explanation even if logging is unavailable.
/// A contract violation is recorded separately from an explained failure.
#[derive(Debug)]
pub struct Failure {
    pub id: String,
    pub decision: Decision,
    pub violation: Option<&'static str>,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Optional plugin {} failed", self.id)
    }
}
impl std::error::Error for Failure {}

/// A per-stream stack with frozen settings and deterministic cleanup.
pub struct ActiveStage<T: ?Sized> {
    active: Vec<Instance<T>>,
    skipped: Vec<Failure>,
}

impl<T: ?Sized> ActiveStage<T> {
    pub fn active(&self) -> impl ExactSizeIterator<Item = (&str, u64)> {
        self.active
            .iter()
            .map(|plugin| (plugin.id.as_str(), plugin.revision))
    }

    pub fn skipped(&self) -> &[Failure] {
        &self.skipped
    }

    /// Run in registration order, preserving the first changed disposition.
    /// On error the item may be partially modified. Discard it or fall back
    /// to a clean copy. The failing hook retires before the next item.
    pub fn process(&mut self, item: &mut T) -> Result<Decision, Failure> {
        let mut outcome = Decision::fulfilled();
        for (index, plugin) in self.active.iter_mut().enumerate() {
            let mut decision = Decision::default();
            let process = plugin.process.as_mut().expect("active plugin");
            let result = catch_unwind(AssertUnwindSafe(|| process(item, &mut decision)));
            let success = matches!(result, Ok(Ok(())));
            let violation = if result.is_err() {
                Some("The plugin panicked while handling an item")
            } else {
                decision.check_result(success).err()
            };
            if let Some(reason) = violation {
                decision = Decision::explained(
                    plugin.scope.context().logger(),
                    Warning::new(
                        "Plugin operation outcome violated its contract",
                        reason,
                        "The item cannot be used and the plugin is retired for this stream",
                    )
                    .for_operation("stage.process", FailureAction::FailOperation),
                );
            }
            if !success || violation.is_some() {
                let retired = self.active.remove(index);
                return Err(Failure {
                    id: retired.id.clone(),
                    decision,
                    violation,
                });
            }
            if outcome.explanation().is_none() && decision.explanation().is_some() {
                outcome = decision;
            }
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests;
