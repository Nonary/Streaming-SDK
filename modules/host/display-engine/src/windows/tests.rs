use super::*;
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use vibeshine_sdk::{
    lifecycle::contract::{self, Scenario},
    logging::Diagnostic,
    outcome::Disposition,
};

const BASELINE: Mode = Mode {
    width: 1920,
    height: 1080,
    refresh_millihz: 60000,
};
const REQUESTED: Mode = Mode {
    width: 1280,
    height: 720,
    refresh_millihz: 120000,
};
const BASELINE_RAW: DesktopMode = DesktopMode {
    width: BASELINE.width,
    height: BASELINE.height,
    hz: 60,
    left: 0,
    top: 0,
    bits_per_pixel: 32,
    orientation: 0,
    fixed_output: 0,
    flags: 0,
};
const TARGET: DesktopMode = DesktopMode {
    width: REQUESTED.width,
    height: REQUESTED.height,
    hz: 120,
    ..BASELINE_RAW
};
const REFRESH_ONLY: DesktopMode = DesktopMode {
    hz: TARGET.hz,
    ..BASELINE_RAW
};

#[derive(Clone)]
struct Fixture {
    name: String,
    state: Arc<Mutex<State>>,
    scenario: Scenario,
}

struct State {
    identity: usize,
    paths: usize,
    mode: DesktopMode,
    writes: Vec<DesktopMode>,
    entered_apply: Option<Sender<()>>,
    resume_apply: Option<Receiver<()>>,
    report_changed_mode: bool,
}

impl Fixture {
    fn new(scenario: Scenario) -> Self {
        static ID: AtomicUsize = AtomicUsize::new(1);
        Self {
            name: format!("fixture-{}", ID.fetch_add(1, Ordering::Relaxed)),
            state: Arc::new(Mutex::new(State {
                identity: 0,
                paths: 1,
                mode: BASELINE_RAW,
                writes: Vec::new(),
                entered_apply: None,
                resume_apply: None,
                report_changed_mode: false,
            })),
            scenario,
        }
    }

    fn request(&self, mode: Mode, allow_temporary_mode: bool) -> Request {
        Request {
            device_name: self.name.clone(),
            expected_monitor_interface: None,
            mode,
            allow_temporary_mode,
        }
    }
}

impl Backend for Fixture {
    fn topology(&self) -> Result<Topology, Failure> {
        if self.scenario.preparation_fails() {
            return Err(Failure::Topology);
        }
        let state = self.state.lock().unwrap();
        Ok(Topology {
            physical: vec![Snapshot {
                output: DesktopOutput {
                    device_name: self.name.clone(),
                    mode: Mode {
                        width: state.mode.width,
                        height: state.mode.height,
                        refresh_millihz: if state.report_changed_mode && state.mode == TARGET {
                            90000
                        } else {
                            state.mode.hz * 1000
                        },
                    },
                    left: state.mode.left,
                    top: state.mode.top,
                },
                identity: format!("{}-{}", self.name, state.identity),
                monitor_path: format!("{}-{}", self.name, state.identity),
                desktop_mode: state.mode,
            }],
            active_paths: state.paths,
        })
    }

    fn candidates(&self, name: &str) -> Result<Vec<DesktopMode>, Failure> {
        assert_eq!(name, self.name);
        Ok(vec![BASELINE_RAW, TARGET, REFRESH_ONLY])
    }

    fn test(&self, name: &str, _: DesktopMode, _: bool) -> Result<(), Failure> {
        assert_eq!(name, self.name);
        if self.scenario.start_fails() {
            return Err(Failure::ModeRejected);
        }
        Ok(())
    }

