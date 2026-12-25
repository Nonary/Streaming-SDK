//! A paired preference API. A separately granted companion owns storage.
//! An operator may grant reads without writes. Neither is a desktop grant.
#[cfg(target_os = "linux")]
mod profiles;
#[cfg(target_os = "linux")]
use profiles::{READ, WRITE};
#[cfg(target_os = "linux")]
use vibeshine_sdk::{
    client::*,
    interfaces::Services,
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
    settings::{Field, FieldKind, Schema},
};

#[cfg(target_os = "linux")]
struct Profiles(&'static dyn Services);

#[cfg(target_os = "linux")]
impl Protocol for Profiles {
    fn manifest(&self) -> Manifest {
        let mut m = Manifest::default();
        m.device.schema = Some(
            Schema::from_fields(
                "Playback preferences",
                [Field::new(
                    "preferences",
                    "Use saved playback preferences",
                    FieldKind::Boolean { default: false },
                )],
            )
            .unwrap(),
        );
        let path = "/preferences/playback";
        for (source, operation, max_body) in [
            (Source::Get(path.into()), "preferences.read", 0),
            (Source::Put(path.into()), "preferences.write", 32),
        ] {
            m.device.rules.push(Rule {
                operation: operation.into(),
                field: "preferences".into(),
                require: Check::Equals(true.into()),
            });
            m.routes.push(Route {
                source,
                operation: operation.into(),
                max_body,
                scope: Scope::Paired,
                target: Target::Handler,
            });
        }
        m
    }

    fn action(&self, r: &ActionRequest, logger: &Logger, d: &mut Decision) -> Action {
        let fail = |d: &mut Decision, cause: &str, audit: Option<u64>, response| {
            let mut warning = Warning::new(
                "Playback preset unavailable",
                cause,
                "The client receives no confirmed preset and the current stream is unchanged",
            )
            .for_operation("client.action", FailureAction::Degrade);
            warning.audit_id = audit;
            *d = Decision::explained(logger, warning);
            response
        };
        let reply = match r.operation.as_str() {
            "preferences.read" => READ.call_reported(self.0, &r.device_handle),
            "preferences.write" => {
                let Ok(value) = serde_json::from_slice(&r.body) else {
                    return fail(d, "Expected a known playback preset", None, Action::Invalid);
                };
                WRITE.call_reported(self.0, &(r.device_handle.clone(), value))
            }
            _ => return fail(d, "Unknown preference operation", None, Action::Invalid),
        };
        let reply = match reply {
            Ok(reply) if reply.decision.check_result(reply.result.is_ok()).is_ok() => reply,
            Ok(_) => {
                return fail(
                    d,
                    "The store did not confirm its result",
                    None,
                    Action::Unavailable,
                );
            }
            Err(error) => return fail(d, error.reason(), None, Action::Unavailable),
        };
        match reply.result {
            Ok(value) => {
                *d = reply.decision;
                Action::Respond(Response::json(&serde_json::json!({"preset":value})))
            }
            Err(error) => fail(
                d,
                error.reason(),
                reply.decision.explanation().and_then(|w| w.audit_id),
                Action::Unavailable,
            ),
        }
    }
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let host = vibeshine_sdk::state::worker::private()?;
    worker::router(Profiles(host))?.publish()?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() -> Result<(), &'static str> {
    Err("This example needs the Linux worker host's private state channel.")
}
