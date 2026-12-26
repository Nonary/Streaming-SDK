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

/// Trusted local Windows adapters. A command handoff may invoke the host's
/// process creator once, under the verified interactive user's profile.
#[cfg(windows)]
pub mod windows {
    use crate::{frame_limiter::FrameRate, lifecycle::ProviderContext, logging::Logger};
    use std::{
        io,
        os::windows::io::OwnedHandle,
        sync::{
            Arc, Weak,
            atomic::{AtomicU64, Ordering},
        },
    };

    pub type CreateProcess<'a> = Box<dyn FnOnce(&str, &str) -> io::Result<OwnedHandle> + 'a>;
    #[derive(Clone, Copy)]
    pub struct DesktopLaunch {
        pub handles: fn(&str) -> bool,
        pub launch: fn(&Logger, u32, &str, CreateProcess<'_>) -> io::Result<OwnedHandle>,
    }

    /// Trusted native launcher for the host's fixed, standard-user worker.
    /// The host supplies a fresh local rendezvous ID. No command, password
    /// or client-supplied argument is part of this call. The returned handle
    /// must pin the verified worker until the host attaches its job.
    pub type DesktopWorker = Arc<dyn Fn(&Logger, &str) -> io::Result<OwnedHandle> + Send + Sync>;

    /// Per-pairing bindings for a Windows desktop. Creating a binding must
    /// be side-effect free. Provision resources only on the launch worker.
    /// Input still passes through the host's live permission check.
    #[derive(Clone)]
    pub struct ClientDesktop {
        pub worker: DesktopWorker,
        pub preparation: Arc<dyn crate::session::StreamHooks>,
        pub gamepads: Arc<dyn crate::session::StreamHooks>,
        pub limiter: JobLimiter,
    }

    /// Receives an opaque pairing ID and the saved human-readable label.
    /// The label is untrusted and may change or be shared by other devices.
    pub type ClientDesktopFactory = Arc<dyn Fn(&str, &str) -> ClientDesktop + Send + Sync>;

    /// Distinguish a quick pause/resume from uninterrupted activity even
    /// when both transitions happen between two samples. Only the host writes.
    #[derive(Clone, Default)]
    pub struct Activity(Arc<AtomicU64>);

    impl Activity {
        pub fn set_connected(&self, connected: bool) {
            if connected {
                self.0.fetch_or(1, Ordering::Release);
            } else {
                let n = self.0.load(Ordering::Relaxed);
                self.0.store(n.wrapping_add(n & 1), Ordering::Release);
            }
        }
        pub fn reader(&self) -> ActivityReader {
            ActivityReader(self.0.clone())
        }
    }

    #[derive(Clone)]
    pub struct ActivityReader(Arc<AtomicU64>);

    impl ActivityReader {
        pub fn generation(&self) -> Option<u64> {
            let n = self.0.load(Ordering::Acquire);
            (n & 1 != 0).then_some(n)
        }
    }

    /// A weak reference prevents an idle helper extending the lifetime of
    /// the application's kill-on-close job. Never use global profile fallback.
    pub type JobLimiter = Arc<
        dyn Fn(&ProviderContext, Weak<OwnedHandle>, ActivityReader, FrameRate) -> io::Result<()>
            + Send
            + Sync,
    >;
}
