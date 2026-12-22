//! The broker copies import-incompatible producer allocations under a driver
//! read lease. A client only receives a fresh allocation owned by that copy.

use crate::{FramePlane, VirtualFrame};
use std::io;
use vibeshine_sdk::{
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
};

#[cfg(vibeshine_capture_snapshot)]
mod native;

#[derive(Debug)]
pub(crate) struct CapturedFrame {
    pub(crate) frame: VirtualFrame,
    pub(crate) decision: Decision,
}

impl CapturedFrame {
    pub(crate) fn with_decision(mut self, decision: Decision) -> Self {
        let Some(next) = decision.explanation() else {
            return self;
        };
        let Some(previous) = self.decision.explanation() else {
            self.decision = decision;
            return self;
        };
        // Each stage emitted its own warning. Carry both facts alongside the
        // frame when one capture also needed calibration or snapshot fallback.
        let combine =
            |first: &str, second: &str| format!("{}. {}", first.trim_end_matches('.'), second);
        let reason = combine(&previous.reason, &next.reason);
        let outcome = combine(capture_effect(previous), capture_effect(next));
        let action = if previous.action == FailureAction::UseFallback
            || next.action == FailureAction::UseFallback
        {
            FailureAction::UseFallback
        } else {
            FailureAction::Degrade
        };
        let mut warning = Warning::new("Virtual Screen capture used a fallback", &reason, &outcome)
            .for_operation("virtual_screen.capture", action);
        warning.audit_id = previous.audit_id.or(next.audit_id);
        self.decision = Decision::with_explanation(warning);
        self
    }
}

fn capture_effect(warning: &Warning) -> &str {
    // The component warnings already describe their full effects in the log.
    // Leave room for several independent causes in the SDK's 512-byte bound.
    match warning.operation.as_str() {
        "virtual_screen.open" => "Viewport-verified export can miss rapid updates.",
        "virtual_screen.calibration" => "The frame has no gamma table.",
        "virtual_screen.snapshot" => "The frame uses a protected lease.",
        _ => &warning.outcome,
    }
}

pub(crate) struct Snapshotter {
    logger: Logger,
    fallback: Option<(&'static str, Decision)>,
    #[cfg(vibeshine_capture_snapshot)]
    native: native::Snapshotter,
}

impl Snapshotter {
    pub(crate) fn new(logger: Logger) -> Self {
        Self {
            #[cfg(vibeshine_capture_snapshot)]
            native: native::Snapshotter::new(logger.clone()),
            logger,
            fallback: None,
        }
    }

    pub(crate) fn required(frame: &VirtualFrame) -> bool {
        const DRM_FORMAT_MOD_VENDOR_NVIDIA: u64 = 0x03;
        frame.modifier >> 56 == DRM_FORMAT_MOD_VENDOR_NVIDIA
            && frame.planes.len() == 1
            && packed_rgb_depth(frame.fourcc).is_some()
    }

    pub(crate) fn available() -> bool {
        cfg!(vibeshine_capture_snapshot)
    }

    pub(crate) fn prepare(&mut self) -> bool {
        #[cfg(vibeshine_capture_snapshot)]
        return self.native.prepare();
        #[cfg(not(vibeshine_capture_snapshot))]
        false
    }

    pub(crate) fn copy(
        &mut self,
        original: VirtualFrame,
        native: Vec<FramePlane>,
    ) -> io::Result<Option<CapturedFrame>> {
        #[cfg(vibeshine_capture_snapshot)]
        let result = self.native.copy(original, native);
        #[cfg(not(vibeshine_capture_snapshot))]
        let result = {
            drop(native);
            Ok(Some(Outcome::Fallback(
                original,
                "This Virtual Screen build has no EGL and GBM snapshot support",
            )))
        };
        self.deliver(result)
    }

    pub(crate) fn wait_for_copy(&mut self) -> io::Result<Option<CapturedFrame>> {
        #[cfg(vibeshine_capture_snapshot)]
        let result = self.native.wait_for_copy();
        #[cfg(not(vibeshine_capture_snapshot))]
        let result = Ok(None);
        self.deliver(result)
    }

    pub(crate) fn fenced_frame(&self) -> Option<VirtualFrame> {
        #[cfg(vibeshine_capture_snapshot)]
        return self.native.fenced_frame();
        #[cfg(not(vibeshine_capture_snapshot))]
        None
    }

    pub(crate) fn can_capture(&self) -> bool {
        #[cfg(vibeshine_capture_snapshot)]
        {
            self.native.can_capture()
        }
        #[cfg(not(vibeshine_capture_snapshot))]
        {
            true
        }
    }

    pub(crate) fn prepare_next(&mut self) {
        #[cfg(vibeshine_capture_snapshot)]
        self.native.prepare_next();
    }

    pub(crate) fn report_pending_retirement(&mut self) {
        #[cfg(vibeshine_capture_snapshot)]
        self.native.report_pending_retirement();
    }

