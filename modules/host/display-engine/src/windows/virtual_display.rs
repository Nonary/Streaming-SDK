//! Session-scoped access to the installed Sunshine Windows virtual display driver.

#[cfg(target_os = "windows")]
mod native;
mod remote;
#[cfg(windows)]
pub use native::{RemoteSnapshot, activate_remote_hdr, in_remote_session, remote_snapshot};
pub use remote::RemoteLayout;

#[cfg(windows)]
pub use native::run_display_service;

use super::{DesktopOutput, Stop, refresh_matches};
use crate::Mode;
use std::{
    fmt,
    rc::Rc,
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};
use streaming_host_sdk::{
    lifecycle::{CleanupFailure, ProviderScope, ResourceReuse},
    logging::{FailureAction, Logger, Warning},
    outcome::{Completion, Decision},
};

const PREPARE: &str = "display_engine.windows.virtual_display.prepare";
const PREPARE_LIMIT: Duration = Duration::from_secs(5);
const RETIRE_WAIT: Duration = Duration::from_millis(250);
const RENEW: Duration = Duration::from_secs(2);
const FRESH_CONFIRMATION: Duration = Duration::from_secs(6);

#[derive(Clone, Debug)]
pub struct Request {
    pub mode: Mode,
    pub selection: Selection,
    /// On an owned output, request Windows HDR after the target is verified.
    pub hdr: bool,
}

#[derive(Clone, Debug)]
pub enum Selection {
    Create,
    /// Temporarily make the verified, owned console target the only active path.
    CreateExclusive,
    /// Only an owned target can move. Peer paths and their modes stay fixed.
    CreateIsolated,
    /// An active permanent output of the installed driver. The path is the
    /// Windows monitor device interface, not the GDI display name.
    Borrow {
        monitor_interface: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ownership {
    Created,
    Borrowed,
    /// Exclusive settings reservation on the pre-existing RDS monitor.
    Remote,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Unavailable,
    RemoteUnavailable,
    Session,
    AmbiguousDriver,
    DriverAccess,
    Protocol,
    Busy,
    Randomness,
    Create,
    Source,
    Topology,
    Apply(i32),
    Mode,
    Lease,
    Release,
    Cancelled,
    Worker,
}

impl fmt::Display for Failure {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Unavailable => "The installed Sunshine virtual display driver interface is absent",
            Self::RemoteUnavailable => "This Windows session has no Sunshine Remote Display Driver. The console driver cannot supply an RDP monitor",
            Self::Session => "Windows could not confirm the presenting session for display control",
            Self::AmbiguousDriver => "Multiple Sunshine virtual display driver interfaces are present",
            Self::DriverAccess => "Windows did not grant access to the Sunshine display driver interface",
            Self::Protocol => "The driver did not confirm a compatible Sunshine virtual display protocol or response",
            Self::Busy => "Virtual display preparation conflicts with an active or unconfirmed display operation",
            Self::Randomness => "Windows could not generate an independent virtual display lease",
            Self::Create => "The installed driver did not confirm creation of the owned display",
            Self::Source => "Windows could not verify the exact Sunshine virtual display target",
            Self::Topology => "Windows did not confirm activation while preserving the other desktop paths",
            Self::Apply(code) => return write!(out, "Windows refused the temporary virtual display topology (status {code})"),
            Self::Mode => "The Sunshine virtual display did not confirm the requested resolution",
            Self::Lease => "The installed driver did not confirm the virtual display lease",
            Self::Release => "The driver or Windows did not confirm virtual display release",
            Self::Cancelled => "Virtual display preparation was cancelled or exceeded its deadline",
            Self::Worker => "The Windows virtual display worker did not complete preparation",
        })
    }
}

impl std::error::Error for Failure {}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Published {
    desktop: DesktopOutput,
    monitor_interface: String,
}

impl Published {
    // Desktop coordinates can settle after hotplug. Capture pins the monitor
    // interface and device name, and reads its current bounds for pointer input.
    #[cfg(any(windows, test))]
    fn same_capture_target(&self, current: &Self) -> bool {
        self.monitor_interface == current.monitor_interface
            && self.desktop.device_name == current.desktop.device_name
            && self.desktop.mode.width == current.desktop.mode.width
            && self.desktop.mode.height == current.desktop.mode.height
            && refresh_matches(
                current.desktop.mode.refresh_millihz,
                self.desktop.mode.refresh_millihz,
            )
    }
}

