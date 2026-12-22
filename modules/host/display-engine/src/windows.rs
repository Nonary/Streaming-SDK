//! Preparation of an attached physical desktop source selected by the host.
//! The scoped worker owns any temporary mode and releases it independently of
//! stream teardown. Capture must still verify actual frames from this source.

#[cfg(target_os = "windows")]
mod native;
pub mod virtual_display;

use crate::Mode;
use std::{
    cell::Cell,
    fmt,
    rc::Rc,
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};
use vibeshine_sdk::{
    lifecycle::{CleanupFailure, ProviderScope, ResourceReuse},
    logging::{FailureAction, Logger, Warning},
    outcome::{Completion, Decision},
};

const PREPARE: &str = "display_engine.windows.prepare";
#[cfg(target_os = "windows")]
const TOPOLOGY_RESOURCE: &str = "windows.desktop.topology";
const PREPARE_LIMIT: Duration = Duration::from_secs(5);
const RETIRE_WAIT: Duration = Duration::from_millis(250);

#[derive(Clone, Debug)]
pub struct Request {
    pub device_name: String,
    /// Monitor device-interface path verified by the capture selector.
    pub expected_monitor_interface: Option<String>,
    pub mode: Mode,
    pub allow_temporary_mode: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopOutput {
    pub device_name: String,
    pub mode: Mode,
    pub left: i32,
    pub top: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Busy,
    Source,
    Topology,
    PeerLayout,
    ModeUnavailable,
    TemporaryModeDisabled,
    ModeRejected,
    Unverified,
    Cancelled,
    Worker,
}

impl fmt::Display for Failure {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Busy => "The selected Windows output is reserved or its release is unconfirmed",
            Self::Source => {
                "The selection did not resolve to one attached physical Windows display"
            }
            Self::Topology => "Windows did not confirm the active display topology",
            Self::PeerLayout => "The requested resolution could rearrange another active desktop",
            Self::ModeUnavailable => "Windows did not advertise an exact compatible display mode",
            Self::TemporaryModeDisabled => {
                "The host policy disabled temporary display mode changes"
            }
            Self::ModeRejected => "Windows declined the temporary mode on the selected display",
            Self::Unverified => "Windows did not confirm the selected display and requested mode",
            Self::Cancelled => "Windows display preparation was cancelled or exceeded its deadline",
            Self::Worker => "The Windows display worker did not complete preparation",
        })
    }
}

impl std::error::Error for Failure {}

pub struct Session {
    output: DesktopOutput,
    used_mode_fallback: bool,
    logger: Logger,
    stop: Option<Sender<()>>,
    retired: Receiver<()>,
}

impl Session {
    pub fn output(&self) -> &DesktopOutput {
        &self.output
    }

    pub fn device_name(&self) -> &str {
        &self.output.device_name
    }

    pub fn mode(&self) -> Mode {
        self.output.mode
    }

    pub fn used_mode_fallback(&self) -> bool {
        self.used_mode_fallback
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        drop(self.stop.take());
        if self.retired.recv_timeout(RETIRE_WAIT).is_err() {
            warn_retirement(
                &self.logger,
                "The Windows display worker did not confirm retirement within 250 ms",
                "Stream teardown continues. Conflicting mode preparation remains fenced until release is confirmed.",
            );
        }
    }
}

/// Enumerate only unambiguous attached physical desktop sources.
#[cfg(target_os = "windows")]
pub fn active_outputs() -> Result<Vec<DesktopOutput>, Failure> {
    Ok(native::Native
        .topology()?
        .physical
        .into_iter()
        .map(|snapshot| snapshot.output)
        .collect())
}

