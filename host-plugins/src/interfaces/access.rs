//! Outbound calls by serving workers. Publish the complete graph atomically
//! after all mandatory layers have been reserved. A worker controls neither
//! its grant set nor its caller identity.
use super::{Access, Backend, Grant, Routes, SessionInterfaces, WorkerMedia};
use crate::{Error, PluginSettings, VerifiedModule, module::linux::Resources};
use std::sync::{Arc, OnceLock, Weak};
use vibeshine::stream_layers::{LayerError, ServiceLayer};
use vibeshine_sdk::interfaces::{Descriptor, InterfaceError, ReportedCall, Requirement, Services};
use vibeshine_sdk::{
    interfaces::worker::{Invocation, Router},
    lifecycle::ProviderContext,
    logging::Logger,
    stream::ProviderResult,
};

/// Extra capabilities of a specific signed provider or layer. All default off.
/// These are independent of the original consumer's grants and of forwarding.
#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkerAccess {
    pub grants: Vec<Grant>,
    pub private_state: bool,
}

pub(super) fn validate(grants: &[Grant]) -> Result<(), Error> {
    for grant in grants {
        Requirement::new(&grant.interface, grant.major, 0).validate_call(&grant.operation, "")?;
    }
    Ok(())
}

// The registry owns the workers. Their broker threads only hold weak links to
// this publication, even when two workers can call each other.
pub(super) type Published = Arc<OnceLock<Arc<Routes>>>;

impl SessionInterfaces {
    pub(super) fn configuring(&mut self) -> Result<&mut Routes, Error> {
        Arc::get_mut(&mut self.routes).ok_or_else(|| "The active worker graph is pinned".into())
    }

    /// Enable nested calls only after the operator's entire graph is ready.
    /// A session using nested calls cannot change its routes after activation.
    /// Ordinary consumer dispatch activates it automatically.
    pub fn activate(&self) {
        if Arc::weak_count(&self.published) != 0 {
            self.published.get_or_init(|| self.routes.clone());
        }
    }

    pub(super) fn resources_with_access<'a>(
        &self,
        module: &VerifiedModule,
        media: &'a WorkerMedia,
        access: &WorkerAccess,
    ) -> Result<Resources<'a>, Error> {
        validate(&access.grants)?;
        let mut resources = self.resources(module, media);
        if access.private_state {
            let db = self
                .settings
                .as_ref()
                .map(PluginSettings::database)
                .ok_or("A private state grant requires a session database")?;
            resources.state = Some(Arc::new(db.worker_store(module)));
        }
        if !access.grants.is_empty() {
            resources.services = Some(self.dependencies(module.owner(), &access.grants));
        }
        Ok(resources)
    }

    fn dependencies(&self, owner: &str, grants: &[Grant]) -> Arc<dyn Services> {
        Arc::new(Dependencies {
            published: Arc::downgrade(&self.published),
            caller: owner.into(),
            grants: grants.to_vec(),
        })
    }

    /// Install a trusted, thread-affine Rust provider behind the same grants,
    /// layer stack, hooks and typed methods as a signed worker. The factory
    /// executes on its own supervised thread. Capture the supplied service
    /// handle for outbound calls after activation. Use the provider context
    /// to claim resources and register releases during initialization.
    pub fn register_builtin(
        &mut self,
        owner: &str,
        interface: &str,
        major: u16,
        grants: &[Grant],
        init: impl FnOnce(&ProviderContext, Arc<dyn Services>) -> ProviderResult<Router<'static>>
        + Send
        + 'static,
    ) -> Result<(), Error> {
        crate::module::validate_id(owner)?;
        validate(grants)?;
        self.check_registration(interface, major)?;
        let owner = format!("builtin:{owner}");
        let services = self.dependencies(&owner, grants);
        let logger = crate::diagnostic_logger(&owner);
        let layer =
            InterfaceLayer::start_with_context(&logger, move |context| init(context, services))?;
        let descriptor = layer.descriptor.clone();
        self.insert_provider(
            interface,
            major,
            owner,
            descriptor,
            Backend::Builtin(Box::new(layer)),
        )
    }
}

/// The module-state adapter owns protocol types and validation. The base
/// service supervisor never needs a JSON or worker transport dependency.
pub(super) struct InterfaceLayer {
    descriptor: Descriptor,
    calls: ServiceLayer<Invocation, ReportedCall<String>>,
}

impl InterfaceLayer {
    fn start_with_context(
        logger: &Logger,
        init: impl FnOnce(&ProviderContext) -> ProviderResult<Router<'static>> + Send + 'static,
    ) -> Result<Self, LayerError> {
        let (announce, descriptor) = std::sync::mpsc::channel();
        let calls = ServiceLayer::start_with_context(logger, move |context| {
            let mut router = init(&context)?;
            router.descriptor().validate()?;
            announce.send(router.descriptor().clone())?;
            Ok(move |request| router.dispatch_reported(request, &context))
        })?;
        Ok(Self {
            descriptor: descriptor.try_recv().map_err(|_| LayerError::Interrupted)?,
            calls,
        })
    }

    pub(super) fn invoke(
        &self,
        request: Invocation,
        deadline: std::time::Instant,
    ) -> ReportedCall<String> {
        self.calls
            .invoke(request, deadline)
            .map_err(|error| match error {
                LayerError::Busy(_) => InterfaceError::Busy,
                _ => InterfaceError::Unavailable,
            })?
    }
}

struct Dependencies {
    published: Weak<OnceLock<Arc<Routes>>>,
    caller: String,
    grants: Vec<Grant>,
}

impl Dependencies {
    fn with_routes<T>(
        &self,
        call: impl FnOnce(Access<'_>) -> Result<T, InterfaceError>,
    ) -> Result<T, InterfaceError> {
        let routes = self
            .published
            .upgrade()
            .and_then(|p| p.get().cloned())
            .ok_or(InterfaceError::Unavailable)?;
        call(Access {
            request_deadline: None,
            routes: &routes,
            caller: &self.caller,
            grants: &self.grants,
        })
    }
}

impl Services for Dependencies {
    fn resolve(&self, interface: &Requirement) -> Result<Descriptor, InterfaceError> {
        self.with_routes(|access| access.resolve(interface))
    }

    fn invoke(
        &self,
        interface: &Requirement,
        operation: &str,
        payload: &str,
    ) -> Result<String, InterfaceError> {
        self.invoke_reported(interface, operation, payload)?.result
    }

    fn invoke_reported(
        &self,
        interface: &Requirement,
        operation: &str,
        payload: &str,
    ) -> ReportedCall<String> {
        self.with_routes(|access| access.invoke_reported(interface, operation, payload))
    }
}

#[cfg(test)]
#[path = "builtin_tests.rs"]
mod tests;
