use crate::{
    FramePlane, LinuxDeviceCapture,
    snapshot::{CapturedFrame, Snapshotter},
};
use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
use std::fmt;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use vibeshine_sdk::{
    logging::{Diagnostic, FailureAction, Logger, Warning},
    outcome::Decision,
};

// Leave room for the DRM presentation wait and broker overhead within
// the client's 100 ms response deadline. Completed copies wake immediately.
const COPY_REPLY_WAIT: Duration = Duration::from_millis(40);
const PREPARATION_WAIT: Duration = Duration::from_secs(2);
const COPY_FAILURE_WAIT: Duration = Duration::from_millis(2500);
const DIAGNOSTIC_QUEUE_SIZE: usize = 32;
const SNAPSHOT_GATE: &str = "/run/vibeshine-virtual-screen/snapshot.lock";

#[derive(Debug)]
pub(super) struct SnapshotFailure {
    cause: io::Error,
    decision: Decision,
}

impl SnapshotFailure {
    pub(super) fn decision(&self) -> &Decision {
        &self.decision
    }
}

impl fmt::Display for SnapshotFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "GPU snapshot failed: {}", self.cause)
    }
}

impl std::error::Error for SnapshotFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

pub(super) struct Snapshots {
    worker: Option<Worker>,
    contended_since: Option<Instant>,
    logger: Logger,
    warning: Option<(&'static str, Decision)>,
}

impl Snapshots {
    pub(super) fn with_logger(logger: Logger) -> Self {
        Self {
            worker: None,
            contended_since: None,
            logger,
            warning: None,
        }
    }

    pub(super) fn capture(
        &mut self,
        device: &mut LinuxDeviceCapture,
    ) -> io::Result<Option<CapturedFrame>> {
        let mut budget = COPY_REPLY_WAIT;
        if let Some(worker) = &mut self.worker {
            if worker.busy {
                // A fenced delivery leaves a retirement event. Consume it and
                // use the remaining wait budget for this request's new frame.
                let start = Instant::now();
                let result = worker.wait_for_copy(budget);
                if worker.busy || !matches!(result, Ok(None)) {
                    return self.copy_result(result);
                }
                budget = budget.saturating_sub(start.elapsed());
            }
            if worker.prepared().is_none() {
                // GPU setup runs without holding a KMS frame lease. In
                // particular, don't drain or skip the only frame of an idle
                // display while EGL is getting ready.
                return Ok(None);
            }
        }
        let Some(frame) = device.capture()? else {
            return Ok(None);
        };
        if !Snapshotter::required(&frame.frame) {
            self.contended_since = None;
            device.consume_frame(&frame.frame);
            self.warning = None;
            return Ok(Some(frame));
        }
        let gate = match self.claim() {
            Ok(Some(gate)) => gate,
            // Leave the cursor unchanged. An idle desktop may never offer
            // another presentation, even after the other copy completes.
            Ok(None) => return Ok(None),
            Err(reason) => {
                device.consume_frame(&frame.frame);
                return self.fallback(frame, reason);
            }
        };
        let Some(worker) = &mut self.worker else {
            match Worker::start(self.logger.clone(), gate, Snapshotter::prepare) {
                Ok(worker) => {
                    self.worker = Some(worker);
                    return Ok(None);
                }
                Err(_) => {
                    device.consume_frame(&frame.frame);
                    return self.fallback(
                        frame,
                        "The capture broker could not start its GPU snapshot worker",
                    );
                }
            }
        };
        device.consume_frame(&frame.frame);
        let native = match device.snapshot_source(&frame.frame) {
            Ok(Some(native)) => native,
            Ok(None) => {
                return self.fallback(
                    frame,
                    "The producer export did not match the leased presentation",
                );
            }
            Err(_) => {
                return self.fallback(
                    frame,
                    "The DRM driver did not provide a usable matched producer export",
                );
            }
        };
        match worker.submit(Job {
            frame,
            native,
            gate,
        }) {
            None => {
                let result = worker.wait_for_copy(budget);
                self.copy_result(result)
            }
            Some(frame) => {
                self.fallback(frame, "The GPU snapshot worker could not accept the frame")
            }
        }
    }

