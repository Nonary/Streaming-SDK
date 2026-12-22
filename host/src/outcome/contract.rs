//! Development scenarios for a real provider or wrapper entry point.
//! Drive an ordinary call with controlled dependencies and report the
//! observed effect and whether the calling adapter diagnosed a violation.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    Fulfilled,
    Idle,
    ExplainedFallback,
    Failed,
    Unanswered,
    UnexplainedFallback,
    ContradictoryDisposition,
    Recovery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    Delivered,
    Idle,
    Fallback,
    Failed,
}

/// Exercise an adapter that cannot independently confirm a result with an
/// invalid disposition.
pub fn verify(attempt: impl FnMut(Scenario) -> (Effect, bool)) {
    verify_with_invalid_effects(InvalidEffects::default(), attempt);
}

/// The effects an adapter independently observes when a disposition is invalid.
/// Use `Failed` for an unconfirmed result or an original failure.
pub struct InvalidEffects {
    pub unanswered: Effect,
    pub unexplained_fallback: Effect,
    pub contradictory_disposition: Effect,
}

impl Default for InvalidEffects {
    fn default() -> Self {
        Self {
            unanswered: Effect::Failed,
            unexplained_fallback: Effect::Failed,
            contradictory_disposition: Effect::Failed,
        }
    }
}

/// Exercise an adapter that can keep independently verified output while
/// diagnosing invalid dispositions. Return the observed effect and whether the
/// adapter issued an operation-specific violation diagnostic.
pub fn verify_with_invalid_effects(
    invalid: InvalidEffects,
    mut attempt: impl FnMut(Scenario) -> (Effect, bool),
) {
    use Scenario::*;
    for (scenario, expected, violation) in [
        (Fulfilled, Effect::Delivered, false),
        (Idle, Effect::Idle, false),
        (ExplainedFallback, Effect::Fallback, false),
        (Failed, Effect::Failed, false),
        (Unanswered, invalid.unanswered, true),
        (UnexplainedFallback, invalid.unexplained_fallback, true),
        (
            ContradictoryDisposition,
            invalid.contradictory_disposition,
            true,
        ),
        (Recovery, Effect::Delivered, false),
    ] {
        assert_eq!(
            attempt(scenario),
            (expected, violation),
            "provider outcome for {scenario:?}"
        );
    }
}
