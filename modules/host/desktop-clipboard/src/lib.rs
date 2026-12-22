//! Operator-granted desktop text service. Neither the client protocol
//! nor the streaming host needs a platform clipboard implementation.
mod desktop;
pub use desktop::Desktop;

use vibeshine_sdk::{
    client::{Invocation, Service, ServiceError},
    interfaces::Descriptor,
    logging::{FailureAction, Logger, Warning},
    outcome::{Completion, Decision},
    stream::ProviderResult,
};

pub const ID: &str = "vibeshine.desktop-text";
pub const READ: &str = "read";
pub const WRITE: &str = "write";

pub const TEXT_LIMIT: usize = 1024 * 1024;
pub enum TextAction<'a> {
    Read,
    Write(&'a str),
}

pub trait Clipboard: Send + Sync {
    fn available(&self) -> bool;
    fn transfer(&self, action: TextAction<'_>) -> ProviderResult<String>;
}

pub fn transfer(
    provider: &dyn Clipboard,
    action: TextAction<'_>,
    logger: &Logger,
) -> Completion<ProviderResult<String>> {
    Completion::run(|decision| {
        let write = matches!(action, TextAction::Write(_));
        let result = provider.transfer(action).and_then(|value| {
            if (write && !value.is_empty()) || value.len() > TEXT_LIMIT || value.contains('\0') {
                Err("Invalid clipboard provider result".into())
            } else {
                Ok(value)
            }
        });
        if result.is_err() {
            *decision = Decision::explained(
                logger,
                Warning::new(
                    "Client text transfer failed",
                    "The desktop clipboard did not return a valid acknowledgement or bounded text",
                    "The clipboard request fails and the stream stays available",
                )
                .for_operation("desktop.text", FailureAction::FailOperation),
            );
        } else {
            decision.fulfill(());
        }
        result
    })
}

pub struct TextService<T>(pub T);

impl<T: Clipboard + 'static> Service for TextService<T> {
    fn descriptor(&self) -> Descriptor {
        Descriptor {
            id: ID.into(),
            major: 1,
            minor: 0,
            client_crate: None,
            operations: vec![READ.into(), WRITE.into()],
        }
    }

    fn available(&self, _: &str) -> bool {
        self.0.available()
    }

    fn invoke(
        &self,
        request: Invocation<'_>,
        logger: &Logger,
        decision: &mut Decision,
    ) -> Result<String, ServiceError> {
        let action = match request.operation {
            READ if request.body.is_empty() => Some(TextAction::Read),
            WRITE if request.body.len() <= TEXT_LIMIT && !request.body.contains(&0) => {
                std::str::from_utf8(request.body)
                    .ok()
                    .map(TextAction::Write)
            }
            _ => None,
        };
        let Some(action) = action else {
            *decision = Decision::explained(
                logger,
                Warning::new(
                    "Invalid desktop text request",
                    "The method or bounded UTF-8 body is invalid",
                    "The desktop clipboard is left unchanged",
                )
                .for_operation("desktop.text", FailureAction::FailOperation),
            );
            return Err(ServiceError::Invalid);
        };
        let reply = transfer(&self.0, action, logger);
        *decision = reply.decision;
        reply.result.map_err(|_| ServiceError::Unavailable)
    }
}

#[test]
fn clipboard_requires_a_valid_result_and_recovers_without_logging_text() {
    struct Fake;
    impl Clipboard for Fake {
        fn available(&self) -> bool {
            true
        }
        fn transfer(&self, action: TextAction<'_>) -> ProviderResult<String> {
            match action {
                TextAction::Read => Ok("recovered".into()),
                TextAction::Write("secret") => Err("secret".into()),
                TextAction::Write(_) => Ok("invalid acknowledgement".into()),
            }
        }
    }
    let log = Logger::with_diagnostics(|event| {
        assert!(!format!("{event:?}").contains("secret"));
        Err(std::io::Error::other("no sink"))
    });
    for value in ["secret", "incorrect"] {
        let reply = transfer(&Fake, TextAction::Write(value), &log);
        assert!(reply.result.is_err());
        reply.decision.check_result(false).unwrap();
    }
    let reply = transfer(&Fake, TextAction::Read, &log);
    assert_eq!(reply.result.unwrap(), "recovered");
    reply.decision.check_result(true).unwrap();
}