pub struct Session {
    output: Published,
    ownership: Ownership,
    used_refresh_fallback: bool,
    hdr_enabled: bool,
    last_confirmation: Arc<Mutex<Option<Instant>>>,
    logger: Logger,
    stop: Option<Sender<()>>,
    retired: Receiver<()>,
}

impl Session {
    pub fn device_name(&self) -> &str {
        &self.output.desktop.device_name
    }

    pub fn monitor_interface(&self) -> &str {
        &self.output.monitor_interface
    }

    pub fn mode(&self) -> Mode {
        self.output.desktop.mode
    }

    pub fn ownership(&self) -> Ownership {
        self.ownership
    }

    pub fn used_refresh_fallback(&self) -> bool {
        self.used_refresh_fallback
    }

    /// Whether Windows accepted this instance's HDR setting request. The
    /// capture provider supplies live HDR evidence and reports borrowed state.
    pub fn hdr_enabled(&self) -> bool {
        self.hdr_enabled
    }

    /// Reports whether the retained worker still confirms the selected output.
    /// Capture independently verifies the monitor interface and actual frames.
    pub fn is_live(&self) -> bool {
        self.stop.is_some()
            && self.last_confirmation.lock().ok().is_some_and(|last| {
                last.is_some_and(|observed| observed.elapsed() < FRESH_CONFIRMATION)
            })
    }

    /// Stop retaining this output and wait briefly for its release. A worker
    /// that has not confirmed release continues to own the conflicting claim.
    pub fn retire(&mut self) {
        let Some(stop) = self.stop.take() else { return };
        drop(stop);
        if self.retired.recv_timeout(RETIRE_WAIT).is_err() {
            let _ = self.logger.record_warning(
                Warning::new(
                    "Windows virtual display retirement is still pending",
                    "The worker did not confirm retirement within 250 ms",
                    "Session teardown continues while the conflicting display operation remains fenced.",
                )
                .for_operation("display_engine.windows.virtual_display.retire", FailureAction::Degrade),
            );
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.retire();
    }
}

/// Stable monitor matching for a newly owned temporary output. The driver
/// retains only the monitor identity. Leases and release rights stay unique
/// to this instance. Borrowed displays never use these values.
#[cfg(target_os = "windows")]
#[derive(Clone, Debug)]
pub struct MonitorIdentity {
    pub display_id: std::num::NonZeroU64,
    pub name: String,
}

#[cfg(target_os = "windows")]
pub fn prepare(
    request: Request,
    logger: Logger,
    cancelled: impl Fn() -> bool,
) -> Completion<Result<Session, Failure>> {
    prepare_with_identity(request, None, logger, cancelled)
}

#[cfg(target_os = "windows")]
pub fn prepare_with_identity(
    request: Request,
    identity: Option<MonitorIdentity>,
    logger: Logger,
    cancelled: impl Fn() -> bool,
) -> Completion<Result<Session, Failure>> {
    prepare_with_layout(
        request,
        identity,
        RemoteLayout::default(),
        logger,
        cancelled,
    )
}

#[cfg(windows)]
pub fn prepare_with_layout(
    request: Request,
    identity: Option<MonitorIdentity>,
    layout: RemoteLayout,
    logger: Logger,
    cancelled: impl Fn() -> bool,
) -> Completion<Result<Session, Failure>> {
    match native::current_seat() {
        Err(cause) => return failure(&logger, cause),
        Ok(Some(session)) => {
            let hdr = request.hdr;
            return prepare_with(
                request,
                logger,
                cancelled,
                move |_| native::Remote::open(session, layout, hdr),
                super::TOPOLOGY_RESOURCE,
                None,
            );
        }
        Ok(None) => {}
    }
    let display_id = identity.as_ref().map(|id| id.display_id);
    prepare_with(
        request,
        logger,
        cancelled,
        move |selection| native::open(selection, identity, layout.scale),
        super::TOPOLOGY_RESOURCE,
        display_id,
    )
}

/// Inspect the installed interface and version using read-only IOCTLs. The
/// caller should run discovery off-thread and verify real display readiness
/// and capture for each request.
#[cfg(target_os = "windows")]
pub fn supports_owned_leases() -> bool {
    inspect_driver().is_ok()
}

/// Preserve the driver diagnostic for inventory without acquiring a lease.
#[cfg(target_os = "windows")]
pub fn inspect_driver() -> Result<(), Failure> {
    native::inspect_driver()
}

trait Backend: 'static {
    type Lease: Clone;
    fn ownership(&self) -> Ownership {
        Ownership::Created
    }

