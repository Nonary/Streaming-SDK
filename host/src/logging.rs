//! Host-scoped logging and diagnostics for plugins.
use std::io::{self, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

#[cfg(feature = "worker")]
pub mod worker;

/// The plugin's local decision. Stream admission and termination belong to the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "interfaces", derive(serde::Serialize, serde::Deserialize))]
pub enum FailureAction {
    FailOperation,
    UseFallback,
    Degrade,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "worker",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct Failure {
    pub operation: String,
    pub action: FailureAction,
    pub reason: String,
    pub audit_id: Option<u64>,
}

impl Failure {
    pub fn new(operation: &str, action: FailureAction, reason: &str) -> Self {
        Self {
            operation: operation.into(),
            action,
            reason: reason.into(),
            audit_id: None,
        }
    }

    pub fn with_audit_id(mut self, audit_id: u64) -> Self {
        self.audit_id = Some(audit_id);
        self
    }

    fn validate(&self) -> io::Result<()> {
        if !valid_operation(&self.operation) || self.reason.len() > 512 || !valid_text(&self.reason)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an operation identifier and a bounded, single-line failure reason",
            ));
        }
        Ok(())
    }
}

fn valid_operation(operation: &str) -> bool {
    !operation.is_empty()
        && operation.len() <= 128
        && operation
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

fn valid_text(text: &str) -> bool {
    !text.trim().is_empty()
        && !text
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

/// A user-facing decision, its cause and its concrete effect.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "interfaces",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct Warning {
    pub warning: String,
    #[cfg_attr(feature = "interfaces", serde(default))]
    pub reason: String,
    #[cfg_attr(feature = "interfaces", serde(default))]
    pub outcome: String,
    pub operation: String,
    pub action: FailureAction,
    pub audit_id: Option<u64>,
}

/// Severity describes a log event. It does not control stream policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "worker", derive(serde::Serialize, serde::Deserialize))]
pub enum Level {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
}

/// A general diagnostic. The host supplies the plugin identity and timestamp.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "worker",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct LogRecord {
    pub level: Level,
    pub message: String,
}

impl LogRecord {
    pub fn new(level: Level, message: impl Into<String>) -> Self {
        Self {
            level,
            message: message.into(),
        }
    }

    fn validate(&self) -> io::Result<()> {
        if self.message.trim().is_empty()
            || self.message.len() > 512
            || self
                .message
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a bounded, single-line log message",
            ));
        }
        Ok(())
    }
}

impl Warning {
    pub fn new(warning: &str, reason: &str, outcome: &str) -> Self {
        Self {
            warning: warning.into(),
            reason: reason.into(),
            operation: "feature.warning".into(),
            action: FailureAction::Degrade,
            audit_id: None,
            outcome: outcome.into(),
        }
    }

    pub fn for_operation(mut self, operation: &str, action: FailureAction) -> Self {
        self.operation = operation.into();
        self.action = action;
        self
    }

    pub fn with_audit_id(mut self, audit_id: u64) -> Self {
        self.audit_id = Some(audit_id);
        self
    }

    fn as_failure(&self) -> Failure {
        Failure {
            reason: format!(
                "{} | Reason: {} | Outcome: {}",
                self.warning, self.reason, self.outcome
            ),
            operation: self.operation.clone(),
            action: self.action,
            audit_id: self.audit_id,
        }
    }

    pub(crate) fn validate(&self) -> io::Result<()> {
        // Keep the combined legacy message in bounds without allocating a copy
        // when an adapter rechecks a persistent explanation on each frame.
        let size = self.warning.len()
            + self.reason.len()
            + self.outcome.len()
            + " | Reason: ".len()
            + " | Outcome: ".len();
        if size > 512
            || !valid_operation(&self.operation)
            || ![&self.warning, &self.reason, &self.outcome]
                .into_iter()
                .all(|s| valid_text(s))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "supply a log-safe operation, warning, reason and outcome",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "worker",
    derive(serde::Serialize, serde::Deserialize),
    serde(untagged)
)]
pub enum Diagnostic {
    Warning(Warning),
    Failure(Failure),
    Log(LogRecord),
}

