//! A dedicated diagnostic stream keeps worker logs independent of state and provider RPC.
use super::{Diagnostic, Logger};
use std::io::{self, BufRead, Read, Write};
use std::sync::{Arc, Mutex, mpsc};
#[cfg(any(target_os = "linux", windows))]
use std::sync::{
    OnceLock,
    atomic::{AtomicU64, Ordering},
};
use std::{thread, time::Duration};

// Validated strings are at most 640 bytes before JSON escaping.
const MAX_LINE: u64 = 2048;
const BUFFER_CAPACITY: usize = 64;
const DRAIN_BUDGET: Duration = Duration::from_millis(25);

/// Available throughout the worker lifetime, including provider startup and teardown.
pub fn logger() -> Logger {
    // Earlier hosts accept only the original failure schema. Keep all three
    // explanations readable there without writing the warning twice.
    if std::env::var_os("VIBESHINE_STRUCTURED_WARNINGS").as_deref()
        != Some(std::ffi::OsStr::new("1"))
    {
        return Logger::new(write_record);
    }
    let supports_levels =
        std::env::var_os("VIBESHINE_LOG_LEVELS").as_deref() == Some(std::ffi::OsStr::new("1"));
    Logger::with_diagnostics(move |event| write_compatible(event, supports_levels, write_record))
}

fn write_compatible(
    event: &Diagnostic,
    supports_levels: bool,
    write: impl FnOnce(&Diagnostic) -> io::Result<()>,
) -> io::Result<()> {
    match event {
        Diagnostic::Log(_) if !supports_levels => Ok(()),
        _ => write(event),
    }
}

fn write_record(event: &impl serde::Serialize) -> io::Result<()> {
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');
    io::stderr().lock().write_all(&line)
}

/// Keep a timed worker operation independent of the stderr writer. Submit each
/// diagnostic to the bounded queue before completing the operation.
pub(crate) fn with_buffered_logger<T>(run: impl FnOnce(Logger) -> T) -> T {
    let downstream = logger();
    let (send, pending) = mpsc::sync_channel(BUFFER_CAPACITY);
    let (done, flushed) = mpsc::channel();
    let _ = thread::Builder::new()
        .name("worker-diagnostics".into())
        .spawn(move || {
            for event in pending {
                let _ = match event {
                    Diagnostic::Failure(failure) => downstream.record(failure),
                    Diagnostic::Warning(warning) => downstream.record_warning(warning),
                    Diagnostic::Log(record) => downstream.record_log(record),
                };
            }
            let _ = done.send(());
        });
    let sender = Arc::new(Mutex::new(Some(send)));
    let drain = DiagnosticDrain {
        sender: sender.clone(),
        flushed,
    };
    let logger = Logger::with_diagnostics(move |event| {
        let sender = sender.lock().map_err(|_| io::ErrorKind::BrokenPipe)?;
        sender
            .as_ref()
            .ok_or(io::ErrorKind::BrokenPipe)?
            .try_send(event.clone())
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => io::ErrorKind::WouldBlock.into(),
                mpsc::TrySendError::Disconnected(_) => io::ErrorKind::BrokenPipe.into(),
            })
    });
    let result = run(logger);
    drop(drain);
    result
}

struct DiagnosticDrain {
    sender: Arc<Mutex<Option<mpsc::SyncSender<Diagnostic>>>>,
    flushed: mpsc::Receiver<()>,
}

