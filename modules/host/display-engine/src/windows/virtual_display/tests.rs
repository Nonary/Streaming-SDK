use super::*;
use std::{
    io,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use streaming_host_sdk::{
    lifecycle::contract::{self, Scenario},
    logging::Diagnostic,
    outcome::Disposition,
};

const MODE: Mode = Mode {
    width: 1280,
    height: 720,
    refresh_millihz: 120_000,
};
const INTERFACE: &str = r"\\?\DISPLAY#SDD2345#fixture";

#[derive(Clone)]
struct Fixture {
    scenario: Scenario,
    key: String,
    current: Published,
    actions: Arc<Mutex<Vec<&'static str>>>,
    hdr_available: bool,
    isolation: Result<bool, Failure>,
    lost_after_move: bool,
    renewal_failure: Arc<Mutex<Option<Failure>>>,
    pending_cleanup: Arc<Mutex<Option<Receiver<()>>>>,
}

impl Fixture {
    fn new(scenario: Scenario) -> Self {
        static ID: AtomicUsize = AtomicUsize::new(0);
        Self {
            scenario,
            key: format!("windows.vdd.fixture.{}", ID.fetch_add(1, Ordering::Relaxed)),
            current: Published {
                desktop: DesktopOutput {
                    device_name: r"\\.\DISPLAY2".into(),
                    mode: MODE,
                    left: 1920,
                    top: 0,
                },
                monitor_interface: INTERFACE.into(),
            },
            actions: Arc::default(),
            hdr_available: true,
            isolation: Ok(true),
            lost_after_move: false,
            renewal_failure: Arc::default(),
            pending_cleanup: Arc::default(),
        }
    }

    fn prepare(
        &self,
        selection: Selection,
        hdr: bool,
        logger: Logger,
    ) -> Completion<Result<Session, Failure>> {
        self.prepare_identity(selection, hdr, logger, None)
    }

    fn prepare_identity(
        &self,
        selection: Selection,
        hdr: bool,
        logger: Logger,
        id: Option<std::num::NonZeroU64>,
    ) -> Completion<Result<Session, Failure>> {
        let fixture = self.clone();
        prepare_with(
            Request {
                mode: MODE,
                selection,
                hdr,
            },
            logger,
            || false,
            move |_| {
                if fixture.scenario.preparation_fails() {
                    Err(Failure::Protocol)
                } else {
                    Ok(fixture)
                }
            },
            &self.key,
            id,
        )
    }

    fn actions(&self) -> Vec<&'static str> {
        self.actions.lock().unwrap().clone()
    }
}

impl Backend for Fixture {
    type Lease = u64;

    fn borrow(&self, path: &str) -> Result<Published, Failure> {
        self.actions.lock().unwrap().push("borrow");
        if path.eq_ignore_ascii_case(INTERFACE) {
            Ok(self.current.clone())
        } else {
            Err(Failure::Source)
        }
    }

    fn allocate(&self) -> Result<Self::Lease, Failure> {
        self.actions.lock().unwrap().push("allocate");
        Ok(42)
    }

    fn create(&self, lease: &Self::Lease, _: Mode, _: &Stop) -> Result<Published, Failure> {
        assert_eq!(*lease, 42);
        self.actions.lock().unwrap().push("create");
        if self.scenario.start_fails() {
            return Err(Failure::Create);
        }
        Ok(self.current.clone())
    }

    fn confirm(&self, lease: &Self::Lease, output: &Published) -> Result<(), Failure> {
        assert_eq!(*lease, 42);
        assert_eq!(output, &self.current);
        let mut actions = self.actions.lock().unwrap();
        let moved = actions.last() == Some(&"isolate");
        actions.push("confirm");
        if self.scenario.operation_fails() || moved && self.lost_after_move {
            return Err(Failure::Lease);
        }
        Ok(())
    }

    fn renew(&self, lease: &Self::Lease, output: &Published) -> Result<(), Failure> {
        if let Some(cause) = self.renewal_failure.lock().unwrap().take() {
            return Err(cause);
        }
        self.confirm(lease, output)
    }

    fn isolate(
        &self,
        lease: &Self::Lease,
        output: &mut Published,
        _: &Stop,
    ) -> Result<bool, Failure> {
        assert_eq!(*lease, 42);
        assert_eq!(output, &self.current);
        self.actions.lock().unwrap().push("isolate");
        self.isolation
    }

