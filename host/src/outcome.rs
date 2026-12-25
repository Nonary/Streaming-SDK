//! One host-requested operation. Its disposition travels with its result.
use crate::logging::{FailureAction, Logger, Warning};
use std::io;

#[cfg(feature = "lifecycle-tests")]
pub mod contract;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "interfaces", derive(serde::Serialize, serde::Deserialize))]
pub enum Disposition {
    #[default]
    Pending,
    Fulfilled,
    Changed(FailureAction),
}

/// The inline success case has no allocation. Only changed outcomes own a warning.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(
    feature = "interfaces",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct Decision {
    #[cfg_attr(feature = "interfaces", serde(default))]
    disposition: Disposition,
    #[cfg_attr(
        feature = "interfaces",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    explanation: Option<std::sync::Arc<Warning>>,
}

impl Decision {
    pub fn fulfilled() -> Self {
        Self {
            disposition: Disposition::Fulfilled,
            explanation: None,
        }
    }

    /// Mark the requested operation fulfilled where its native result is produced.
    pub fn fulfill<T>(&mut self, value: T) -> T {
        *self = Self::fulfilled();
        value
    }

    /// Submit the warning before returning. A dropped diagnostic cannot erase
    /// the explanation carried in the reply.
    pub fn explained(logger: &Logger, warning: Warning) -> Self {
        let _ = logger.record_warning(warning.clone());
        Self::with_explanation(warning)
    }

    /// Carry the explanation for an already reported decision, including a
    /// persistent fallback. Use `explained` when reporting a new decision.
    pub fn with_explanation(warning: Warning) -> Self {
        Self {
            disposition: Disposition::Changed(warning.action),
            explanation: Some(std::sync::Arc::new(warning)),
        }
    }

    /// Reconcile a wrapper's decision with the call it forwarded. A transparent
    /// wrapper inherits the outcome. A changed result or recovery needs its own
    /// explanation. A bare success cannot erase a failed or missing decision.
    /// Returns true if the wrapper inherited the downstream disposition.
    pub fn forward(&mut self, downstream: Self, same_result: bool) -> bool {
        match self.disposition() {
            Disposition::Pending if same_result => {
                *self = downstream;
                return true;
            }
            Disposition::Fulfilled
                if !same_result || downstream.disposition() != Disposition::Fulfilled =>
            {
                *self = Self::default();
            }
            _ => {}
        }
        false
    }

    pub fn explanation(&self) -> Option<&Warning> {
        self.explanation.as_deref()
    }

    pub fn disposition(&self) -> Disposition {
        self.disposition
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        match (self.disposition, self.explanation.as_deref()) {
            (Disposition::Pending, _) => Err("The operation returned without a disposition"),
            (Disposition::Fulfilled, None) => Ok(()),
            (Disposition::Fulfilled, Some(_)) => {
                Err("A fulfilled reply carried a conflicting explanation")
            }
            (Disposition::Changed(_), None) => Err("The changed outcome has no reason or effect"),
            (Disposition::Changed(_), Some(w))
                if w.reason.trim().is_empty() || w.outcome.trim().is_empty() =>
            {
                Err("The changed outcome has no reason or effect")
            }
            (Disposition::Changed(action), Some(w))
                if w.action == action && w.validate().is_ok() =>
            {
                Ok(())
            }
            _ => Err("The explanation has an invalid cause, effect or action"),
        }
    }

    pub fn check(&self, expected: Option<Disposition>) -> Result<(), &'static str> {
        self.validate()?;
        if expected.is_some_and(|expected| expected != self.disposition) {
            return Err("The disposition contradicts the observed operation result");
        }
        Ok(())
    }

    /// Compare the decision with an independently observed result. A success
    /// may still be degraded or use a fallback. A failed operation requires
    /// its own failure explanation even when it carries no value.
    pub fn check_result(&self, success: bool) -> Result<(), &'static str> {
        let failed = Disposition::Changed(FailureAction::FailOperation);
        self.check((!success).then_some(failed))?;
        if success && self.disposition == failed {
            return Err("The successful result contradicts the failed disposition");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(
    feature = "interfaces",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct Completion<T> {
    pub result: T,
    #[cfg_attr(feature = "interfaces", serde(default))]
    pub decision: Decision,
}

impl<T> Completion<T> {
    pub fn run(call: impl FnOnce(&mut Decision) -> T) -> Self {
        let mut decision = Decision::default();
        let result = call(&mut decision);
        Self { result, decision }
    }
}

/// Static, log-safe host observation; the caller supplies verified identity
/// and the operation name from the outstanding call.
#[derive(Debug)]
pub struct Violation(pub &'static str);
impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Violation {}
impl From<Violation> for io::Error {
    fn from(value: Violation) -> Self {
        io::Error::new(io::ErrorKind::InvalidData, value)
    }
}

pub fn report_violation(logger: &Logger, operation: &str, cause: &str, effect: &str) {
    let _ = logger.record_warning(
        Warning::new(
            "Plugin operation outcome violated its contract",
            cause,
            effect,
        )
        .for_operation(operation, FailureAction::Degrade),
    );
}
