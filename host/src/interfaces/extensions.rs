//! Named, operator-composed hooks and bounded event topics. Both use the
//! ordinary service capability. No participant receives a stream decision,
//! an unscoped handle, or another participant's authority.
use super::{InterfaceError, ReportedCall, Requirement, Services, call};
use crate::outcome::Completion;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::marker::PhantomData;

/// The broker owns these two versioned routes. A method grant on HOOKS is
/// separate from the grants on the operations listed in the hook.
pub const HOOKS: &str = "vibeshine.hooks";
pub const EVENTS: &str = "vibeshine.events";
pub const MAJOR: u16 = 1;
pub const MAX_PARTICIPANTS: usize = 8;
pub const MAX_CONTRIBUTION: usize = 2048;
pub const MAX_EVENT: usize = 8192;

/// A typed extension point shared by its owner and callers. Names are stable
/// operation IDs. Include a version in the name for incompatible schemas.
pub struct Hook<I, O> {
    name: &'static str,
    types: PhantomData<fn(I) -> O>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Broadcast,
    Chain,
}

/// Broker request. Participants receive only the inner payload.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub mode: Mode,
    pub payload: String,
}

/// One result in configuration order. Outer errors cover local dispatch,
/// missing confirmation or an incompatible result. A reported failure keeps
/// the participant's own explanation and audit ID.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer<T> {
    pub interface: String,
    pub major: u16,
    pub operation: String,
    pub reply: ReportedCall<T>,
}

impl<T> Answer<T> {
    pub fn value(&self) -> Option<&T> {
        let reply = self.reply.as_ref().ok()?;
        reply.decision.check_result(true).ok()?;
        reply.result.as_ref().ok()
    }
}

impl<I, O> Hook<I, O> {
    /// Check that both the named operation and every participant are granted.
    pub fn available(&self, services: &dyn Services) -> Result<bool, InterfaceError> {
        super::Method::<(), ()>::new(HOOKS, MAJOR, 0, self.name).available(services)
    }

    /// Declare a participant with the same input and output types. Its
    /// interface version and operation remain under the publisher's control.
    pub const fn method(
        &self,
        interface: &'static str,
        major: u16,
        min_minor: u16,
        operation: &'static str,
    ) -> super::Method<I, O> {
        super::Method::new(interface, major, min_minor, operation)
    }

    pub const fn name(&self) -> &'static str {
        self.name
    }

    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            types: PhantomData,
        }
    }
}

impl<I: Serialize, O: DeserializeOwned> Hook<I, O> {
    /// Ask every participant for its own contribution on the same input.
    /// Validate each returned value before applying effects. No automatic
    /// retry is performed after a transport failure.
    pub fn broadcast(
        &self,
        services: &dyn Services,
        input: &I,
    ) -> Result<Vec<Answer<O>>, InterfaceError> {
        self.run(services, input, Mode::Broadcast)
    }

    fn run(
        &self,
        services: &dyn Services,
        input: &I,
        mode: Mode,
    ) -> Result<Vec<Answer<O>>, InterfaceError> {
        let payload = serde_json::to_string(input).map_err(|_| InterfaceError::InvalidPayload)?;
        if payload.len() > MAX_CONTRIBUTION {
            return Err(InterfaceError::LimitExceeded);
        }
        let answers: Vec<Answer<String>> = call(
            services,
            &Requirement::new(HOOKS, MAJOR, 0),
            self.name,
            &Run { mode, payload },
        )?;
        if answers.len() > MAX_PARTICIPANTS {
            return Err(InterfaceError::LimitExceeded);
        }
        Ok(answers
            .into_iter()
            .map(|answer| Answer {
                interface: answer.interface,
                major: answer.major,
                operation: answer.operation,
                reply: answer.reply.map(|reply| Completion {
                    result: reply.result.and_then(super::decode_reply),
                    decision: reply.decision,
                }),
            })
            .collect())
    }
}

impl<T: Serialize + DeserializeOwned> Hook<T, T> {
    /// Each successful JSON contribution becomes the next participant's input.
    /// Unavailable, malformed or failed replies leave the last JSON value in
    /// place. A schema mismatch is local to the owner, which must validate
    /// the final reply before use. Prefer broadcast for independent effects.
    pub fn chain(
        &self,
        services: &dyn Services,
        input: &T,
    ) -> Result<Vec<Answer<T>>, InterfaceError> {
        self.run(services, input, Mode::Chain)
    }
}

/// A bounded, session-local event log. Publishing and reading require
/// independent grants. Each reader owns its cursor and never blocks a writer.
pub struct Topic<T> {
    name: &'static str,
    types: PhantomData<fn() -> T>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event<T> {
    pub sequence: u64,
    pub publisher: String,
    pub payload: T,
}

impl<T> Topic<T> {
    pub const fn name(&self) -> &'static str {
        self.name
    }

    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            types: PhantomData,
        }
    }
}

