//! Author-side conformance tests. Wire the fixture into a real layer factory,
//! operation and retirement path, then run the same failure matrix on that adapter.
use super::{CleanupFailure, LifecycleState, ProviderContext, ProviderStop, ResourceReuse};
use crate::logging::{Diagnostic, Logger};
use std::io;
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub enum Scenario {
    None,
    Prepare,
    Start,
    Operation,
    Cleanup,
    OperationAndCleanup,
    Stall,
    StartAndStall,
    PrepareAndStall,
    CleanupStall,
    CleanupPanic,
    OperationAndCleanupPanic,
}

impl Scenario {
    /// Every adapter runs the same cases, including layers whose phases are no-ops.
    pub const ALL: [Self; 12] = [
        Self::None,
        Self::Prepare,
        Self::Start,
        Self::Operation,
        Self::Cleanup,
        Self::OperationAndCleanup,
        Self::Stall,
        Self::StartAndStall,
        Self::PrepareAndStall,
        Self::CleanupStall,
        Self::CleanupPanic,
        Self::OperationAndCleanupPanic,
    ];

    pub fn preparation_fails(self) -> bool {
        matches!(self, Self::Prepare | Self::PrepareAndStall)
    }

    pub fn start_fails(self) -> bool {
        matches!(self, Self::Start | Self::StartAndStall)
    }

    pub fn cleanup_stalls(self) -> bool {
        matches!(
            self,
            Self::Stall | Self::StartAndStall | Self::PrepareAndStall | Self::CleanupStall
        )
    }

    pub fn operation_fails(self) -> bool {
        matches!(
            self,
            Self::Operation
                | Self::OperationAndCleanup
                | Self::Stall
                | Self::OperationAndCleanupPanic
        )
    }

    pub fn cleanup_fails(self) -> bool {
        matches!(self, Self::Cleanup | Self::OperationAndCleanup)
    }

    pub fn cleanup_panics(self) -> bool {
        matches!(self, Self::CleanupPanic | Self::OperationAndCleanupPanic)
    }
}

/// Run each isolated/native fixture and immediately repeat with a healthy
/// instance. The adapter checks its typed failures and release evidence, then
/// returns whether the original operation completed.
pub fn verify_attempts(mut attempt: impl FnMut(Scenario) -> bool) {
    for scenario in Scenario::ALL {
        let expected =
            !scenario.preparation_fails() && !scenario.start_fails() && !scenario.operation_fails();
        assert_eq!(
            attempt(scenario),
            expected,
            "original result for {scenario:?}"
        );
        assert!(attempt(Scenario::None), "healthy retry after {scenario:?}");
    }
}

const LIMIT: Duration = Duration::from_secs(4);
const PREPARE: &str = "fixture preparation failed after acquisition";
const START: &str = "fixture start failed";
const OPERATION: &str = "fixture operation failed";
const RELEASE: &str = "fixture release failed";

#[derive(Default)]
struct Observed {
    owner: Option<ProviderStop>,
    prepared: bool,
    started: bool,
    operated: bool,
    releasing: bool,
    independent_cleanup: usize,
    resume: bool,
    cleanup_hook: bool,
    provider_cleanup: usize,
    warnings: Vec<crate::logging::Warning>,
}

/// Clone this control into a provider or wrapper. Its faulting release is
/// registered before any injected initialization error can leave the factory.
#[derive(Clone)]
pub struct Fixture {
    fault: Scenario,
    reuse: ResourceReuse,
    observed: Arc<(Mutex<Observed>, Condvar)>,
}

impl Fixture {
    fn new(fault: Scenario, reuse: ResourceReuse) -> Self {
        Self {
            fault,
            reuse,
            observed: Arc::default(),
        }
    }

    pub fn logger(&self) -> Logger {
        let observed = self.observed.clone();
        Logger::with_diagnostics(move |record| {
            if let Diagnostic::Warning(warning) = record {
                observed.0.lock().unwrap().warnings.push(warning.clone());
                observed.1.notify_all();
            }
            // A failing log destination must leave the caller's result intact.
            Err(io::Error::other("fixture diagnostic sink unavailable"))
        })
    }

    fn fail(&self, cause: &'static str) -> io::Error {
        let _ = self.logger().log_warning(
            "Fixture could not complete the attempt",
            cause,
            "The host receives the original failure and can assess another attempt.",
        );
        io::Error::other(cause)
    }

