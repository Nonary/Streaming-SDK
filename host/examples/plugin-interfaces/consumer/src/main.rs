use example_display_client::{DisplayClient, DisplayMode};
use vibeshine_sdk::interfaces::InterfaceError;
use vibeshine_sdk::logging::{FailureAction, Warning, worker};
use vibeshine_sdk::{Worker, outcome::Decision};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    Worker::run_with_context(|services, _, decision| display(services, decision))
}

fn display(services: &Worker, decision: &mut Decision) -> Result<(), Box<dyn std::error::Error>> {
    let logger = worker::logger();
    let failure = |decision: &mut Decision, op, warning, why: &str, outcome| {
        *decision = Decision::explained(
            &logger,
            Warning::new(warning, why, outcome).for_operation(op, FailureAction::FailOperation),
        );
    };
    let displays = DisplayClient::connect(services).inspect_err(|error| {
        failure(
            decision,
            "display.resolve",
            "Could not find a virtual display provider",
            error.reason(),
            "This consumer will not request a virtual screen.",
        )
    })?;
    let report_create_failure = |decision: &mut Decision, reason| {
        failure(
            decision,
            "display.create",
            "Could not start a virtual display",
            reason,
            "This consumer cannot use a virtual screen from this request.",
        )
    };
    let mode = DisplayMode {
        width: 1920,
        height: 1080,
    };
    let display = if services.supports_reported_invocation() {
        let completed = displays
            .create_reported(mode)
            .inspect_err(|error| report_create_failure(decision, error.reason()))?;
        if let Err(reason) = completed.decision.check_result(completed.result.is_ok()) {
            report_create_failure(decision, reason);
            return Err(InterfaceError::InvalidContract.into());
        }
        *decision = completed.decision;
        completed.result?
    } else {
        let display = displays
            .create(mode)
            .inspect_err(|error| report_create_failure(decision, error.reason()))?;
        decision.fulfill(display)
    };
    let cleanup = match displays.release(display) {
        Ok(true) => None,
        Ok(false) => Some("The provider did not recognize the display handle"),
        Err(error) => Some(error.reason()),
    };
    if let Some(reason) = cleanup {
        vibeshine_sdk::lifecycle::CleanupFailure::new(reason).warn(
            &logger,
            "Could not release the virtual display",
            "The consumer cannot confirm release. Session teardown continues.",
        );
    }
    Ok(())
}
