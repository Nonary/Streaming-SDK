//! Host supervision budget shared by in-process layers and isolated workers.
use std::io;
use std::sync::{OnceLock, mpsc};
use std::thread;
use std::time::Duration;
use vibeshine_sdk::lifecycle::CleanupFailure;
use vibeshine_sdk::logging::{Diagnostic, Logger};

pub const CLEANUP_GRACE: Duration = Duration::from_millis(250);
// Match the SDK's short flush window. Leave time to release resources even
// when the layer is already draining and the diagnostic sink has stalled.
pub(crate) const FAILURE_LOG_GRACE: Duration = Duration::from_millis(25);

/// A slow or panicking diagnostic sink must not hold the lifecycle caller.
/// Only the exceptional path starts a diagnostic thread.
pub fn warn_within(
    logger: &Logger,
    reason: impl Into<String>,
    warning: &'static str,
    outcome: &'static str,
    remaining: Duration,
) {
    let reason = CleanupFailure::new(reason);
    let logger = logger.clone();
    let (sent, delivery) = mpsc::channel();
    if thread::Builder::new()
        .name("vibe-cleanup-log".into())
        .spawn(move || {
            reason.warn(&logger, warning, outcome);
            let _ = sent.send(());
        })
        .is_ok()
    {
        let _ = delivery.recv_timeout(remaining);
    }
}

/// Keep a provider's failure reports off its owner thread. Repeated failures
/// share one bounded queue, even when the sink never returns. Attribute the
/// event on the calling thread before forwarding it to the original sink.
pub fn worker_logger(logger: &Logger) -> Logger {
    let downstream = logger.forwarded();
    let queue = OnceLock::new();
    let scoped = Logger::with_diagnostics(move |event| {
        let sender = queue.get_or_init(|| {
            let (send, pending) = mpsc::sync_channel(64);
            let sink = downstream.clone();
            thread::Builder::new()
                .name("vibe-worker-log".into())
                .spawn(move || {
                    for record in pending {
                        let _ = match record {
                            Diagnostic::Warning(warning) => sink.record_warning(warning),
                            Diagnostic::Failure(failure) => sink.record(failure),
                            Diagnostic::Log(log) => sink.record_log(log),
                        };
                    }
                })
                .ok()
                .map(|_| send)
        });
        sender
            .as_ref()
            .ok_or(io::ErrorKind::BrokenPipe)?
            .try_send(event.clone())
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => io::ErrorKind::WouldBlock.into(),
                mpsc::TrySendError::Disconnected(_) => io::ErrorKind::BrokenPipe.into(),
            })
    });
    match logger.owner() {
        Some(owner) => scoped.with_owner(owner),
        None => scoped,
    }
}