#[cfg(target_os = "windows")]
pub fn prepare(
    request: Request,
    logger: Logger,
    cancelled: impl Fn() -> bool,
) -> Completion<Result<Session, Failure>> {
    prepare_with(request, logger, cancelled, native::Native)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DesktopMode {
    width: u32,
    height: u32,
    hz: u32,
    left: i32,
    top: i32,
    bits_per_pixel: u32,
    orientation: u32,
    fixed_output: u32,
    flags: u32,
}

#[derive(Clone, Debug)]
struct Snapshot {
    output: DesktopOutput,
    // A GDI name can be reassigned after hotplug. The adapter, source, target,
    // and monitor interface must all match to authorize mutation or restore.
    identity: String,
    monitor_path: String,
    desktop_mode: DesktopMode,
}

struct Topology {
    physical: Vec<Snapshot>,
    active_paths: usize,
}

impl Topology {
    fn select(
        self,
        device_name: &str,
        expected_monitor_interface: Option<&str>,
    ) -> Result<(Snapshot, usize), Failure> {
        let snapshot = self
            .physical
            .into_iter()
            .find(|snapshot| {
                snapshot
                    .output
                    .device_name
                    .eq_ignore_ascii_case(device_name)
                    && expected_monitor_interface
                        .is_none_or(|expected| snapshot.monitor_path.eq_ignore_ascii_case(expected))
            })
            .ok_or(Failure::Source)?;
        Ok((snapshot, self.active_paths))
    }
}

trait Backend: 'static {
    fn topology_resource(&self) -> Option<&str> {
        None
    }
    fn topology(&self) -> Result<Topology, Failure>;
    fn candidates(&self, name: &str) -> Result<Vec<DesktopMode>, Failure>;
    fn test(&self, name: &str, mode: DesktopMode, resize: bool) -> Result<(), Failure>;
    fn apply(&self, name: &str, mode: DesktopMode, resize: bool) -> Result<(), Failure>;
}

struct Stop {
    signal: Receiver<()>,
    deadline: Instant,
}

impl Stop {
    fn check(&self) -> Result<(), Failure> {
        if Instant::now() >= self.deadline
            || self.signal.try_recv() != Err(mpsc::TryRecvError::Empty)
        {
            return Err(Failure::Cancelled);
        }
        Ok(())
    }
}

