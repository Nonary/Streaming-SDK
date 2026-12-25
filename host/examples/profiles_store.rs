//! Storage companion. Its private records are separated by the verified
//! upstream provider identity and that provider's opaque device handle.
#[cfg(target_os = "linux")]
mod profiles;
#[cfg(target_os = "linux")]
use profiles::{Preset, READ, WRITE};
#[cfg(target_os = "linux")]
use vibeshine_sdk::{
    interfaces::{InterfaceError, worker::Router},
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
    state::{JsonState, StateStore},
};

#[cfg(target_os = "linux")]
fn router(store: &'static dyn StateStore) -> Result<Router<'static>, InterfaceError> {
    let mut router = Router::new(READ.interface, READ.major, 0);
    let access = move |caller: &str,
                       device: String,
                       value: Option<Preset>,
                       logger: &Logger,
                       d: &mut Decision| {
        let operation = if value.is_some() {
            WRITE.operation
        } else {
            READ.operation
        };
        let mut fail = |cause: &str| {
            *d = Decision::explained(
                logger,
                Warning::new(
                    "Playback storage unavailable",
                    cause,
                    "The caller receives no confirmed preference",
                )
                .for_operation(operation, FailureAction::FailOperation),
            );
            InterfaceError::ProviderFailed
        };
        if device.is_empty()
            || device.len() > 96
            || !device.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err(fail("The supplied device handle is invalid"));
        }
        let key = format!("{caller}/{device}");
        let result = match value {
            Some(preset) => store.put_json(&key, &preset).map(|()| Some(preset)),
            None => store.get_json(&key),
        };
        match result {
            Ok(v) => Ok(d.fulfill(v)),
            Err(_) => Err(fail("The private store could not complete this operation")),
        }
    };
    router.add_with_context(READ, move |caller, device, context, d| {
        access(caller, device, None, context.logger(), d)
    })?;
    router.add_with_context(WRITE, move |caller, (device, value), context, d| {
        access(caller, device, Some(value), context.logger(), d)
    })?;
    Ok(router)
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    router(vibeshine_sdk::state::worker::private()?)?.publish()?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() -> Result<(), &'static str> {
    Err("This example needs the Linux worker host's private state channel.")
}
