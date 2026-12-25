use crate::{Enforcement, TargetId, TargetKind};

use super::authority::{AuthorizedRejection, AuthorizedTermination};

pub(super) type Dispatch = (Box<dyn FnOnce(Enforcement) + Send>, Enforcement);

/// Proof that authorization is being opened inside the executor.
pub(super) struct ExecutorKey(());

pub(super) struct NetworkExecutor {
    id: TargetId,
    apply: Option<Box<dyn FnOnce(Enforcement) + Send>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ExecutionError {
    WrongTarget,
    AlreadyEnforced,
}

impl NetworkExecutor {
    pub(super) fn new(id: TargetId, apply: impl FnOnce(Enforcement) + Send + 'static) -> Self {
        Self {
            id,
            apply: Some(Box::new(apply)),
        }
    }

    pub(super) fn id(&self) -> TargetId {
        self.id
    }

    pub(super) fn can_enforce(&self) -> bool {
        self.apply.is_some()
    }

    pub(super) fn reject(
        &mut self,
        authorization: AuthorizedRejection,
    ) -> Result<Dispatch, ExecutionError> {
        self.execute(authorization.consume(ExecutorKey(())), TargetKind::Request)
    }

    pub(super) fn terminate(
        &mut self,
        authorization: AuthorizedTermination,
    ) -> Result<Dispatch, ExecutionError> {
        self.execute(authorization.consume(ExecutorKey(())), TargetKind::Session)
    }

    fn execute(
        &mut self,
        enforcement: Enforcement,
        kind: TargetKind,
    ) -> Result<Dispatch, ExecutionError> {
        if enforcement.target != self.id || self.id.kind() != kind {
            return Err(ExecutionError::WrongTarget);
        }
        let apply = self.apply.take().ok_or(ExecutionError::AlreadyEnforced)?;
        Ok((apply, enforcement))
    }
}
