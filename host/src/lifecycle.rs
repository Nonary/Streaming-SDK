//! One provider instance owns one scope. Its ordinary callbacks run on its
//! layer thread. Helpers receive owned work and cooperative cancellation only.
#[cfg(any(test, feature = "lifecycle-tests"))]
pub mod contract;
mod reuse;
pub use reuse::{ResourceClaim, ResourceReuse, ReuseBlocked};

use crate::logging::{FailureAction, Logger, Warning};
use std::cell::RefCell;
use std::io;
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle, Thread};

/// A log-safe explanation from a cleanup hook. Preserve the original audit
/// ID when reporting the cleanup of an audited operation.
#[derive(Debug)]
pub struct CleanupFailure {
    reason: String,
    audit_id: Option<u64>,
}

impl CleanupFailure {
    pub fn new(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        let reason = if reason.trim().is_empty()
            || reason.len() > 200
            || reason
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            "The provider supplied no log-safe cleanup reason".into()
        } else {
            reason
        };
        Self {
            reason,
            audit_id: None,
        }
    }

    pub fn with_audit_id(mut self, id: u64) -> Self {
        self.audit_id = Some(id);
        self
    }

    /// Diagnostics are best effort. A failing sink cannot change a stream outcome.
    pub fn warn(&self, logger: &Logger, what: &'static str, outcome: &'static str) {
        let warning = self.warning(what, outcome);
        let _ = catch_unwind(AssertUnwindSafe(|| logger.record_warning(warning)));
    }

    fn warning(&self, what: &'static str, outcome: &'static str) -> Warning {
        let mut warning = Warning::new(what, &self.reason, outcome)
            .for_operation("provider.cleanup", FailureAction::Degrade);
        warning.audit_id = self.audit_id;
        warning
    }
}

pub type CleanupResult = Result<(), CleanupFailure>;

/// How the host obtained a usable route, relative to the original failed
/// attempt. An error preserves the adapter's local failure or policy receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryRoute {
    SameInstance,
    NewInstance,
    Fallback,
}
pub type RecoveryResult<E> = Result<RecoveryRoute, E>;

#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Progress of the provider scope, independent of the original operation result
/// and of the eligibility of any particular shared resource.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LifecycleState {
    #[default]
    Preparing,
    Running,
    Retiring,
    Finished,
}

/// Host handle for closing helper intake from the lifecycle caller. The
/// registry lock only protects thread handles. No plugin code runs under it.
#[derive(Clone, Default)]
pub struct ProviderStop {
    cancel: Cancellation,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
    state: Arc<Mutex<LifecycleState>>,
    release_failed: Arc<AtomicBool>,
}

impl ProviderStop {
    pub fn state(&self) -> LifecycleState {
        *self.state.lock().unwrap()
    }

    pub fn cancel(&self) {
        let mut state = self.state.lock().unwrap();
        if *state != LifecycleState::Finished {
            *state = LifecycleState::Retiring;
        }
        drop(state);
        self.cancel.0.store(true, Ordering::Release);
        for worker in self.workers.lock().unwrap().iter() {
            worker.thread().unpark();
        }
    }
}

type Step = Box<dyn FnOnce() -> CleanupResult>;
struct Local {
    steps: RefCell<Option<Vec<Step>>>,
    claims: RefCell<Vec<ResourceClaim>>,
    cleanup_warnings: Arc<Mutex<Option<CleanupWarnings>>>,
    logger: Logger,
    stop: ProviderStop,
}

/// Created on the provider thread, including for partial initialization. The
/// host supervises that thread or process and bounds its wait for retirement.
pub struct ProviderScope {
    local: Rc<Local>,
}

impl ProviderScope {
    pub fn new(logger: Logger) -> Self {
        Self {
            local: Rc::new(Local {
                steps: RefCell::new(Some(Vec::new())),
                claims: RefCell::default(),
                cleanup_warnings: Default::default(),
                logger,
                stop: ProviderStop::default(),
            }),
        }
    }

    /// Call after successful initialization and before accepting ordinary work.
    /// Cancellation during a slow start is irreversible for this attempt.
    pub fn started(&self) {
        let mut state = self.local.stop.state.lock().unwrap();
        if *state == LifecycleState::Preparing {
            *state = LifecycleState::Running;
        }
    }

    pub fn context(&self) -> ProviderContext {
        ProviderContext {
            local: self.local.clone(),
        }
    }

    pub fn stop_handle(&self) -> ProviderStop {
        self.local.stop.clone()
    }

