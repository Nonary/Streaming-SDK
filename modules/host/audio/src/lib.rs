//! Built-in desktop monitor audio. This provider never opens a microphone.
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{LinuxDesktopAudio, LinuxDesktopAudioProvider};
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod opus;
#[cfg(target_os = "macos")]
pub use macos::MacDesktopAudioProvider;
#[cfg(windows)]
mod wasapi;
#[cfg(windows)]
pub use wasapi::WindowsDesktopAudioProvider;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const CHANNELS: usize = 2;

use std::{io, time::Duration};
use vibeshine_sdk::{
    audio::{AudioPacket, AudioStream},
    logging::Logger,
    outcome::{Decision, report_violation},
};

/// Validates a provider's per-call disposition without discarding its original result.
pub struct CheckedAudioStream {
    source: Box<dyn AudioStream>,
    logger: Logger,
}
impl CheckedAudioStream {
    pub fn new(source: Box<dyn AudioStream>, logger: Logger) -> Self {
        Self { source, logger }
    }
    pub fn next_packet(&mut self, timeout: Duration) -> io::Result<Option<AudioPacket>> {
        let mut decision = Decision::default();
        let result = self.source.next_packet(timeout, &mut decision);
        if let Err(cause) = decision.check_result(result.is_ok()) {
            report_violation(
                &self.logger,
                "audio.capture",
                cause,
                "The host preserves the observed audio result and can assess fallback",
            );
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use vibeshine_sdk::{
        logging::{Diagnostic, FailureAction, Warning},
        outcome::contract::{self, Effect, InvalidEffects, Scenario},
    };
    struct Script(Scenario);
    impl AudioStream for Script {
        fn next_packet(
            &mut self,
            _: Duration,
            decision: &mut Decision,
        ) -> io::Result<Option<AudioPacket>> {
            use Scenario::*;
            *decision = match self.0 {
                Fulfilled | Idle | Recovery => Decision::fulfilled(),
                ExplainedFallback => Decision::with_explanation(
                    Warning::new(
                        "audio fallback",
                        "monitor temporarily unavailable",
                        "audio uses fallback",
                    )
                    .for_operation("audio.capture", FailureAction::UseFallback),
                ),
                Failed => Decision::with_explanation(
                    Warning::new(
                        "audio failed",
                        "monitor unavailable",
                        "audio operation failed",
                    )
                    .for_operation("audio.capture", FailureAction::FailOperation),
                ),
                Unanswered => Decision::default(),
                UnexplainedFallback => Decision::with_explanation(
                    Warning::new("audio fallback", "", "")
                        .for_operation("audio.capture", FailureAction::UseFallback),
                ),
                ContradictoryDisposition => Decision::with_explanation(
                    Warning::new(
                        "audio failed",
                        "monitor unavailable",
                        "audio operation failed",
                    )
                    .for_operation("audio.capture", FailureAction::FailOperation),
                ),
            };
            match self.0 {
                Idle => Ok(None),
                Failed => Err(io::Error::other("original failure")),
                _ => Ok(Some(AudioPacket {
                    sequence: 0,
                    data: vec![0; 60],
                })),
            }
        }
    }
    #[test]
    fn checks_dispositions_and_preserves_observable_results_with_failed_diagnostics() {
        contract::verify_with_invalid_effects(
            InvalidEffects {
                unanswered: Effect::Delivered,
                unexplained_fallback: Effect::Delivered,
                contradictory_disposition: Effect::Delivered,
            },
            |scenario| {
                let seen = Arc::new(AtomicBool::new(false));
                let observed = seen.clone();
                let logger = Logger::with_diagnostics(move |diagnostic| {
                    if matches!(diagnostic, Diagnostic::Warning(_)) {
                        observed.store(true, Ordering::SeqCst);
                    }
                    Err(io::Error::other("sink unavailable"))
                });
                let mut stream = CheckedAudioStream::new(Box::new(Script(scenario)), logger);
                let effect = match stream.next_packet(Duration::ZERO) {
                    Ok(None) => Effect::Idle,
                    Ok(Some(packet)) => {
                        assert_eq!(packet.data.len(), 60);
                        if scenario == Scenario::ExplainedFallback {
                            Effect::Fallback
                        } else {
                            Effect::Delivered
                        }
                    }
                    Err(error) => {
                        assert_eq!(error.to_string(), "original failure");
                        Effect::Failed
                    }
                };
                (effect, seen.load(Ordering::SeqCst))
            },
        );
    }
}