    fn enable_hdr(
        &self,
        lease: &Self::Lease,
        output: &Published,
        _: &Logger,
        _: &Stop,
    ) -> Result<(), String> {
        assert_eq!(*lease, 42);
        assert_eq!(output, &self.current);
        self.actions.lock().unwrap().push("hdr");
        self.hdr_available
            .then_some(())
            .ok_or_else(|| "test monitor declined HDR".into())
    }

    fn release(&self, lease: &Self::Lease) -> Result<(), Failure> {
        assert_eq!(*lease, 42);
        self.actions.lock().unwrap().push("release");
        if let Some(gate) = self.pending_cleanup.lock().unwrap().take() {
            gate.recv_timeout(Duration::from_secs(3)).unwrap();
        }
        assert!(!self.scenario.cleanup_panics(), "fixture cleanup panic");
        if self.scenario.cleanup_fails() {
            return Err(Failure::Release);
        }
        Ok(())
    }
}

fn diagnostics() -> (Logger, Receiver<Diagnostic>) {
    let (sender, warnings) = mpsc::channel();
    let logger = Logger::with_diagnostics(move |diagnostic| {
        let _ = sender.send(diagnostic.clone());
        Err(io::Error::other("test diagnostic sink unavailable"))
    });
    (logger, warnings)
}

#[test]
fn independent_monitors_fence_each_identity_and_exclusive_layout_until_release() {
    let fixture = Fixture::new(Scenario::None);
    let (logger, _warnings) = diagnostics();
    let monitor = |slot| {
        let attempt = fixture.prepare_identity(
            Selection::Create,
            false,
            logger.clone(),
            std::num::NonZeroU64::new(slot),
        );
        attempt
            .decision
            .check_result(attempt.result.is_ok())
            .unwrap();
        attempt.result
    };
    let first = monitor(1).unwrap();
    let second = monitor(2).unwrap();
    let before = fixture.actions();
    assert_eq!(monitor(1).err(), Some(Failure::Busy));
    assert_eq!(monitor(0).err(), Some(Failure::Busy));
    assert_eq!(
        fixture
            .prepare(Selection::CreateIsolated, false, logger.clone())
            .result
            .err(),
        Some(Failure::Busy)
    );
    assert_eq!(fixture.actions(), before);
    drop(first);
    drop(monitor(1).unwrap());
    assert_eq!(monitor(2).err(), Some(Failure::Busy));
    assert!(second.is_live());
    drop(second);
    drop(monitor(0).unwrap());
}

#[test]
fn retention_allows_layout_settling_only_on_the_original_monitor() {
    let original = Fixture::new(Scenario::None).current;
    let mut next = original.clone();
    next.desktop.left -= 100;
    next.desktop.top += 5;
    next.desktop.mode.refresh_millihz -= 120;
    assert!(original.same_capture_target(&next));
    for change in 0..5 {
        let mut replaced = next.clone();
        match change {
            0 => replaced.monitor_interface.push('X'),
            1 => replaced.desktop.device_name.push('3'),
            2 => replaced.desktop.mode.width += 1,
            3 => replaced.desktop.mode.height += 1,
            _ => replaced.desktop.mode.refresh_millihz /= 2,
        }
        assert!(!original.same_capture_target(&replaced));
    }
}