impl<T: Serialize> Topic<T> {
    pub fn publish(&self, services: &dyn Services, value: &T) -> Result<u64, InterfaceError> {
        let payload = serde_json::to_string(value).map_err(|_| InterfaceError::InvalidPayload)?;
        if payload.len() > MAX_EVENT {
            return Err(InterfaceError::LimitExceeded);
        }
        let interface = Requirement::new(EVENTS, MAJOR, 0);
        let operation = format!("publish.{}", self.name);
        interface.validate_call(&operation, &payload)?;
        super::decode_reply(services.invoke(&interface, &operation, &payload)?)
    }
}

/// A reader moves forward even after an incompatible event. A schema error
/// never pins it behind the same bad record.
#[derive(Default, Debug)]
pub struct Cursor(u64);

impl Cursor {
    pub fn after(sequence: u64) -> Self {
        Self(sequence)
    }
    pub fn sequence(&self) -> u64 {
        self.0
    }
}

#[derive(Debug)]
pub struct Delivery<T> {
    pub event: Event<T>,
    /// Number of earlier records evicted since the last read.
    pub missed: u64,
}

impl<T: DeserializeOwned> Topic<T> {
    /// Read just the newest retained event without advancing any cursor.
    /// Use this to initialize a view, then resume with [`Cursor::after`].
    pub fn latest(&self, services: &dyn Services) -> Result<Option<Event<T>>, InterfaceError> {
        let event: Option<Event<String>> = call(
            services,
            &Requirement::new(EVENTS, MAJOR, 0),
            &format!("read.{}", self.name),
            &Option::<u64>::None,
        )?;
        event
            .map(|event| {
                Ok(Event {
                    sequence: event.sequence,
                    publisher: event.publisher,
                    payload: super::decode_reply(event.payload)?,
                })
            })
            .transpose()
    }

    /// Return the oldest retained event after this cursor, or None if idle.
    /// Start at zero to catch up. Keep a separate cursor per session and topic.
    pub fn next(
        &self,
        services: &dyn Services,
        cursor: &mut Cursor,
    ) -> Result<Option<Delivery<T>>, InterfaceError> {
        let event: Option<Event<String>> = call(
            services,
            &Requirement::new(EVENTS, MAJOR, 0),
            &format!("read.{}", self.name),
            &cursor.0,
        )?;
        let Some(event) = event else { return Ok(None) };
        let missed = event
            .sequence
            .checked_sub(cursor.0)
            .and_then(|gap| gap.checked_sub(1))
            .ok_or(InterfaceError::InvalidPayload)?;
        cursor.0 = event.sequence;
        Ok(Some(Delivery {
            missed,
            event: Event {
                sequence: event.sequence,
                publisher: event.publisher,
                payload: super::decode_reply(event.payload)?,
            },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        interfaces::Descriptor,
        logging::{FailureAction, Logger, Warning},
        outcome::Decision,
    };

    struct Broker;
    impl Services for Broker {
        fn resolve(&self, _: &Requirement) -> Result<Descriptor, InterfaceError> {
            unreachable!()
        }

        fn invoke(
            &self,
            _: &Requirement,
            _: &str,
            payload: &str,
        ) -> Result<String, InterfaceError> {
            let run: Run = serde_json::from_str(payload).unwrap();
            assert_eq!(run.mode, Mode::Broadcast);
            let explain = |action| {
                Decision::explained(
                    &Logger::new(|_| Err(std::io::ErrorKind::BrokenPipe.into())),
                    Warning::new(
                        "Test value unavailable",
                        "The preferred source is missing",
                        "The consumer can use another contribution",
                    )
                    .for_operation("provide", action)
                    .with_audit_id(48),
                )
            };
            let answer = |payload: &str, decision| Answer {
                interface: "test.provider".into(),
                major: 1,
                operation: "provide".into(),
                reply: Ok(Completion {
                    result: Ok(payload.to_string()),
                    decision,
                }),
            };
            Ok(serde_json::to_string(&[
                answer("false", explain(FailureAction::Degrade)),
                answer("1", explain(FailureAction::FailOperation)),
                answer("2", Decision::default()),
                answer("3", Decision::fulfilled()),
            ])
            .unwrap())
        }
    }

    #[test]
    fn incompatible_and_unconfirmed_contributions_keep_their_own_explanations() {
        let points = Hook::<u32, u32>::new("demo.points.v1");
        let answers = points.broadcast(&Broker, &1).unwrap();
        let incompatible = answers[0].reply.as_ref().unwrap();
        assert_eq!(incompatible.result, Err(InterfaceError::InvalidPayload));
        assert_eq!(
            incompatible.decision.explanation().unwrap().audit_id,
            Some(48)
        );
        assert!(answers[..3].iter().all(|answer| answer.value().is_none()));
        assert_eq!(answers[3].value(), Some(&3));
        assert!(
            answers[3]
                .reply
                .as_ref()
                .unwrap()
                .decision
                .explanation()
                .is_none()
        );
    }
}
