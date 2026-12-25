//! Import app-supplied Android ImageReader planes. The app owns each
//! MediaProjection session and keeps its Image open during conversion.
//! Use [capture_session] to hand off the newest frame to a host provider.

use super::{CaptureProvider, ProviderResult};
use crate::encoder::{
    ColorInfo, CpuFrame, CpuPlane, EncoderError, EncoderErrorKind, EncoderFrame, EncoderResult,
    PixelFormat,
};
use crate::{
    lifecycle::{Cancellation, CleanupResult, ProviderContext},
    logging::{FailureAction, Logger},
    outcome::Decision,
};
use std::{
    borrow::Cow,
    sync::{Arc, Mutex},
};

/// Visible dimensions and byte strides of an Android `RGBA_8888` image.
/// The buffer must start at the first visible pixel. Supply the dimensions
/// after cropping or rotation and refresh the layout when they change.
#[derive(Clone, Copy, Debug)]
pub struct Rgba8888 {
    pub width: u32,
    pub height: u32,
    /// Distance in bytes between the starts of adjacent rows.
    pub row_stride: usize,
    /// Distance in bytes between the starts of adjacent pixels, at least 4.
    pub pixel_stride: usize,
    /// Use `None` if the producer's color space and range are unknown.
    pub color: Option<ColorInfo>,
}

impl Rgba8888 {
    /// Build an owned capture frame with tight rows and unchanged RGBA bytes.
    /// Pass a borrowed slice while the Image is live, or move a Rust-owned
    /// vector to reuse its storage if the pixels are already tightly packed.
    /// Only active bytes through the last pixel of the last row are required.
    /// Use a host sequence number and a timestamp in the host's monotonic
    /// clock domain. This conversion never samples or adjusts the clock.
    pub fn frame<'a>(
        &self,
        bytes: impl Into<Cow<'a, [u8]>>,
        sequence: u64,
        timestamp_ns: u64,
    ) -> EncoderResult<EncoderFrame> {
        let input = bytes.into();
        let (width, height) = (self.width as usize, self.height as usize);
        let invalid = || {
            EncoderError::new(
                EncoderErrorKind::InvalidInput,
                "Invalid RGBA_8888 dimensions, strides or plane length",
            )
        };
        if width == 0 || height == 0 || self.pixel_stride < 4 {
            return Err(invalid());
        }
        // Android may omit padding after the final pixel, even on a padded row.
        let row_end = (width - 1)
            .checked_mul(self.pixel_stride)
            .and_then(|last| last.checked_add(4))
            .ok_or_else(invalid)?;
        let end = (height - 1)
            .checked_mul(self.row_stride)
            .and_then(|offset| offset.checked_add(row_end))
            .ok_or_else(invalid)?;
        if self.row_stride < row_end || end > input.len() {
            return Err(invalid());
        }

        // The checked source span contains at least width * height * 4 bytes.
        let stride = width * 4;
        let packed = self.pixel_stride == 4 && self.row_stride == stride;
        let bytes = match input {
            Cow::Owned(mut bytes) if packed => {
                bytes.truncate(end);
                bytes
            }
            input => {
                let mut output = Vec::new();
                output.try_reserve_exact(stride * height).map_err(|_| {
                    EncoderError::new(
                        EncoderErrorKind::Unavailable,
                        "Unable to allocate an RGBA frame",
                    )
                })?;
                if packed {
                    output.extend_from_slice(&input[..end]);
                } else {
                    for row in input[..end].chunks(self.row_stride) {
                        if self.pixel_stride == 4 {
                            output.extend_from_slice(&row[..stride]);
                        } else {
                            for pixel in row[..row_end].chunks(self.pixel_stride) {
                                output.extend_from_slice(&pixel[..4]);
                            }
                        }
                    }
                }
                output
            }
        };
        Ok(EncoderFrame::Cpu(CpuFrame {
            width: self.width,
            height: self.height,
            format: PixelFormat::Rgba8,
            color: self.color,
            sequence,
            timestamp_ns,
            bytes,
            planes: vec![CpuPlane { offset: 0, stride }],
        }))
    }
}