    /// Run on the owner thread. Join helpers, call the backend's cleanup hook,
    /// then unwind acquisitions in reverse order. Each step is warning-only.
    pub fn finish_with(&mut self, hook: impl FnOnce() -> CleanupResult) {
        let local = &self.local;
        let Some(steps) = local.steps.borrow_mut().take() else {
            return;
        };
        local.stop.cancel();
        let workers = std::mem::take(&mut *local.stop.workers.lock().unwrap());
        join_helpers(workers, &local.stop.release_failed, |failure| {
            warn_cleanup(local, failure, "Could not finish helper cleanup")
        });
        run_cleanup(local, hook);
        for step in steps.into_iter().rev() {
            run_cleanup(local, step);
        }
        drop(local.cleanup_warnings.lock().unwrap().take());
    }

    /// Drop a provider with panic containment while its claims are still held.
    pub fn drop_owner<T>(&self, owner: T) {
        if catch_unwind(AssertUnwindSafe(|| drop(owner))).is_err() {
            self.local
                .stop
                .release_failed
                .store(true, Ordering::Release);
            warn_cleanup(
                &self.local,
                CleanupFailure::new("A resource destructor panicked"),
                "Provider resources could not be fully released",
            );
        }
    }

    pub fn finish(&mut self) {
        self.finish_with(|| Ok(()));
    }

    /// A failed release only prevents reusing this worker. The completed
    /// operation keeps its original result, and Drop still owns the claims.
    #[cfg(all(feature = "worker", target_os = "linux"))]
    pub(crate) fn finish_for_handoff(mut self) -> bool {
        self.finish();
        !self.local.stop.release_failed.load(Ordering::Acquire)
    }
}

fn join_helpers(
    workers: Vec<JoinHandle<()>>,
    release_failed: &AtomicBool,
    mut report: impl FnMut(CleanupFailure),
) {
    for worker in workers {
        if worker.join().is_err() {
            release_failed.store(true, Ordering::Release);
            report(CleanupFailure::new("A helper panicked during thread exit"));
        }
    }
}

fn run_cleanup(local: &Local, hook: impl FnOnce() -> CleanupResult) {
    let result = catch_unwind(AssertUnwindSafe(hook))
        .unwrap_or_else(|_| Err(CleanupFailure::new("The provider cleanup hook panicked")));
    if let Err(failure) = result {
        local.stop.release_failed.store(true, Ordering::Release);
        warn_cleanup(local, failure, "Provider cleanup failed");
    }
}

// Owner and helpers share one lazy forwarder. A blocked sink cannot hold a
// helper join or later release steps. Healthy sinks flush before worker exit.
struct CleanupWarnings {
    pending: Option<SyncSender<Warning>>,
    flushed: mpsc::Receiver<()>,
}

impl CleanupWarnings {
    fn new(logger: Logger) -> Self {
        let (send, receive) = mpsc::sync_channel(64);
        let (done, flushed) = mpsc::channel();
        let pending = thread::Builder::new()
            .name("vibe-cleanup-log".into())
            .spawn(move || {
                for warning in receive {
                    let _ = logger.record_warning(warning);
                }
                let _ = done.send(());
            })
            .ok()
            .map(|_| send);
        Self { pending, flushed }
    }

    fn enqueue(queue: &Mutex<Option<Self>>, logger: &Logger, warning: Warning) {
        let mut queue = queue.lock().unwrap();
        let warnings = queue.get_or_insert_with(|| Self::new(logger.clone()));
        if let Some(sender) = &warnings.pending {
            let _ = sender.try_send(warning);
        }
    }
}

impl Drop for CleanupWarnings {
    fn drop(&mut self) {
        self.pending.take();
        let _ = self
            .flushed
            .recv_timeout(std::time::Duration::from_millis(25));
    }
}

fn warn_cleanup(local: &Local, failure: CleanupFailure, what: &'static str) {
    let warning = failure.warning(
        what,
        "The host continues teardown and may start another provider.",
    );
    CleanupWarnings::enqueue(&local.cleanup_warnings, &local.logger, warning);
}

impl Drop for ProviderScope {
    fn drop(&mut self) {
        self.finish();
        drop(self.local.cleanup_warnings.lock().unwrap().take());
        let clean = !thread::panicking() && !self.local.stop.release_failed.load(Ordering::Acquire);
        for claim in self.local.claims.take() {
            if clean {
                claim.confirm_release();
            }
        }
        *self.local.stop.state.lock().unwrap() = LifecycleState::Finished;
    }
}