#[test]
fn transient_snapshot_rechecks_the_lease_before_reopening() {
    let fixture = Fixture::new(Scenario::None);
    let (logger, events) = diagnostics();
    let session = fixture
        .prepare(Selection::Create, false, logger)
        .result
        .unwrap();
    *fixture.renewal_failure.lock().unwrap() = Some(Failure::Source);
    let limit = Instant::now() + RENEW + Duration::from_secs(2);
    while session.is_live() {
        assert!(Instant::now() < limit);
        thread::sleep(Duration::from_millis(10));
    }
    while !session.is_live() {
        assert!(Instant::now() < limit);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(events.try_recv().is_ok());
    assert_eq!(
        fixture.actions(),
        ["allocate", "create", "confirm", "confirm"]
    );
    drop(session);
    assert_eq!(fixture.actions().last(), Some(&"release"));
}

#[test]
fn windows_virtual_display_lifecycle() {
    verify_display_lifecycle(None);
}

#[test]
fn windows_named_monitor_lifecycle() {
    verify_display_lifecycle(std::num::NonZeroU64::new(2));
}

fn verify_display_lifecycle(id: Option<std::num::NonZeroU64>) {
    contract::verify_attempts(|scenario| {
        let fixture = Fixture::new(scenario);
        let (logger, warnings) = diagnostics();
        let gate = scenario.cleanup_stalls().then(|| {
            let (resume, waiting) = mpsc::channel();
            *fixture.pending_cleanup.lock().unwrap() = Some(waiting);
            resume
        });
        let create = |provider: &Fixture| {
            provider.prepare_identity(Selection::Create, false, logger.clone(), id)
        };
        let report = create(&fixture);
        let success = report.result.is_ok();
        report.decision.check_result(success).unwrap();
        match report.result {
            Ok(session) => {
                assert_eq!(session.ownership(), Ownership::Created);
                assert_eq!(session.mode(), MODE);
                assert_eq!(session.monitor_interface(), INTERFACE);
                assert_eq!(session.device_name(), fixture.current.desktop.device_name);
                assert!(session.is_live());
                let concurrent = if id.is_some() {
                    create(&fixture)
                } else {
                    fixture.prepare(
                        Selection::Borrow {
                            monitor_interface: INTERFACE.into(),
                        },
                        false,
                        logger.clone(),
                    )
                };
                assert_eq!(concurrent.result.err(), Some(Failure::Busy));
                let started = Instant::now();
                drop(session);
                assert!(started.elapsed() < Duration::from_secs(1));
                assert_eq!(
                    fixture.actions(),
                    ["allocate", "create", "confirm", "release"]
                );
            }
            Err(cause) => {
                assert_eq!(
                    cause,
                    if scenario.preparation_fails() {
                        Failure::Protocol
                    } else if scenario.start_fails() {
                        Failure::Create
                    } else {
                        Failure::Lease
                    }
                );
                assert!(report.decision.explanation().is_some());
            }
        }
        if !scenario.preparation_fails()
            && let Some(resume) = gate.as_ref()
        {
            let overlapping = create(&fixture);
            assert_eq!(overlapping.result.err(), Some(Failure::Busy));
            resume.send(()).unwrap();
        }
        if scenario.cleanup_fails() || scenario.cleanup_panics() {
            let retry = Fixture {
                scenario: Scenario::None,
                ..fixture.clone()
            };
            assert_eq!(create(&retry).result.err(), Some(Failure::Busy));
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                assert!(Instant::now() < deadline);
                if matches!(warnings.recv_timeout(Duration::from_millis(200)).unwrap(), Diagnostic::Warning(record) if record.operation == "provider.cleanup")
                {
                    break;
                }
            }
        }
        success
    });
}

#[test]
fn borrowed_virtual_display_is_explicit_read_only_and_refresh_fallback_is_explained() {
    let mut fixture = Fixture::new(Scenario::None);
    fixture.current.desktop.mode.refresh_millihz = 60_000;
    let (logger, warnings) = diagnostics();
    let failed = fixture.prepare(
        Selection::Borrow {
            monitor_interface: "a-peer-display".into(),
        },
        true,
        logger.clone(),
    );
    failed.decision.check_result(false).unwrap();
    assert_eq!(failed.result.err(), Some(Failure::Source));
    let borrowed = fixture.prepare(
        Selection::Borrow {
            monitor_interface: INTERFACE.to_ascii_lowercase(),
        },
        true,
        logger,
    );
    borrowed.decision.check_result(true).unwrap();
    assert_eq!(
        borrowed.decision.disposition(),
        Disposition::Changed(FailureAction::UseFallback)
    );
    let session = borrowed.result.unwrap();
    assert_eq!(session.mode().refresh_millihz, 60_000);
    assert!(session.used_refresh_fallback());
    assert!(!session.hdr_enabled());
    assert_eq!(session.ownership(), Ownership::Borrowed);
    drop(session);
    assert_eq!(fixture.actions(), ["borrow", "borrow"]);
    assert!(warnings.try_iter().any(
        |record| matches!(record, Diagnostic::Warning(warning) if warning.operation == PREPARE
        && warning.outcome.contains("limit the rate"))
    ));
}

#[test]
fn owned_hdr_failure_retains_the_display_and_records_sdr_fallback() {
    let mut fixture = Fixture::new(Scenario::None);
    fixture.hdr_available = false;
    let (logger, warning) = diagnostics();
    let report = fixture.prepare(Selection::Create, true, logger.clone());
    report.decision.check_result(true).unwrap();
    let mut session = report.result.unwrap();
    assert!(!session.hdr_enabled());
    assert!(session.is_live());
    assert!(
        matches!(warning.recv().unwrap(), Diagnostic::Warning(record) if record.reason == "test monitor declined HDR" && record.outcome.contains("SDR"))
    );
    session.retire();
    assert!(!session.is_live());
    session.retire();
    drop(session);
    assert_eq!(
        fixture.actions(),
        ["allocate", "create", "confirm", "hdr", "confirm", "release"]
    );

    fixture.hdr_available = true;
    let report = fixture.prepare(Selection::Create, true, logger);
    report.decision.check_result(true).unwrap();
    let session = report.result.unwrap();
    assert!(session.hdr_enabled());
}