    fn apply(&self, name: &str, mode: DesktopMode, resize: bool) -> Result<(), Failure> {
        assert_eq!(name, self.name);
        let mut state = self.state.lock().unwrap();
        assert_eq!(
            resize,
            (mode.width, mode.height) != (state.mode.width, state.mode.height)
        );
        let entered = state.entered_apply.take();
        let resume = state.resume_apply.take();
        state.writes.push(mode);
        drop(state);
        if let Some(entered) = entered {
            entered.send(()).unwrap();
        }
        if let Some(resume) = resume {
            resume.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        if mode == TARGET && self.scenario.operation_fails() {
            return Err(Failure::ModeRejected);
        }
        if mode == BASELINE_RAW {
            assert!(!self.scenario.cleanup_panics(), "fixture cleanup panic");
            if self.scenario.cleanup_fails() {
                return Err(Failure::ModeRejected);
            }
        }
        self.state.lock().unwrap().mode = mode;
        Ok(())
    }
}

fn diagnostics() -> (Logger, Receiver<Diagnostic>) {
    let (sender, warnings) = mpsc::channel();
    let logger = Logger::with_diagnostics(move |diagnostic| {
        let _ = sender.send(diagnostic.clone());
        Err(io::Error::other("fixture drops diagnostics"))
    });
    (logger, warnings)
}

#[test]
fn windows_display_provider_lifecycle() {
    contract::verify_attempts(|scenario| {
        let fixture = Fixture::new(scenario);
        let (logger, warnings) = diagnostics();
        let report = prepare_with(
            fixture.request(REQUESTED, true),
            logger.clone(),
            || false,
            fixture.clone(),
        );
        let success = report.result.is_ok();
        report.decision.check_result(success).unwrap();
        if let Ok(session) = report.result {
            assert_eq!(session.mode(), REQUESTED);
            assert_eq!(session.device_name(), fixture.name);
            assert!(!session.used_mode_fallback());
            assert_eq!(fixture.state.lock().unwrap().mode, TARGET);

            let overlap = prepare_with(
                fixture.request(REQUESTED, false),
                logger.clone(),
                || false,
                fixture.clone(),
            );
            assert_eq!(overlap.result.err(), Some(Failure::Busy));

            drop(session);
            let failed_release = scenario.cleanup_fails() || scenario.cleanup_panics();
            let state = fixture.state.lock().unwrap();
            assert_eq!(state.writes, [TARGET, BASELINE_RAW]);
            assert_eq!(
                state.mode,
                if failed_release { TARGET } else { BASELINE_RAW }
            );
            drop(state);

            let retry = Fixture {
                scenario: Scenario::None,
                ..fixture.clone()
            };
            let retry = prepare_with(retry.request(BASELINE, false), logger, || false, retry);
            if failed_release {
                assert_eq!(retry.result.err(), Some(Failure::Busy));
                assert!(warnings.try_iter().any(|record| {
                    matches!(record, Diagnostic::Warning(warning) if warning.operation == "provider.cleanup")
                }));
            } else {
                assert!(retry.result.is_ok());
            }
        } else {
            assert!(report.decision.explanation().is_some());
            assert_eq!(fixture.state.lock().unwrap().mode, BASELINE_RAW);
        }
        success
    });
}

#[test]
fn mismatched_capture_monitor_cannot_claim_or_write_mode() {
    let fixture = Fixture::new(Scenario::None);
    let (logger, _) = diagnostics();
    let denied = prepare_with(
        Request {
            expected_monitor_interface: Some(format!("{}-1", fixture.name)),
            ..fixture.request(REQUESTED, true)
        },
        logger.clone(),
        || false,
        fixture.clone(),
    );
    denied.decision.check_result(false).unwrap();
    assert_eq!(denied.result.err(), Some(Failure::Source));
    assert!(fixture.state.lock().unwrap().writes.is_empty());

    let healthy = prepare_with(
        Request {
            expected_monitor_interface: Some(format!("{}-0", fixture.name.to_ascii_uppercase())),
            ..fixture.request(REQUESTED, true)
        },
        logger,
        || false,
        fixture.clone(),
    );
    healthy
        .decision
        .check(Some(Disposition::Fulfilled))
        .unwrap();
    let session = healthy.result.unwrap();
    assert_eq!(session.mode(), REQUESTED);
    drop(session);
    assert_eq!(fixture.state.lock().unwrap().writes, [TARGET, BASELINE_RAW]);
}

#[test]
fn compatible_existing_output_preserves_peers_and_reports_refresh_fallback() {
    let fixture = Fixture::new(Scenario::None);
    fixture.state.lock().unwrap().paths = 2;
    let (logger, warnings) = diagnostics();
    let existing = prepare_with(
        fixture.request(BASELINE, false),
        logger.clone(),
        || false,
        fixture.clone(),
    );
    existing
        .decision
        .check(Some(Disposition::Fulfilled))
        .unwrap();
    let session = existing.result.unwrap();
    assert_eq!(session.mode(), BASELINE);
    drop(session);
    let fallback = prepare_with(
        fixture.request(
            Mode {
                refresh_millihz: 120000,
                ..BASELINE
            },
            false,
        ),
        logger.clone(),
        || false,
        fixture.clone(),
    );
    fallback
        .decision
        .check(Some(Disposition::Changed(FailureAction::UseFallback)))
        .unwrap();
    assert!(fallback.result.as_ref().unwrap().used_mode_fallback());
    assert_eq!(fallback.result.as_ref().unwrap().mode(), BASELINE);
    drop(fallback);
    assert!(warnings.try_iter().any(|record| {
        matches!(record, Diagnostic::Warning(warning) if warning.operation == PREPARE)
    }));

    let resize = prepare_with(
        fixture.request(REQUESTED, true),
        logger.clone(),
        || false,
        fixture.clone(),
    );
    assert_eq!(resize.result.err(), Some(Failure::PeerLayout));
    assert!(fixture.state.lock().unwrap().writes.is_empty());

    let requested_refresh = Mode {
        refresh_millihz: 120000,
        ..BASELINE
    };
    let refresh = prepare_with(
        fixture.request(requested_refresh, true),
        logger,
        || false,
        fixture.clone(),
    );
    refresh
        .decision
        .check(Some(Disposition::Fulfilled))
        .unwrap();
    let session = refresh.result.unwrap();
    assert_eq!(session.mode(), requested_refresh);
    drop(session);
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.writes, [REFRESH_ONLY, BASELINE_RAW]);
    assert_eq!(state.paths, 2);
}