/// Capability for one layer thread. Only the helper mailbox, its owned work,
/// and the read-only cancellation token need to cross thread boundaries.
#[derive(Clone)]
pub struct ProviderContext {
    local: Rc<Local>,
}

impl ProviderContext {
    /// Reserve a resource before acquisition. The owning scope must outlive
    /// its backend and destructors. Failed cleanup leaves this resource fenced.
    /// Independently releasable resources can use individual ResourceClaims.
    pub fn reserve(&self, reuse: ResourceReuse) -> Result<(), ReuseBlocked> {
        if self.cancellation().is_cancelled() {
            let _ = self.logger().log_warning(
                "Could not acquire a provider resource",
                "The provider is retiring",
                "This instance skips the acquisition.",
            );
            return Err(ReuseBlocked::Owned);
        }
        if reuse != ResourceReuse::Independent {
            let claim = reuse.claim(self.logger())?;
            self.local.claims.borrow_mut().push(claim);
        }
        Ok(())
    }

    /// The diagnostic sink bound to this provider by the host.
    pub fn logger(&self) -> &Logger {
        &self.local.logger
    }

    pub fn cancellation(&self) -> Cancellation {
        self.local.stop.cancel.clone()
    }

    /// Register release immediately after acquisition, including during init.
    /// Steps may own thread-affine resources. A step registered during cleanup
    /// runs immediately on the same thread.
    pub fn defer_cleanup(&self, step: impl FnOnce() -> CleanupResult + 'static) {
        if let Some(steps) = self.local.steps.borrow_mut().as_mut() {
            steps.push(Box::new(step));
            return;
        }
        run_cleanup(&self.local, step);
    }

    /// Run optional independent work in FIFO order. Capacity counts queued
    /// items in addition to the running job. Work must own its resources and
    /// check cancellation around bounded I/O. Unstarted jobs expire on stop.
    pub fn spawn_helper<T: Send + 'static>(
        &self,
        capacity: NonZeroUsize,
        mut work: impl FnMut(T, &Cancellation) + Send + 'static,
    ) -> io::Result<Helper<T>> {
        let cancel = self.cancellation();
        if cancel.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "provider is stopping",
            ));
        }
        let (send, queue) = mpsc::sync_channel(capacity.get());
        let token = cancel.clone();
        let retiring = cancel.clone();
        let release_failed = self.local.stop.release_failed.clone();
        let warnings = self.local.cleanup_warnings.clone();
        let logger = self.local.logger.clone();
        let (handoff, previous) = mpsc::channel();
        let run = move || {
            let result = catch_unwind(AssertUnwindSafe(move || {
                while !token.is_cancelled() {
                    match queue.try_recv() {
                        Ok(item) => work(item, &token),
                        Err(TryRecvError::Empty) => thread::park(),
                        Err(TryRecvError::Disconnected) => break,
                    }
                }
            }));
            if result.is_err() {
                release_failed.store(true, Ordering::Release);
                let warning = if retiring.is_cancelled() {
                    CleanupFailure::new("A helper panicked while releasing its work").warning(
                        "Helper cleanup failed",
                        "The layer continues releasing the provider.",
                    )
                } else {
                    Warning::new(
                        "A provider helper stopped",
                        "The helper callback or its destructor panicked",
                        "Remaining jobs on this helper are discarded. The layer can continue.",
                    )
                    .for_operation("provider.helper", FailureAction::Degrade)
                };
                CleanupWarnings::enqueue(&warnings, &logger, warning);
            }
            // Join completed predecessors off the layer thread. Their OS thread-local
            // destructors can still be running after JoinHandle::is_finished is true.
            if let Ok(handles) = previous.recv() {
                join_helpers(handles, &release_failed, |failure| {
                    let warning = failure.warning(
                        "Could not finish helper cleanup",
                        "The layer continues releasing the provider.",
                    );
                    CleanupWarnings::enqueue(&warnings, &logger, warning);
                });
            }
        };
        let worker = thread::Builder::new()
            .name("vibe-helper".into())
            .spawn(run)?;
        let thread = worker.thread().clone();
        let mut workers = self.local.stop.workers.lock().unwrap();
        let completed = workers
            .extract_if(.., |worker| worker.is_finished())
            .collect();
        workers.push(worker);
        drop(workers);
        let _ = handoff.send(completed);
        if cancel.is_cancelled() {
            thread.unpark();
        }
        Ok(Helper {
            send: Some(send),
            thread,
            cancel,
        })
    }
}

