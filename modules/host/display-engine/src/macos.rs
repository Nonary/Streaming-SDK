//! Capture one approved desktop with ScreenCaptureKit (macOS 12.3+).
//!
//! Select the output at admission. Open and poll on the provider thread.
//! The embedding app owns the Screen Recording consent flow. This module
//! only checks the existing grant and never requests access.
#![allow(unsafe_code)]

use std::{
    ffi::c_void,
    fmt,
    num::NonZeroUsize,
    ptr::NonNull,
    time::{Duration, Instant},
};
use vibeshine_sdk::{
    encoder::{
        ColorInfo, ColorRange, ColorSpace, EncoderFrame, FrameKind, NativeFormat, NativeFrame,
        NativeResource, PixelFormat,
    },
    lifecycle::{Cancellation, CleanupFailure, CleanupResult, ProviderContext, ResourceReuse},
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
    stream::{CaptureProvider, ProviderResult},
};

/// A display snapshot. The private identity fields distinguish devices even
/// when macOS reuses a display number between admission and stream startup.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
#[repr(C)]
pub struct CaptureOutput {
    pub display_id: u32,
    pub width: u32,
    pub height: u32,
    vendor: u32,
    model: u32,
    serial: u32,
    unit: u32,
}

impl fmt::Debug for CaptureOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CaptureOutput")
            .field("display_id", &self.display_id)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

unsafe extern "C" {
    fn CGGetActiveDisplayList(max: u32, ids: *mut u32, count: *mut u32) -> i32;
    fn vs_mac_capture_clock_ns() -> u64;
    fn vs_mac_preflight() -> i32;
    fn vs_mac_display(requested: u32, output: *mut CaptureOutput) -> i32;
    fn vs_mac_open(
        output: *const CaptureOutput,
        width: u32,
        height: u32,
        fps: u32,
        check: unsafe extern "C" fn(*const c_void) -> i32,
        startup: *const c_void,
        session: *mut *mut c_void,
    ) -> i32;
    fn vs_mac_take(session: *mut c_void, pixel: *mut usize, timestamp_ns: *mut u64) -> i32;
    fn vs_mac_close(session: *mut c_void) -> i32;
    fn vs_mac_release_pixel(pixel: usize);
}

/// Host time in the same monotonic clock domain as the capture presentation
/// timestamps. Zero means the clock is unavailable.
pub fn capture_clock_ns() -> u64 {
    // SAFETY: Core Media reads its process-independent host clock by value.
    unsafe { vs_mac_capture_clock_ns() }
}

// Keep these codes in step with native/macos/capture.m. Never forward
// NSError descriptions, which can contain identifiers or window titles.
const OK: i32 = 0;
const TIMED_OUT: i32 = 4;
const STOPPED: i32 = 8;
const INVALID_FRAME: i32 = 9;
const BLANK: i32 = 10;
const SUSPENDED: i32 = 11;
const CANCELLED: i32 = 12;

struct Startup {
    cancellation: Cancellation,
    started: Instant,
}

unsafe extern "C" fn startup_status(context: *const c_void) -> i32 {
    // SAFETY: The bridge only calls this synchronously inside vs_mac_open
    // with the original borrowed Startup pointer on the provider thread.
    let startup = unsafe { &*context.cast::<Startup>() };
    if startup.cancellation.is_cancelled() {
        CANCELLED
    } else if startup.started.elapsed() >= Duration::from_secs(3) {
        TIMED_OUT
    } else {
        OK
    }
}

fn reason(status: i32) -> &'static str {
    match status {
        1 => "ScreenCaptureKit is unavailable. It requires macOS 12.3 or later",
        2 => "The host does not have Screen Recording permission",
        3 => "The selected display is unavailable or its identity or mode changed",
        CANCELLED => "The host cancelled capture startup",
        TIMED_OUT => "ScreenCaptureKit did not finish starting within three seconds",
        5 => "ScreenCaptureKit could not enumerate shareable displays",
        6 => "ScreenCaptureKit could not attach the desktop output",
        7 => "ScreenCaptureKit could not start the desktop stream",
        STOPPED => "The desktop capture stream has stopped",
        INVALID_FRAME => "ScreenCaptureKit returned an incomplete or incompatible frame",
        BLANK => "The selected display is blank",
        SUSPENDED => "ScreenCaptureKit suspended desktop updates",
        _ => "ScreenCaptureKit did not return a usable capture result",
    }
}

