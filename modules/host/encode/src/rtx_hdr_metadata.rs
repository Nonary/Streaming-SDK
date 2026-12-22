use std::time::{Duration, Instant};
use vibeshine_sdk::encoder::{HdrMetadata, RtxHdrSettings};

const PEAK_SETTLE_TIME: Duration = Duration::from_millis(250);

/// Keeps the initial peak immediately available and coalesces live changes.
/// The provider reads it only when the source frame is converted from SDR.
pub(crate) struct SynthesizedHdr {
    current: HdrMetadata,
    pending: Option<(HdrMetadata, Instant)>,
}

impl SynthesizedHdr {
    pub(crate) fn new(settings: RtxHdrSettings) -> Self {
        Self {
            current: settings.mastering_metadata(),
            pending: None,
        }
    }

    pub(crate) fn update(&mut self, settings: RtxHdrSettings, now: Instant) {
        let metadata = settings.mastering_metadata();
        if metadata == self.current {
            self.pending = None;
        } else if self.pending.is_none_or(|(pending, _)| pending != metadata) {
            self.pending = Some((metadata, now));
        }
    }

    pub(crate) fn metadata(&mut self, now: Instant) -> HdrMetadata {
        if let Some((pending, since)) = self.pending
            && now.saturating_duration_since(since) >= PEAK_SETTLE_TIME
        {
            self.current = pending;
            self.pending = None;
        }
        self.current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(peak_brightness: i16) -> RtxHdrSettings {
        RtxHdrSettings {
            enabled: true,
            peak_brightness,
            ..Default::default()
        }
    }

    #[test]
    fn slider_changes_apply_after_the_final_peak_settles() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut hdr = SynthesizedHdr::new(settings(1000));
        assert_eq!(hdr.metadata(at(0)), settings(1000).mastering_metadata());
        hdr.update(settings(1200), at(1));
        hdr.update(settings(1400), at(150));
        hdr.update(settings(1400), at(350));
        assert_eq!(hdr.metadata(at(399)), settings(1000).mastering_metadata());
        assert_eq!(hdr.metadata(at(400)), settings(1400).mastering_metadata());

        hdr.update(settings(1600), at(500));
        hdr.update(settings(1400), at(600));
        assert_eq!(hdr.metadata(at(1000)), settings(1400).mastering_metadata());
    }
}