    fn claim(&mut self) -> Result<Option<OwnedFd>, &'static str> {
        if !Snapshotter::available() {
            return Err("This Virtual Screen build has no EGL and GBM snapshot support");
        }
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.initialized != Some(true))
        {
            return Err(
                "No NVIDIA render node initialized the EGL snapshot path before the preparation deadline",
            );
        }
        claim_gate(&mut self.contended_since, acquire_system_gate())
    }

    fn copy_result(
        &mut self,
        result: io::Result<Option<CapturedFrame>>,
    ) -> io::Result<Option<CapturedFrame>> {
        match result {
            Ok(frame) => {
                if frame.is_some() {
                    self.warning = None;
                }
                Ok(frame)
            }
            Err(error) => {
                let decision = Decision::explained(
                    &self.logger,
                    Warning::new(
                        "Virtual Screen GPU snapshot unavailable",
                        &error.to_string(),
                        "This capture provider stops. The host can assess another route.",
                    )
                    .for_operation("virtual_screen.snapshot", FailureAction::FailOperation),
                );
                Err(io::Error::new(
                    error.kind(),
                    SnapshotFailure {
                        cause: error,
                        decision,
                    },
                ))
            }
        }
    }

    fn fallback(
        &mut self,
        frame: CapturedFrame,
        reason: &'static str,
    ) -> io::Result<Option<CapturedFrame>> {
        if let Some((previous, decision)) = &self.warning
            && *previous == reason
        {
            return Ok(Some(frame.with_decision(decision.clone())));
        }
        let decision = Decision::explained(
            &self.logger,
            Warning::new(
                "Virtual Screen GPU snapshot unavailable",
                reason,
                "Capture supplies the protected lease for this frame.",
            )
            .for_operation("virtual_screen.snapshot", FailureAction::UseFallback),
        );
        self.warning = Some((reason, decision.clone()));
        Ok(Some(frame.with_decision(decision)))
    }

    pub(super) fn retire(self) {
        if let Some(worker) = self.worker
            && worker.retire().is_err()
        {
            let _ = self.logger.record_warning(
                Warning::new(
                    "Virtual Screen GPU snapshot worker stopped unexpectedly",
                    "The snapshot worker did not complete its normal retirement",
                    "Capture for the closed connection is finished.",
                )
                .for_operation("virtual_screen.snapshot.cleanup", FailureAction::Degrade),
            );
        }
    }
}

struct Job {
    frame: CapturedFrame,
    native: Vec<FramePlane>,
    gate: OwnedFd,
}

enum CopyReply {
    // The consumer owns a fenced destination. EGL still owns a source read.
    Fenced(CapturedFrame),
    // Normal synchronous completion, including a guarded fallback.
    Complete(CapturedFrame),
    // The previously delivered frame retired. Never deliver it twice.
    Retired,
}

struct Worker {
    jobs: SyncSender<Job>,
    frames: Receiver<io::Result<CopyReply>>,
    preparation: Receiver<bool>,
    preparation_started: Instant,
    initialized: Option<bool>,
    thread: JoinHandle<()>,
    stopping: Arc<AtomicBool>,
    busy: bool,
    busy_since: Option<Instant>,
}