    fn borrow(&self, monitor_interface: &str) -> Result<Published, Failure>;
    fn allocate(&self) -> Result<Self::Lease, Failure>;
    fn create(&self, lease: &Self::Lease, mode: Mode, stop: &Stop) -> Result<Published, Failure>;
    fn confirm(&self, lease: &Self::Lease, output: &Published) -> Result<(), Failure>;
    fn renew(&self, lease: &Self::Lease, output: &Published) -> Result<(), Failure> {
        self.confirm(lease, output)
    }
    fn exclusive(&self, _: &Self::Lease, _: &mut Published, _: &Stop) -> Result<(), Failure> {
        Err(Failure::Unavailable)
    }
    fn isolate(
        &self,
        lease: &Self::Lease,
        output: &mut Published,
        stop: &Stop,
    ) -> Result<bool, Failure>;
    fn enable_hdr(
        &self,
        lease: &Self::Lease,
        output: &Published,
        logger: &Logger,
        stop: &Stop,
    ) -> Result<(), String>;
    fn apply_scale(&self, _lease: &Self::Lease, _logger: &Logger) {}
    fn release(&self, lease: &Self::Lease) -> Result<(), Failure>;
}

struct Active<B: Backend> {
    backend: Rc<B>,
    lease: Option<B::Lease>,
    output: Published,
}

