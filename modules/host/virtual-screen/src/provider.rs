use crate::{VirtualFrame, VirtualScreenSource, broker::BrokerCapture};
use std::io;
use vibeshine_sdk::lifecycle::CleanupResult;
use vibeshine_sdk::logging::{FailureAction, Logger, Warning};
use vibeshine_sdk::stream::{CaptureProvider, ProviderResult};

/// Acquires the managed connector's latest completed primary-plane scanout.
/// Frames carry DMA-BUFs for GPU import. A read-only direct lease can keep the
/// producer's scanout buffer busy until the last importer reference is released.
/// A copied frame owns independent storage for its consumer.
pub struct VirtualScreenCapture {
    broker: Option<BrokerCapture>,
    stopped: Option<vibeshine_sdk::outcome::Decision>,
    logger: Logger,
}

impl VirtualScreenCapture {
    pub(super) fn from_broker(broker: BrokerCapture, logger: Logger) -> Self {
        Self {
            broker: Some(broker),
            stopped: None,
            logger,
        }
    }

    pub fn open(source: VirtualScreenSource, logger: Logger) -> ProviderResult<Self> {
        match BrokerCapture::open(source, &logger) {
            Ok(broker) => Ok(Self::from_broker(broker, logger)),
            Err(error) => {
                warn(
                    &logger,
                    "virtual_screen.open",
                    &error,
                    "Capture of the selected virtual screen could not start.",
                );
                Err(error.into())
            }
        }
    }
}

impl CaptureProvider for VirtualScreenCapture {
    type Frame = VirtualFrame;

    fn capture(
        &mut self,
        decision: &mut vibeshine_sdk::outcome::Decision,
    ) -> ProviderResult<Option<VirtualFrame>> {
        let Some(broker) = &mut self.broker else {
            let error = io::Error::new(io::ErrorKind::NotConnected, "capture has stopped");
            *decision = self
                .stopped
                .get_or_insert_with(|| {
                    warn(
                        &self.logger,
                        "virtual_screen.capture",
                        &error,
                        "This provider no longer supplies frames from the selected virtual screen.",
                    )
                })
                .clone();
            return Err(error.into());
        };
        match broker.capture(decision) {
            Ok(frame) => Ok(frame),
            Err(error) => {
                self.broker.take();
                if decision.check_result(false).is_err() {
                    *decision = warn(
                        &self.logger,
                        "virtual_screen.capture",
                        &error,
                        "This provider no longer supplies frames from the selected virtual screen.",
                    );
                }
                self.stopped = Some(decision.clone());
                Err(error.into())
            }
        }
    }

    fn cleanup(&mut self) -> CleanupResult {
        self.broker.take();
        Ok(())
    }
}

fn warn(
    logger: &Logger,
    operation: &str,
    error: &io::Error,
    outcome: &str,
) -> vibeshine_sdk::outcome::Decision {
    // Transport/device messages are generated locally. Preserve their cause
    // while satisfying the SDK's bounded, single-line diagnostics contract.
    let reason: String = error
        .to_string()
        .chars()
        .map(|character| match character {
            ' '..='~' => character,
            _ => ' ',
        })
        .take(240)
        .collect();
    let warning = Warning::new("Virtual Screen capture is unavailable", &reason, outcome)
        .for_operation(operation, FailureAction::FailOperation);
    // A diagnostic sink must not replace the provider error.
    vibeshine_sdk::outcome::Decision::explained(logger, warning)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::logging::Diagnostic;

    #[test]
    fn sdk_warning_has_a_safe_reason_and_the_capture_outcome() {
        let (send, received) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |record| {
            send.send(record.clone()).unwrap();
            Err(io::Error::other("diagnostic sink unavailable"))
        });
        warn(
            &logger,
            "virtual_screen.capture",
            &io::Error::other("capture source disconnected\n"),
            "This provider no longer supplies frames from the selected virtual screen.",
        );
        let Diagnostic::Warning(warning) = received.try_recv().unwrap() else {
            panic!("expected structured warning");
        };
        assert_eq!(warning.action, FailureAction::FailOperation);
        assert!(warning.reason.contains("capture source disconnected"));
        assert!(!warning.reason.contains('\n'));
        assert_eq!(
            warning.outcome,
            "This provider no longer supplies frames from the selected virtual screen."
        );
    }
}