#[test]
fn cancelled_before_hdr_does_not_change_the_owned_output() {
    let mut fixture = Fixture::new(Scenario::None);
    fixture.current.desktop.mode.refresh_millihz = 60_000;
    let (warning_started, started) = mpsc::channel();
    let (resume_warning, paused) = mpsc::channel();
    let paused = Mutex::new(paused);
    let logger = Logger::with_diagnostics(move |diagnostic| {
        if matches!(diagnostic, Diagnostic::Warning(warning) if warning.warning.contains("observed refresh"))
        {
            warning_started.send(()).unwrap();
            paused
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
        }
        Ok(())
    });
    let cancelled = Arc::new(AtomicBool::new(false));
    let caller_cancelled = cancelled.clone();
    let sender_fixture = fixture.clone();
    let preparation = thread::spawn(move || {
        let worker_fixture = sender_fixture.clone();
        prepare_with(
            Request {
                mode: MODE,
                selection: Selection::Create,
                hdr: true,
            },
            logger,
            || caller_cancelled.load(Ordering::Acquire),
            move |_| Ok(worker_fixture),
            &sender_fixture.key,
            None,
        )
    });
    started.recv_timeout(Duration::from_secs(1)).unwrap();
    cancelled.store(true, Ordering::Release);
    let report = preparation.join().unwrap();
    assert_eq!(report.result.err(), Some(Failure::Cancelled));
    report.decision.check_result(false).unwrap();
    resume_warning.send(()).unwrap();

    let deadline = Instant::now() + Duration::from_secs(1);
    while fixture.actions().last() != Some(&"release") {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        fixture.actions(),
        ["allocate", "create", "confirm", "release"]
    );
}

#[cfg(target_os = "windows")]
#[test]
#[ignore = "requires the installed signed Sunshine device and an idle Windows desktop"]
fn sunshine_virtual_driver_round_trip() {
    super::native::native_round_trip(Selection::Create);
}

#[cfg(target_os = "windows")]
#[test]
#[ignore = "temporarily disables peer monitors, requires an idle Windows console and Sunshine driver"]
fn sunshine_exclusive_round_trip() {
    super::native::native_round_trip(Selection::CreateExclusive);
}

#[test]
fn isolated_placement_reconfirms_the_lease_and_recovers_after_fallback() {
    let mut fixture = Fixture::new(Scenario::None);
    let (logger, warnings) = diagnostics();
    for isolation in [Ok(false), Err(Failure::Topology), Ok(true)] {
        fixture.isolation = isolation;
        fixture.actions.lock().unwrap().clear();
        let report = fixture.prepare(Selection::CreateIsolated, false, logger.clone());
        report.decision.check_result(true).unwrap();
        assert_eq!(
            report.decision.disposition(),
            if isolation == Ok(true) {
                Disposition::Fulfilled
            } else {
                Disposition::Changed(FailureAction::UseFallback)
            }
        );
        let session = report.result.unwrap();
        assert_eq!(session.ownership(), Ownership::Created);
        assert!(session.is_live());
        drop(session);
        assert_eq!(
            fixture.actions(),
            [
                "allocate", "create", "confirm", "isolate", "confirm", "release"
            ]
        );
    }
    assert_eq!(warnings.try_iter().filter(|event| matches!(event, Diagnostic::Warning(w) if w.operation == PREPARE && w.outcome.contains("observed position"))).count(),2);
    fixture.lost_after_move = true;
    let lost = fixture.prepare(Selection::CreateIsolated, false, logger);
    lost.decision.check_result(false).unwrap();
    assert_eq!(lost.result.err(), Some(Failure::Lease));
}

#[test]
fn unsupported_exclusive_layout_releases_the_lease_instead_of_returning_extended() {
    let fixture = Fixture::new(Scenario::None);
    let (logger, _warnings) = diagnostics();
    let failed = fixture.prepare(Selection::CreateExclusive, false, logger.clone());
    assert_eq!(failed.result.err(), Some(Failure::Unavailable));
    for _ in 0..100 {
        if fixture.actions().last() == Some(&"release") {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        fixture.actions(),
        ["allocate", "create", "confirm", "release"]
    );
    let extended = fixture
        .prepare(Selection::Create, false, logger.clone())
        .result
        .unwrap();
    assert_eq!(
        fixture
            .prepare(Selection::CreateExclusive, false, logger)
            .result
            .err(),
        Some(Failure::Busy)
    );
    drop(extended);
}
