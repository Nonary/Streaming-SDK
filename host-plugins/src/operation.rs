//! Managed decorators and alternative providers for an application's own operation.
//! The SDK borrows the application's request and returns the provider's result
//! without copying it. Only registration and stream setup access the database.

use crate::{CatalogEntry, Error, Manager, diagnostic_logger};
use std::{
    collections::BTreeSet,
    panic::{AssertUnwindSafe, catch_unwind},
};
use vibeshine_sdk::{
    lifecycle::{ProviderContext, ProviderScope},
    logging::{FailureAction, Logger, Warning},
    outcome::{Completion, Decision},
    settings::{Choice, Error as SettingsError, Field, FieldKind, Schema, Snapshot},
    stream::ProviderResult,
    trace::Trace,
};

mod dispatch;
mod providers;
pub use dispatch::{Active, Next};
pub use providers::{capture, video};

type Provider<'a, T, R> = dyn FnMut(&mut T, &mut Decision) -> ProviderResult<R> + 'a;
type Decorator<T, R> = dyn FnMut(&mut T, Next<'_, T, R>, &mut Decision) -> ProviderResult<R>;
type Factory<F, S> =
    dyn Fn(&Snapshot, &ProviderContext, &S) -> ProviderResult<Box<F>> + Send + Sync;

struct Plugin<F: ?Sized, S> {
    id: String,
    configured: bool,
    open: Box<Factory<F, S>>,
}

/// Define one operation during trusted application startup. Pages become
/// visible together when [register](Self::register) succeeds.
pub struct Builder<T: ?Sized, R, S = ()> {
    operation: Operation<T, R, S>,
    ids: BTreeSet<String>,
    options: Vec<Choice>,
    pages: Vec<(String, Schema)>,
}

/// Share the definition across streams. Each open creates thread-local callbacks.
pub struct Operation<T: ?Sized, R, S = ()> {
    manager: Manager,
    id: String,
    title: String,
    decorators: Vec<Plugin<Decorator<T, R>, S>>,
    alternatives: Vec<Plugin<Provider<'static, T, R>, S>>,
    delivered: fn(&R) -> bool,
}

impl Manager {
    /// The operation ID is also the saved value for the application's provider.
    pub fn operation<T: ?Sized, R>(&self, id: &str, title: &str) -> Builder<T, R> {
        self.operation_for(id, title)
    }

    /// Give all selected factories a shared view of a host-defined session
    /// value, such as a pinned capture output. It is borrowed only during open.
    pub fn operation_for<T: ?Sized, R, S>(&self, id: &str, title: &str) -> Builder<T, R, S> {
        Builder {
            operation: Operation {
                manager: self.clone(),
                id: id.into(),
                title: title.into(),
                decorators: Vec::new(),
                alternatives: Vec::new(),
                delivered: |_| true,
            },
            ids: BTreeSet::from([id.into()]),
            options: vec![Choice {
                value: id.into(),
                label: "Application default".into(),
            }],
            pages: Vec::new(),
        }
    }
}

impl<T: ?Sized, R, S> Builder<T, R, S> {
    /// For calls with ordinary idle or backpressure results, supply a predicate
    /// such as `Option::is_some`. A change from delivered to idle or vice versa
    /// needs its own explanation. Errors are always distinguished from success.
    pub fn delivered_when(&mut self, observe: fn(&R) -> bool) {
        self.operation.delivered = observe;
    }

    fn reserve(&mut self, id: &str) -> Result<(), SettingsError> {
        crate::settings::validate_builtin_id(id)?;
        if !self.ids.insert(id.to_owned()) {
            return Err(SettingsError::AlreadyRegistered);
        }
        Ok(())
    }

    /// Append an optional wrapper. Each has its own disabled-by-default switch.
    /// The first registered wrapper runs first on entry and last on return.
    pub fn decorate<F>(
        &mut self,
        id: &str,
        title: &str,
        fields: impl IntoIterator<Item = Field>,
        open: impl Fn(&Snapshot, &ProviderContext) -> ProviderResult<F> + Send + Sync + 'static,
    ) -> Result<(), SettingsError>
    where
        F: FnMut(&mut T, Next<'_, T, R>, &mut Decision) -> ProviderResult<R> + 'static,
    {
        self.decorate_for(id, title, fields, move |settings, context, _| {
            open(settings, context)
        })
    }

    /// Like [`decorate`](Self::decorate), with access to the host's session value at open.
    pub fn decorate_for<F>(
        &mut self,
        id: &str,
        title: &str,
        fields: impl IntoIterator<Item = Field>,
        open: impl Fn(&Snapshot, &ProviderContext, &S) -> ProviderResult<F> + Send + Sync + 'static,
    ) -> Result<(), SettingsError>
    where
        F: FnMut(&mut T, Next<'_, T, R>, &mut Decision) -> ProviderResult<R> + 'static,
    {
        let enabled = Field::new("enabled", "Enabled", FieldKind::Boolean { default: false });
        let schema = Schema::from_fields(title, std::iter::once(enabled).chain(fields))?;
        self.reserve(id)?;
        self.pages.push((id.into(), schema));
        self.operation.decorators.push(Plugin {
            id: id.into(),
            configured: true,
            open: Box::new(move |settings, context, session| {
                Ok(Box::new(open(settings, context, session)?))
            }),
        });
        Ok(())
    }

    /// Offer an alternative implementation. Only the selected factory opens.
    /// A replacement without fields only appears in the operation's selector.
    pub fn replace<F>(
        &mut self,
        id: &str,
        title: &str,
        fields: impl IntoIterator<Item = Field>,
        open: impl Fn(&Snapshot, &ProviderContext) -> ProviderResult<F> + Send + Sync + 'static,
    ) -> Result<(), SettingsError>
    where
        F: FnMut(&mut T, &mut Decision) -> ProviderResult<R> + 'static,
    {
        self.replace_for(id, title, fields, move |settings, context, _| {
            open(settings, context)
        })
    }

    /// Like [`replace`](Self::replace), with access to the host's session value at open.
    pub fn replace_for<F>(
        &mut self,
        id: &str,
        title: &str,
        fields: impl IntoIterator<Item = Field>,
        open: impl Fn(&Snapshot, &ProviderContext, &S) -> ProviderResult<F> + Send + Sync + 'static,
    ) -> Result<(), SettingsError>
    where
        F: FnMut(&mut T, &mut Decision) -> ProviderResult<R> + 'static,
    {
        let mut fields = fields.into_iter().peekable();
        let configured = fields.peek().is_some();
        let schema = configured
            .then(|| Schema::from_fields(title, fields))
            .transpose()?;
        self.reserve(id)?;
        if let Some(schema) = schema {
            self.pages.push((id.into(), schema));
        }
        self.options.push(Choice {
            value: id.into(),
            label: title.into(),
        });
        self.operation.alternatives.push(Plugin {
            id: id.into(),
            configured,
            open: Box::new(move |settings, context, session| {
                Ok(Box::new(open(settings, context, session)?))
            }),
        });
        Ok(())
    }

    /// Install the selector and plugin pages into the manager's existing catalog.
    pub fn register(mut self) -> Result<Operation<T, R, S>, SettingsError> {
        let op = self.operation;
        let provider = Field::new(
            "provider",
            "Provider",
            FieldKind::Choice {
                default: op.id.clone(),
                options: self.options,
            },
        );
        self.pages
            .push((op.id.clone(), Schema::from_fields(&op.title, [provider])?));
        op.manager.register_group(self.pages)?;
        Ok(op)
    }
}

/// A call or startup error. The original error is available through
/// `std::error::Error::source`, never copied into the public diagnostic.
#[derive(Debug)]
pub struct Failure {
    pub id: String,
    pub decision: Decision,
    pub violation: Option<&'static str>,
    cause: Error,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Host operation failed in {}", self.id)
    }
}

impl std::error::Error for Failure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

impl Failure {
    /// Return the provider's typed error to an existing application error
    /// handler. Keep provider details out of public diagnostics.
    pub fn into_cause(self) -> Error {
        self.cause
    }

    fn opening(id: &str, logger: &Logger, cause: Error, optional: bool) -> Self {
        let (action, effect) = if optional {
            (
                FailureAction::Degrade,
                "This stream will continue without this optional decorator",
            )
        } else {
            (
                FailureAction::FailOperation,
                "The host must review this operation before using another provider",
            )
        };
        let warning = Warning::new(
            "Could not open a host operation",
            "The selected implementation or its settings could not be initialized",
            effect,
        )
        .for_operation("operation.open", action);
        Self {
            id: id.into(),
            decision: Decision::explained(logger, warning),
            violation: None,
            cause,
        }
    }
}

impl<T: ?Sized, R, S> Operation<T, R, S> {
    /// Select one registered provider for future opens. Use the operation ID
    /// to restore the app's implementation. Refresh after a stale revision.
    pub fn select(&self, revision: u64, provider: &str) -> Result<CatalogEntry, SettingsError> {
        self.manager.save(
            &self.id,
            revision,
            [("provider".into(), provider.into())].into(),
        )
    }
}

impl<T: ?Sized, R> Operation<T, R> {
    /// Adapt an existing function without changing its signature. The closure
    /// may borrow live application state for the duration of this stream.
    pub fn bind<'a, F>(&self, owner: F) -> Result<Active<'a, T, R>, Failure>
    where
        F: FnMut(&mut T) -> ProviderResult<R> + 'a,
    {
        self.bind_for(&(), owner)
    }

    /// Open the selected terminal first, then the decorators from the inside
    /// out. Only the owner factory can borrow host state. A failed selection
    /// is reported to the application without opening another provider.
    pub fn open<'a, F>(
        &self,
        owner: impl FnOnce(&ProviderContext) -> ProviderResult<F>,
    ) -> Result<Active<'a, T, R>, Failure>
    where
        F: FnMut(&mut T, &mut Decision) -> ProviderResult<R> + 'a,
    {
        self.open_for(&(), owner)
    }
}

impl<T: ?Sized, R, S> Operation<T, R, S> {
    /// Adapt an existing function and share session information with the
    /// selected factories. The session value is borrowed only during open.
    pub fn bind_for<'a, F>(&self, session: &S, mut owner: F) -> Result<Active<'a, T, R>, Failure>
    where
        F: FnMut(&mut T) -> ProviderResult<R> + 'a,
    {
        self.open_for(session, |context| {
            let logger = context.logger().clone();
            Ok(
                move |item: &mut T, decision: &mut Decision| match owner(item) {
                    Ok(value) => decision.fulfill(Ok(value)),
                    Err(error) => {
                        *decision = Decision::explained(
                            &logger,
                            Warning::new(
                                "Application operation failed",
                                "The application's provider returned an error",
                                "This item cannot be used. The application chooses how to recover.",
                            )
                            .for_operation("operation.call", FailureAction::FailOperation),
                        );
                        Err(error)
                    }
                },
            )
        })
    }

    /// Freeze the selection, settings and session-specific callbacks together.
    pub fn open_for<'a, F>(
        &self,
        session: &S,
        owner: impl FnOnce(&ProviderContext) -> ProviderResult<F>,
    ) -> Result<Active<'a, T, R>, Failure>
    where
        F: FnMut(&mut T, &mut Decision) -> ProviderResult<R> + 'a,
    {
        self.open_logged(session, owner, diagnostic_logger)
    }

    fn open_logged<'a, F>(
        &self,
        session: &S,
        owner: impl FnOnce(&ProviderContext) -> ProviderResult<F>,
        logger: impl Fn(&str) -> Logger,
    ) -> Result<Active<'a, T, R>, Failure>
    where
        F: FnMut(&mut T, &mut Decision) -> ProviderResult<R> + 'a,
    {
        let page_error = |error: SettingsError| {
            Failure::opening(&self.id, &logger(&self.id), error.into(), false)
        };
        let page = self.manager.snapshot(&self.id).map_err(page_error)?;
        let selected = page.get::<String>("provider").map_err(page_error)?;
        // Resolve configuration before any factory executes. A slow owner
        // initialization or an edit made inside it cannot change this stack.
        let wrappers = self
            .decorators
            .iter()
            .rev()
            .map(|plugin| (plugin, plugin.snapshot(&self.manager, &logger, true)))
            .collect::<Vec<_>>();
        let provider = if selected == self.id {
            Live::start(
                &self.id,
                page.revision,
                logger(&self.id),
                false,
                move |context| Ok(Box::new(owner(context)?) as Box<Provider<'a, T, R>>),
            )?
        } else {
            let plugin = self
                .alternatives
                .iter()
                .find(|p| p.id == selected)
                .ok_or_else(|| page_error(SettingsError::InvalidValue))?;
            let snapshot = plugin.snapshot(&self.manager, &logger, false)?;
            Live::start(
                &plugin.id,
                snapshot.revision,
                logger(&plugin.id),
                false,
                |context| (plugin.open)(&snapshot, context, session),
            )?
        };
        let mut live = Active {
            selected,
            provider: Some(provider),
            revision: page.revision,
            decorators: Vec::new(),
            skipped: Vec::new(),
            delivered: self.delivered,
        };
        for (plugin, saved) in wrappers {
            let snapshot = match saved {
                Ok(snapshot) if snapshot.get::<bool>("enabled") == Ok(true) => snapshot,
                Ok(_) => continue,
                Err(failure) => {
                    live.skipped.push(failure);
                    continue;
                }
            };
            match Live::start(
                &plugin.id,
                snapshot.revision,
                logger(&plugin.id),
                true,
                |context| (plugin.open)(&snapshot, context, session),
            ) {
                Ok(decorator) => live.decorators.push(decorator),
                Err(failure) => live.skipped.push(failure),
            }
        }
        live.decorators.reverse();
        live.skipped.reverse();
        Ok(live)
    }
}