    pub fn prepare(&self, ctx: &ProviderContext) -> io::Result<()> {
        self.prepare_inner(ctx, false)
    }

    /// Use the provider's real cleanup hook for successful factories. Failed
    /// factories still roll back their partial acquisition through the scope.
    pub fn prepare_with_cleanup_hook(&self, ctx: &ProviderContext) -> io::Result<()> {
        self.prepare_inner(ctx, true)
    }

    fn prepare_inner(&self, ctx: &ProviderContext, cleanup_hook: bool) -> io::Result<()> {
        ctx.reserve(self.reuse.clone()).map_err(io::Error::other)?;
        {
            let mut state = self.observed.0.lock().unwrap();
            state.owner = Some(ctx.local.stop.clone());
            state.prepared = true;
            state.cleanup_hook = cleanup_hook;
        }
        let observed = self.observed.clone();
        ctx.defer_cleanup(move || {
            observed.0.lock().unwrap().independent_cleanup += 1;
            observed.1.notify_all();
            Ok(())
        });
        let fixture = self.clone();
        ctx.defer_cleanup(move || {
            let state = fixture.observed.0.lock().unwrap();
            if cleanup_hook && state.started && !fixture.fault.start_fails() {
                return Ok(());
            }
            drop(state);
            fixture.release()
        });
        if self.fault.preparation_fails() {
            return Err(self.fail(PREPARE));
        }
        Ok(())
    }

    pub fn cleanup(&self) -> super::CleanupResult {
        self.observed.0.lock().unwrap().provider_cleanup += 1;
        self.release()
    }

    fn release(&self) -> super::CleanupResult {
        let (lock, wake) = &*self.observed;
        let mut state = lock.lock().unwrap();
        state.releasing = true;
        wake.notify_all();
        if self.fault.cleanup_stalls() {
            let (resumed, timed) = wake
                .wait_timeout_while(state, LIMIT, |s| !s.resume)
                .unwrap();
            assert!(!timed.timed_out(), "host waited for the stalled finalizer");
            state = resumed;
        }
        // Do not poison the evidence mutex when testing a provider panic.
        drop(state);
        assert!(!self.fault.cleanup_panics(), "fixture cleanup panicked");
        if self.fault.cleanup_fails() {
            return Err(CleanupFailure::new(RELEASE).with_audit_id(741));
        }
        Ok(())
    }

    pub fn start(&self) -> io::Result<()> {
        self.observed.0.lock().unwrap().started = true;
        if self.fault.start_fails() {
            return Err(self.fail(START));
        }
        Ok(())
    }

    pub fn operate(&self) -> io::Result<()> {
        self.observed.0.lock().unwrap().operated = true;
        if self.fault.operation_fails() {
            return Err(self.fail(OPERATION));
        }
        Ok(())
    }

