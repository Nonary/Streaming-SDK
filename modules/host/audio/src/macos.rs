//! Stereo program audio from ScreenCaptureKit (macOS 13+).
//! The embedding application owns consent and local playback routing.
#![allow(unsafe_code)]

use super::{CHANNELS, opus::Encoder};
use std::{
    ffi::c_void,
    io::{self, ErrorKind},
    ptr::NonNull,
    time::{Duration, Instant},
};
use vibeshine_sdk::{
    audio::{AudioPacket, AudioProvider, AudioStream},
    lifecycle::{Cancellation, CleanupFailure, CleanupResult, ProviderContext, ResourceReuse},
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
};

unsafe extern "C" {
    fn vs_mac_audio_open(
        frames: u32,
        check: unsafe extern "C" fn(*const c_void) -> i32,
        context: *const c_void,
        session: *mut *mut c_void,
    ) -> i32;
    fn vs_mac_audio_take(
        session: *mut c_void,
        pcm: *mut i16,
        sequence: *mut u64,
        timeout_us: u32,
    ) -> i32;
    fn vs_mac_audio_close(session: *mut c_void) -> i32;
}

// Keep these codes and the largest packet size in sync with native/macos/capture.m.
const OK: i32 = 0;
const TIMEOUT: i32 = 4;
const CANCELLED: i32 = 5;
const STOPPED: i32 = 8;
const IDLE: i32 = 10;
const MAX_SAMPLES: usize = 480 * CHANNELS;

struct Startup {
    cancellation: Cancellation,
    started: Instant,
}

unsafe extern "C" fn startup_status(context: *const c_void) -> i32 {
    // SAFETY: The native open function uses this borrow synchronously on
    // the calling thread. Its async blocks never capture this pointer.
    let startup = unsafe { &*context.cast::<Startup>() };
    if startup.cancellation.is_cancelled() {
        CANCELLED
    } else if startup.started.elapsed() >= Duration::from_secs(3) {
        TIMEOUT
    } else {
        OK
    }
}

fn error(status: i32) -> io::Error {
    let (kind, reason) = match status {
        1 => (
            ErrorKind::Unsupported,
            "System audio requires ScreenCaptureKit on macOS 13 or later",
        ),
        2 => (
            ErrorKind::PermissionDenied,
            "The host lacks Screen Recording permission",
        ),
        3 => (
            ErrorKind::NotFound,
            "ScreenCaptureKit could not access the main display",
        ),
        TIMEOUT => (
            ErrorKind::TimedOut,
            "ScreenCaptureKit audio startup timed out",
        ),
        CANCELLED => (ErrorKind::Interrupted, "The host cancelled audio startup"),
        6 => (
            ErrorKind::Other,
            "ScreenCaptureKit could not attach the system audio output",
        ),
        7 => (
            ErrorKind::Other,
            "ScreenCaptureKit could not start system audio",
        ),
        STOPPED => (ErrorKind::BrokenPipe, "The system audio stream has stopped"),
        9 => (
            ErrorKind::InvalidData,
            "ScreenCaptureKit returned incompatible stereo PCM",
        ),
        _ => (
            ErrorKind::Other,
            "ScreenCaptureKit returned an unknown audio result",
        ),
    };
    io::Error::new(kind, reason)
}

