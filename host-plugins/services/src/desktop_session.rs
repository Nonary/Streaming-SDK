//! Desktop capture and encoding for hosts that already own their transport.
//!
//! Keep one [`DesktopSession`] per stream. Connect an owner, replacement or
//! decorated [`CaptureLayer`] to [`DesktopSession::input`]. A failed source can
//! be reopened on the same input, without touching the running [`EncoderVideo`].
//! Poll or submit on the caller's schedule. The first output is checked by
//! the encoder worker for an accepted input and an initial keyframe.

use crate::{
    encoder::EncoderVideo,
    stream_layers::{CaptureLayer, LayerError, Pending, VideoLayer},
};
use std::time::{Duration, Instant};
use vibeshine_sdk::{
    encoder::{AccessUnit, DrainResult, EncoderFrame},
    lifecycle::CleanupResult,
    logging::Logger,
    outcome::{Decision, Disposition},
    stream::{CaptureProvider, ProviderResult, VideoProvider},
};

/// An event-driven desktop can stay still while the encoder needs more input
/// to emit its first picture, or a decoder asks for a new keyframe. Install
/// this adapter **inside** the owner factory so decorators see every sample
/// and a replacement can still suppress output or implement its own cadence.
///
/// A successful idle poll is the only permission to repeat the previous
/// image. Blank, suspended, failed or unexplained operations disarm it. The
/// source is polled on every call, even if a repeat would already be due.
pub struct CadencedCapture<P> {
    source: P,
    interval_ns: u64,
    now_ns: fn() -> u64,
    retain: fn(&EncoderFrame) -> Option<EncoderFrame>,
    image: Option<EncoderFrame>,
    last_sample_ns: u64,
}

impl<P: CaptureProvider<Frame = EncoderFrame>> CadencedCapture<P> {
    /// `now_ns` is the source's monotonic clock. `retain` grants one extra
    /// immutable read, or returns `None` if that resource cannot be shared.
    /// For ScreenCaptureKit use [`EncoderFrame::retain_cv_pixel_buffer`].
    pub fn new(
        source: P,
        interval: Duration,
        now_ns: fn() -> u64,
        retain: fn(&EncoderFrame) -> Option<EncoderFrame>,
    ) -> Self {
        Self {
            source,
            interval_ns: interval.as_nanos().clamp(1, u64::MAX as u128) as u64,
            now_ns,
            retain,
            image: None,
            last_sample_ns: 0,
        }
    }
}

impl<P: CaptureProvider<Frame = EncoderFrame>> CaptureProvider for CadencedCapture<P> {
    type Frame = EncoderFrame;

    fn capture(&mut self, decision: &mut Decision) -> ProviderResult<Option<Self::Frame>> {
        // Never allow a previous success to mask an omitted disposition.
        let mut observed = Decision::default();
        let result = self.source.capture(&mut observed);
        *decision = observed;
        if result.is_err() || decision.check(Some(Disposition::Fulfilled)).is_err() {
            self.image = None;
            return result;
        }
        let now = (self.now_ns)();
        if let Some(mut frame) = result? {
            // A source counts only new images. Keep the sequence and
            // presentation time increasing for decorators after a repeat.
            if let Some(previous) = self.image.as_ref() {
                advance(&mut frame, previous.sequence(), previous.timestamp_ns());
            }
            self.image = (self.retain)(&frame);
            self.last_sample_ns = now;
            return Ok(Some(frame));
        }
        if now.saturating_sub(self.last_sample_ns) < self.interval_ns {
            return Ok(None);
        }
        let Some(mut image) = self.image.take() else {
            return Ok(None);
        };
        let sequence = image.sequence().wrapping_add(1);
        let timestamp = now.max(image.timestamp_ns().saturating_add(1));
        stamp(&mut image, sequence, timestamp);
        self.image = (self.retain)(&image);
        self.last_sample_ns = now;
        Ok(Some(image))
    }

    fn cleanup(&mut self) -> CleanupResult {
        self.image = None;
        self.source.cleanup()
    }
}