    // A detached worker can finish every cleanup callback before dropping
    // its backend. Only the scope's final transition confirms that the
    // backend, its destructors and the resource claims have all retired.
    fn wait_for_retirement(&self) {
        let owner = self
            .observed
            .0
            .lock()
            .unwrap()
            .owner
            .clone()
            .expect("prepared provider");
        let end = Instant::now() + LIMIT;
        while owner.state() != LifecycleState::Finished {
            assert!(
                Instant::now() < end,
                "provider did not retire after {:?}",
                self.fault
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn wait(&self, predicate: impl Fn(&Observed) -> bool) {
        let (lock, wake) = &*self.observed;
        let (state, _) = wake
            .wait_timeout_while(lock.lock().unwrap(), LIMIT, |s| !predicate(s))
            .unwrap();
        assert!(
            predicate(&state),
            "missing lifecycle evidence for {:?}",
            self.fault
        );
    }
}

/// Execute through normal preparation, start, operation and bounded retirement.
/// The adapter returns the original local operation error, including through
/// any host error chain. Returning from it must close that instance's intake.
pub fn verify(budget: Duration, mut attempt: impl FnMut(Fixture) -> Result<(), String>) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    for fault in Scenario::ALL {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let reuse = ResourceReuse::AfterRelease(format!("lifecycle-contract-{id}"));
        let fixture = Fixture::new(fault, reuse.clone());
        let started = Instant::now();
        let result = attempt(fixture.clone());
        if fault.cleanup_stalls() {
            assert!(
                started.elapsed() < budget,
                "retiring provider exceeded host wait"
            );
        }
        let expected = match fault {
            Scenario::None
            | Scenario::Cleanup
            | Scenario::CleanupStall
            | Scenario::CleanupPanic => None,
            Scenario::Prepare | Scenario::PrepareAndStall => Some(PREPARE),
            Scenario::Start | Scenario::StartAndStall => Some(START),
            _ => Some(OPERATION),
        };
        match expected {
            Some(cause) => {
                let error = result.unwrap_err();
                assert!(error.contains(cause), "lost {cause}: {error}");
                fixture.wait(|s| s.warnings.iter().any(|w| w.reason == cause));
            }
            None => result.unwrap(),
        }
        fixture.wait(|s| s.releasing);
        {
            let state = fixture.observed.0.lock().unwrap();
            assert!(state.prepared);
            assert_eq!(state.started, !fault.preparation_fails());
            assert_eq!(
                state.operated,
                !fault.preparation_fails() && !fault.start_fails()
            );
            if state.cleanup_hook {
                assert_eq!(
                    state.provider_cleanup,
                    usize::from(state.started && !fault.start_fails())
                );
            }
        }
        if fault.cleanup_fails() || fault.cleanup_panics() || fault.cleanup_stalls() {
            let retry = Fixture::new(Scenario::None, reuse.clone());
            let error = attempt(retry.clone()).unwrap_err();
            assert!(
                !retry.observed.0.lock().unwrap().prepared,
                "unsafe reacquisition: {error}"
            );
            retry.wait(|s| {
                s.warnings
                    .iter()
                    .any(|w| w.warning == "Could not reuse a provider resource")
            });
            let fallback = Fixture::new(Scenario::None, ResourceReuse::Independent);
            attempt(fallback.clone()).unwrap();
            fallback.wait(|s| s.independent_cleanup == 1);
            if fault.cleanup_stalls() {
                fixture.wait(|s| s.warnings.iter().any(|w| w.operation == "provider.cleanup"));
                fixture.observed.0.lock().unwrap().resume = true;
                fixture.observed.1.notify_all();
            } else if fault.cleanup_fails() {
                fixture.wait(|s| {
                    s.warnings
                        .iter()
                        .any(|w| w.reason == RELEASE && w.audit_id == Some(741))
                });
            } else {
                fixture.wait(|s| {
                    s.warnings
                        .iter()
                        .any(|w| w.reason == "The provider cleanup hook panicked")
                });
            }
        }
        fixture.wait(|s| s.independent_cleanup == 1);
        if !fault.cleanup_fails() && !fault.cleanup_panics() {
            fixture.wait_for_retirement();
            let retry = Fixture::new(Scenario::None, reuse);
            attempt(retry.clone())
                .unwrap_or_else(|error| panic!("healthy retry after {fault:?} failed: {error}"));
            retry.wait(|s| s.operated && s.independent_cleanup == 1);
            retry.wait_for_retirement();
        }
    }
}

#[cfg(test)]
#[test]
fn cleanup_completion_precedes_release_of_a_detached_owner() {
    use super::ProviderScope;
    use std::sync::mpsc;

    let resource = ResourceReuse::AfterRelease("test-detached-owner".into());
    let fixture = Fixture::new(Scenario::None, resource.clone());
    let mut scope = ProviderScope::new(fixture.logger());
    fixture.prepare(&scope.context()).unwrap();
    scope.started();
    scope.finish();
    fixture.wait(|s| s.independent_cleanup == 1);
    assert!(matches!(
        resource.clone().claim(&fixture.logger()),
        Err(super::ReuseBlocked::Owned)
    ));
    std::thread::scope(|threads| {
        let (done, finished) = mpsc::channel();
        let observer = fixture.clone();
        threads.spawn(move || {
            observer.wait_for_retirement();
            done.send(()).unwrap();
        });
        assert_eq!(
            finished.recv_timeout(Duration::from_millis(20)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        drop(scope);
        finished.recv_timeout(LIMIT).unwrap();
    });
    resource.claim(&fixture.logger()).unwrap().confirm_release();
}
