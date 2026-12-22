//! Metadata notifications around one host-owned Virtual Screen capture attempt.

use serde::{Deserialize, Serialize};

pub const INTERFACE: &str = "vibeshine.virtual-screen.capture-observer";
pub const MAJOR: u16 = 1;
pub const OPERATION: &str = "observe";
/// Set by a host that accepts a serialized InterfaceError in a failed acknowledgement.
pub const ERROR_REPLIES_ENV: &str = "VIBESHINE_CAPTURE_OBSERVER_ERROR_REPLIES";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// The configured DRM card number, when the operator explicitly selected it.
    pub card: Option<u32>,
    /// The nonzero number in the selected `Virtual-N` connector name.
    pub connector: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    /// Session-local ID shared by the before and after notification.
    pub attempt: u64,
    pub source: Source,
    pub event: Event,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(
    tag = "stage",
    content = "result",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Event {
    Before,
    After(Outcome),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(
    tag = "status",
    content = "frame",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Outcome {
    Frame(Frame),
    NoFrame,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub sequence: u64,
    /// CLOCK_MONOTONIC timestamp of the completed presentation.
    pub timestamp_ns: u64,
    pub color: Color,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Color {
    Unknown,
    Srgb,
    Bt2020Pq,
}

#[cfg(feature = "worker")]
pub use protocol::{Acknowledgement, exchange, exchange_reported, publish, publish_with_context};

#[cfg(feature = "worker")]
mod protocol {
    use super::*;
    use crate::interfaces::{Descriptor, InterfaceError, worker};
    use crate::lifecycle::ProviderContext;
    use crate::logging::worker::with_buffered_logger;
    use crate::logging::{FailureAction, Warning};
    use crate::outcome::{Decision, Disposition, Violation};
    use std::io::{self, Read, Write};

    const CALLER: &str = "vibeshine-core";

    /// Publish an observer on the worker's private interface channel. An
    /// observation acknowledges receipt. Return a local error after recording
    /// its cause and effect through the worker's Logging SDK.
    pub fn publish(
        observe: impl FnMut(Observation, &mut Decision) -> Result<(), InterfaceError>,
    ) -> io::Result<()> {
        publish_with_context(|_| Ok(observe))
    }

    /// Initialize an observer with provider-scoped helpers and cleanup.
    pub fn publish_with_context<H>(
        init: impl FnOnce(ProviderContext) -> io::Result<H>,
    ) -> io::Result<()>
    where
        H: FnMut(Observation, &mut Decision) -> Result<(), InterfaceError>,
    {
        let typed_errors = std::env::var_os(ERROR_REPLIES_ENV).as_deref() == Some("1".as_ref());
        let descriptor = Descriptor {
            id: INTERFACE.into(),
            major: MAJOR,
            minor: 0,
            client_crate: Some("vibeshine-sdk".into()),
            operations: vec![OPERATION.into()],
        };
        with_buffered_logger(|logger| {
            worker::publish_with_context_and_logger(descriptor, logger, |context| {
                let logger = context.logger().clone();
                let mut observe = init(context)?;
                Ok(
                    move |request: worker::Invocation, decision: &mut Decision| {
                        let decoded = if request.caller == CALLER && request.operation == OPERATION
                        {
                            request.decode()
                        } else {
                            Err(InterfaceError::Denied)
                        };
                        let result = match decoded {
                            Ok(observation) => observe(observation, decision),
                            Err(error) => {
                                *decision = Decision::explained(
                                    &logger,
                                    Warning::new(
                                        "Skipped an invalid capture notification",
                                        error.reason(),
                                        "The observer did not receive this notification.",
                                    )
                                    .for_operation(OPERATION, FailureAction::FailOperation),
                                );
                                Err(error)
                            }
                        };
                        match result {
                            Ok(()) => Ok("null".into()),
                            Err(error) if typed_errors => worker::encode(&error),
                            Err(error) => Err(error),
                        }
                    },
                )
            })
        })
    }

    /// Exchange a notification and require a disposition matching the acknowledgement.
    pub fn exchange(
        stream: &mut (impl Read + Write),
        observation: &Observation,
    ) -> io::Result<Result<(), InterfaceError>> {
        let reply = exchange_reported(stream, observation)?;
        reply.check()?;
        Ok(reply.result)
    }

    /// Read one bounded acknowledgement and its decision. The host can diagnose
    /// a bad disposition while retaining the decoded notification result.
    pub fn exchange_reported(
        stream: &mut (impl Read + Write),
        observation: &Observation,
    ) -> io::Result<Acknowledgement> {
        let payload = worker::encode(observation).map_err(io::Error::other)?;
        worker::begin_exchange(
            stream,
            worker::Invocation {
                caller: CALLER.into(),
                operation: OPERATION.into(),
                payload,
            },
        )?;
        acknowledgement(worker::read_reply(stream)?)
    }

    pub struct Acknowledgement {
        pub result: Result<(), InterfaceError>,
        pub decision: Decision,
    }

    impl Acknowledgement {
        pub fn check(&self) -> Result<(), Violation> {
            let expected = if self.result.is_ok() {
                Disposition::Fulfilled
            } else {
                Disposition::Changed(FailureAction::FailOperation)
            };
            self.decision.check(Some(expected)).map_err(Violation)
        }
    }

    fn acknowledgement(reply: worker::Reply) -> io::Result<Acknowledgement> {
        let result = match reply.result {
            Ok(payload) if payload == "null" => Ok(()),
            Ok(payload) => {
                Err(serde_json::from_str(&payload).map_err(|_| io::ErrorKind::InvalidData)?)
            }
            Err(error) => Err(error),
        };
        Ok(Acknowledgement {
            result,
            decision: reply.decision,
        })
    }
    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn flags_a_success_claim_with_a_failed_acknowledgement() {
            let reply = worker::Reply {
                result: Ok(worker::encode(&InterfaceError::Busy).unwrap()),
                decision: Decision::fulfilled(),
            };
            let reply = acknowledgement(reply).unwrap();
            assert_eq!(reply.result, Err(InterfaceError::Busy));
            assert!(reply.check().is_err());
        }
    }
}