/// Nonblocking producer. A rejected submission returns the original item.
pub struct Helper<T> {
    send: Option<SyncSender<T>>,
    thread: Thread,
    cancel: Cancellation,
}

impl<T> Helper<T> {
    pub fn try_send(&self, item: T) -> Result<(), TrySendError<T>> {
        if self.cancel.is_cancelled() {
            return Err(TrySendError::Disconnected(item));
        }
        self.send.as_ref().unwrap().try_send(item)?;
        self.thread.unpark();
        Ok(())
    }
}

impl<T> Drop for Helper<T> {
    fn drop(&mut self) {
        self.send.take();
        self.thread.unpark();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn stalled_helper_panic_diagnostic_cannot_prevent_owner_cleanup() {
        use std::time::Duration;
        for during_stop in [false, true] {
            let (seen, warning) = mpsc::channel();
            let (release, gate) = mpsc::channel();
            let gate = Mutex::new(gate);
            let logger = Logger::with_diagnostics(move |event| {
                if let crate::logging::Diagnostic::Warning(w) = event {
                    let _ = seen.send(w.operation.clone());
                    let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(4));
                }
                Err(io::ErrorKind::BrokenPipe.into())
            });
            let (finished, cleanup) = mpsc::channel();
            let owner = thread::spawn(move || {
                let mut scope = ProviderScope::new(logger);
                let (started, running) = mpsc::channel();
                let helper = scope
                    .context()
                    .spawn_helper(NonZeroUsize::MIN, move |(), cancel| {
                        started.send(()).unwrap();
                        if during_stop {
                            while !cancel.is_cancelled() {
                                thread::park_timeout(Duration::from_millis(10));
                            }
                        }
                        panic!("helper failed");
                    })
                    .unwrap();
                scope.started();
                helper.try_send(()).unwrap();
                running.recv_timeout(Duration::from_secs(1)).unwrap();
                if during_stop {
                    scope.stop_handle().cancel();
                }
                let operation = warning.recv_timeout(Duration::from_secs(1)).unwrap();
                scope.finish_with(|| {
                    finished.send(operation).unwrap();
                    Ok(())
                });
                assert!(scope.local.stop.release_failed.load(Ordering::Acquire));
            });
            let result = cleanup.recv_timeout(Duration::from_secs(2));
            let _ = release.send(());
            owner.join().unwrap();
            assert_eq!(
                result.unwrap(),
                if during_stop {
                    "provider.cleanup"
                } else {
                    "provider.helper"
                }
            );
        }
    }

    #[test]
    fn failed_release_is_reported_while_other_steps_and_the_sink_can_still_be_running() {
        use std::time::Duration;
        let (seen, delivered) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let gate = Mutex::new(gate);
        let logger = Logger::with_diagnostics(move |event| {
            assert!(
                matches!(event, crate::logging::Diagnostic::Warning(w) if w.audit_id == Some(72))
            );
            seen.send(()).unwrap();
            gate.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            Err(io::Error::other("sink unavailable"))
        });
        let mut scope = ProviderScope::new(logger);
        let independent = Rc::new(Cell::new(false));
        let checked = independent.clone();
        scope.context().defer_cleanup(move || {
            delivered.recv_timeout(Duration::from_secs(1)).unwrap();
            checked.set(true);
            Ok(())
        });
        scope.finish_with(|| Err(CleanupFailure::new("release failed").with_audit_id(72)));
        assert!(independent.get());
        release.send(()).unwrap();
    }

    #[test]
    fn partial_init_unwinds_on_owner_in_reverse_even_if_steps_or_the_sink_panic() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = attempts.clone();
        let logger = Logger::with_diagnostics(move |_| {
            observed.fetch_add(1, Ordering::Relaxed);
            panic!("unavailable diagnostic sink");
        });
        let called = Rc::new(RefCell::new(Vec::new()));
        let mut scope = ProviderScope::new(logger);
        let owner = thread::current().id();
        for n in 1..=3 {
            let called = called.clone();
            scope.context().defer_cleanup(move || {
                assert_eq!(thread::current().id(), owner);
                called.borrow_mut().push(n);
                match n {
                    3 => Err(CleanupFailure::new("release failed")),
                    2 => panic!("failed finalizer"),
                    _ => Ok(()),
                }
            });
        }
        scope.finish();
        scope.finish();
        assert_eq!(*called.borrow(), [3, 2, 1]);
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        let late = Rc::new(Cell::new(false));
        let seen = late.clone();
        scope.context().defer_cleanup(move || {
            seen.set(true);
            Ok(())
        });
        assert!(late.get());
    }
}
