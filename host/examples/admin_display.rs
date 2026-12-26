//! A one-shot consumer. Sign for Admin with both vibeshine.display v1
//! operations and grant them to this consumer on a scoped display graph.
use vibeshine_sdk::{
    Worker,
    interfaces::{
        InterfaceError, ReportedCall,
        display::{PREPARE, RELEASE},
    },
    logging::{FailureAction, Warning, worker},
    outcome::Decision,
};

// Preserve the host's explanation and audit ID. A successful release must
// not erase a display preparation warning.
fn receive<T>(call: ReportedCall<T>, decision: &mut Decision) -> Result<T, InterfaceError> {
    match call {
        Ok(reply) => {
            if reply.decision.explanation().is_some() || decision.explanation().is_none() {
                *decision = reply.decision;
            }
            reply.result
        }
        Err(error) => {
            *decision = Decision::explained(
                &worker::logger(),
                Warning::new(
                    "Display qualification did not complete",
                    error.reason(),
                    "The consumer exits and surrenders any outstanding lease.",
                )
                .for_operation("display.qualify", FailureAction::FailOperation),
            );
            Err(error)
        }
    }
}

fn main() -> Result<(), InterfaceError> {
    Worker::run_with_context(|host, _, decision| {
        let lease = receive(PREPARE.call_reported(host, &()), decision)?;
        receive(RELEASE.call_reported(host, &lease), decision)
    })
}