/// Check OS support and the existing Screen Recording grant without a prompt.
pub fn has_screen_capture_access() -> bool {
    // SAFETY: The preflight takes no arguments and transfers no resources.
    unsafe { vs_mac_preflight() != 0 }
}

/// Discover active display IDs and pixel dimensions for an output picker.
/// This queries Core Graphics metadata only. Select the chosen ID again at
/// admission so unplugging a display cannot silently select another one.
pub fn active_outputs() -> ProviderResult<Vec<CaptureOutput>> {
    let mut ids = [0u32; 128];
    let mut count = 0;
    // SAFETY: The arrays have space for exactly the requested number of
    // CGDirectDisplayIDs and one count. Neither pointer escapes this call.
    let status = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if status != 0 || count as usize > ids.len() {
        return Err("Core Graphics display inventory unavailable".into());
    }
    ids[..count as usize]
        .iter()
        .map(|id| CaptureOutput::select(Some(*id)))
        .collect()
}

impl CaptureOutput {
    /// Snapshot a specific active display, or the current main display for
    /// `None`. An explicit missing display never selects another desktop.
    pub fn select(display_id: Option<u32>) -> ProviderResult<Self> {
        if display_id == Some(0) {
            return Err("A macOS display ID must be nonzero".into());
        }
        let mut output = Self::default();
        // SAFETY: The shim writes the repr(C) snapshot during this call only.
        let status = unsafe { vs_mac_display(display_id.unwrap_or_default(), &mut output) };
        if status != OK {
            return Err(reason(status).into());
        }
        Ok(output)
    }
}

struct Pixel(NonZeroUsize);

impl Drop for Pixel {
    fn drop(&mut self) {
        // SAFETY: Each successful take transfers one independent Core Video
        // retain. The last SDK lease may release it on any thread.
        unsafe { vs_mac_release_pixel(self.0.get()) }
    }
}

/// Continuous ScreenCaptureKit stream with one unread frame. The stream
/// never waits for the consumer to poll and does not enqueue old frames.
pub struct MacCapture {
    session: Option<NonNull<c_void>>,
    width: u32,
    height: u32,
    sequence: u64,
    last_status: i32,
    logger: Logger,
}

fn valid_size(width: u32, height: u32) -> bool {
    [width, height]
        .into_iter()
        .all(|n| (2..=8192).contains(&n) && n.is_multiple_of(2))
}

impl MacCapture {
    const FORMAT: NativeFormat = NativeFormat::CvPixelBuffer(PixelFormat::Nv12);

    /// The VideoToolbox-compatible input to negotiate for this provider.
    pub const fn input() -> FrameKind {
        FrameKind::Native(Self::FORMAT)
    }

