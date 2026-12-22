mod compositor;
mod desktop;
use desktop::Desktop;
mod native;
pub mod placement;
mod pool;

use crate::Mode;
use std::{
    cell::RefCell,
    fmt, io,
    rc::Rc,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError},
    thread,
    time::{Duration, Instant},
};
use vibeshine_sdk::{
    lifecycle::{ProviderScope, ResourceReuse},
    logging::{FailureAction, Logger, Warning},
    outcome::{Completion, Decision},
};

const PREPARE_LIMIT: Duration = Duration::from_secs(5);
const RETIRE_WAIT: Duration = Duration::from_millis(250);
const PREPARE: &str = "display_engine.prepare";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub connector: u32,
    pub card: Option<u32>,
    pub mode: Mode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Owned,
    Existing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Busy,
    Source,
    Grant,
    Claim,
    Compositor,
    DesktopUnavailable,
    ModeUnavailable,
    Unverified,
    Cancelled,
    Worker,
}

impl fmt::Display for Failure {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Busy => "A display resource is still reserved",
            Self::Source => "The selected connector could not be verified on the managed DRM card",
            Self::Grant => "The private connector-control connection could not be established",
            Self::Claim => "The connector broker did not confirm this instance's claim",
            Self::DesktopUnavailable => {
                "The graphical session has not published a live compositor socket"
            }
            Self::Compositor => "KScreen did not provide a usable output configuration",
            Self::ModeUnavailable => "The Virtual Screen does not advertise the requested mode",
            Self::Unverified => "The compositor did not confirm the requested output and mode",
            Self::Cancelled => "Display preparation was cancelled or exceeded its deadline",
            Self::Worker => "The display worker did not complete its operation",
        })
    }
}

impl std::error::Error for Failure {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Layout {
    #[default]
    Extended,
    Monitor,
    Exclusive,
    PreservePeer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Applied {
    mode: Mode,
    layout: Layout,
}

impl Applied {
    fn used_refresh_fallback(self, requested: Mode) -> bool {
        !compositor::refresh_matches(self.mode.refresh_millihz, requested.refresh_millihz)
    }

    fn used_layout_fallback(self) -> bool {
        self.layout == Layout::PreservePeer
    }
}

pub struct Session {
    desktop: Desktop,
    logger: Logger,
    stop: Option<Sender<()>>,
    retired: Receiver<()>,
    route: Route,
    request: Request,
    applied: Applied,
    hdr: Option<bool>,
}

impl Session {
    pub fn route(&self) -> Route {
        self.route
    }

    /// An exclusive desktop may own restoration of other outputs. Keeping
    /// it for an independent monitor would also keep those outputs disabled.
    pub fn owned_extension(&self) -> bool {
        self.route == Route::Owned && self.applied.layout != Layout::Exclusive
    }

    /// A retained monitor or a borrowed game output may have moved since
    /// preparation. Check it without changing the user's current arrangement.
    pub fn monitor_ready(&self) -> bool {
        let (_sender, receiver) = mpsc::channel();
        let stop = Stop {
            stop: &receiver,
            desktop: &self.desktop,
            deadline: Instant::now() + Duration::from_secs(1),
        };
        if self.owned_extension()
            && compositor::verify(
                Request {
                    mode: self.applied.mode,
                    ..self.request
                },
                &stop,
                true,
                Layout::Monitor,
                self.hdr,
            )
            .is_ok()
        {
            return true;
        }
        let _ = self.logger.log_warning(
            "Remote Monitor could not verify its private output",
            "KScreen did not confirm an owned, active, separate screen at the selected mode",
            "This connection cannot capture the monitor. Other displays are unchanged.",
        );
        false
    }

    /// Only a lease that explicitly selected SDR may correct later color drift.
    pub fn owns_sdr(&self) -> bool {
        self.route == Route::Owned && self.hdr == Some(false)
    }

    /// Wake the display worker, never run compositor IPC on the media thread.
    /// Dropping the sole sender still cancels the worker and retires its lease.
    pub fn request_sdr_repair(&self) {
        if self.owns_sdr() && let Some(worker) = &self.stop {
            let _ = worker.send(());
        }
    }

    pub fn used_refresh_fallback(&self) -> bool {
        self.applied.used_refresh_fallback(self.request.mode)
    }

    pub fn used_layout_fallback(&self) -> bool {
        self.applied.used_layout_fallback()
    }

    /// Watch newly launched windows for this configured capture connector.
    /// This does not acquire or modify an externally prepared output.
    pub fn placement(&self, capture: Request) -> io::Result<placement::Placement> {
        self.placement_before(
            capture,
            Instant::now() + PREPARE_LIMIT + placement::READY_LIMIT,
        )
    }