impl Worker {
    fn start(
        logger: Logger,
        gate: OwnedFd,
        prepare: fn(&mut Snapshotter) -> bool,
    ) -> io::Result<Self> {
        let preparation_started = Instant::now();
        let (jobs, queue) = mpsc::sync_channel::<Job>(1);
        let (ready, frames) = mpsc::sync_channel(1);
        let (prepared, preparation) = mpsc::sync_channel(1);
        let stopping = Arc::new(AtomicBool::new(false));
        let cancelled = stopping.clone();
        let thread = thread::Builder::new()
            .name("virtual-screen-snapshot".into())
            .spawn(move || {
                // Keep the active claim outside the unwind boundary. Neither
                // a panic nor an early fenced reply proves the read retired.
                let mut active_gate = Some(gate);
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    let mut snapshot = Snapshotter::new(logger.clone());
                    let initialized = prepare(&mut snapshot);
                    drop(active_gate.take());
                    if prepared.send(initialized).is_err() || !initialized {
                        return;
                    }
                    while let Ok(job) = queue.recv() {
                        if cancelled.load(Ordering::Acquire) {
                            break;
                        }
                        active_gate = Some(job.gate);
                        let CapturedFrame { frame, decision } = job.frame;
                        let mut result = snapshot.copy(frame, job.native);
                        let published = if matches!(result, Ok(None))
                            && let Some(frame) = snapshot.fenced_frame()
                        {
                            let fenced = CapturedFrame { frame, decision: decision.clone() };
                            if ready.send(Ok(CopyReply::Fenced(fenced))).is_err() {
                                snapshot.retire_after_disconnect();
                                break;
                            }
                            true
                        } else {
                            false
                        };
                        while matches!(&result, Ok(None))
                            && !snapshot.can_capture()
                            && !cancelled.load(Ordering::Acquire)
                        {
                            result = snapshot.wait_for_copy();
                        }
                        if result.is_err() && !snapshot.can_capture() {
                            // Queue the cleanup outcome before publishing the
                            // failed result that lets the broker close its socket.
                            snapshot.report_pending_retirement();
                        }
                        let settled = result.map(|frame| match frame {
                            Some(frame) if !published => CopyReply::Complete(frame.with_decision(decision)),
                            _ => CopyReply::Retired,
                        });
                        if !complete_copy(settled, !snapshot.can_capture(), &ready, || {
                            // An error after submission can still leave a GPU read.
                            snapshot.retire_after_disconnect();
                        }) {
                            break;
                        }
                        // Publish first so allocation overlaps consumption of
                        // this picture and the wait for the next presentation.
                        if !cancelled.load(Ordering::Acquire) {
                            snapshot.prepare_next();
                        }
                        // complete_copy returns true only after confirmed
                        // retirement. An idle connection owns no GPU claim.
                        drop(active_gate.take());
                    }
                }));
                if outcome.is_err() {
                    let _ = logger.record_warning(
                        Warning::new(
                            "Virtual Screen snapshot worker stopped unexpectedly",
                            "The snapshot worker panicked while its GPU resources may still be in use",
                            "Capture may use the protected frame, or this provider may stop if its snapshot was already submitted; the broker retains its resources.",
                        )
                        .for_operation("virtual_screen.snapshot.cleanup", FailureAction::Degrade),
                    );
                    // Drop channels first so the host can continue. A panic may
                    // have left an uncertain GPU read: keep the gate and this
                    // process alive, including any resources retained by Drop.
                    drop(prepared);
                    drop(ready);
                    drop(queue);
                    loop {
                        thread::park();
                    }
                }
            })?;
        Ok(Self {
            jobs,
            frames,
            preparation,
            preparation_started,
            initialized: None,
            thread,
            stopping,
            busy: false,
            busy_since: None,
        })
    }

    fn prepared(&mut self) -> Option<bool> {
        poll_preparation(
            &mut self.initialized,
            &self.preparation,
            self.preparation_started.elapsed(),
        )
    }

    fn submit(&mut self, job: Job) -> Option<CapturedFrame> {
        match self.jobs.try_send(job) {
            Ok(()) => {
                self.busy = true;
                self.busy_since = Some(Instant::now());
                None
            }
            Err(TrySendError::Full(job) | TrySendError::Disconnected(job)) => Some(job.frame),
        }
    }

    fn wait_for_copy(&mut self, budget: Duration) -> io::Result<Option<CapturedFrame>> {
        let remaining = self.busy_since.map_or(budget, |started| {
            COPY_FAILURE_WAIT
                .saturating_sub(started.elapsed())
                .min(budget)
        });
        let result = match self.frames.recv_timeout(remaining) {
            Ok(Ok(CopyReply::Fenced(frame))) => return Ok(Some(frame)),
            Ok(Ok(CopyReply::Complete(frame))) => Ok(Some(frame)),
            Ok(Ok(CopyReply::Retired)) => Ok(None),
            Ok(Err(error)) => Err(error),
            Err(RecvTimeoutError::Timeout) => {
                if self
                    .busy_since
                    .is_some_and(|started| started.elapsed() >= COPY_FAILURE_WAIT)
                {
                    return Err(io::Error::new(
                        ErrorKind::TimedOut,
                        "the GPU snapshot worker did not return before its deadline",
                    ));
                }
                return Ok(None);
            }
            Err(RecvTimeoutError::Disconnected) => Err(io::Error::new(
                ErrorKind::BrokenPipe,
                "the GPU snapshot worker closed its result channel",
            )),
        };
        self.busy = false;
        self.busy_since = None;
        result
    }

    fn retire(self) -> thread::Result<()> {
        self.stopping.store(true, Ordering::Release);
        drop(self.jobs);
        drop(self.frames);
        self.thread.join()
    }
}

