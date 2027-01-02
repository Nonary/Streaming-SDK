//! Win32 backend for the installed Sunshine VDD control interface.

mod driver;
pub use driver::run_display_service;
mod terminal;
mod topology;
pub(super) use driver::current_seat;
pub(super) use terminal::Remote;
pub use terminal::{RemoteSnapshot, kmt::run as activate_remote_hdr, remote_snapshot};
pub fn in_remote_session() -> Result<bool, Failure> {
    current_seat().map(|s| s.is_some())
}

use super::{Backend, Failure, Mode, MonitorIdentity, Published, Selection, Stop};
use driver::{Driver, LeaseIds};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    thread,
    time::{Duration, Instant},
};
use streaming_host_sdk::logging::Logger;
use topology::{Target, Topology};

pub(super) struct Native {
    driver: Driver,
    identity: Option<MonitorIdentity>,
    scale_percent: Option<u32>,
}

#[derive(Clone)]
pub(super) struct Lease {
    ids: LeaseIds,
    state: Rc<LeaseState>,
}

#[derive(Default)]
struct LeaseState {
    attempted: Cell<bool>,
    target: Cell<Option<Target>>,
    baseline: RefCell<Option<Topology>>,
    restore: Cell<bool>,
}

pub(super) fn open(
    selection: &Selection,
    identity: Option<MonitorIdentity>,
    scale_percent: Option<u32>,
) -> Result<Native, Failure> {
    Ok(Native {
        driver: Driver::open(matches!(
            selection,
            Selection::Create | Selection::CreateIsolated | Selection::CreateExclusive
        ))?,
        identity,
        scale_percent,
    })
}

pub(super) fn inspect_driver() -> Result<(), Failure> {
    match current_seat()? {
        Some(session) => Remote::inspect(session),
        None => Driver::open(true)?.inspect(),
    }
}

impl Backend for Native {
    type Lease = Lease;

    fn borrow(&self, monitor_interface: &str) -> Result<Published, Failure> {
        let topology = Topology::active()?;
        let (output, product) = topology.borrowed(monitor_interface, &self.driver.instance()?)?;
        self.driver.confirm_permanent(product)?;
        Ok(output)
    }

    fn allocate(&self) -> Result<Lease, Failure> {
        Ok(Lease {
            ids: self
                .driver
                .allocate(self.identity.as_ref().map(|identity| identity.display_id))?,
            state: Rc::default(),
        })
    }

    fn create(&self, lease: &Lease, mode: Mode, stop: &Stop) -> Result<Published, Failure> {
        let baseline = Topology::active()?;
        check(stop)?;
        lease.state.attempted.set(true);
        let target = self.driver.create(
            lease.ids,
            mode,
            self.identity
                .as_ref()
                .map(|identity| identity.name.as_str()),
        )?;
        if baseline.has_target(target) {
            return Err(Failure::Source);
        }
        lease.state.target.set(Some(target));
        let instance = self.driver.instance()?;
        if topology::adapter_instance(target.adapter).as_deref() != Some(instance.as_str()) {
            return Err(Failure::Source);
        }
        let ready_deadline = Instant::now() + Duration::from_secs(3);
        let mut activation_sent = false;
        let mut origin_restored = false;
        let mut observed_incompatible_mode = false;
        loop {
            check(stop)?;
            let current = Topology::active()?;
            if !current.preserves(&baseline, target) {
                if origin_restored {
                    return Err(Failure::Topology);
                }
                let next = current
                    .restore_origin(&baseline, target)
                    .ok_or(Failure::Topology)?;
                // The path can appear before Windows publishes its EDID
                // and monitor interface. Wait within the same arrival budget.
                let Some((_, product)) = current.output(target)? else {
                    if Instant::now() >= ready_deadline {
                        return Err(Failure::Source);
                    }
                    thread::sleep(Duration::from_millis(75));
                    continue;
                };
                self.driver.feed(lease.ids, target.connector, product)?;
                if !Topology::active()?.same_peers(&current) {
                    return Err(Failure::Topology);
                }
                check(stop)?;
                next.apply()?;
                origin_restored = true;
                continue;
            }
            if let Some((output, _)) = current.output(target)? {
                if (output.desktop.mode.width, output.desktop.mode.height)
                    == (mode.width, mode.height)
                {
                    lease.state.baseline.replace(Some(baseline));
                    return Ok(output);
                }
                observed_incompatible_mode = true;
            }
            if !activation_sent
                && let Some(next) = Topology::prepare_target(&current, target, mode)?
            {
                check(stop)?;
                if Topology::active()?.same_peers(&current) {
                    next.apply()?;
                    activation_sent = true;
                }
            }
            if Instant::now() >= ready_deadline {
                return Err(if observed_incompatible_mode {
                    Failure::Mode
                } else {
                    Failure::Source
                });
            }
            thread::sleep(Duration::from_millis(75));
        }
    }

