//! The selected converter settles an eligible RTX HDR request.
use vibeshine_sdk::{
    logging::{FailureAction, Logger, Warning},
    outcome::{Decision, Disposition, report_violation},
};

/// Establish eligibility from the incoming frame before selecting or calling
/// a converter. An early successful return must still answer this request.
pub(crate) fn requested(
    config: &vibeshine_sdk::encoder::EncoderConfig,
    frame: &vibeshine_sdk::encoder::EncoderFrame,
) -> bool {
    use vibeshine_sdk::encoder::{BitDepth, ColorSpace, EncoderFrame, RtxHdrSettings};
    if config.bit_depth != BitDepth::Ten
        || config.color.space != ColorSpace::Bt2020Pq
        || !RtxHdrSettings::from_tuning(&config.tuning).is_ok_and(|s| s.enabled)
    {
        return false;
    }
    match frame {
        #[cfg(target_os = "linux")]
        EncoderFrame::DmaBuf(frame) => {
            matches!(frame.color, vibeshine_sdk::stream::dmabuf::FrameColor::Srgb)
        }
        #[cfg(target_os = "windows")]
        EncoderFrame::Native(frame) => {
            let (vibeshine_sdk::encoder::NativeFormat::D3d11Texture(format), Some(color)) =
                (frame.format, frame.color)
            else {
                return false;
            };
            crate::color_policy::transfer(format, color, config.color.space)
                == Ok(crate::color_policy::RgbTransfer::SdrToPq)
        }
        _ => false,
    }
}

#[derive(Default)]
pub(crate) struct HdrOutcome {
    fallback: Option<(&'static str, Decision)>,
}

impl HdrOutcome {
    pub(crate) fn applied(&mut self, decision: &mut Decision) {
        self.fallback = None;
        *decision = Decision::fulfilled();
    }

    pub(crate) fn neutral(
        &mut self,
        decision: &mut Decision,
        logger: &Logger,
        reason: Option<&'static str>,
    ) {
        let Some(reason) = reason.filter(|reason| !reason.trim().is_empty()) else {
            *decision = Decision::default();
            return;
        };
        if self
            .fallback
            .as_ref()
            .is_none_or(|(last, _)| *last != reason)
        {
            let warning = Warning::new(
                "NVIDIA RTX HDR is unavailable",
                reason,
                "Frames use neutral SDR-to-PQ conversion and retain the negotiated HDR format.",
            )
            .for_operation("pyrowave.rtx_hdr", FailureAction::Degrade);
            let explained = Decision::explained(logger, warning);
            self.fallback = Some((reason, explained));
        }
        *decision = self.fallback.as_ref().expect("fallback recorded").1.clone();
    }

    #[cfg(all(test, target_os = "windows"))]
    pub(crate) fn degraded(&self) -> bool {
        self.fallback.is_some()
    }
}

pub(crate) fn check(decision: &Decision, logger: &Logger, applied: Option<bool>) {
    let expected = applied.map(|enhanced| {
        if enhanced {
            Disposition::Fulfilled
        } else {
            Disposition::Changed(FailureAction::Degrade)
        }
    });
    if let Err(reason) = decision.check(expected) {
        report_violation(
            logger,
            "pyrowave.rtx_hdr",
            reason,
            "The completed frame is usable. The requested enhancement could not be confirmed.",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn neutral_conversion_reports_each_transition_even_when_the_sink_drops_it() {
        let records = Arc::new(Mutex::new(Vec::new()));
        let sink = records.clone();
        let logger = Logger::new(move |record| {
            sink.lock().unwrap().push(record.clone());
            Err(std::io::ErrorKind::BrokenPipe.into())
        });
        let mut hdr = HdrOutcome::default();
        let mut decision = Decision::default();
        let cause = "Model could not prepare this input";
        for _ in 0..2 {
            hdr.neutral(&mut decision, &logger, Some(cause));
            check(&decision, &logger, Some(false));
            assert_eq!(decision.explanation().unwrap().reason, cause);
        }
        assert_eq!(records.lock().unwrap().len(), 1);
        hdr.applied(&mut decision);
        check(&decision, &logger, Some(true));
        hdr.neutral(&mut decision, &logger, Some(cause));
        assert_eq!(records.lock().unwrap().len(), 2);
    }

    #[test]
    fn requested_conversion_detects_a_silent_skip_and_a_false_shader_claim() {
        let records = Arc::new(Mutex::new(Vec::new()));
        let sink = records.clone();
        let logger = Logger::new(move |record| {
            sink.lock().unwrap().push(record.clone());
            Ok(())
        });
        let mut hdr = HdrOutcome::default();
        let mut decision = Decision::default();
        check(&decision, &logger, None);
        hdr.neutral(&mut decision, &logger, None);
        check(&decision, &logger, Some(false));
        hdr.applied(&mut decision);
        check(&decision, &logger, Some(false));
        let records = records.lock().unwrap();
        assert_eq!(records.len(), 3);
        assert!(
            records
                .iter()
                .all(|record| record.operation == "pyrowave.rtx_hdr")
        );
        assert!(records[2].reason.contains("contradicts"));
    }
}