fn advance(frame: &mut EncoderFrame, last_sequence: u64, last_time: u64) {
    let sequence = frame.sequence().max(last_sequence.wrapping_add(1));
    let timestamp = frame.timestamp_ns().max(last_time.saturating_add(1));
    stamp(frame, sequence, timestamp);
}

fn stamp(frame: &mut EncoderFrame, sequence: u64, timestamp_ns: u64) {
    match frame {
        EncoderFrame::Cpu(image) => (image.sequence, image.timestamp_ns) = (sequence, timestamp_ns),
        EncoderFrame::Native(image) => {
            (image.sequence, image.timestamp_ns) = (sequence, timestamp_ns)
        }
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        EncoderFrame::DmaBuf(image) => {
            (image.sequence, image.timestamp_ns) = (sequence, timestamp_ns)
        }
    }
}

#[derive(Default)]
struct Timeline {
    last: Option<(u64, u64)>,
}

impl VideoProvider<EncoderFrame> for Timeline {
    type Output = EncoderFrame;

    fn encode(
        &mut self,
        mut frame: EncoderFrame,
        decision: &mut Decision,
    ) -> ProviderResult<Option<Self::Output>> {
        // A reopened provider may start its counter from zero. Preserve
        // source stamps whenever possible and avoid aliasing pending output.
        if let Some((last_sequence, last_time)) = self.last {
            advance(&mut frame, last_sequence, last_time);
        }
        self.last = Some((frame.sequence(), frame.timestamp_ns()));
        Ok(decision.fulfill(Some(frame)))
    }
}

/// One bounded staging worker. Only frame metadata survives a capture
/// reopen. A new session starts without a previous desktop image.
pub struct DesktopSession(VideoLayer<EncoderFrame, EncoderFrame>);

impl DesktopSession {
    pub fn start(logger: Logger) -> Result<Self, LayerError> {
        VideoLayer::start_with_context(logger, |_| Ok(Timeline::default())).map(Self)
    }

    pub fn input(&self) -> &VideoLayer<EncoderFrame, EncoderFrame> {
        &self.0
    }

    /// Obtain a compatible first image before committing a stream. This
    /// never opens a different display or substitutes a generated image.
    pub fn first_frame(
        capture: &CaptureLayer<EncoderFrame>,
        deadline: Instant,
        stopped: impl Fn() -> bool,
        mut accept: impl FnMut(&EncoderFrame) -> bool,
    ) -> Result<EncoderFrame, LayerError> {
        loop {
            if stopped() {
                return Err(LayerError::Interrupted);
            }
            let wait = remaining(deadline, "capture")?;
            if let Some(frame) = capture.request_frame()?.wait_timeout(wait)?
                && accept(&frame)
            {
                if stopped() {
                    return Err(LayerError::Interrupted);
                }
                remaining(deadline, "capture")?;
                return Ok(frame);
            }
            pause(deadline);
        }
    }
}

/// A frame accepted by the running encoder worker. The encoder can buffer
/// that submission and deliver it on a subsequent call or output poll.
pub type Submission = Pending<Option<Vec<AccessUnit>>>;

/// Preserve the failing operation and its typed cause. Deciding whether to
/// reopen the same display, try a different encoder or retry belongs to the
/// embedding host.
#[derive(Debug)]
pub enum QualificationError {
    Capture(LayerError),
    Encoder(LayerError),
    Interrupted,
    TimedOut,
}

impl std::fmt::Display for QualificationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capture(_) => f.write_str("Desktop capture could not deliver a picture"),
            Self::Encoder(_) => f.write_str("The encoder could not produce a coded picture"),
            Self::Interrupted => f.write_str("Desktop qualification was cancelled"),
            Self::TimedOut => f.write_str("No coded picture arrived before the desktop deadline"),
        }
    }
}

impl std::error::Error for QualificationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Capture(error) | Self::Encoder(error) => Some(error),
            _ => None,
        }
    }
}