    /// The connection is closed before this runs. A stalled GPU can retain its
    /// own source lease here without holding the host's request or pool lock.
    pub(crate) fn retire_after_disconnect(&mut self) {
        #[cfg(vibeshine_capture_snapshot)]
        self.native.retire_after_disconnect();
    }

    fn deliver(
        &mut self,
        outcome: io::Result<Option<Outcome>>,
    ) -> io::Result<Option<CapturedFrame>> {
        match outcome? {
            #[cfg(vibeshine_capture_snapshot)]
            Some(Outcome::Copied(frame)) => {
                self.fallback = None;
                Ok(Some(CapturedFrame {
                    frame,
                    decision: Decision::fulfilled(),
                }))
            }
            Some(Outcome::Fallback(frame, reason)) => {
                if self
                    .fallback
                    .as_ref()
                    .is_none_or(|(last, _)| *last != reason)
                {
                    let decision = Decision::explained(
                        &self.logger,
                        Warning::new(
                            "Virtual Screen could not copy a tiled NVIDIA frame",
                            reason,
                            "Capture sends the existing guarded descriptor. The host can use a compatible encoder route.",
                        )
                        .for_operation("virtual_screen.snapshot", FailureAction::UseFallback),
                    );
                    self.fallback = Some((reason, decision));
                }
                let decision = self
                    .fallback
                    .as_ref()
                    .expect("snapshot fallback recorded")
                    .1
                    .clone();
                Ok(Some(CapturedFrame { frame, decision }))
            }
            None => Ok(None),
        }
    }
}

enum Outcome {
    #[cfg(vibeshine_capture_snapshot)]
    Copied(VirtualFrame),
    Fallback(VirtualFrame, &'static str),
}

fn packed_rgb_depth(fourcc: u32) -> Option<u8> {
    match &fourcc.to_le_bytes() {
        b"XR24" | b"AR24" | b"XB24" | b"AB24" => Some(8),
        b"XR30" | b"AR30" | b"XB30" | b"AB30" => Some(10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{AsFd, OwnedFd};
    use vibeshine_sdk::logging::Diagnostic;

    #[test]
    fn guarded_snapshot_fallback_keeps_calibration_reason_and_frame() {
        let (send, warnings) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            if let Diagnostic::Warning(warning) = event {
                send.send(warning.clone()).unwrap();
            }
            Err(io::ErrorKind::BrokenPipe.into())
        });
        let calibration = Decision::explained(
            &logger,
            Warning::new(
                "Virtual Screen CRTC calibration could not be verified",
                "The installed DRM driver cannot verify CRTC calibration for this publication-time frame lease",
                "The frame is sent without a gamma lookup table.",
            )
            .for_operation("virtual_screen.calibration", FailureAction::Degrade),
        );
        let mut snapshot = Snapshotter::new(logger);
        let fixture: OwnedFd = std::fs::File::open("/dev/zero").unwrap().into();
        let original = || VirtualFrame {
            width: 4,
            height: 4,
            fourcc: u32::from_le_bytes(*b"XR24"),
            modifier: 0x03 << 56,
            sequence: 13,
            timestamp_ns: 42,
            color: crate::FrameColor::Srgb,
            gamma_lut: None,
            planes: vec![FramePlane {
                dma_buf: fixture.as_fd().try_clone_to_owned().unwrap(),
                acquire_fence: None,
                pitch: 16,
                offset: 0,
            }],
        };
        let reason = "The paired NVIDIA export did not supply the expected planes";
        let first = snapshot
            .deliver(Ok(Some(Outcome::Fallback(original(), reason))))
            .unwrap()
            .unwrap()
            .with_decision(calibration.clone());
        first.decision.validate().unwrap();
        let warning = first.decision.explanation().unwrap();
        assert_eq!(warning.action, FailureAction::UseFallback);
        assert!(warning.reason.contains(reason));
        assert!(warning.reason.contains("cannot verify CRTC calibration"));
        assert!(warning.outcome.contains("uses a protected lease"));
        assert!(warning.outcome.contains("has no gamma table"));
        assert_eq!((first.frame.sequence, first.frame.timestamp_ns), (13, 42));
        let mut bytes = [0xff; 4];
        std::io::Read::read_exact(
            &mut std::fs::File::from(
                first.frame.planes[0]
                    .dma_buf
                    .as_fd()
                    .try_clone_to_owned()
                    .unwrap(),
            ),
            &mut bytes,
        )
        .unwrap();
        assert_eq!(bytes, [0; 4]);
        let repeated = snapshot
            .deliver(Ok(Some(Outcome::Fallback(original(), reason))))
            .unwrap()
            .unwrap()
            .with_decision(calibration);
        assert_eq!(first.decision, repeated.decision);
        assert_eq!(warnings.try_iter().count(), 2);

        #[cfg(vibeshine_capture_snapshot)]
        {
            let recovered = snapshot
                .deliver(Ok(Some(Outcome::Copied(original()))))
                .unwrap()
                .unwrap();
            assert_eq!(recovered.decision, Decision::fulfilled());
            assert_eq!(recovered.frame.sequence, 13);
        }
    }
}
