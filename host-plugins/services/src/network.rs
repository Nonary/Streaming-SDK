mod authority;
mod executor;

pub(super) use authority::DecisionAuthority;
use executor::NetworkExecutor;

use crate::{Enforcement, TargetId};

pub(super) struct Target(NetworkExecutor);

impl Target {
    pub(super) fn new(id: TargetId, enforce: impl FnOnce(Enforcement) + Send + 'static) -> Self {
        Self(NetworkExecutor::new(id, enforce))
    }

    pub(super) fn id(&self) -> TargetId {
        self.0.id()
    }
}
