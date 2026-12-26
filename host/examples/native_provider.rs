//! Exercise native approval and a typed PLAY reply without opening any device.
//! For ordinary controller preferences, use a User worker.
use std::io;
use vibeshine_sdk::{
    interfaces::worker::layer::wrap_method,
    lifecycle::ProviderContext,
    logging::worker::logger,
    outcome::Decision,
    privileges::NativeApproval,
    session::{PREPARE, SessionHooks, StreamInfo, StreamPlan, worker::publish},
    stream::ProviderResult,
};

const ID: &str = "example.native";
const LAYER: &str = "example.native.layer";

struct Example;

impl SessionHooks for Example {
    fn prepare(
        &mut self,
        _: &StreamInfo,
        _: &ProviderContext,
        decision: &mut Decision,
    ) -> ProviderResult<StreamPlan> {
        decision.fulfill(Ok(StreamPlan {
            stick_deadzone: Some(2400),
            ..StreamPlan::default()
        }))
    }
}

fn main() -> io::Result<()> {
    let log = logger();
    let approval = match NativeApproval::from_env() {
        Ok(Some(snapshot)) if snapshot.owner().rsplit(':').next() == Some(LAYER) => {
            // Optional second role, signed and approved independently.
            return wrap_method(
                PREPARE.method(ID, 1, 0, "prepare"),
                0,
                |_, _, next, _, _| next.original(),
            );
        }
        Ok(Some(snapshot)) if snapshot.owner().rsplit(':').next() == Some(ID) => snapshot,
        _ => {
            let _ = log.log_warning(
                "Native provider did not start",
                "Expected this package's native approval at startup",
                "The provider offers no controller preference.",
            );
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    };
    let _ = log.info(format!(
        "Native provider started at revision {}",
        approval.revision()
    ));
    publish(ID, Example)
}