fn poll_preparation(
    initialized: &mut Option<bool>,
    preparation: &Receiver<bool>,
    elapsed: Duration,
) -> Option<bool> {
    if initialized.is_none() {
        *initialized = match preparation.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Disconnected) => Some(false),
            Err(TryRecvError::Empty) if elapsed >= PREPARATION_WAIT => Some(false),
            Err(TryRecvError::Empty) => None,
        };
    }
    *initialized
}

fn claim_gate(
    waiting: &mut Option<Instant>,
    result: io::Result<OwnedFd>,
) -> Result<Option<OwnedFd>, &'static str> {
    match result {
        Ok(gate) => {
            *waiting = None;
            Ok(Some(gate))
        }
        Err(error) if error.kind() == ErrorKind::WouldBlock => {
            if waiting.get_or_insert_with(Instant::now).elapsed() < PREPARATION_WAIT {
                Ok(None)
            } else {
                Err("Another GPU snapshot still owns the gate after the preparation deadline")
            }
        }
        Err(_) => Err("The capture broker could not verify and lock the GPU snapshot gate"),
    }
}

fn acquire_system_gate() -> io::Result<OwnedFd> {
    let path = Path::new(SNAPSHOT_GATE);
    for directory in path.parent().into_iter().flat_map(Path::ancestors) {
        super::pool::require_trusted_dir(directory, 0)?;
    }
    acquire_gate(path, 0)
}

fn acquire_gate(path: &Path, owner: u32) -> io::Result<OwnedFd> {
    let file = File::from(open(
        path,
        OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )?);
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != owner
        || metadata.nlink() != 1
        || metadata.mode() & 0o7777 != 0o600
    {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "untrusted GPU snapshot gate",
        ));
    }
    flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    Ok(file.into())
}

// A plugin warning must not make capture or GPU retirement wait for a slow
// journal sink. One bounded queue and one sink thread belong to this broker.
pub(super) fn asynchronous_logger(downstream: Logger) -> Logger {
    let (send, receive) = mpsc::sync_channel(DIAGNOSTIC_QUEUE_SIZE);
    if thread::Builder::new()
        .name("virtual-screen-diagnostics".into())
        .spawn(move || {
            for event in receive {
                let _ = match event {
                    Diagnostic::Warning(warning) => downstream.record_warning(warning),
                    Diagnostic::Failure(failure) => downstream.record(failure),
                    Diagnostic::Log(record) => downstream.record_log(record),
                };
            }
        })
        .is_err()
    {
        return Logger::with_diagnostics(|_| {
            Err(io::Error::other("diagnostic worker unavailable"))
        });
    }
    Logger::with_diagnostics(move |event| {
        send.try_send(event.clone())
            .map_err(|_| io::Error::other("diagnostic queue unavailable"))
    })
}

