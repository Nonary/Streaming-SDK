//! A native worker that persists its launch count across upgrades.
use vibeshine_sdk::logging::{FailureAction, Warning, worker};
use vibeshine_sdk::outcome::Decision;
use vibeshine_sdk::state::{Change, Check, StateError, StateStore, worker::WorkerState};

fn main() -> Result<(), StateError> {
    WorkerState::run_with_context(|state, _, decision| count_launch(state, decision))
}

fn count_launch(state: &WorkerState, decision: &mut Decision) -> Result<(), StateError> {
    let logger = worker::logger();
    let mut failure = |reason: &str| {
        *decision = Decision::explained(
            &logger,
            Warning::new(
                "Could not update the launch counter",
                reason,
                "The worker cannot confirm a count for this launch.",
            )
            .for_operation("state.count-launch", FailureAction::FailOperation),
        );
    };
    loop {
        let previous = state
            .get("launches")
            .inspect_err(|e| failure(&format!("could not read launch count ({e})")))?;
        let count = match previous.as_deref() {
            None => 0u64,
            Some(bytes) => u64::from_le_bytes(bytes.try_into().map_err(|_| {
                failure("stored launch count must be an eight-byte integer");
                StateError::InvalidValue
            })?),
        };
        let next = count.checked_add(1).ok_or_else(|| {
            failure("stored launch count has reached its maximum");
            StateError::InvalidValue
        })?;
        let result = state.apply(
            &[Check {
                key: "launches".into(),
                expected: previous,
            }],
            &[Change::Put {
                key: "launches".into(),
                value: next.to_le_bytes().to_vec(),
            }],
        );
        if result != Err(StateError::Conflict) {
            if result.is_ok() {
                *decision = Decision::fulfilled();
                return result;
            }
            return result.inspect_err(|e| failure(&format!("could not save launch count ({e})")));
        }
    }
}