/// Capture the current desktop mix without prompting for access or opening
/// an input device. A named sink cannot be isolated by ScreenCaptureKit.
///
/// Build with macOS 13 or newer SDK headers. The embedding application owns
/// the Screen Recording consent flow and decides when to open the provider.
/// Ship `libopus.0.dylib` in the app's `Contents/Frameworks` directory or
/// install Homebrew Opus for development. Local playback stays unchanged.
///
/// The stream supplies stereo 48 kHz Opus. Each packet carries a sequence
/// number that advances even when an overloaded reader misses an interval.
/// A timeout returns `Ok(None)`. Open and poll on a worker so a startup
/// failure or temporary loss of audio does not interrupt video.
///
/// ```no_run
/// use std::time::Duration;
/// use vibeshine_audio::MacDesktopAudioProvider;
/// use vibeshine_sdk::{audio::AudioProvider, outcome::Decision};
///
/// # fn main() -> std::io::Result<()> {
/// let provider = MacDesktopAudioProvider { duration_ms: 5, sink: None };
/// let mut stream = provider.open(&mut Decision::default())?;
/// if let Some(packet) = stream.next_packet(Duration::from_millis(50), &mut Decision::default())? {
///     assert_eq!(packet.data.len(), 60);
/// }
/// # Ok(())
/// # }
/// ```
pub struct MacDesktopAudioProvider {
    /// Negotiated Opus duration in milliseconds, either 5 or 10.
    pub duration_ms: u32,
    /// Leave unset to capture system playback. Named sinks fail closed.
    pub sink: Option<String>,
}

impl AudioProvider for MacDesktopAudioProvider {
    fn open(&self, decision: &mut Decision) -> io::Result<Box<dyn AudioStream>> {
        self.open_inner(None, &Logger::stderr("desktop-audio"), decision)
    }
}

impl MacDesktopAudioProvider {
    /// Bind startup cancellation, diagnostics and rollback to the host's layer.
    pub fn open_with_context(
        &self,
        context: &ProviderContext,
        decision: &mut Decision,
    ) -> io::Result<Box<dyn AudioStream>> {
        self.open_inner(Some(context), context.logger(), decision)
    }

    fn open_inner(
        &self,
        context: Option<&ProviderContext>,
        logger: &Logger,
        decision: &mut Decision,
    ) -> io::Result<Box<dyn AudioStream>> {
        match self.start(context, logger) {
            Ok(stream) => Ok(decision.fulfill(Box::new(stream) as Box<dyn AudioStream>)),
            Err(cause) => {
                *decision = Decision::explained(
                    logger,
                    Warning::new(
                        "Desktop audio unavailable",
                        &cause.to_string(),
                        "The host can continue without desktop audio and retry capture",
                    )
                    .for_operation("audio.open", FailureAction::FailOperation),
                );
                Err(cause)
            }
        }
    }

    fn start(
        &self,
        context: Option<&ProviderContext>,
        logger: &Logger,
    ) -> io::Result<MacDesktopAudio> {
        let frames = match self.duration_ms {
            5 => 240,
            10 => 480,
            _ => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "Unsupported audio packet duration",
                ));
            }
        };
        if self.sink.is_some() {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "ScreenCaptureKit cannot isolate a named audio sink",
            ));
        }
        if let Some(context) = context {
            context
                .reserve(ResourceReuse::Independent)
                .map_err(|_| error(CANCELLED))?;
        }
        // Check the codec before touching the desktop.
        let encoder = Encoder::new()?;
        let startup = Startup {
            cancellation: context
                .map(ProviderContext::cancellation)
                .unwrap_or_default(),
            started: Instant::now(),
        };
        let mut session = std::ptr::null_mut();
        // SAFETY: The bridge transfers one retain on success or partial
        // startup. No borrowed argument survives this call.
        let status = unsafe {
            vs_mac_audio_open(
                frames,
                startup_status,
                std::ptr::from_ref(&startup).cast(),
                &mut session,
            )
        };
        let mut audio = MacDesktopAudio {
            session: NonNull::new(session),
            cancellation: startup.cancellation,
            samples: frames as usize * CHANNELS,
            encoder,
            expected: 0,
            logger: logger.clone(),
        };
        if status != OK || audio.session.is_none() {
            if let Err(warning) = audio.cleanup() {
                if let Some(context) = context {
                    context.defer_cleanup(move || Err(warning));
                } else {
                    warning.warn(
                        logger,
                        "Desktop audio rollback unconfirmed",
                        "Startup still reports the original audio failure",
                    );
                }
            }
            return Err(error(status));
        }
        Ok(audio)
    }
}