    pub fn placement_before(
        &self,
        capture: Request,
        deadline: Instant,
    ) -> io::Result<placement::Placement> {
        if self.request != capture {
            placement::warn(
                &self.logger,
                "The captured source or mode does not match the selected output",
            );
            return Err(io::Error::other(
                "capture source or mode does not match the display",
            ));
        }
        if self.route == Route::Existing {
            let (_sender, receiver) = mpsc::channel();
            let stop = Stop {
                stop: &receiver,
                desktop: &self.desktop,
                deadline: deadline.min(Instant::now() + PREPARE_LIMIT),
            };
            compositor::verify(capture, &stop, false, Layout::Extended, self.hdr).map_err(
                |_| {
                    placement::warn(
                        &self.logger,
                        "KScreen could not verify the existing output mode",
                    );
                    io::Error::other("the existing output mode could not be verified")
                },
            )?;
        }
        placement::Placement::begin_on(
            self.request.connector,
            self.logger.clone(),
            deadline,
            &self.desktop,
        )
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        drop(self.stop.take());
        let warning = match self.retired.recv_timeout(RETIRE_WAIT) {
            Ok(()) => return,
            Err(RecvTimeoutError::Timeout) => Warning::new(
                "Virtual Screen retirement is pending",
                "The display worker did not confirm retirement within 250 ms",
                "The stream closes. The worker retains the connector claim until cleanup is verified.",
            ),
            Err(RecvTimeoutError::Disconnected) => Warning::new(
                "Virtual Screen retirement was not confirmed",
                "The display worker exited without acknowledging retirement",
                "The stream closes. Any unconfirmed connector claim remains fenced.",
            ),
        }
        .for_operation("display_engine.retire", FailureAction::Degrade);
        retirement_warning(&self.logger, warning);
    }
}

// A slow diagnostic sink must not hold a resource reservation.
fn retirement_warning(logger: &Logger, warning: Warning) {
    let logger = logger.clone();
    let _ = thread::Builder::new()
        .name("virtual-screen-retire-log".into())
        .spawn(move || {
            let _ = logger.record_warning(warning);
        });
}

pub fn prepare(
    request: Request,
    manage: bool,
    exclusive: bool,
    logger: Logger,
    cancelled: impl Fn() -> bool,
) -> Completion<Result<Session, Failure>> {
    prepare_hdr(request, manage, exclusive, Some(false), logger, cancelled)
}

/// Prepare an owned output for the negotiated color mode. Existing external
/// outputs are never modified; their actual frames remain the capture authority.
pub fn prepare_hdr(
    request: Request,
    manage: bool,
    exclusive: bool,
    hdr: Option<bool>,
    logger: Logger,
    cancelled: impl Fn() -> bool,
) -> Completion<Result<Session, Failure>> {
    prepare_with(
        request,
        manage,
        logger,
        cancelled,
        Native {
            desktop: Desktop::current(),
            layout: if exclusive {
                Layout::Exclusive
            } else {
                Layout::Extended
            },
            hdr,
            ..Native::default()
        },
        hdr,
    )
}

/// Extend only a newly claimed private connector, even alongside an
/// application that owns the desktop layout. Never disable a peer output.
pub fn prepare_monitor(
    request: Request,
    hdr: Option<bool>,
    logger: Logger,
    cancelled: impl Fn() -> bool,
) -> Completion<Result<Session, Failure>> {
    prepare_with(
        request,
        true,
        logger,
        cancelled,
        Native {
            desktop: Desktop::current(),
            layout: Layout::Monitor,
            hdr,
            ..Native::default()
        },
        hdr,
    )
}

trait Backend: Send + 'static {
    fn desktop(&self) -> Desktop {
        Desktop::Inherited
    }
    fn preflight(&self, _stop: &Stop<'_>) -> Result<(), Failure> {
        Ok(())
    }
    fn requires_owned(&self) -> bool {
        false
    }
    fn topology_reuse(&self, _manage: bool) -> ResourceReuse {
        ResourceReuse::Independent
    }
    // Verify the source and open control without sending a mutation request.
    fn open_control(&self, request: Request) -> Result<(), Failure>;
    fn claim(&self, request: Request) -> Result<pool::Claim, Failure>;
    fn apply(&self, request: Request, stop: &Stop<'_>) -> Result<Applied, Failure>;
    fn restore_color(&self) -> io::Result<()> {
        Ok(())
    }
    fn restore_outputs(&self) -> io::Result<()> {
        Ok(())
    }
    fn release(&self, request: Request) -> io::Result<()>;
}

#[derive(Default)]
struct Native {
    desktop: Desktop,
    connection: RefCell<Option<pool::Connection>>,
    layout: Layout,
    disabled: RefCell<compositor::DisabledOutputs>,
    hdr: Option<bool>,
    color_restore: RefCell<compositor::ColorRestore>,
}
impl Backend for Native {
    fn desktop(&self) -> Desktop {
        self.desktop.clone()
    }
    fn preflight(&self, stop: &Stop<'_>) -> Result<(), Failure> {
        compositor::preflight(stop)
    }
    fn requires_owned(&self) -> bool {
        self.layout == Layout::Monitor
    }
    fn topology_reuse(&self, manage: bool) -> ResourceReuse {
        if self.requires_owned() {
            // Only the output-specific claim below is needed. This path
            // cannot run the layout transaction that disables other screens.
            return ResourceReuse::Independent;
        }
        let key = "linux.kscreen.topology".into();
        if manage && self.layout == Layout::Exclusive {
            ResourceReuse::AfterRelease(key)
        } else {
            ResourceReuse::Shared(key)
        }
    }