fn prepare_with(
    request: Request,
    logger: Logger,
    cancelled: impl Fn() -> bool,
    backend: impl Backend + Send,
) -> Completion<Result<Session, Failure>> {
    if cancelled() {
        return failure(&logger, Failure::Cancelled);
    }
    let (stop, signal) = mpsc::channel();
    let (reply, ready) = mpsc::sync_channel(1);
    let (finished, retired) = mpsc::channel();
    let deadline = Instant::now() + PREPARE_LIMIT;
    let worker_logger = logger.clone();
    let worker = thread::Builder::new()
        .name("windows-display".into())
        .spawn(move || {
            let stop = Stop { signal, deadline };
            let scope = ProviderScope::new(worker_logger.clone());
            let report = match start(request, Rc::new(backend), &scope, &stop) {
                Ok((output, fallback)) => {
                    scope.started();
                    let decision = fallback.map_or_else(Decision::fulfilled, |cause| {
                        Decision::explained(
                            &worker_logger,
                            Warning::new(
                                "Windows display preparation uses the current desktop refresh",
                                &cause.to_string(),
                                "Capture can use the selected desktop at the requested resolution. A lower display refresh can limit new frames.",
                            )
                            .for_operation(PREPARE, FailureAction::UseFallback),
                        )
                    });
                    Completion {
                        result: Ok((output, fallback.is_some())),
                        decision,
                    }
                }
                Err(cause) => failure(&worker_logger, cause),
            };
            let running = report.result.is_ok();
            if reply.send(report).is_ok() && running {
                let _ = stop.signal.recv();
            }
            drop(scope);
            let _ = finished.send(());
        });
    if worker.is_err() {
        return failure(&logger, Failure::Worker);
    }
    loop {
        if cancelled() || Instant::now() >= deadline {
            return failure(&logger, Failure::Cancelled);
        }
        match ready.recv_timeout(Duration::from_millis(20)) {
            Ok(Completion { result, decision }) => {
                if cancelled() || Instant::now() >= deadline {
                    return failure(&logger, Failure::Cancelled);
                }
                return Completion {
                    result: result.map(|(output, used_mode_fallback)| Session {
                        output,
                        used_mode_fallback,
                        logger,
                        stop: Some(stop),
                        retired,
                    }),
                    decision,
                };
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return failure(&logger, Failure::Worker);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn failure<T>(logger: &Logger, cause: Failure) -> Completion<Result<T, Failure>> {
    Completion {
        result: Err(cause),
        decision: Decision::explained(
            logger,
            Warning::new(
                "Windows physical display preparation did not complete",
                &cause.to_string(),
                "The host cannot use this preparation result for capture.",
            )
            .for_operation(PREPARE, FailureAction::FailOperation),
        ),
    }
}

fn warn_retirement(logger: &Logger, reason: &str, effect: &str) {
    let _ = logger.record_warning(
        Warning::new(
            "Windows physical display retirement needs attention",
            reason,
            effect,
        )
        .for_operation("display_engine.windows.retire", FailureAction::Degrade),
    );
}

fn start(
    request: Request,
    backend: Rc<impl Backend>,
    scope: &ProviderScope,
    stop: &Stop,
) -> Result<(DesktopOutput, Option<Failure>), Failure> {
    stop.check()?;
    let expected = request.expected_monitor_interface.as_deref();
    let (initial, _) = backend.topology()?.select(&request.device_name, expected)?;
    let context = scope.context();
    let reserve = |key| {
        let claim = if request.allow_temporary_mode {
            ResourceReuse::AfterRelease(key)
        } else {
            ResourceReuse::Shared(key)
        };
        context.reserve(claim).map_err(|_| Failure::Busy)
    };
    if let Some(key) = backend.topology_resource() {
        reserve(key.to_owned())?;
    }
    let name = &initial.output.device_name;
    reserve(format!("windows.gdi.{}", name.to_ascii_uppercase()))?;
    reserve(format!("windows.monitor.{}", initial.monitor_path))?;

    let (baseline, paths) = backend.topology()?.select(name, expected)?;
    if initial.identity != baseline.identity {
        return Err(Failure::Source);
    }
    stop.check()?;
    let display = baseline.output.mode;
    if request.mode.width == 0 || request.mode.height == 0 || request.mode.refresh_millihz == 0 {
        return Err(Failure::ModeUnavailable);
    }
    let same_size = mode_size(display) == mode_size(request.mode);
    if same_size && refresh_matches(display.refresh_millihz, request.mode.refresh_millihz) {
        return Ok((baseline.output, None));
    }
    if !request.allow_temporary_mode {
        return fallback(baseline, same_size, Failure::TemporaryModeDisabled);
    }
    if baseline.desktop_mode.hz < 2 {
        return fallback(baseline, same_size, Failure::Unverified);
    }
    // Changing the desktop extent can implicitly rearrange other sources.
    if !same_size && paths != 1 {
        return Err(Failure::PeerLayout);
    }
    let verify_baseline = || {
        stop.check()?;
        let (current, active_paths) = backend.topology()?.select(name, expected)?;
        if !same_snapshot(&baseline, &current) {
            return Err(Failure::Topology);
        }
        if !same_size && active_paths != 1 {
            return Err(Failure::PeerLayout);
        }
        Ok(())
    };
    let requested = request.mode;
    let candidates = match backend.candidates(name) {
        Ok(candidates) => candidates,
        Err(cause) => {
            verify_baseline()?;
            return fallback(baseline, same_size, cause);
        }
    };
    let candidate = candidates
        .into_iter()
        .filter(|candidate| {
            (candidate.width, candidate.height) == mode_size(requested)
                && candidate.hz >= 2
                && refresh_matches(candidate.hz.saturating_mul(1000), requested.refresh_millihz)
                && candidate.bits_per_pixel == baseline.desktop_mode.bits_per_pixel
                && candidate.orientation == baseline.desktop_mode.orientation
                && candidate.flags == baseline.desktop_mode.flags
        })
        .min_by_key(|candidate| {
            candidate
                .hz
                .saturating_mul(1000)
                .abs_diff(requested.refresh_millihz)
        });
    let Some(candidate) = candidate else {
        verify_baseline()?;
        return fallback(baseline, same_size, Failure::ModeUnavailable);
    };
    let target = DesktopMode {
        width: candidate.width,
        height: candidate.height,
        hz: candidate.hz,
        ..baseline.desktop_mode
    };
    stop.check()?;
    let tested = backend.test(name, target, !same_size);
    verify_baseline()?;
    if let Err(cause) = tested {
        return fallback(baseline, same_size, cause);
    }
    stop.check()?;

    let transition = Rc::new(Cell::new(Transition::Unknown));
    context.defer_cleanup({
        let backend = backend.clone();
        let baseline = baseline.clone();
        let transition = transition.clone();
        let logger = context.logger().clone();
        move || release(&*backend, baseline, target, transition.get(), &logger)
    });

    let dispatched = backend.apply(name, target, !same_size);
    if dispatched.is_ok() {
        transition.set(Transition::Applied);
    }
    let (observed, _) = backend.topology()?.select(name, expected)?;
    if same_snapshot(&observed, &baseline) {
        transition.set(Transition::Unchanged);
        stop.check()?;
        return fallback(
            observed,
            same_size,
            dispatched.err().unwrap_or(Failure::Unverified),
        );
    }
    let observed_target = observed.identity == baseline.identity && observed.desktop_mode == target;
    if dispatched.is_ok() && observed_target {
        transition.set(Transition::Observed(observed.output.mode));
    }
    stop.check()?;
    dispatched?;
    if !observed_target
        || mode_size(observed.output.mode) != mode_size(requested)
        || !refresh_matches(
            observed.output.mode.refresh_millihz,
            requested.refresh_millihz,
        )
    {
        return Err(Failure::Unverified);
    }
    Ok((observed.output, None))
}

fn fallback(
    snapshot: Snapshot,
    same_size: bool,
    cause: Failure,
) -> Result<(DesktopOutput, Option<Failure>), Failure> {
    if same_size {
        Ok((snapshot.output, Some(cause)))
    } else {
        Err(cause)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transition {
    Unknown,
    Unchanged,
    Applied,
    Observed(Mode),
}

fn release(
    backend: &impl Backend,
    baseline: Snapshot,
    target: DesktopMode,
    transition: Transition,
    logger: &Logger,
) -> Result<(), CleanupFailure> {
    if transition == Transition::Unchanged {
        return Ok(());
    }
    let name = &baseline.output.device_name;
    let inspect = || {
        backend
            .topology()
            .and_then(|topology| topology.select(name, Some(&baseline.monitor_path)))
            .map_err(|cause| CleanupFailure::new(cause.to_string()))
    };
    let (current, paths) = inspect()?;
    if current.identity != baseline.identity {
        return Err(CleanupFailure::new(
            "The selected desktop name no longer identifies the original physical display",
        ));
    }
    if same_snapshot(&baseline, &current) {
        return Ok(());
    }
    if transition == Transition::Unknown {
        return Err(CleanupFailure::new(
            "Windows did not acknowledge the attempted mode and the desktop changed",
        ));
    }
    let observed = match transition {
        Transition::Observed(mode) => Some(mode),
        _ => None,
    };
    if current.desktop_mode != target || observed.is_some_and(|mode| mode != current.output.mode) {
        if observed.is_none() {
            return Err(CleanupFailure::new(
                "The selected desktop differs from both the original and the attempted mode",
            ));
        }
        warn_retirement(
            logger,
            "The selected desktop mode changed outside this display session",
            "The current desktop mode is left in place.",
        );
        return Ok(());
    }
    let resize = mode_size(current.output.mode) != mode_size(baseline.output.mode);
    if paths != 1 && resize {
        return Err(CleanupFailure::new(
            "Another active display prevents restoration without risking its desktop layout",
        ));
    }
    backend
        .apply(name, baseline.desktop_mode, resize)
        .map_err(|cause| CleanupFailure::new(cause.to_string()))?;
    let (restored, _) = inspect()?;
    if !same_snapshot(&baseline, &restored) {
        return Err(CleanupFailure::new(
            "Windows did not confirm restoration on the original physical display",
        ));
    }
    Ok(())
}

fn mode_size(mode: Mode) -> (u32, u32) {
    (mode.width, mode.height)
}

fn refresh_matches(observed: u32, requested: u32) -> bool {
    observed.abs_diff(requested) <= 500
}

fn same_snapshot(a: &Snapshot, b: &Snapshot) -> bool {
    a.identity == b.identity && a.desktop_mode == b.desktop_mode && a.output.mode == b.output.mode
}

#[cfg(test)]
mod tests;