    /// Verify the pinned display again, and scale the captured image without
    /// changing the desktop mode. The frame rate is an upper bound.
    pub fn open_pinned(
        output: &CaptureOutput,
        width: u32,
        height: u32,
        fps: u32,
        context: &ProviderContext,
    ) -> ProviderResult<Self> {
        context.reserve(ResourceReuse::Independent)?;
        let fail = |cause: &'static str| {
            let _ = context.logger().record_warning(
                Warning::new(
                    "Could not open macOS desktop capture",
                    cause,
                    "This capture route is unavailable. The host can assess another approved route.",
                )
                .for_operation("capture.open", FailureAction::FailOperation),
            );
            cause
        };
        if output.display_id == 0 {
            return Err(fail("The pinned display ID is invalid").into());
        }
        if !valid_size(width, height) {
            return Err(fail("NV12 dimensions must be even and between 2 and 8192 pixels").into());
        }
        if fps == 0 || fps > i32::MAX as u32 {
            return Err(fail("The capture rate must be a positive Core Media timescale").into());
        }
        let startup = Startup {
            cancellation: context.cancellation(),
            started: Instant::now(),
        };
        let mut session = std::ptr::null_mut();
        // SAFETY: No borrowed pointer escapes this call. The shim hands back
        // one retained stream if initialization reached stream creation.
        let status = unsafe {
            vs_mac_open(
                output,
                width,
                height,
                fps,
                startup_status,
                std::ptr::from_ref(&startup).cast(),
                &mut session,
            )
        };
        let mut capture = Self {
            session: NonNull::new(session),
            width,
            height,
            sequence: 0,
            last_status: OK,
            logger: context.logger().clone(),
        };
        if status != OK || capture.session.is_none() {
            if let Err(warning) = capture.cleanup() {
                context.defer_cleanup(move || Err(warning));
            }
            return Err(fail(reason(status)).into());
        }
        Ok(capture)
    }

    fn settle(
        &mut self,
        decision: &mut Decision,
        status: i32,
        pixel: Option<Pixel>,
        timestamp_ns: u64,
    ) -> ProviderResult<Option<EncoderFrame>> {
        let previous = std::mem::replace(&mut self.last_status, status);
        if status != OK {
            let temporary = matches!(status, BLANK | SUSPENDED);
            let (action, effect) = if temporary {
                (
                    FailureAction::Degrade,
                    "Capture will wait for desktop updates to resume.",
                )
            } else {
                (
                    FailureAction::FailOperation,
                    "No frame is available. The host can retry capture or assess another route.",
                )
            };
            let warning = Warning::new(
                "Could not acquire a macOS desktop frame",
                reason(status),
                effect,
            )
            .for_operation("capture.frame", action);
            *decision = if status == previous {
                Decision::with_explanation(warning)
            } else {
                Decision::explained(&self.logger, warning)
            };
            return if temporary {
                Ok(None)
            } else {
                Err(reason(status).into())
            };
        }
        let Some(pixel) = pixel else {
            return Ok(decision.fulfill(None));
        };
        // SAFETY: The shim validates layout, size, and readiness, and passes
        // an owned retain. Core Video keeps this buffer out of its reuse
        // pool until all SDK consumers, including pending encodes, release it.
        let resource = unsafe { NativeResource::from_cv_pixel_buffer(pixel.0, pixel) };
        let frame = NativeFrame {
            width: self.width,
            height: self.height,
            format: Self::FORMAT,
            color: Some(ColorInfo {
                space: ColorSpace::Bt709,
                range: ColorRange::Limited,
                hdr: None,
            }),
            sequence: self.sequence,
            timestamp_ns,
            subresource_index: 0,
            resource,
        };
        self.sequence = self.sequence.wrapping_add(1);
        Ok(decision.fulfill(Some(EncoderFrame::Native(frame))))
    }
}

impl CaptureProvider for MacCapture {
    type Frame = EncoderFrame;

    fn capture(&mut self, decision: &mut Decision) -> ProviderResult<Option<Self::Frame>> {
        let Some(session) = self.session else {
            return self.settle(decision, STOPPED, None, 0);
        };
        let (mut pixel, mut timestamp) = (0, 0);
        // SAFETY: Exclusive access rules out close during take. No callback
        // receives these pointers. A null result means no unread image.
        let status = unsafe { vs_mac_take(session.as_ptr(), &mut pixel, &mut timestamp) };
        self.settle(
            decision,
            status,
            NonZeroUsize::new(pixel).map(Pixel),
            timestamp,
        )
    }

    fn cleanup(&mut self) -> CleanupResult {
        if let Some(session) = self.session.take() {
            // SAFETY: Taking the handle consumes the only +1 stream reference.
            if unsafe { vs_mac_close(session.as_ptr()) } == 0 {
                return Err(CleanupFailure::new(
                    "ScreenCaptureKit did not confirm a clean stop",
                ));
            }
        }
        Ok(())
    }
}

impl Drop for MacCapture {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            error.warn(
                &self.logger,
                "Could not confirm macOS capture cleanup",
                "The provider discarded its output and released the capture handle.",
            );
        }
    }
}

#[cfg(any(test, feature = "test-capture"))]
mod samples;
#[cfg(test)]
mod tests;