    fn open_control(&self, request: Request) -> Result<(), Failure> {
        pool::verify_source(request).map_err(|_| Failure::Source)?;
        *self.connection.borrow_mut() = Some(pool::Connection::open().map_err(|_| Failure::Grant)?);
        Ok(())
    }

    fn claim(&self, request: Request) -> Result<pool::Claim, Failure> {
        self.connection
            .borrow_mut()
            .as_mut()
            .expect("connection was installed before claim")
            .claim(request.connector)
            .map_err(|_| Failure::Claim)
    }

    fn apply(&self, request: Request, stop: &Stop<'_>) -> Result<Applied, Failure> {
        native::prepare(
            request,
            stop,
            self.layout,
            &mut self.disabled.borrow_mut(),
            self.hdr,
            &mut self.color_restore.borrow_mut(),
        )
    }

    fn restore_color(&self) -> io::Result<()> {
        if self.desktop.retired() {
            return Ok(());
        }
        self.color_restore.borrow().restore(&self.desktop)
    }

    fn restore_outputs(&self) -> io::Result<()> {
        if self.desktop.retired() {
            return Ok(());
        }
        self.disabled.borrow().restore(&self.desktop)
    }

    fn release(&self, request: Request) -> io::Result<()> {
        self.connection
            .borrow_mut()
            .take()
            .map_or(Ok(()), |connection| connection.release(request.connector))
            .map_err(|_| {
                io::Error::other("The broker did not confirm release of the owned Virtual Screen")
            })
    }
}

fn restore_setting(logger: &Logger, what: &str, restore: impl FnOnce() -> io::Result<()>) {
    let reason = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(restore)) {
        Ok(Ok(())) => return,
        Ok(Err(error)) => error.to_string(),
        Err(_) => "The desktop restoration step panicked".into(),
    };
    retirement_warning(
        logger,
        Warning::new(
            what,
            &reason,
            "The desktop may need adjustment. Connector retirement continues independently.",
        )
        .for_operation("display_engine.retire", FailureAction::Degrade),
    );
}

struct Stop<'a> {
    desktop: &'a Desktop,
    stop: &'a Receiver<()>,
    deadline: Instant,
}

impl Stop<'_> {
    fn check(&self) -> Result<(), Failure> {
        if Instant::now() >= self.deadline || self.stop.try_recv() != Err(TryRecvError::Empty) {
            return Err(Failure::Cancelled);
        }
        Ok(())
    }
}

fn failure(logger: &Logger, cause: Failure) -> Decision {
    Decision::explained(
        logger,
        Warning::new(
            "Virtual Screen preparation did not complete",
            &cause.to_string(),
            "This attempt has no verified display. The host can retry or assess its remaining capture routes.",
        )
        .for_operation(PREPARE, FailureAction::FailOperation),
    )
}

