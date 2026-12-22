use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::logging::{FailureAction, Logger, Warning};

pub type EncoderResult<T> = Result<T, EncoderError>;

/// Provider-local outcomes. The trusted host verifies compatibility and route
/// exhaustion independently before deciding what happens to a stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub enum EncoderErrorKind {
    Unsupported,
    Unavailable,
    InvalidInput,
    Failed,
    /// The operation did not settle, such as losing the channel during open.
    Interrupted,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "json", serde(deny_unknown_fields))]
pub struct EncoderError {
    kind: EncoderErrorKind,
    reason: String,
    requirement: Option<String>,
    audit_id: Option<u64>,
}

impl EncoderError {
    pub fn new(kind: EncoderErrorKind, reason: impl Into<String>) -> Self {
        Self {
            kind,
            reason: reason.into(),
            requirement: None,
            audit_id: None,
        }
        .validated()
    }

    /// Explain which requirement would be violated by the default fallback.
    /// This informs the host's inventory without authorizing enforcement.
    pub fn with_requirement(mut self, requirement: impl Into<String>) -> Self {
        self.requirement = Some(requirement.into());
        self.validated()
    }

    pub fn with_audit_id(mut self, audit_id: u64) -> Self {
        self.audit_id = Some(audit_id);
        self
    }

    pub fn kind(&self) -> EncoderErrorKind {
        self.kind
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }

    pub fn requirement(&self) -> Option<&str> {
        self.requirement.as_deref()
    }

    pub fn audit_id(&self) -> Option<u64> {
        self.audit_id
    }

    /// Check bounded, single-line diagnostics from an external provider before
    /// displaying or recording them. Providers must omit user content and secrets.
    pub fn validated(mut self) -> Self {
        if !log_safe(&self.reason) {
            self.reason = "The encoder supplied no log-safe reason".into();
        }
        self.requirement = self.requirement.filter(|value| log_safe(value));
        self
    }

    pub fn warn(&self, logger: &Logger, operation: &str, warning: &str, outcome: &str) {
        self.warn_action(
            logger,
            operation,
            FailureAction::FailOperation,
            warning,
            outcome,
        );
    }

    /// Record the local outcome without allowing a diagnostic sink failure to
    /// change the provider's result or its cleanup.
    pub fn warn_action(
        &self,
        logger: &Logger,
        operation: &str,
        action: FailureAction,
        warning: &str,
        outcome: &str,
    ) {
        let record = self.warning(operation, action, warning, outcome);
        let _ = catch_unwind(AssertUnwindSafe(|| logger.record_warning(record)));
    }

    pub fn warning(
        &self,
        operation: &str,
        action: FailureAction,
        warning: &str,
        outcome: &str,
    ) -> Warning {
        let reason = match self.requirement() {
            Some(requirement) => format!("{} Required: {requirement}", self.reason()),
            None => self.reason().to_owned(),
        };
        let mut record = Warning::new(warning, &reason, outcome).for_operation(operation, action);
        record.audit_id = self.audit_id();
        record
    }
}

impl fmt::Display for EncoderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)?;
        if let Some(requirement) = &self.requirement {
            write!(f, " (required: {requirement})")?;
        }
        if let Some(audit_id) = self.audit_id {
            write!(f, " (audit {audit_id})")?;
        }
        Ok(())
    }
}

impl std::error::Error for EncoderError {}

impl From<crate::lifecycle::ReuseBlocked> for EncoderError {
    fn from(blocked: crate::lifecycle::ReuseBlocked) -> Self {
        Self::new(EncoderErrorKind::Interrupted, blocked.to_string())
    }
}

fn log_safe(message: &str) -> bool {
    !message.trim().is_empty()
        && message.len() <= 160
        && !message
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
}
