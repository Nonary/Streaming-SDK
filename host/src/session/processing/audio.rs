//! A signed worker can attenuate either channel of the current stereo
//! stream. Capture routing and the samples themselves stay in the host.

/// Fixed per-channel amplitude in percent of the captured signal. This is
/// an optional effect, unsuitable for privacy filtering or enforcing mute.
/// Withdrawal restores the original levels for future PCM blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "json",
    derive(serde::Serialize, serde::Deserialize),
    serde(try_from = "Levels")
)]
pub struct AudioPlan {
    left_percent: u8,
    right_percent: u8,
}

impl AudioPlan {
    pub const IDENTITY: Self = Self {
        left_percent: 100,
        right_percent: 100,
    };

    /// Amplitude can only be reduced. No clipping, channel exchange or gain
    /// above the negotiated desktop mix is permitted.
    pub const fn new(left_percent: u8, right_percent: u8) -> Option<Self> {
        if left_percent > 100 || right_percent > 100 {
            return None;
        }
        Some(Self {
            left_percent,
            right_percent,
        })
    }

    /// Left, then right, in the same order as the Opus input.
    pub const fn percentages(self) -> [u8; 2] {
        [self.left_percent, self.right_percent]
    }
}

#[cfg(feature = "json")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Levels {
    left_percent: u8,
    right_percent: u8,
}

#[cfg(feature = "json")]
impl TryFrom<Levels> for AudioPlan {
    type Error = &'static str;

    fn try_from(levels: Levels) -> Result<Self, Self::Error> {
        Self::new(levels.left_percent, levels.right_percent)
            .ok_or("Audio amplitude must be between 0 and 100 percent")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_plan_only_reduces_stereo_levels() {
        assert_eq!(AudioPlan::new(100, 100), Some(AudioPlan::IDENTITY));
        assert_eq!(AudioPlan::new(0, 75).unwrap().percentages(), [0, 75]);
        assert_eq!(AudioPlan::new(101, 0), None);
        assert_eq!(AudioPlan::new(0, 255), None);
    }

    #[cfg(feature = "json")]
    #[test]
    fn a_worker_cannot_request_gain_or_choose_the_monitor() {
        let plan = AudioPlan::new(50, 100).unwrap();
        let json = serde_json::to_string(&plan).unwrap();
        assert_eq!(serde_json::from_str::<AudioPlan>(&json).unwrap(), plan);
        for invalid in [
            r#"{"left_percent":101,"right_percent":50}"#,
            r#"{"left_percent":20,"right_percent":-1}"#,
            r#"{"left_percent":70}"#,
            r#"{"left_percent":0,"right_percent":0,"sink":"other"}"#,
        ] {
            assert!(serde_json::from_str::<AudioPlan>(invalid).is_err());
        }
    }
}