fn prepare_with<B: Backend>(
    request: Request,
    logger: Logger,
    cancelled: impl Fn() -> bool,
    connect: impl FnOnce(&Selection) -> Result<B, Failure> + Send + 'static,
    resource: &str,
    display_id: Option<std::num::NonZeroU64>,
) -> Completion<Result<Session, Failure>> {
    if cancelled() {
        return failure(&logger, Failure::Cancelled);
    }
    let (stop, signal) = mpsc::channel();
    let (reply, ready) = mpsc::sync_channel(1);
    let (finished, retired) = mpsc::channel();
    let deadline = Instant::now() + PREPARE_LIMIT;
    let worker_logger = logger.clone();
    let last_confirmation = Arc::new(Mutex::new(None));
    let worker_confirmation = last_confirmation.clone();
    let resource = resource.to_owned();
    let worker = thread::Builder::new()
        .name("windows-virtual-display".into())
        .spawn(move || {
            let confirm_at = |observed| {
                *worker_confirmation.lock().unwrap_or_else(|error| error.into_inner()) = observed;
            };
            let stop = Stop { signal, deadline };
            let scope = ProviderScope::new(worker_logger.clone());
            let preparation = start(&request, connect, &resource, display_id, &stop, &scope).and_then(|mut active| {
                let (fallback, hdr_enabled, decision) = complete_settings(&mut active, &request, &worker_logger, &stop)?;
                Ok((active, fallback, hdr_enabled, decision))
            });
            match preparation {
                Ok((Active { backend, lease, output }, fallback, hdr_enabled, decision)) => {
                    scope.started();
                    let ownership = if lease.is_some() { backend.ownership() } else { Ownership::Borrowed };
                    confirm_at(Some(Instant::now()));
                    let report = Completion { result: Ok((output.clone(), ownership, fallback, hdr_enabled)), decision };
                    if reply.send(report).is_ok() {
                        let mut last_verified = Instant::now();
                        let mut retrying = false;
                        loop {
                            let wait = if retrying { Duration::from_millis(125) } else { RENEW };
                            if stop.signal.recv_timeout(wait) != Err(mpsc::RecvTimeoutError::Timeout) {
                                break;
                            }
                            let observed = match &lease {
                                Some(lease) => backend.renew(lease, &output),
                                None => backend.borrow(&output.monitor_interface).and_then(|current| {
                                    (current == output).then_some(()).ok_or(Failure::Source)
                                }),
                            };
                            if let Err(cause) = observed {
                                confirm_at(None);
                                // A topology snapshot may briefly omit an owned monitor.
                                // Never retry a rejected lease or reselect another output.
                                if ownership == Ownership::Created
                                    && matches!(cause, Failure::Source | Failure::Topology)
                                    && last_verified.elapsed() < FRESH_CONFIRMATION
                                {
                                    if !retrying {
                                        let _ = worker_logger.log_warning(
                                            "Virtual display verification interrupted",
                                            &cause.to_string(),
                                            "Capture reopen is suspended while the same display and lease are rechecked",
                                        );
                                    }
                                    retrying = true;
                                    continue;
                                }
                                let _ = worker_logger.record_warning(
                                    Warning::new(
                                        "Windows virtual display is no longer verified",
                                        &cause.to_string(),
                                        "The host cannot reopen capture on the retained virtual display. The session can still close normally.",
                                    )
                                    .for_operation("display_engine.windows.virtual_display.retain", FailureAction::Degrade),
                                );
                                let _ = stop.signal.recv();
                                break;
                            }
                            last_verified = Instant::now();
                            confirm_at(Some(last_verified));
                            if retrying {
                                retrying = false;
                                let _ = worker_logger.info("Virtual display and lease reverified on the original output");
                            }
                        }
                    }
                }
                Err(cause) => {
                    let _ = reply.send(failure(&worker_logger, cause));
                }
            }
            confirm_at(None);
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
                    result: result.map(
                        |(output, ownership, used_refresh_fallback, hdr_enabled)| Session {
                            output,
                            ownership,
                            used_refresh_fallback,
                            hdr_enabled,
                            last_confirmation,
                            logger,
                            stop: Some(stop),
                            retired,
                        },
                    ),
                    decision,
                };
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return failure(&logger, Failure::Worker),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn start<B: Backend>(
    request: &Request,
    connect: impl FnOnce(&Selection) -> Result<B, Failure>,
    resource: &str,
    display_id: Option<std::num::NonZeroU64>,
    stop: &Stop,
    scope: &ProviderScope,
) -> Result<Active<B>, Failure> {
    stop.check().map_err(|_| Failure::Cancelled)?;
    if !(320..=7680).contains(&request.mode.width)
        || !(200..=4320).contains(&request.mode.height)
        || request.mode.refresh_millihz == 0
    {
        return Err(Failure::Mode);
    }
    let context = scope.context();
    // Stable extended displays can coexist. Fence each driver identity
    // through confirmed release and still respect exclusive desktop changes
    // (physical mode changes, isolated layout and anonymous preparations).
    let reserve = |claim| context.reserve(claim).map_err(|_| Failure::Busy);
    match (&request.selection, display_id) {
        (Selection::Create, Some(id)) => {
            reserve(ResourceReuse::Shared(resource.to_owned()))?;
            reserve(ResourceReuse::AfterRelease(format!("{resource}.vdd.{id}")))?;
        }
        (Selection::Borrow { .. }, _) => reserve(ResourceReuse::Shared(resource.to_owned()))?,
        _ => reserve(ResourceReuse::AfterRelease(resource.to_owned()))?,
    }
    let backend = Rc::new(connect(&request.selection)?);
    let (lease, output) = match &request.selection {
        Selection::Create | Selection::CreateIsolated | Selection::CreateExclusive => {
            let lease = backend.allocate()?;
            context.defer_cleanup({
                let backend = backend.clone();
                let lease = lease.clone();
                move || {
                    backend
                        .release(&lease)
                        .map_err(|cause| CleanupFailure::new(cause.to_string()))
                }
            });
            stop.check().map_err(|_| Failure::Cancelled)?;
            let output = backend.create(&lease, request.mode, stop)?;
            backend.confirm(&lease, &output)?;
            (Some(lease), output)
        }
        Selection::Borrow { monitor_interface } => (None, backend.borrow(monitor_interface)?),
    };
    stop.check().map_err(|_| Failure::Cancelled)?;
    let observed = output.desktop.mode;
    if observed.width != request.mode.width || observed.height != request.mode.height {
        return Err(Failure::Mode);
    }
    Ok(Active {
        backend,
        lease,
        output,
    })
}

fn complete_settings<B: Backend>(
    active: &mut Active<B>,
    request: &Request,
    logger: &Logger,
    stop: &Stop,
) -> Result<(bool, bool, Decision), Failure> {
    stop.check().map_err(|_| Failure::Cancelled)?;
    let fallback = !refresh_matches(
        active.output.desktop.mode.refresh_millihz,
        request.mode.refresh_millihz,
    );
    let mut decision = Decision::fulfilled();
    if matches!(request.selection, Selection::CreateExclusive) {
        let lease = active.lease.as_ref().ok_or(Failure::Lease)?;
        active.backend.exclusive(lease, &mut active.output, stop)?;
        stop.check().map_err(|_| Failure::Cancelled)?;
        active.backend.confirm(lease, &active.output)?;
    }
    if matches!(request.selection, Selection::CreateIsolated) {
        let lease = active.lease.as_ref().ok_or(Failure::Lease)?;
        let isolation = active.backend.isolate(lease, &mut active.output, stop);
        stop.check().map_err(|_| Failure::Cancelled)?;
        if isolation == Err(Failure::Cancelled) {
            return Err(Failure::Cancelled);
        }
        // Placement is optional. Recheck the monitor and its exact lease
        // after every attempt, even if a topology query or apply failed.
        active.backend.confirm(lease, &active.output)?;
        if isolation != Ok(true) {
            let cause = match isolation {
                Err(error) => error.to_string(),
                Ok(_) => {
                    "Corner placement was not confirmed while preserving the other desktop paths"
                        .into()
                }
            };
            decision = Decision::explained(
                logger,
                Warning::new(
                    "Windows virtual display isolation unavailable",
                    &cause,
                    "Capture continues on the verified virtual monitor at its observed position",
                )
                .for_operation(PREPARE, FailureAction::UseFallback),
            );
        }
    }
    if fallback {
        decision = Decision::explained(
            logger,
            Warning::new(
                "Windows virtual display preparation uses the observed refresh",
                "Windows confirmed the selected virtual display at the requested resolution with a different refresh",
                "Capture can use this virtual display. Its refresh can limit the rate of new frames.",
            )
            .for_operation(PREPARE, FailureAction::UseFallback),
        );
    }
    if let Some(lease) = active.lease.as_ref() {
        active.backend.apply_scale(lease, logger);
    }
    stop.check().map_err(|_| Failure::Cancelled)?;
    let mut hdr_enabled = false;
    if let Some(lease) = active.lease.as_ref().filter(|_| request.hdr) {
        let hdr = active
            .backend
            .enable_hdr(lease, &active.output, logger, stop);
        stop.check().map_err(|_| Failure::Cancelled)?;
        match hdr {
            Ok(()) => hdr_enabled = true,
            Err(cause) => {
                decision = Decision::explained(
                    logger,
                    Warning::new(
                        "Windows HDR was not confirmed on the owned virtual display",
                        &cause,
                        "The host can try verified SDR capture from the retained virtual display.",
                    )
                    .for_operation(PREPARE, FailureAction::UseFallback),
                );
                stop.check().map_err(|_| Failure::Cancelled)?;
            }
        }
    }
    if request.hdr
        && let Some(lease) = &active.lease
    {
        // A mode or color transition can recreate the target.
        active.backend.confirm(lease, &active.output)?;
    }
    Ok((fallback, hdr_enabled, decision))
}

fn failure<T>(logger: &Logger, cause: Failure) -> Completion<Result<T, Failure>> {
    Completion {
        result: Err(cause),
        decision: Decision::explained(
            logger,
            Warning::new(
                "Windows virtual display preparation did not complete",
                &cause.to_string(),
                "The host cannot capture the requested virtual display through this preparation.",
            )
            .for_operation(PREPARE, FailureAction::FailOperation),
        ),
    }
}

#[cfg(test)]
mod tests;