#[test]
fn unverified_readback_rolls_back_the_acknowledged_temporary_mode() {
    let fixture = Fixture::new(Scenario::None);
    fixture.state.lock().unwrap().report_changed_mode = true;
    let (logger, _) = diagnostics();
    let report = prepare_with(
        fixture.request(REQUESTED, true),
        logger,
        || false,
        fixture.clone(),
    );
    assert_eq!(report.result.err(), Some(Failure::Unverified));
    report.decision.check_result(false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let state = fixture.state.lock().unwrap();
        if state.mode == BASELINE_RAW {
            assert_eq!(state.writes, [TARGET, BASELINE_RAW]);
            break;
        }
        assert!(Instant::now() < deadline);
        drop(state);
        thread::yield_now();
    }
}

#[test]
fn retirement_leaves_external_mode_and_reassigned_name_alone() {
    #[derive(Clone, Copy)]
    enum ExternalChange {
        DriverMode,
        SignalRefresh,
        ReassignedName,
    }
    for change in [
        ExternalChange::DriverMode,
        ExternalChange::SignalRefresh,
        ExternalChange::ReassignedName,
    ] {
        let fixture = Fixture::new(Scenario::None);
        let (logger, warnings) = diagnostics();
        let active = prepare_with(
            fixture.request(REQUESTED, true),
            logger.clone(),
            || false,
            fixture.clone(),
        );
        let session = active.result.unwrap();
        let mut state = fixture.state.lock().unwrap();
        match change {
            ExternalChange::DriverMode => state.mode.hz = 144,
            ExternalChange::SignalRefresh => state.report_changed_mode = true,
            ExternalChange::ReassignedName => state.identity += 1,
        }
        drop(state);
        drop(session);
        assert_eq!(fixture.state.lock().unwrap().writes, [TARGET]);
        assert!(warnings.try_iter().any(|record| {
            matches!(record, Diagnostic::Warning(warning)
                if warning.operation == "provider.cleanup"
                    || warning.operation == "display_engine.windows.retire")
        }));
        let retry = prepare_with(
            fixture.request(REQUESTED, false),
            logger,
            || false,
            fixture.clone(),
        );
        if matches!(change, ExternalChange::ReassignedName) {
            assert_eq!(retry.result.err(), Some(Failure::Busy));
        } else {
            assert!(retry.result.as_ref().unwrap().used_mode_fallback());
        }
    }
}

#[test]
fn cancelled_apply_retains_claim_until_the_worker_restores() {
    let fixture = Fixture::new(Scenario::None);
    let (logger, _) = diagnostics();
    let (entered, applying) = mpsc::channel();
    let (resume, blocked) = mpsc::channel();
    {
        let mut state = fixture.state.lock().unwrap();
        state.entered_apply = Some(entered);
        state.resume_apply = Some(blocked);
    }
    let report = prepare_with(
        fixture.request(REQUESTED, true),
        logger.clone(),
        || applying.try_recv().is_ok(),
        fixture.clone(),
    );
    assert_eq!(report.result.err(), Some(Failure::Cancelled));

    let start = prepare_with(
        fixture.request(BASELINE, false),
        logger.clone(),
        || false,
        fixture.clone(),
    );
    assert_eq!(start.result.err(), Some(Failure::Busy));
    resume.send(()).unwrap();

    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let result = prepare_with(
            fixture.request(BASELINE, false),
            logger.clone(),
            || false,
            fixture.clone(),
        )
        .result;
        match result {
            Ok(session) => {
                assert_eq!(session.mode(), BASELINE);
                assert_eq!(fixture.state.lock().unwrap().writes, [TARGET, BASELINE_RAW]);
                break;
            }
            Err(Failure::Busy) if Instant::now() < deadline => thread::yield_now(),
            Err(cause) => panic!("fixture did not release its mode: {cause}"),
        }
    }
}

#[cfg(target_os = "windows")]
#[test]
fn native_enumeration_and_read_only_preparation() {
    let outputs = match active_outputs() {
        Ok(outputs) => outputs,
        Err(cause) => {
            eprintln!("Windows display enumeration unavailable: {cause}");
            return;
        }
    };
    let Some(output) = outputs.first() else {
        eprintln!("Windows display enumeration found no verified physical output");
        return;
    };
    let (logger, _) = diagnostics();
    let report = prepare(
        Request {
            device_name: output.device_name.clone(),
            expected_monitor_interface: None,
            mode: output.mode,
            allow_temporary_mode: false,
        },
        logger,
        || false,
    );
    assert_eq!(report.result.as_ref().map(Session::output), Ok(output));
    report.decision.check(Some(Disposition::Fulfilled)).unwrap();
    eprintln!("Windows verified a physical desktop and prepared it without a display write");
}