type Sink = dyn Fn(&Diagnostic) -> io::Result<()> + Send + Sync;

/// The host supplies one logger per plugin and binds the identity in its sink.
#[derive(Clone)]
pub struct Logger(Arc<Sink>, Option<Arc<str>>);

impl Logger {
    pub fn new(sink: impl Fn(&Failure) -> io::Result<()> + Send + Sync + 'static) -> Self {
        Self::with_diagnostics(move |event| match event {
            Diagnostic::Failure(failure) => sink(failure),
            Diagnostic::Warning(warning) => sink(&warning.as_failure()),
            Diagnostic::Log(_) => Ok(()),
        })
    }

    /// Receives structured warnings and existing failure events.
    pub fn with_diagnostics(
        sink: impl Fn(&Diagnostic) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(sink), None)
    }

    /// Default host sink. Pass the identity from the loader.
    pub fn stderr(plugin: impl Into<String>) -> Self {
        let plugin = plugin.into();
        let owner = plugin.clone();
        Self::with_diagnostics(move |record| {
            let mut output = io::stderr().lock();
            let audit_id = match record {
                Diagnostic::Failure(failure) => {
                    write!(
                        output,
                        "plugin={plugin:?} operation={} action={:?} reason={:?}",
                        failure.operation, failure.action, failure.reason
                    )?;
                    failure.audit_id
                }
                Diagnostic::Warning(w) => {
                    write!(
                        output,
                        "plugin={plugin:?} operation={} action={:?} warning={:?} reason={:?} outcome={:?}",
                        w.operation, w.action, w.warning, w.reason, w.outcome
                    )?;
                    w.audit_id
                }
                Diagnostic::Log(event) => {
                    write!(
                        output,
                        "plugin={plugin:?} level={:?} message={:?}",
                        event.level, event.message
                    )?;
                    None
                }
            };
            if let Some(id) = audit_id {
                write!(output, " audit_id={id}")?;
            }
            writeln!(output)
        }).with_owner(&owner)
    }

    /// Submit before returning from the branch. Keep the original operation
    /// result if diagnostic delivery fails.
    pub fn record(&self, failure: Failure) -> io::Result<()> {
        failure.validate()?;
        self.emit(Diagnostic::Failure(failure))
    }

    /// Explain a feature loss: what happened, the observed cause, and the impact.
    pub fn log_warning(&self, warning: &str, reason: &str, outcome: &str) -> io::Result<()> {
        self.record_warning(Warning::new(warning, reason, outcome))
    }

    pub fn record_warning(&self, warning: Warning) -> io::Result<()> {
        warning.validate()?;
        self.emit(Diagnostic::Warning(warning))
    }

    /// Submit a general log message to the host-provided sink.
    pub fn record_log(&self, record: LogRecord) -> io::Result<()> {
        record.validate()?;
        self.emit(Diagnostic::Log(record))
    }

    #[doc(hidden)]
    pub fn with_owner(mut self, owner: &str) -> Self {
        self.1 = Some(Arc::from(owner));
        self
    }

    #[doc(hidden)]
    pub fn owner(&self) -> Option<&str> {
        self.1.as_deref()
    }

    #[doc(hidden)]
    pub fn forwarded(&self) -> Self {
        Self(self.0.clone(), None)
    }

    fn emit(&self, event: Diagnostic) -> io::Result<()> {
        if let Some(owner) = &self.1 {
            crate::trace::diagnostic(owner, &event);
        }
        catch_unwind(AssertUnwindSafe(|| (self.0)(&event)))
            .unwrap_or_else(|_| Err(io::Error::other("The diagnostic sink panicked")))
    }

    pub fn log(&self, level: Level, message: impl Into<String>) -> io::Result<()> {
        self.record_log(LogRecord::new(level, message))
    }

    pub fn trace(&self, message: impl Into<String>) -> io::Result<()> {
        self.log(Level::Trace, message)
    }
    pub fn debug(&self, message: impl Into<String>) -> io::Result<()> {
        self.log(Level::Debug, message)
    }
    pub fn info(&self, message: impl Into<String>) -> io::Result<()> {
        self.log(Level::Info, message)
    }
    pub fn warn(&self, message: impl Into<String>) -> io::Result<()> {
        self.log(Level::Warn, message)
    }
    pub fn error(&self, message: impl Into<String>) -> io::Result<()> {
        self.log(Level::Error, message)
    }
    pub fn fatal(&self, message: impl Into<String>) -> io::Result<()> {
        self.log(Level::Fatal, message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn sink_panic_is_a_delivery_error() {
        let logger = Logger::with_diagnostics(|_| panic!("fixture sink panic"));
        for delivery in [
            logger.record(Failure::new(
                "encoder.start",
                FailureAction::UseFallback,
                "A device was unavailable",
            )),
            logger.log_warning(
                "A preferred device was unavailable",
                "The device did not support this format",
                "The alternate device can encode the stream.",
            ),
            logger.info("Using the alternate device"),
        ] {
            let error = delivery.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Other);
            assert_eq!(error.to_string(), "The diagnostic sink panicked");
        }
    }

    #[test]
    fn leveled_messages_reach_structured_sinks_and_are_bounded() {
        let (send, received) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            send.send(event.clone()).unwrap();
            Ok(())
        });
        logger.info("ready").unwrap();
        assert_eq!(
            received.try_recv().unwrap(),
            Diagnostic::Log(LogRecord::new(Level::Info, "ready"))
        );
        assert!(logger.error("bad\nline").is_err());
        assert!(logger.debug("x".repeat(513)).is_err());
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn warning_requires_all_three_facts_and_keeps_them_in_older_sinks() {
        let (send, received) = std::sync::mpsc::channel();
        let logger = Logger::new(move |event| {
            send.send(event.clone()).unwrap();
            Ok(())
        });
        for (what, why, outcome) in [
            ("", "why", "impact"),
            ("what", " ", "impact"),
            ("what", "why", ""),
            ("multi\nline", "why", "impact"),
            ("what", "why", &"x".repeat(512)),
        ] {
            assert!(logger.log_warning(what, why, outcome).is_err());
        }
        let w = Warning::new(
            "Display unavailable",
            "Lookup timed out",
            "No virtual screen",
        )
        .for_operation("display.lookup", FailureAction::Degrade)
        .with_audit_id(23);
        logger.record_warning(w).unwrap();
        let old = received.try_recv().unwrap();
        assert_eq!(
            old,
            Failure::new(
                "display.lookup",
                FailureAction::Degrade,
                "Display unavailable | Reason: Lookup timed out | Outcome: No virtual screen"
            )
            .with_audit_id(23)
        );
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn base_logger_preserves_action_reason_and_audit_id_and_rejects_invalid_fields() {
        let records = Arc::new(Mutex::new(Vec::new()));
        let logger = Logger::new({
            let records = records.clone();
            move |event| {
                records.lock().unwrap().push(event.clone());
                Ok(())
            }
        });
        let event = Failure::new(
            "display.hdr",
            FailureAction::UseFallback,
            "HDR unavailable; SDR permitted",
        )
        .with_audit_id(17);
        logger.record(event.clone()).unwrap();
        for (operation, reason) in [
            ("op", " "),
            ("bad op", "missing mode"),
            ("op", "a\nb"),
            ("op", &"x".repeat(513)),
        ] {
            assert!(
                logger
                    .record(Failure::new(
                        operation,
                        FailureAction::FailOperation,
                        reason
                    ))
                    .is_err()
            );
        }
        assert_eq!(*records.lock().unwrap(), [event]);
    }
}