/// Create one handoff after the app obtains consent for this projection.
/// Give the sender to the image callback and the provider to the host layer.
/// Closing either end or retiring the provider scope permanently discards
/// pending data. A new projection needs fresh authorization and a new pair.
pub fn capture_session(context: &ProviderContext) -> (FrameSender, ImageCapture) {
    let frames = Arc::new(Frames {
        pending: Mutex::new(Pending::Open(None)),
        stop: context.cancellation(),
    });
    let cleanup = Arc::clone(&frames);
    context.defer_cleanup(move || {
        cleanup.close();
        Ok(())
    });
    let sender = FrameSender(Arc::clone(&frames));
    (
        sender,
        ImageCapture {
            frames,
            logger: context.logger().clone(),
        },
    )
}

enum Pending {
    Open(Option<EncoderFrame>),
    Closed,
}

struct Frames {
    pending: Mutex<Pending>,
    stop: Cancellation,
}

impl Frames {
    // Only inspect or move the slot under the lock. Image conversion,
    // diagnostics and retiring a replaced frame happen outside it.
    fn access<T>(&self, op: impl FnOnce(&mut Option<EncoderFrame>) -> T) -> EncoderResult<T> {
        let mut state = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if let Pending::Open(slot) = &mut *state
            && !self.stop.is_cancelled()
            && !self.pending.is_poisoned()
        {
            return Ok(op(slot));
        }
        *state = Pending::Closed;
        Err(EncoderError::new(
            EncoderErrorKind::Unavailable,
            "The Android capture session has closed",
        ))
    }

    fn close(&self) {
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = Pending::Closed;
    }
}

/// The result of publishing a complete image to the single pending slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Submission {
    Queued,
    /// The new image superseded an unread image.
    Replaced,
}

/// App side of one authorized projection. Dropping this sender closes it.
pub struct FrameSender(Arc<Frames>);

impl FrameSender {
    /// Submit in ImageReader callback order. The newest accepted submission
    /// wins, regardless of sequence or timestamp. A malformed image leaves
    /// an earlier valid frame pending. The app may release its Image on return.
    pub fn submit<'a>(
        &self,
        layout: Rgba8888,
        bytes: impl Into<Cow<'a, [u8]>>,
        sequence: u64,
        timestamp_ns: u64,
    ) -> EncoderResult<Submission> {
        // Avoid reading another plane after revocation. Recheck at publication
        // so a stop during conversion cannot put pixels back in the slot.
        self.0.access(|_| ())?;
        let frame = layout.frame(bytes, sequence, timestamp_ns)?;
        let previous = self.0.access(|slot| slot.replace(frame))?;
        Ok(if previous.is_some() {
            Submission::Replaced
        } else {
            Submission::Queued
        })
    }

    /// Call immediately on stop or revocation. Repeated calls are harmless.
    /// This does not recall frames already handed to the host.
    pub fn close(&self) {
        self.0.close();
    }
}

impl Drop for FrameSender {
    fn drop(&mut self) {
        self.close();
    }
}

/// Host side. Polling an active empty slot returns `Ok(None)` without
/// waiting for a frame. A closed session reports a terminal capture error.
pub struct ImageCapture {
    frames: Arc<Frames>,
    logger: Logger,
}

impl CaptureProvider for ImageCapture {
    type Frame = EncoderFrame;

    fn capture(&mut self, decision: &mut Decision) -> ProviderResult<Option<Self::Frame>> {
        match self.frames.access(Option::take) {
            Ok(frame) => decision.fulfill(Ok(frame)),
            Err(error) => {
                *decision = Decision::explained(
                    &self.logger,
                    error.warning(
                        "android.capture",
                        FailureAction::FailOperation,
                        "Android capture ended",
                        "No further images can be supplied by this projection.",
                    ),
                );
                Err(error.into())
            }
        }
    }

    fn cleanup(&mut self) -> CleanupResult {
        self.frames.close();
        Ok(())
    }
}

impl Drop for ImageCapture {
    fn drop(&mut self) {
        self.frames.close();
    }
}