// A failed submitted read must be reported while its source remains guarded.
// The worker then retains that guard until the read really completes. This
// allows the broker to close the connection before waiting for GPU retirement.
fn complete_copy<T>(
    result: io::Result<T>,
    pending: bool,
    ready: &SyncSender<io::Result<T>>,
    retire: impl FnOnce(),
) -> bool {
    if pending {
        if result.is_err() {
            let _ = ready.send(result);
        }
        retire();
        false
    } else {
        ready.send(result).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::Mutex;
    use vibeshine_sdk::logging::Diagnostic;

    #[test]
    fn failed_gpu_read_is_reported_before_its_guard_can_be_released() {
        struct Guard(SyncSender<()>);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }

        let (ready, result) = mpsc::sync_channel::<io::Result<Option<()>>>(1);
        let (dropped, drop_notice) = mpsc::sync_channel(1);
        let (release, wait_for_release) = mpsc::sync_channel(1);
        let guard = Guard(dropped);
        let worker = thread::spawn(move || {
            let continued = complete_copy(
                Err(io::Error::other("GPU completion unknown")),
                true,
                &ready,
                || {
                    wait_for_release.recv().unwrap();
                    drop(guard);
                },
            );
            assert!(!continued);
        });

        let error = result
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .unwrap_err();
        assert_eq!(error.to_string(), "GPU completion unknown");
        assert!(matches!(drop_notice.try_recv(), Err(TryRecvError::Empty)));
        release.send(()).unwrap();
        drop_notice.recv_timeout(Duration::from_secs(1)).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn snapshot_error_reaches_caller_even_if_diagnostics_fail() {
        let (send, warnings) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |record| {
            send.send(record.clone()).unwrap();
            Err(io::Error::other("diagnostic sink unavailable"))
        });
        let mut snapshots = Snapshots::with_logger(logger);
        let error = snapshots
            .copy_result(Err(io::Error::other("GPU completion unknown")))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "GPU snapshot failed: GPU completion unknown"
        );
        let Diagnostic::Warning(warning) = warnings.try_recv().unwrap() else {
            panic!("expected a failure warning");
        };
        assert_eq!(warning.action, FailureAction::FailOperation);
        assert!(warning.outcome.contains("host can assess another route"));
        let failure = error
            .get_ref()
            .unwrap()
            .downcast_ref::<SnapshotFailure>()
            .unwrap();
        assert_eq!(failure.decision().explanation(), Some(&warning));
    }

    #[test]
    fn stalled_preparation_selects_the_guarded_frame_fallback() {
        let (send, receive) = mpsc::channel();
        let mut initialized = None;
        assert_eq!(
            poll_preparation(
                &mut initialized,
                &receive,
                PREPARATION_WAIT - Duration::from_millis(1)
            ),
            None
        );
        assert_eq!(
            poll_preparation(&mut initialized, &receive, PREPARATION_WAIT),
            Some(false)
        );
        send.send(true).unwrap();
        assert_eq!(
            poll_preparation(&mut initialized, &receive, PREPARATION_WAIT),
            Some(false)
        );
    }

    #[test]
    fn fenced_reply_keeps_the_worker_busy_until_retirement_or_error() {
        let (jobs, queue) = mpsc::sync_channel(1);
        let (ready, frames) = mpsc::sync_channel(1);
        let (_prepared, preparation) = mpsc::sync_channel(1);
        let mut worker = Worker {
            jobs,
            frames,
            preparation,
            preparation_started: Instant::now(),
            initialized: Some(true),
            thread: thread::spawn(|| {}),
            stopping: Arc::new(AtomicBool::new(false)),
            busy: false,
            busy_since: None,
        };
        let decision = Decision::with_explanation(
            Warning::new(
                "Calibration unavailable",
                "No calibration table",
                "The frame uses its original RGB values.",
            )
            .for_operation("virtual_screen.calibration", FailureAction::Degrade),
        );
        for sequence in 1..=2 {
            let frame = CapturedFrame {
                frame: crate::VirtualFrame {
                    width: 4,
                    height: 4,
                    fourcc: u32::from_le_bytes(*b"AR24"),
                    modifier: 0,
                    sequence,
                    timestamp_ns: sequence * 100,
                    color: crate::FrameColor::Srgb,
                    gamma_lut: None,
                    planes: vec![FramePlane {
                        dma_buf: File::open("/dev/zero").unwrap().into(),
                        acquire_fence: Some(File::open("/dev/null").unwrap().into()),
                        pitch: 16,
                        offset: 0,
                    }],
                },
                decision: decision.clone(),
            };
            assert!(
                worker
                    .submit(Job {
                        frame,
                        gate: File::open("/dev/null").unwrap().into(),
                        native: vec![]
                    })
                    .is_none()
            );
            let job = queue.recv().unwrap();
            ready.send(Ok(CopyReply::Fenced(job.frame))).unwrap();
            let delivered = worker.wait_for_copy(Duration::ZERO).unwrap().unwrap();
            assert_eq!(delivered.decision, decision);
            assert_eq!(delivered.frame.sequence, sequence);
            assert!(worker.wait_for_copy(Duration::ZERO).unwrap().is_none());
            assert!(worker.busy);
            if sequence == 1 {
                ready.send(Ok(CopyReply::Retired)).unwrap();
                assert!(worker.wait_for_copy(Duration::ZERO).unwrap().is_none());
            } else {
                ready
                    .send(Err(io::Error::other("retirement failed")))
                    .unwrap();
                assert_eq!(
                    worker
                        .wait_for_copy(Duration::ZERO)
                        .unwrap_err()
                        .to_string(),
                    "retirement failed"
                );
            }
            assert!(!worker.busy);
            assert!(worker.busy_since.is_none());
        }
        worker.retire().unwrap();
    }

    #[test]
    fn a_copy_that_finishes_after_a_short_poll_is_returned_to_the_current_request() {
        let (jobs, _queue) = mpsc::sync_channel(1);
        let (ready, frames) = mpsc::sync_channel(1);
        let (_prepared, preparation) = mpsc::sync_channel(1);
        let mut worker = Worker {
            jobs,
            frames,
            preparation,
            preparation_started: Instant::now(),
            initialized: Some(true),
            thread: thread::spawn(move || {
                thread::sleep(Duration::from_millis(8));
                ready.send(Err(io::Error::other("copy failed"))).unwrap();
            }),
            stopping: Arc::new(AtomicBool::new(false)),
            busy: true,
            busy_since: Some(Instant::now()),
        };
        assert_eq!(
            worker.wait_for_copy(COPY_REPLY_WAIT).unwrap_err().kind(),
            ErrorKind::Other
        );
        assert!(!worker.busy);
        worker.retire().unwrap();
    }

    #[test]
    fn stalled_worker_reports_failure_without_waiting_for_driver() {
        let (jobs, _queue) = mpsc::sync_channel(1);
        let (_ready, frames) = mpsc::sync_channel(1);
        let (_prepared, preparation) = mpsc::sync_channel(1);
        let mut worker = Worker {
            jobs,
            frames,
            preparation,
            preparation_started: Instant::now(),
            initialized: Some(true),
            thread: thread::spawn(|| {}),
            stopping: Arc::new(AtomicBool::new(false)),
            busy: true,
            busy_since: Some(Instant::now() - COPY_FAILURE_WAIT),
        };
        assert_eq!(
            worker.wait_for_copy(COPY_REPLY_WAIT).unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        worker.retire().unwrap();
    }

    #[test]
    fn stalled_diagnostic_sink_does_not_block_failure_reporting() {
        let (started, entered) = mpsc::sync_channel(1);
        let (release, blocked) = mpsc::sync_channel::<()>(1);
        let blocked = Mutex::new(blocked);
        let sink = Logger::with_diagnostics(move |_| {
            let _ = started.try_send(());
            let _ = blocked.lock().unwrap().recv();
            Ok(())
        });
        let logger = asynchronous_logger(sink);
        logger
            .log_warning("initial", "sink test", "test proceeds")
            .unwrap();
        entered.recv_timeout(Duration::from_secs(1)).unwrap();
        // The sink is now blocked. Submission still returns immediately, and
        // eventually reports a full queue instead of creating more threads.
        let mut full = false;
        for _ in 0..=DIAGNOSTIC_QUEUE_SIZE {
            if logger
                .log_warning("failure", "sink blocked", "capture can continue")
                .is_err()
            {
                full = true;
                break;
            }
        }
        assert!(full);
        drop(logger);
        drop(release);
    }

    fn alternate_workers(
        prepare: fn(&mut Snapshotter) -> bool,
        frames: usize,
        mut exercise: impl FnMut(&mut Worker, OwnedFd, u64),
    ) {
        let directory = std::env::temp_dir().join(format!(
            "vibeshine-monitor-gate-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("snapshot.lock");
        let acquire = || acquire_gate(&path, rustix::process::geteuid().as_raw());
        let take = || {
            let mut waiting = None;
            loop {
                if let Some(gate) = claim_gate(&mut waiting, acquire()).unwrap() {
                    return gate;
                }
                thread::yield_now();
            }
        };
        let make_worker = || {
            let mut worker = Worker::start(Logger::stderr("test"), take(), prepare).unwrap();
            while worker.prepared().is_none() {
                thread::yield_now();
            }
            assert_eq!(worker.initialized, Some(true));
            worker
        };
        let mut workers = [make_worker(), make_worker()];
        for sequence in 0..frames {
            let gate = take();
            let mut waiting = None;
            assert!(claim_gate(&mut waiting, acquire()).unwrap().is_none());
            waiting = Some(Instant::now() - PREPARATION_WAIT);
            assert!(claim_gate(&mut waiting, acquire()).is_err());
            exercise(&mut workers[sequence % 2], gate, sequence as u64 + 1);
            drop(take());
            assert!(claim_gate(&mut waiting, acquire()).unwrap().is_some());
            assert!(waiting.is_none());
        }
        for worker in workers {
            worker.retire().unwrap();
        }
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn idle_workers_can_take_turns_without_unlocking_an_in_flight_read() {
        // The production worker and locks run without an EGL device.
        // An absent native plane exercises its guarded frame fallback.
        alternate_workers(
            |_| true,
            4,
            |worker, gate, sequence| {
                let frame = CapturedFrame {
                    frame: super::super::tests::test_frame(sequence),
                    decision: Decision::fulfilled(),
                };
                assert!(
                    worker
                        .submit(Job {
                            frame,
                            native: vec![],
                            gate
                        })
                        .is_none()
                );
                let delivered = worker.wait_for_copy(COPY_FAILURE_WAIT).unwrap().unwrap();
                assert_eq!(delivered.frame.sequence, sequence);
                assert!(delivered.decision.explanation().is_some());
            },
        );
    }

    #[cfg(all(vibeshine_capture_snapshot, target_endian = "little"))]
    #[test]
    #[ignore = "requires snapshot-target and an NVIDIA render device"]
    fn independent_gpu_workers_copy_two_tiled_sources() {
        use super::super::wire::{self, Version};
        use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
        use std::{
            os::fd::AsFd,
            process::{Command, Stdio},
        };
        let (socket, target) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        let mut child = Command::new(std::env::var_os("VIBESHINE_TEST_SNAPSHOT_TARGET").unwrap())
            .arg(std::env::var_os("VIBESHINE_TEST_RENDER_NODE").unwrap())
            .arg("--workers")
            .stdout(Stdio::from(target))
            .spawn()
            .unwrap();
        let version = Version::Legacy;
        alternate_workers(Snapshotter::prepare, 16, |worker, gate, sequence| {
            let (mut source, _) = wire::recv_frame(socket.as_fd(), version)
                .unwrap()
                .frame(version)
                .unwrap();
            source.sequence = sequence;
            let plane = &source.planes[0];
            let original = rustix::fs::fstat(&plane.dma_buf).unwrap().st_ino;
            let native = vec![FramePlane {
                dma_buf: plane.dma_buf.try_clone().unwrap(),
                pitch: plane.pitch,
                offset: plane.offset,
                acquire_fence: None,
            }];
            let frame = CapturedFrame {
                frame: source,
                decision: Decision::fulfilled(),
            };
            assert!(
                worker
                    .submit(Job {
                        frame,
                        native,
                        gate
                    })
                    .is_none()
            );
            let mut copy = worker.wait_for_copy(COPY_FAILURE_WAIT).unwrap().unwrap();
            assert_eq!(copy.decision, Decision::fulfilled());
            assert_eq!(copy.frame.sequence, sequence);
            assert_ne!(
                rustix::fs::fstat(&copy.frame.planes[0].dma_buf)
                    .unwrap()
                    .st_ino,
                original
            );
            if worker.busy {
                assert!(worker.wait_for_copy(COPY_FAILURE_WAIT).unwrap().is_none());
                assert!(!worker.busy);
            }
            // EGL has confirmed retirement. The producer independently
            // imports and reads each returned image to verify its pixels.
            assert!(copy.frame.planes[0].acquire_fence.take().is_some());
            wire::frame(socket.as_fd(), &copy.frame, version, &copy.decision).unwrap();
        });
        drop(socket);
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn snapshot_gate_child() {
        let Ok(path) = std::env::var("VIBESHINE_SNAPSHOT_TEST_GATE_PATH") else {
            return;
        };
        let held = std::env::var("VIBESHINE_SNAPSHOT_TEST_GATE_HELD").unwrap() == "1";
        let result = acquire_gate(Path::new(&path), rustix::process::geteuid().as_raw());
        assert_eq!(result.is_err(), held);
    }

    #[test]
    fn gate_is_shared_between_brokers_and_rejects_untrusted_files() {
        let directory = std::env::temp_dir().join(format!(
            "vibeshine-snapshot-gate-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("snapshot.lock");
        let owner = rustix::process::geteuid().as_raw();
        let gate = acquire_gate(&path, owner).unwrap();
        let run_child = |held: &str| {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "broker::snapshots::tests::snapshot_gate_child"])
                .env("VIBESHINE_SNAPSHOT_TEST_GATE_PATH", &path)
                .env("VIBESHINE_SNAPSHOT_TEST_GATE_HELD", held)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(String::from_utf8_lossy(&result.stdout).contains("running 1 test"));
        };
        run_child("1");
        drop(gate);
        run_child("0");
        let hardlink = directory.join("hardlink");
        std::fs::hard_link(&path, &hardlink).unwrap();
        assert!(acquire_gate(&path, owner).is_err());
        std::fs::remove_file(hardlink).unwrap();
        let symbolic = directory.join("symbolic");
        symlink(&path, &symbolic).unwrap();
        assert!(acquire_gate(&symbolic, owner).is_err());
        std::fs::remove_file(symbolic).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }
}