    fn confirm(&self, lease: &Lease, output: &Published) -> Result<(), Failure> {
        let target = lease.state.target.get().ok_or(Failure::Lease)?;
        let (observed, product) = Topology::active()?.output(target)?.ok_or(Failure::Source)?;
        if &observed != output {
            return Err(Failure::Source);
        }
        self.driver.feed(lease.ids, target.connector, product)
    }

    fn renew(&self, lease: &Lease, output: &Published) -> Result<(), Failure> {
        let target = lease.state.target.get().ok_or(Failure::Lease)?;
        let (current, product) = Topology::active()?.output(target)?.ok_or(Failure::Source)?;
        if !output.same_capture_target(&current) {
            return Err(Failure::Source);
        }
        self.driver.feed(lease.ids, target.connector, product)
    }

    fn exclusive(&self, lease: &Lease, output: &mut Published, stop: &Stop) -> Result<(), Failure> {
        let target = lease.state.target.get().ok_or(Failure::Lease)?;
        let before = Topology::active()?;
        let baseline = lease.state.baseline.borrow();
        if !before.preserves(baseline.as_ref().ok_or(Failure::Topology)?, target) {
            return Err(Failure::Topology);
        }
        let next = before.exclusive(target).ok_or(Failure::Topology)?;
        self.confirm(lease, output)?;
        if before.only(target) {
            return Ok(());
        }
        if current_seat()?.is_some() {
            return Err(Failure::Session);
        }
        if !Topology::active()?.same_peers(&before) {
            return Err(Failure::Topology);
        }
        check(stop)?;
        // Even an unsuccessful CCD dispatch may have changed the desktop.
        // The provider scope already owns release on every exit path.
        lease.state.restore.set(true);
        next.apply()?;
        // The CCD path can appear before its GDI name is ready. Only wait
        // for this target. Never dispatch another change over new peers.
        let until = Instant::now() + Duration::from_millis(750);
        loop {
            check(stop)?;
            let current = Topology::active()?;
            if current.only(target)
                && let Some((observed, _)) = current.output(target)?
                && (observed.desktop.left, observed.desktop.top) == (0, 0)
                && observed.monitor_interface == output.monitor_interface
                && observed.desktop.mode == output.desktop.mode
            {
                *output = observed;
                return Ok(());
            }
            if Instant::now() >= until {
                return Err(Failure::Topology);
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn isolate(&self, lease: &Lease, output: &mut Published, stop: &Stop) -> Result<bool, Failure> {
        check(stop)?;
        let target = lease.state.target.get().ok_or(Failure::Lease)?;
        let before = Topology::active()?;
        if before.output(target)?.as_ref().map(|v| &v.0) != Some(output) {
            return Err(Failure::Source);
        }
        let Some((next, corner)) = before.corner_layout(target) else {
            return Ok(false);
        };
        if (output.desktop.left, output.desktop.top) == (corner.x, corner.y) {
            return Ok(true);
        }
        // The driver lease was confirmed before planning. Check again just
        // before dispatch. Never apply a snapshot over a changed desktop.
        self.confirm(lease, output)?;
        if !Topology::active()?.same_peers(&before) {
            return Ok(false);
        }
        check(stop)?;
        // CCD can reject corner-only adjacency. Read back even on error,
        // since a successful status alone cannot establish placement.
        let applied = next.apply();
        let current = Topology::active()?;
        let (observed, _) = current.output(target)?.ok_or(Failure::Source)?;
        if observed.monitor_interface != output.monitor_interface
            || observed.desktop.device_name != output.desktop.device_name
            || observed.desktop.mode != output.desktop.mode
        {
            return Err(Failure::Source);
        }
        *output = observed;
        Ok(applied.is_ok()
            && current.same_peers(&next)
            && (output.desktop.left, output.desktop.top) == (corner.x, corner.y))
    }

    fn enable_hdr(
        &self,
        lease: &Lease,
        output: &Published,
        logger: &Logger,
        stop: &Stop,
    ) -> Result<(), String> {
        let target = lease
            .state
            .target
            .get()
            .ok_or_else(|| Failure::Lease.to_string())?;
        crate::windows::native::enable_hdr(target.adapter, target.id, logger, || {
            check(stop).is_ok() && self.confirm(lease, output).is_ok() && check(stop).is_ok()
        })
        .map_err(|cause| cause.to_string())
    }

    fn apply_scale(&self, lease: &Lease, logger: &Logger) {
        let Some(target_percent) = self.scale_percent else {
            return;
        };
        let Some(target) = lease.state.target.get() else {
            return;
        };
        let result = Topology::active()
            .map_err(|_| -1)
            .and_then(|topo| topo.apply_dpi_scale(target, target_percent));
        if let Err(code) = result {
            let _ = logger.log_warning(
                "Windows virtual display scaling unavailable",
                &format!("Could not apply {target_percent}% DPI scale (status {code})"),
                "Capture continues using the display scale Windows selected",
            );
        }
    }

    fn release(&self, lease: &Lease) -> Result<(), Failure> {
        if !lease.state.attempted.get() {
            return Ok(());
        }
        // Restore while the temporary monitor is still present. Do not
        // overwrite a layout the user has since activated, or operate on
        // another desktop after a session switch. Always release our lease.
        let restore = (|| {
            if !lease.state.restore.get() {
                return Ok(());
            }
            let target = lease.state.target.get().ok_or(Failure::Lease)?;
            if current_seat()?.is_some() {
                return Err(Failure::Session);
            }
            let current = Topology::active()?;
            if current.only(target) {
                let baseline = lease.state.baseline.borrow();
                let baseline = baseline.as_ref().ok_or(Failure::Topology)?;
                baseline.apply()?;
                if !Topology::active()?.same_peers(baseline) {
                    return Err(Failure::Topology);
                }
            }
            Ok(())
        })();
        let deadline = Instant::now() + Duration::from_secs(2);
        let removal = self.driver.remove(lease.ids);
        loop {
            if self.driver.lease_gone(lease.ids)?
                && match lease.state.target.get() {
                    Some(target) => !Topology::active()?.has_target(target),
                    None => true,
                }
            {
                return restore;
            }
            if Instant::now() >= deadline {
                return removal.and(Err(Failure::Release));
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn check(stop: &Stop) -> Result<(), Failure> {
    stop.check().map_err(|_| Failure::Cancelled)
}

#[cfg(test)]
pub(super) fn native_round_trip(selection: Selection) {
    use super::{Ownership, Request, prepare};
    let exclusive = matches!(selection, Selection::CreateExclusive);
    let native = open(&selection, None, None).expect("installed signed Sunshine driver");
    let driver_baseline = native.driver.inventory_counts().unwrap();
    let desktop_baseline = Topology::active().unwrap();
    let hdr = std::env::var_os("STREAMING_TEST_WINDOWS_VDD_HDR").is_some();
    let mode = Mode {
        width: 1280,
        height: 720,
        refresh_millihz: 60_000,
    };
    let report = prepare(
        Request {
            mode,
            selection,
            hdr,
        },
        Logger::stderr("virtual-display-qualification"),
        || false,
    );
    report.decision.check_result(report.result.is_ok()).unwrap();
    let session = report
        .result
        .expect("owned virtual display and exact desktop");
    assert_eq!(session.ownership(), Ownership::Created);
    let observed = session.mode();
    assert_eq!((observed.width, observed.height), (mode.width, mode.height));
    assert!(super::refresh_matches(
        observed.refresh_millihz,
        mode.refresh_millihz
    ));
    if hdr {
        assert!(session.hdr_enabled());
    }
    let interface = session.monitor_interface().to_owned();
    let current = Topology::active().unwrap();
    assert!(current.contains_interface(&interface));
    if exclusive {
        assert!(current.sole_primary());
    }
    assert_eq!(
        native.driver.inventory_counts().unwrap(),
        (driver_baseline.0, driver_baseline.1 + 1)
    );
    thread::sleep(super::RENEW + Duration::from_millis(250));
    assert!(session.is_live());
    println!(
        "Sunshine virtual display confirmed {} at {}x{} @ {} mHz; HDR:{}",
        session.device_name(),
        observed.width,
        observed.height,
        observed.refresh_millihz,
        session.hdr_enabled()
    );
    drop(session);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let topology = Topology::active().unwrap();
        if topology.same_peers(&desktop_baseline)
            && !topology.contains_interface(&interface)
            && native.driver.inventory_counts().unwrap() == driver_baseline
        {
            println!("Sunshine virtual display released; peer modes and topology verified");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "display departure and baseline topology were not confirmed"
        );
        thread::sleep(Duration::from_millis(50));
    }
}