impl<F: ?Sized, S> Plugin<F, S> {
    fn snapshot(
        &self,
        manager: &Manager,
        logger: &impl Fn(&str) -> Logger,
        optional: bool,
    ) -> Result<Snapshot, Failure> {
        if !self.configured {
            return Ok(Snapshot {
                revision: 0,
                values: Default::default(),
            });
        }
        manager
            .snapshot(&self.id)
            .map_err(|error| Failure::opening(&self.id, &logger(&self.id), error.into(), optional))
    }
}

struct Live<F> {
    id: String,
    revision: u64,
    callback: Option<F>,
    scope: ProviderScope,
    trace: Trace,
    retired: bool,
}

impl<F> Live<F> {
    fn start(
        id: &str,
        revision: u64,
        logger: Logger,
        optional: bool,
        factory: impl FnOnce(&ProviderContext) -> ProviderResult<F>,
    ) -> Result<Self, Failure> {
        let scope = ProviderScope::new(logger);
        let context = scope.context();
        let callback = catch_unwind(AssertUnwindSafe(|| factory(&context)))
            .unwrap_or_else(|_| Err("provider factory panicked".into()))
            .map_err(|error| Failure::opening(id, context.logger(), error, optional))?;
        scope.started();
        Ok(Self {
            id: id.into(),
            revision,
            callback: Some(callback),
            scope,
            trace: Trace::bind(id),
            retired: false,
        })
    }
}

impl<F> Drop for Live<F> {
    fn drop(&mut self) {
        self.scope.finish();
        self.scope.drop_owner(self.callback.take());
    }
}

#[cfg(test)]
mod tests;