struct MacDesktopAudio {
    session: Option<NonNull<c_void>>,
    cancellation: Cancellation,
    samples: usize,
    encoder: Encoder,
    expected: u64,
    logger: Logger,
}

// SAFETY: Native callbacks own no Rust pointers. The receiver protects its
// queue with a condition lock, and only the owning thread calls take/close.
unsafe impl Send for MacDesktopAudio {}

impl MacDesktopAudio {
    fn take(&mut self, timeout: Duration, pcm: &mut [i16; MAX_SAMPLES]) -> io::Result<Option<u64>> {
        let session = self.session.ok_or_else(|| error(STOPPED))?;
        // A caller may ask to wait longer than the layer's retirement
        // deadline. Return to the cancellation token between native waits.
        let started = Instant::now();
        let mut remaining = timeout;
        while !self.cancellation.is_cancelled() {
            let mut sequence = 0;
            let wait = remaining.min(Duration::from_millis(20));
            // SAFETY: The session is retained until cleanup. Its initializer
            // enforces a maximum of 480 stereo frames. Both outputs are copied.
            let status = unsafe {
                vs_mac_audio_take(
                    session.as_ptr(),
                    pcm.as_mut_ptr(),
                    &mut sequence,
                    wait.as_micros() as u32,
                )
            };
            match status {
                OK if self.cancellation.is_cancelled() => break,
                OK => return Ok(Some(sequence)),
                IDLE => {
                    remaining = timeout.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        return Ok(None);
                    }
                }
                _ => return Err(error(status)),
            }
        }
        Err(error(STOPPED))
    }

    fn read(&mut self, timeout: Duration) -> io::Result<Option<AudioPacket>> {
        let mut pcm = [0_i16; MAX_SAMPLES];
        let Some(sequence) = self.take(timeout, &mut pcm)? else {
            return Ok(None);
        };
        let data = self.encoder.encode(&pcm[..self.samples])?;
        Ok(Some(AudioPacket { sequence, data }))
    }
}

impl AudioStream for MacDesktopAudio {
    fn next_packet(
        &mut self,
        timeout: Duration,
        decision: &mut Decision,
    ) -> io::Result<Option<AudioPacket>> {
        let result = self.read(timeout);
        *decision = match &result {
            Ok(Some(packet)) => {
                let gap = packet.sequence != self.expected;
                self.expected = packet.sequence.wrapping_add(1);
                if gap {
                    Decision::explained(
                        &self.logger,
                        Warning::new(
                            "Desktop audio queue overrun",
                            "The reader fell behind system playback",
                            "The next available packet preserves the gap in the capture clock",
                        )
                        .for_operation("audio.capture", FailureAction::Degrade),
                    )
                } else {
                    Decision::fulfilled()
                }
            }
            Ok(None) => Decision::fulfilled(),
            Err(cause) => Decision::explained(
                &self.logger,
                Warning::new(
                    "Desktop audio capture failed",
                    &cause.to_string(),
                    "No packet is available. The host can retry desktop audio",
                )
                .for_operation("audio.capture", FailureAction::FailOperation),
            ),
        };
        result
    }

    fn cleanup(&mut self) -> CleanupResult {
        if let Some(session) = self.session.take() {
            // SAFETY: Consume the sole transferred retain exactly once,
            // including if the native layer must finish stopping later.
            if unsafe { vs_mac_audio_close(session.as_ptr()) } == 0 {
                return Err(CleanupFailure::new(
                    "ScreenCaptureKit did not confirm that system audio stopped",
                ));
            }
        }
        Ok(())
    }
}

impl Drop for MacDesktopAudio {
    fn drop(&mut self) {
        if let Err(warning) = self.cleanup() {
            warning.warn(
                &self.logger,
                "Desktop audio cleanup unconfirmed",
                "Stream cleanup continues",
            );
        }
    }
}

#[cfg(test)]
mod tests;
