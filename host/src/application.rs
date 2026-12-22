//! Provider-neutral application lifecycle. The host authorizes the target;
//! the provider owns its backend and reports only its local operation result.
use crate::{lifecycle::CleanupResult, outcome::Decision, stream::ProviderResult};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// An application selected by an already authorized host request. The ID is
/// meaningful to the selected provider, not a command or executable path.
#[derive(Clone)]
pub struct LaunchRequest {
    pub app_id: u32,
    cancelled: Arc<AtomicBool>,
    stopping: Option<Arc<AtomicBool>>,
    attempt_cancelled: Arc<AtomicBool>,
}

impl LaunchRequest {
    pub fn new(app_id: u32, cancelled: Arc<AtomicBool>) -> Self {
        Self {
            app_id,
            cancelled,
            stopping: None,
            attempt_cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_stopping(mut self, stopping: Arc<AtomicBool>) -> Self {
        self.stopping = Some(stopping);
        self
    }

    /// Cancels only this provider attempt, leaving the owning session intact.
    pub fn cancel_attempt(&self) {
        self.attempt_cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
            || self.attempt_cancelled.load(Ordering::Acquire)
            || self
                .stopping
                .as_ref()
                .is_some_and(|stopping| stopping.load(Ordering::Acquire))
    }
}

/// Observed termination of the authorized application. A failed status query
/// returns an error instead of an exit observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplicationExit {
    Success,
    Unsuccessful,
}

/// One instance per launch, called and cleaned up on its owning host thread.
/// A failed launch must retain partially acquired resources for cleanup.
pub trait ApplicationProvider: Send + 'static {
    fn launch(
        &mut self,
        request: &LaunchRequest,
        context: &crate::lifecycle::ProviderContext,
        decision: &mut Decision,
    ) -> ProviderResult<()>;
    /// `false` is normal completion; errors leave stream policy to the host.
    fn running(&mut self, decision: &mut Decision) -> ProviderResult<bool> {
        *decision = Decision::fulfilled();
        Ok(true)
    }
    /// Inspect the launched instance. Providers with an exit status can report
    /// it directly. Older providers retain their normal-completion semantics.
    fn poll_exit(&mut self, decision: &mut Decision) -> ProviderResult<Option<ApplicationExit>> {
        self.running(decision)
            .map(|running| (!running).then_some(ApplicationExit::Success))
    }
    fn cleanup(&mut self) -> CleanupResult;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct LegacyProvider(Result<bool, &'static str>);

    impl ApplicationProvider for LegacyProvider {
        fn launch(
            &mut self,
            _: &LaunchRequest,
            _: &crate::lifecycle::ProviderContext,
            decision: &mut Decision,
        ) -> ProviderResult<()> {
            decision.fulfill(());
            Ok(())
        }

        fn running(&mut self, decision: &mut Decision) -> ProviderResult<bool> {
            use crate::logging::{FailureAction, Logger, Warning};
            match self.0 {
                Ok(running) => Ok(decision.fulfill(running)),
                Err(message) => {
                    *decision = Decision::explained(
                        &Logger::new(|_| Ok(())),
                        Warning::new(
                            "Application status unavailable",
                            message,
                            "The host may retry the status query",
                        )
                        .for_operation("application.running", FailureAction::FailOperation),
                    );
                    Err(std::io::Error::other(message).into())
                }
            }
        }

        fn cleanup(&mut self) -> CleanupResult {
            Ok(())
        }
    }

    #[test]
    fn legacy_running_maps_to_exit_and_preserves_decision_and_error() {
        for (running, expected) in [(true, None), (false, Some(ApplicationExit::Success))] {
            let mut decision = Decision::default();
            assert_eq!(
                LegacyProvider(Ok(running))
                    .poll_exit(&mut decision)
                    .unwrap(),
                expected
            );
            assert_eq!(decision, Decision::fulfilled());
        }
        let mut decision = Decision::default();
        let error = LegacyProvider(Err("status failed"))
            .poll_exit(&mut decision)
            .unwrap_err();
        assert_eq!(error.to_string(), "status failed");
        assert_eq!(decision.explanation().unwrap().reason, "status failed");
        assert!(decision.check_result(false).is_ok());
    }
}