impl Drop for DiagnosticDrain {
    fn drop(&mut self) {
        self.sender
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let _ = self.flushed.recv_timeout(DRAIN_BUDGET);
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StageRecord {
    trace_stage: String,
    #[serde(default)]
    omitted: u32,
}

#[cfg(any(target_os = "linux", windows))]
pub(crate) fn stage(name: &'static str) {
    static QUEUE: OnceLock<Option<mpsc::SyncSender<&'static str>>> = OnceLock::new();
    static DROPPED: AtomicU64 = AtomicU64::new(0);
    let queue = QUEUE.get_or_init(|| {
        if std::env::var_os("VIBESHINE_TRACE_STAGES").as_deref() != Some("1".as_ref()) {
            return None;
        }
        let (send, receive) = mpsc::sync_channel::<&'static str>(32);
        thread::Builder::new()
            .name("worker-trace".into())
            .spawn(move || {
                for name in receive {
                    let _ = write_record(&StageRecord {
                        trace_stage: name.into(),
                        omitted: u32::try_from(DROPPED.swap(0, Ordering::Relaxed))
                            .unwrap_or(u32::MAX),
                    });
                }
            })
            .ok()?;
        Some(send)
    });
    if let Some(queue) = queue
        && queue.try_send(name).is_err()
    {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Trusted host end. Ignore unrelated stderr and malformed records. Bound memory
/// even when a worker writes arbitrary bytes without a newline.
pub fn forward(input: impl BufRead, logger: &Logger) -> io::Result<()> {
    forward_with_stages(input, logger, |_, _| {})
}

#[doc(hidden)]
pub fn forward_with_stages(
    mut input: impl BufRead,
    logger: &Logger,
    mut stage: impl FnMut(Option<String>, u32),
) -> io::Result<()> {
    let mut stage_window = std::time::Instant::now();
    let mut stages = 0;
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.by_ref().take(MAX_LINE).read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if !line.ends_with(b"\n") {
            input.skip_until(b'\n')?;
            continue;
        }
        // A malformed event or a failed sink must not disrupt worker RPC.
        match serde_json::from_slice(&line) {
            Ok(Diagnostic::Warning(warning)) => {
                let _ = logger.record_warning(warning);
            }
            Ok(Diagnostic::Failure(failure)) => {
                let _ = logger.record(failure);
            }
            Ok(Diagnostic::Log(record)) => {
                let _ = logger.record_log(record);
            }
            Err(_) => {
                if stage_window.elapsed() >= Duration::from_secs(1) {
                    stages = 0;
                    stage_window = std::time::Instant::now();
                }
                if let Ok(record) = serde_json::from_slice::<StageRecord>(&line)
                    && crate::trace::valid_stage(&record.trace_stage)
                {
                    let report = stages < 32;
                    stages += u32::from(report);
                    stage(
                        report.then_some(record.trace_stage),
                        if report { record.omitted.min(4096) } else { 1 },
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::{Failure, FailureAction, Level, LogRecord};
    use std::sync::{Arc, Mutex};

    #[test]
    fn new_records_require_host_capability() {
        let log = Diagnostic::Log(LogRecord::new(Level::Info, "ready"));
        let mut written = false;
        write_compatible(&log, false, |_| {
            written = true;
            Ok(())
        })
        .unwrap();
        assert!(!written);
        write_compatible(&log, true, |_| {
            written = true;
            Ok(())
        })
        .unwrap();
        assert!(written);

        let failure = Diagnostic::Failure(Failure::new(
            "display.init",
            FailureAction::Degrade,
            "missing",
        ));
        written = false;
        write_compatible(&failure, false, |_| {
            written = true;
            Ok(())
        })
        .unwrap();
        assert!(written);
    }

    #[test]
    fn forwards_leveled_records_and_rejects_invalid_messages() {
        let mut input =
            serde_json::to_vec(&Diagnostic::Log(LogRecord::new(Level::Info, "ready"))).unwrap();
        input.push(b'\n');
        input.extend(
            serde_json::to_vec(&Diagnostic::Log(LogRecord::new(
                Level::Error,
                "bad\nmessage",
            )))
            .unwrap(),
        );
        input.push(b'\n');
        let records = Arc::new(Mutex::new(Vec::new()));
        let logger = Logger::with_diagnostics({
            let records = records.clone();
            move |event| {
                records.lock().unwrap().push(event.clone());
                Ok(())
            }
        });
        forward(input.as_slice(), &logger).unwrap();
        assert_eq!(
            *records.lock().unwrap(),
            [Diagnostic::Log(LogRecord::new(Level::Info, "ready"))]
        );
    }

    #[test]
    fn only_complete_valid_worker_records_reach_the_bound_sink() {
        let event = Failure::new(
            "display.hdr",
            FailureAction::Degrade,
            "display supports SDR only",
        )
        .with_audit_id(9);
        let valid = serde_json::to_vec(&event).unwrap();
        let mut wire = vec![b'x'; MAX_LINE as usize * 2];
        wire.extend_from_slice(b"\nplugin crashed\n");
        let mut injected = serde_json::to_value(&event).unwrap();
        injected["plugin"] = "other plugin".into();
        wire.extend(serde_json::to_vec(&injected).unwrap());
        wire.push(b'\n');
        let mut invalid = event.clone();
        invalid.reason = " \n ".into();
        wire.extend(serde_json::to_vec(&invalid).unwrap());
        wire.push(b'\n');
        wire.extend(&valid);
        wire.push(b'\n');
        wire.extend(valid);
        let received = Arc::new(Mutex::new(Vec::new()));
        let logger = Logger::new({
            let received = received.clone();
            move |event| {
                received.lock().unwrap().push(event.clone());
                Ok(())
            }
        });
        forward(wire.as_slice(), &logger).unwrap();
        assert_eq!(*received.lock().unwrap(), [event]);
    }
}