/// Prove the live capture-to-encoder path and retain its first coded output
/// for transport. Supply the frame used to select the encoder. Even an idle
/// desktop can then make progress through output polls. This never drains
/// or reopens the session. The host can continue encoding after admission.
pub fn qualify(
    capture: &CaptureLayer<EncoderFrame>,
    encoder: &EncoderVideo,
    first: EncoderFrame,
    deadline: Instant,
    stopped: impl Fn() -> bool,
) -> Result<Vec<AccessUnit>, QualificationError> {
    qualify_with(capture, encoder, first, deadline, stopped, |frame| {
        submit(encoder, frame, deadline).map(Some)
    })
}

/// Like [`qualify`], with the host's own frame type and submission step.
/// Call [`submit`] with this encoder and deadline after validating the
/// picture. Return `Ok(None)` to discard an incompatible image and keep
/// waiting for the same source. This callback can record metadata and
/// frame traces at the point where an encoder accepts a submission.
pub fn qualify_with<F: Send + 'static>(
    capture: &CaptureLayer<F>,
    encoder: &EncoderVideo,
    first: F,
    deadline: Instant,
    stopped: impl Fn() -> bool,
    mut enqueue: impl FnMut(F) -> Result<Option<Submission>, LayerError>,
) -> Result<Vec<AccessUnit>, QualificationError> {
    use QualificationError::{Capture, Encoder, Interrupted, TimedOut};
    let budget = || {
        if stopped() {
            return Err(Interrupted);
        }
        deadline
            .checked_duration_since(Instant::now())
            .filter(|time| !time.is_zero())
            .ok_or(TimedOut)
    };
    let mut first = Some(first);
    loop {
        let wait = budget()?;
        let frame = match first.take() {
            Some(frame) => Some(frame),
            None => capture
                .request_frame()
                .and_then(|op| op.wait_timeout(wait))
                .map_err(Capture)?,
        };
        if let Some(frame) = frame {
            budget()?;
            if let Some(receipt) = enqueue(frame).map_err(Encoder)?
                && let Some(units) = receipt.wait_timeout(budget()?).map_err(Encoder)?
                && !units.is_empty()
            {
                budget()?;
                return Ok(units);
            }
        }
        let wait = budget()?;
        let ready = encoder
            .request_output()
            .and_then(|op| op.wait_timeout(wait))
            .map_err(Encoder)?;
        if !ready.is_empty() {
            budget()?;
            return Ok(ready);
        }
        std::thread::sleep(Duration::from_millis(2).min(budget()?));
    }
}

/// Submit an image without blocking on worker acceptance beyond `deadline`.
/// A buffered encoder may return no picture. Continue polling output and
/// supplying frames while it warms up, without entering end-of-stream drain.
pub fn submit(
    encoder: &EncoderVideo,
    mut frame: EncoderFrame,
    deadline: Instant,
) -> Result<Submission, LayerError> {
    loop {
        remaining(deadline, "encoder")?;
        match encoder.video().try_encode(frame) {
            Ok(receipt) => return Ok(receipt),
            Err((LayerError::Busy(_), returned)) => {
                frame = returned;
                pause(deadline);
            }
            Err((error, _)) => return Err(error),
        }
    }
}

/// After capture has retired, collect any delayed pictures and release the
/// backend within the remaining budget. A live stream must poll instead.
pub fn drain(
    encoder: &EncoderVideo,
    deadline: Instant,
    mut output: impl FnMut(AccessUnit),
) -> Result<(), LayerError> {
    loop {
        let budget = remaining(deadline, "encoder drain")?;
        match encoder.request_drain() {
            Ok(receipt) => match receipt.wait_timeout(budget)? {
                DrainResult::Complete => return Ok(()),
                DrainResult::Output(unit) => output(unit),
                DrainResult::Pending => pause(deadline),
            },
            Err(LayerError::Busy(_)) => pause(deadline),
            Err(error) => return Err(error),
        }
    }
}

fn remaining(deadline: Instant, operation: &'static str) -> Result<Duration, LayerError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|time| !time.is_zero())
        .ok_or(LayerError::TimedOut(operation))
}

fn pause(deadline: Instant) {
    std::thread::sleep(
        Duration::from_millis(1).min(deadline.saturating_duration_since(Instant::now())),
    );
}

#[cfg(test)]
mod tests;
