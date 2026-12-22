//! Frame limiter contributions for an already authorized application launch.
use crate::{outcome::Decision, stream::ProviderResult};
use std::{collections::BTreeMap, ffi::OsString};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameRate(u32);

impl FrameRate {
    /// An application limit from 0.001 through 1000 frames per second.
    pub fn from_millihertz(value: u32) -> Option<Self> {
        (1..=1_000_000).contains(&value).then_some(Self(value))
    }

    pub fn millihertz(self) -> u32 {
        self.0
    }
}

/// Child-only edits. A missing value removes the inherited variable.
pub type LaunchEnvironment = BTreeMap<&'static str, Option<OsString>>;

#[derive(Default)]
pub struct LaunchPlan {
    pub environment: LaunchEnvironment,
}

/// Plans a per-process effect. The host applies the result to its authorized
/// child command. Providers must leave the host environment unchanged and
/// explain any requested effect they cannot fulfill through the Logging SDK.
pub trait FrameLimiter {
    fn prepare(&self, rate: FrameRate, decision: &mut Decision) -> ProviderResult<LaunchPlan>;
}

/// Verified launch facts used by the automatic limiter policy. A stream rate
/// does not establish an explicit client display-mode override.
#[derive(Clone, Copy, Debug, Default)]
pub struct AutomaticPolicy {
    pub virtual_display_active: bool,
    pub auto_virtual_frame_generation: bool,
    pub frame_generation_active: bool,
    pub lossless_scaling_limit: Option<FrameRate>,
    pub client_display_rate: Option<FrameRate>,
    pub stream_rate: Option<FrameRate>,
}

impl AutomaticPolicy {
    pub fn requested(self, enabled: bool) -> bool {
        enabled
            || (self.virtual_display_active && self.auto_virtual_frame_generation)
            || self.frame_generation_active
            || self.lossless_scaling_limit.is_some()
    }

    pub fn resolve_rate(self, configured: Option<FrameRate>) -> Option<FrameRate> {
        configured
            .or(self.lossless_scaling_limit)
            .or(self.client_display_rate)
            .or(self.stream_rate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_activation_and_rate_precedence() {
        let rate = FrameRate::from_millihertz;
        let policy = AutomaticPolicy {
            virtual_display_active: true,
            auto_virtual_frame_generation: true,
            lossless_scaling_limit: rate(120_000),
            client_display_rate: rate(59_940),
            stream_rate: rate(60_000),
            ..Default::default()
        };
        assert!(policy.requested(false));
        assert_eq!(policy.resolve_rate(rate(117_500)), rate(117_500));
        assert_eq!(policy.resolve_rate(None), rate(120_000));
        let policy = AutomaticPolicy {
            lossless_scaling_limit: None,
            ..policy
        };
        assert_eq!(policy.resolve_rate(None), rate(59_940));
        assert!(!AutomaticPolicy::default().requested(false));
        assert!(
            AutomaticPolicy {
                frame_generation_active: true,
                ..Default::default()
            }
            .requested(false)
        );
    }
}