fn prepare_with(
    request: Request,
    manage: bool,
    logger: Logger,
    cancelled: impl Fn() -> bool,
    backend: impl Backend,
    hdr: Option<bool>,
) -> Completion<Result<Session, Failure>> {
    let (stop, stopping) = mpsc::channel();
    let (ready, result) = mpsc::sync_channel(1);
    let (finished, retired) = mpsc::channel();
    let deadline = Instant::now() + PREPARE_LIMIT;
    let worker_logger = logger.clone();
    let desktop = backend.desktop();
    let worker_desktop = desktop.clone();
    let worker = thread::Builder::new()
        .name("virtual-screen-display".into())
        .spawn(move || {
            let scope = ProviderScope::new(worker_logger.clone());
            let signal = Stop {
                stop: &stopping,
                desktop: &worker_desktop,
                deadline,
            };
            let disposition = Completion::run(|decision| {
                match start(request, manage, backend, &scope, &signal, decision) {
                    Ok(route) => {
                        scope.started();
                        Ok(route)
                    }
                    Err(cause) => {
                        *decision = failure(&worker_logger, cause);
                        Err(cause)
                    }
                }
            });
            let running = disposition.result.as_ref().ok().copied();
            if ready.send(disposition).is_ok() && let Some((route, applied)) = running {
                while stopping.recv().is_ok() {
                    if route != Route::Owned || hdr != Some(false) || worker_desktop.retired() {
                        continue;
                    }
                    let repair = Stop {
                        desktop: &worker_desktop,
                        stop: &stopping,
                        deadline: Instant::now() + Duration::from_millis(900),
                    };
                    if let Err(cause) = compositor::repair_sdr(request.connector, applied.mode, &repair)
                        && cause != Failure::Cancelled
                    {
                        let _ = worker_logger.log_warning(
                            "Virtual Screen SDR recovery failed",
                            &cause.to_string(),
                            "The host continues to require verified SDR frames on this output",
                        );
                    }
                }
            }
            drop(scope);
            let _ = finished.send(());
        });
    let received = if worker.is_err() {
        Err(Failure::Worker)
    } else {
        loop {
            if cancelled() || Instant::now() >= deadline {
                break Err(Failure::Cancelled);
            }
            match result.recv_timeout(Duration::from_millis(20)) {
                Ok(result) => break Ok(result),
                Err(mpsc::RecvTimeoutError::Disconnected) => break Err(Failure::Worker),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    };
    match received {
        Ok(Completion { result, decision }) => Completion {
            result: result.map(|(route, applied)| Session {
                logger,
                desktop,
                stop: Some(stop),
                retired,
                route,
                request,
                applied,
                hdr,
            }),
            decision,
        },
        Err(cause) => Completion {
            result: Err(cause),
            decision: failure(&logger, cause),
        },
    }
}

fn start(
    request: Request,
    manage: bool,
    backend: impl Backend,
    scope: &ProviderScope,
    stop: &Stop<'_>,
    decision: &mut Decision,
) -> Result<(Route, Applied), Failure> {
    stop.check()?;
    let context = scope.context();
    context
        .reserve(backend.topology_reuse(manage))
        .map_err(|_| Failure::Busy)?;
    let key = format!("linux.vkms.Virtual-{}", request.connector);
    let existing = (
        Route::Existing,
        Applied {
            mode: request.mode,
            layout: Layout::Extended,
        },
    );
    if !manage {
        context
            .reserve(ResourceReuse::Shared(key))
            .map_err(|_| Failure::Busy)?;
        return Ok(decision.fulfill(existing));
    }
    context
        .reserve(ResourceReuse::AfterRelease(key))
        .map_err(|_| Failure::Busy)?;
    let require_owned = backend.requires_owned();
    let use_existing = |decision: &mut Decision, cause: &str, unavailable: Failure| {
        // Capturing another user's existing output cannot satisfy a request
        // for a private desktop extension. Leave their lease untouched.
        if require_owned {
            return Err(unavailable);
        }
        *decision = Decision::explained(
            context.logger(),
            Warning::new(
                "Automatic Virtual Screen preparation deferred to existing capture",
                cause,
                "Capture can try the saved connector without modifying it, subject to its own grant and frame verification.",
            )
            .for_operation(PREPARE, FailureAction::UseFallback),
        );
        Ok(existing)
    };
    let opened = backend.open_control(request);
    stop.check()?;
    match opened {
        Ok(()) => (),
        // Opening control cannot change ownership. Leave the independently
        // authorized capture route open for an already prepared display.
        Err(Failure::Grant) => {
            return use_existing(
                decision,
                "The private connector-control connection could not be established before any claim was sent",
                Failure::Grant,
            );
        }
        Err(cause) => return Err(cause),
    }
    if let Err(cause) = backend.preflight(stop) {
        stop.check()?;
        return use_existing(decision, &cause.to_string(), cause);
    }
    let backend = Rc::new(backend);
    // Arm rollback before dispatch. If the reply is lost, the same broker
    // connection still owns the mutation and will retire it on EOF.
    let release_state = Rc::new(std::cell::Cell::new(true));
    context.defer_cleanup({
        let backend = backend.clone();
        let release_state = release_state.clone();
        let logger = context.logger().clone();
        move || {
            if release_state.get() {
                // Restore while the connector is still present. Only the broker
                // acknowledgement determines whether ownership was relinquished.
                restore_setting(&logger, "Desktop color restoration failed", || {
                    backend.restore_color()
                });
                restore_setting(&logger, "Monitor restoration failed", || {
                    backend.restore_outputs()
                });
                backend.release(request).map_err(|error| {
                    vibeshine_sdk::lifecycle::CleanupFailure::new(error.to_string())
                })
            } else {
                Ok(())
            }
        }
    });
    let claim = backend.claim(request)?;
    let fallback = match claim {
        pool::Claim::Acquired => None,
        pool::Claim::External => Some("The selected connector already has an external lease"),
        pool::Claim::Unsupported => {
            Some("The control broker does not support connection-owned leases")
        }
        pool::Claim::Busy => {
            release_state.set(false);
            return Err(Failure::Busy);
        }
    };
    if let Some(cause) = fallback {
        release_state.set(false);
        return use_existing(decision, cause, Failure::Claim);
    }
    stop.check()?;
    let applied = backend.apply(request, stop)?;
    stop.check()?;
    let result = (Route::Owned, applied);
    let mut reasons = Vec::new();
    let mut effects = Vec::new();
    if applied.used_layout_fallback() {
        reasons.push("Another virtual output is active and may belong to another session.".into());
        effects.push("The selected virtual output is prepared for capture with the other outputs left active.".into());
    }
    if applied.used_refresh_fallback(request.mode) {
        reasons.push(format!(
            "The compositor does not advertise a compatible mode near {} mHz.",
            request.mode.refresh_millihz
        ));
        effects.push(format!("The output uses {} mHz at the requested resolution. The stream keeps the requested encoder cadence; fewer new frames may be available at a lower display refresh.", applied.mode.refresh_millihz));
    }
    if reasons.is_empty() {
        return Ok(decision.fulfill(result));
    }
    *decision = Decision::explained(
        context.logger(),
        Warning::new(
            "Virtual Screen prepared with a fallback",
            &reasons.join(" "),
            &effects.join(" "),
        )
        .for_operation(PREPARE, FailureAction::UseFallback),
    );
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU32, Ordering},
    };
    use vibeshine_sdk::{
        lifecycle::contract::{self, Scenario},
        logging::Diagnostic,
        outcome::Disposition,
    };

    type ReleaseGate = Arc<(Mutex<bool>, Condvar)>;

    struct Fake {
        monitor: bool,
        topology: Option<u32>,
        restore_fault: bool,
        fault: Scenario,
        open_failure: Option<Failure>,
        preflight_failure: Option<Failure>,
        claim: pool::Claim,
        calls: Sender<&'static str>,
        gate: ReleaseGate,
        refresh: Option<u32>,
        layout: Layout,
    }

    impl Backend for Fake {
        fn requires_owned(&self) -> bool {
            self.monitor
        }
        fn preflight(&self, _: &Stop<'_>) -> Result<(), Failure> {
            self.preflight_failure.map_or(Ok(()), Err)
        }
        fn open_control(&self, _: Request) -> Result<(), Failure> {
            self.open_failure.map_or(Ok(()), |cause| {
                self.calls.send("open failed").unwrap();
                Err(cause)
            })
        }

        fn claim(&self, _: Request) -> Result<pool::Claim, Failure> {
            self.calls.send("claim").unwrap();
            if self.fault.preparation_fails() {
                return Err(Failure::Claim);
            }
            Ok(self.claim)
        }

        fn apply(&self, request: Request, _: &Stop<'_>) -> Result<Applied, Failure> {
            self.calls.send("apply").unwrap();
            if self.fault.start_fails() {
                return Err(Failure::Compositor);
            }
            if self.fault.operation_fails() {
                return Err(Failure::Unverified);
            }
            Ok(Applied {
                mode: Mode {
                    refresh_millihz: self.refresh.unwrap_or(request.mode.refresh_millihz),
                    ..request.mode
                },
                layout: self.layout,
            })
        }

        fn topology_reuse(&self, _: bool) -> ResourceReuse {
            self.topology.map_or(ResourceReuse::Independent, |id| {
                ResourceReuse::AfterRelease(format!("test.kscreen.topology.{id}"))
            })
        }

        fn restore_color(&self) -> io::Result<()> {
            assert!(!self.restore_fault, "injected color panic");
            Ok(())
        }

        fn restore_outputs(&self) -> io::Result<()> {
            if self.restore_fault {
                return Err(io::Error::other("injected monitor failure"));
            }
            Ok(())
        }

        fn release(&self, _: Request) -> io::Result<()> {
            self.calls.send("release").unwrap();
            if self.fault.cleanup_stalls() {
                let (lock, changed) = &*self.gate;
                let (guard, wait) = changed
                    .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(2), |resume| {
                        !*resume
                    })
                    .unwrap();
                assert!(*guard && !wait.timed_out());
            }
            assert!(!self.fault.cleanup_panics(), "injected release panic");
            if self.fault.cleanup_fails() {
                return Err(io::Error::other("injected release failure"));
            }
            self.calls.send("retired").unwrap();
            Ok(())
        }
    }

    fn request() -> Request {
        static NEXT: AtomicU32 = AtomicU32::new(100);
        Request {
            connector: NEXT.fetch_add(1, Ordering::Relaxed),
            card: None,
            mode: Mode {
                width: 1280,
                height: 720,
                refresh_millihz: 60_000,
            },
        }
    }

    fn fake(fault: Scenario, claim: pool::Claim) -> (Fake, Receiver<&'static str>) {
        let (calls, observed) = mpsc::channel();
        (
            Fake {
                monitor: false,
                topology: None,
                restore_fault: false,
                fault,
                open_failure: None,
                preflight_failure: None,
                claim,
                calls,
                gate: ReleaseGate::default(),
                refresh: None,
                layout: Layout::Exclusive,
            },
            observed,
        )
    }

    #[test]
    fn missing_desktop_never_claims_and_next_preparation_can_own_the_same_output() {
        let request = request();
        let logger = Logger::new(|_| Ok(()));
        let (mut before, calls) = fake(Scenario::None, pool::Claim::Acquired);
        before.preflight_failure = Some(Failure::DesktopUnavailable);
        let first = prepare_with(request, true, logger.clone(), || false, before, Some(false));
        assert_eq!(
            first.decision.disposition(),
            Disposition::Changed(FailureAction::UseFallback)
        );
        let session = first.result.unwrap();
        assert_eq!(session.route(), Route::Existing);
        drop(session);
        assert!(calls.try_iter().next().is_none());
        let (after, _calls) = fake(Scenario::None, pool::Claim::Acquired);
        let second = prepare_with(request, true, logger, || false, after, Some(false));
        assert_eq!(second.result.unwrap().route(), Route::Owned);
    }

    #[test]
    fn private_monitor_refuses_unowned_routes_without_mutating_existing_outputs() {
        let logger = Logger::new(|_| Ok(()));
        for (claim, open, preflight, reason) in [
            (pool::Claim::External, None, None, Failure::Claim),
            (pool::Claim::Unsupported, None, None, Failure::Claim),
            (
                pool::Claim::Acquired,
                Some(Failure::Grant),
                None,
                Failure::Grant,
            ),
            (
                pool::Claim::Acquired,
                None,
                Some(Failure::DesktopUnavailable),
                Failure::DesktopUnavailable,
            ),
        ] {
            let request = request();
            let (mut blocked, calls) = fake(Scenario::None, claim);
            blocked.monitor = true;
            blocked.open_failure = open;
            blocked.preflight_failure = preflight;
            let rejected = prepare_with(request, true, logger.clone(), || false, blocked, None);
            assert_eq!(rejected.result.err(), Some(reason));
            rejected.decision.check_result(false).unwrap();
            assert!(
                calls
                    .into_iter()
                    .all(|call| matches!(call, "claim" | "open failed"))
            );
            let (mut recovered, _calls) = fake(Scenario::None, pool::Claim::Acquired);
            recovered.monitor = true;
            let next = prepare_with(request, true, logger.clone(), || false, recovered, None);
            assert_eq!(next.result.unwrap().route(), Route::Owned);
            next.decision.check_result(true).unwrap();
        }
    }

    #[test]
    fn display_provider_preserves_operation_and_retires_before_reuse() {
        verify_display_lifecycle(false);
        verify_display_lifecycle(true);
    }

    fn verify_display_lifecycle(monitor: bool) {
        contract::verify_attempts(|fault| {
            let request = request();
            let (mut fake, calls) = fake(fault, pool::Claim::Acquired);
            fake.monitor = monitor;
            let gate = fake.gate.clone();
            let (records, warnings) = mpsc::channel();
            // Capture structured records even when the diagnostic sink fails.
            let logger = Logger::with_diagnostics(move |diagnostic| {
                let _ = records.send(diagnostic.clone());
                Err(io::Error::other("test diagnostic sink unavailable"))
            });
            let started = Instant::now();
            let completion =
                prepare_with(request, true, logger.clone(), || false, fake, Some(false));
            let usable = completion.result.is_ok();
            completion.decision.check_result(usable).unwrap();
            assert_eq!(calls.recv_timeout(Duration::from_secs(1)).unwrap(), "claim");
            if !fault.preparation_fails() {
                assert_eq!(calls.recv_timeout(Duration::from_secs(1)).unwrap(), "apply");
            }
            if let Err(cause) = completion.result.as_ref() {
                let expected = if fault.preparation_fails() {
                    Failure::Claim
                } else if fault.start_fails() {
                    Failure::Compositor
                } else {
                    Failure::Unverified
                };
                assert_eq!(*cause, expected);
                assert_eq!(
                    completion.decision.explanation().unwrap().reason,
                    cause.to_string()
                );
            }
            drop(completion);
            assert_eq!(
                calls.recv_timeout(Duration::from_secs(1)).unwrap(),
                "release"
            );
            let key =
                ResourceReuse::AfterRelease(format!("linux.vkms.Virtual-{}", request.connector));
            if fault.cleanup_stalls() {
                assert!(started.elapsed() < Duration::from_secs(1));
                assert!(matches!(
                    key.clone().claim(&logger),
                    Err(vibeshine_sdk::lifecycle::ReuseBlocked::Owned)
                ));
                *gate.0.lock().unwrap() = true;
                gate.1.notify_all();
            }
            if fault.cleanup_fails() || fault.cleanup_panics() {
                let limit = Instant::now() + Duration::from_secs(1);
                loop {
                    if matches!(
                        key.clone().claim(&logger),
                        Err(vibeshine_sdk::lifecycle::ReuseBlocked::ReleaseUnconfirmed)
                    ) {
                        break;
                    }
                    assert!(Instant::now() < limit);
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(warnings.try_iter().any(
                    |diagnostic| matches!(diagnostic, Diagnostic::Warning(warning)
                    if warning.warning.contains("cleanup") && warning.outcome.contains("continues"))
                ));
            } else {
                assert_eq!(
                    calls.recv_timeout(Duration::from_secs(1)).unwrap(),
                    "retired"
                );
                let limit = Instant::now() + Duration::from_secs(1);
                loop {
                    if let Ok(claim) = key.clone().claim(&logger) {
                        claim.confirm_release();
                        break;
                    }
                    assert!(Instant::now() < limit);
                    thread::sleep(Duration::from_millis(5));
                }
            }
            usable
        });
    }

    #[test]
    fn failed_desktop_restore_allows_same_topology_and_connector_after_broker_ack() {
        for fault in [Scenario::None, Scenario::Start] {
            let request = request();
            let (tx, rx) = mpsc::channel();
            let logger = Logger::with_diagnostics(move |record| {
                if let Diagnostic::Warning(warning) = record {
                    let _ = tx.send(warning.warning.clone());
                }
                Err(io::Error::other("sink unavailable"))
            });
            let (mut first, calls) = fake(fault, pool::Claim::Acquired);
            first.topology = Some(request.connector);
            first.restore_fault = true;
            let attempt = prepare_with(request, true, logger.clone(), || false, first, Some(true));
            assert_eq!(
                attempt.result.as_ref().err(),
                fault.start_fails().then_some(&Failure::Compositor)
            );
            drop(attempt);
            while calls.recv_timeout(Duration::from_secs(1)).unwrap() != "retired" {}
            let deadline = Instant::now() + Duration::from_secs(1);
            for key in [
                format!("test.kscreen.topology.{}", request.connector),
                format!("linux.vkms.Virtual-{}", request.connector),
            ] {
                let reuse = ResourceReuse::AfterRelease(key);
                loop {
                    if let Ok(claim) = reuse.clone().claim(&Logger::new(|_| Ok(()))) {
                        claim.confirm_release();
                        break;
                    }
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(5));
                }
            }
            let (mut next, events) = fake(Scenario::None, pool::Claim::Acquired);
            next.topology = Some(request.connector);
            let session = prepare_with(request, true, logger, || false, next, Some(false))
                .result
                .unwrap();
            assert_eq!(session.route(), Route::Owned);
            assert_eq!(events.try_iter().collect::<Vec<_>>(), ["claim", "apply"]);
            let warnings: Vec<_> = (0..2 + usize::from(fault.start_fails()))
                .map(|_| rx.recv_timeout(Duration::from_secs(1)).unwrap())
                .collect();
            assert!(
                warnings
                    .iter()
                    .any(|s| s == "Desktop color restoration failed")
            );
            assert!(warnings.iter().any(|s| s == "Monitor restoration failed"));
            drop(session);
        }
    }

    #[test]
    fn placement_rejects_mismatched_capture_evidence_with_warning() {
        let request = request();
        let (records, observed) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |diagnostic| {
            let _ = records.send(diagnostic.clone());
            Ok(())
        });
        let (backend, _) = fake(Scenario::None, pool::Claim::External);
        let session = prepare_with(request, false, logger, || false, backend, Some(false))
            .result
            .unwrap();
        let mut other = request;
        other.connector += 1;
        assert!(session.placement(other).is_err());
        assert!(observed.try_iter().any(|record| matches!(record,
            Diagnostic::Warning(warning) if warning.warning.contains("placement")
                && warning.reason.contains("does not match")
                && warning.outcome.contains("compositor-selected"))));
    }

    #[test]
    fn pending_retirement_does_not_wait_for_the_diagnostic_sink() {
        let request = request();
        let (backend, calls) = fake(Scenario::CleanupStall, pool::Claim::Acquired);
        let release = Arc::clone(&backend.gate);
        let (diagnostics, observed) = mpsc::channel();
        let (resume_sink, blocked_sink) = mpsc::channel();
        let blocked_sink = Mutex::new(blocked_sink);
        let logger = Logger::with_diagnostics(move |record| {
            let _ = diagnostics.send(record.clone());
            let _ = blocked_sink
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(2));
            Err(io::Error::other("test sink unavailable"))
        });
        let session = prepare_with(request, true, logger, || false, backend, Some(false))
            .result
            .unwrap();
        assert_eq!(calls.recv_timeout(Duration::from_secs(1)).unwrap(), "claim");
        assert_eq!(calls.recv_timeout(Duration::from_secs(1)).unwrap(), "apply");
        let (done, closed) = mpsc::channel();
        let caller = thread::spawn(move || {
            drop(session);
            let _ = done.send(());
        });
        let release_seen = calls.recv_timeout(Duration::from_secs(1));
        let warning = observed.recv_timeout(Duration::from_secs(1));
        let closed_before_sink_resumed = closed.recv_timeout(Duration::from_millis(300));
        *release.0.lock().unwrap() = true;
        release.1.notify_all();
        let _ = resume_sink.send(());
        caller.join().unwrap();
        assert_eq!(release_seen.unwrap(), "release");
        assert_eq!(
            calls.recv_timeout(Duration::from_secs(1)).unwrap(),
            "retired"
        );
        closed_before_sink_resumed.expect("a blocked warning sink held stream closure");
        assert!(matches!(warning.unwrap(), Diagnostic::Warning(warning)
            if warning.operation == "display_engine.retire"
                && warning.action == FailureAction::Degrade
                && warning.reason.contains("250 ms")
                && warning.outcome.contains("The stream closes")));
    }

    #[test]
    fn lost_retirement_acknowledgement_is_not_a_deadline_warning() {
        let request = request();
        let (stop, stopping) = mpsc::channel();
        let (finished, retired) = mpsc::channel();
        drop(finished);
        let (diagnostics, observed) = mpsc::channel();
        drop(Session {
            desktop: Desktop::Inherited,
            logger: Logger::with_diagnostics(move |record| {
                let _ = diagnostics.send(record.clone());
                Ok(())
            }),
            stop: Some(stop),
            retired,
            route: Route::Owned,
            request,
            applied: Applied {
                mode: request.mode,
                layout: Layout::Extended,
            },
            hdr: None,
        });
        assert_eq!(stopping.try_recv(), Err(TryRecvError::Disconnected));
        assert!(
            matches!(observed.recv_timeout(Duration::from_secs(1)).unwrap(), Diagnostic::Warning(warning)
            if warning.operation == "display_engine.retire"
                && warning.action == FailureAction::Degrade
                && warning.reason.contains("exited without acknowledging")
                && warning.outcome.contains("unconfirmed connector claim remains fenced"))
        );
    }

    #[test]
    fn missing_control_connection_leaves_independent_capture_available() {
        let request = request();
        let (mut backend, calls) = fake(Scenario::None, pool::Claim::Acquired);
        backend.open_failure = Some(Failure::Grant);
        let (diagnostics, warnings) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |record| {
            let _ = diagnostics.send(record.clone());
            Err(io::Error::other("test sink unavailable"))
        });
        let completion = prepare_with(
            request,
            true,
            logger.clone(),
            || false,
            backend,
            Some(false),
        );
        assert_eq!(
            completion.decision.disposition(),
            Disposition::Changed(FailureAction::UseFallback)
        );
        let session = completion.result.unwrap();
        assert_eq!(session.route(), Route::Existing);
        assert!(
            matches!(warnings.try_recv().unwrap(), Diagnostic::Warning(warning)
            if warning.operation == PREPARE
                && warning.reason.contains("before any claim was sent")
                && warning.outcome.contains("own grant and frame verification"))
        );
        let (blocked, no_calls) = fake(Scenario::None, pool::Claim::Acquired);
        assert!(matches!(
            prepare_with(
                request,
                true,
                logger.clone(),
                || false,
                blocked,
                Some(false)
            )
            .result,
            Err(Failure::Busy)
        ));
        assert!(no_calls.try_recv().is_err());
        drop(session);
        assert_eq!(calls.try_iter().collect::<Vec<_>>(), ["open failed"]);

        let (healthy, healthy_calls) = fake(Scenario::None, pool::Claim::Acquired);
        let session = prepare_with(request, true, logger, || false, healthy, Some(false))
            .result
            .unwrap();
        assert_eq!(session.route(), Route::Owned);
        drop(session);
        assert_eq!(
            healthy_calls.try_iter().collect::<Vec<_>>(),
            ["claim", "apply", "release", "retired"]
        );
    }

    #[test]
    fn a_mismatched_source_and_a_broker_busy_reply_are_not_borrowed() {
        let logger = Logger::new(|_| Ok(()));
        let (mut backend, calls) = fake(Scenario::None, pool::Claim::Acquired);
        backend.open_failure = Some(Failure::Source);
        let result = prepare_with(
            request(),
            true,
            logger.clone(),
            || false,
            backend,
            Some(false),
        )
        .result;
        assert!(matches!(result, Err(Failure::Source)));
        assert_eq!(calls.try_iter().collect::<Vec<_>>(), ["open failed"]);

        let (backend, calls) = fake(Scenario::None, pool::Claim::Busy);
        let result = prepare_with(request(), true, logger, || false, backend, Some(false)).result;
        assert!(matches!(result, Err(Failure::Busy)));
        assert_eq!(calls.try_iter().collect::<Vec<_>>(), ["claim"]);
    }

    #[test]
    fn an_external_output_has_a_fallback_receipt_and_no_mutation_or_release() {
        let request = request();
        let (backend, calls) = fake(Scenario::None, pool::Claim::External);
        let completion = prepare_with(
            request,
            true,
            Logger::new(|_| Ok(())),
            || false,
            backend,
            Some(false),
        );
        assert_eq!(
            completion.decision.disposition(),
            Disposition::Changed(FailureAction::UseFallback)
        );
        assert_eq!(completion.result.as_ref().unwrap().route(), Route::Existing);
        drop(completion);
        assert_eq!(calls.try_iter().collect::<Vec<_>>(), ["claim"]);
    }

    #[test]
    fn an_active_virtual_peer_preserves_the_owned_capture_route_with_a_warning() {
        let request = request();
        let (mut backend, calls) = fake(Scenario::None, pool::Claim::Acquired);
        backend.layout = Layout::PreservePeer;
        let (records, observed) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |diagnostic| {
            let _ = records.send(diagnostic.clone());
            Err(io::Error::other("test sink unavailable"))
        });
        let completion = prepare_with(request, true, logger, || false, backend, Some(false));
        let session = completion.result.unwrap();
        assert_eq!(session.route(), Route::Owned);
        assert!(session.used_layout_fallback());
        assert!(!session.used_refresh_fallback());
        completion
            .decision
            .check(Some(Disposition::Changed(FailureAction::UseFallback)))
            .unwrap();
        let explanation = completion.decision.explanation().unwrap();
        assert!(explanation.reason.contains("Another virtual output"));
        assert!(explanation.outcome.contains("other outputs left active"));
        assert!(observed.try_iter().any(|record| matches!(
            record,
            Diagnostic::Warning(warning) if warning.operation == PREPARE
                && warning.action == FailureAction::UseFallback
        )));
        drop(session);
        assert_eq!(
            calls.try_iter().collect::<Vec<_>>(),
            ["claim", "apply", "release", "retired"]
        );
    }

    #[test]
    fn a_verified_refresh_fallback_keeps_the_owned_output_and_explains_the_result() {
        let mut request = request();
        request.mode.refresh_millihz = 116_000;
        let (mut backend, calls) = fake(Scenario::None, pool::Claim::Acquired);
        backend.refresh = Some(120_000);
        let logger = Logger::with_diagnostics(|_| Err(io::Error::other("test sink unavailable")));
        let completion = prepare_with(request, true, logger, || false, backend, Some(false));
        let session = completion.result.unwrap();
        assert_eq!(session.route(), Route::Owned);
        assert!(session.used_refresh_fallback());
        completion
            .decision
            .check(Some(Disposition::Changed(FailureAction::UseFallback)))
            .unwrap();
        let explanation = completion.decision.explanation().unwrap();
        assert!(explanation.reason.contains("116000 mHz"));
        assert!(explanation.outcome.contains("120000 mHz"));
        drop(session);
        assert_eq!(
            calls.try_iter().collect::<Vec<_>>(),
            ["claim", "apply", "release", "retired"]
        );
    }
}
