//! Operator-facing stream incidents. Use the failed observation as the reason;
//! never infer a remote cause from a status code or include raw protocol data.
use serde::Serialize;
use std::{fmt::Display, io::Write};
#[derive(Serialize)]
pub enum Level {
    #[serde(rename = "warn")]
    Warn,
    #[serde(rename = "error")]
    Error,
}
#[derive(Serialize)]
struct Incident<'a> {
    level: Level,
    operation: &'a str,
    message: &'a str,
    reason: String,
    outcome: &'a str,
}
pub fn emit(level: Level, operation: &str, message: &str, reason: impl Display, outcome: &str) {
    let event = Incident {
        level,
        operation,
        message,
        reason: reason.to_string(),
        outcome,
    };
    // Diagnostic I/O must not turn a recoverable failure into a panic.
    if let Ok(line) = serde_json::to_string(&event) {
        let _ = writeln!(std::io::stderr().lock(), "incident {line}");
    }
}
pub fn warn(operation: &str, message: &str, reason: impl Display, outcome: &str) {
    emit(Level::Warn, operation, message, reason, outcome)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reasons_are_one_record_even_with_native_newlines() {
        let row = Incident {
            level: Level::Error,
            operation: "video.decode",
            message: "Frame rejected",
            reason: "parser: bad\nheader".into(),
            outcome: "Stream stopped",
        };
        let line = serde_json::to_string(&row).unwrap();
        assert_eq!(line.lines().count(), 1);
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        for key in ["level", "operation", "message", "reason", "outcome"] {
            assert!(!value[key].as_str().unwrap().is_empty());
        }
        assert_eq!(value["reason"], row.reason);
    }
}
