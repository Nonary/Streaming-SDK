//! Bounded hints for the direct game selected by an authorized fresh PLAY.
//! The host owns all commands, accounts, environment keys and process handles.
use crate::session::StreamInfo;
use std::num::NonZeroU64;

/// Optional SDL defaults for the main game process. Both flags false preserve
/// host behavior. A game or launcher can ignore the hints. They never apply to
/// preparation, detached helpers, rollback commands or a retained application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "json",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct LaunchPlan {
    #[cfg_attr(feature = "json", serde(deserialize_with = "application_id"))]
    app_id: u32,
    generation: NonZeroU64,
    keep_visible: bool,
    disable_renderer_vsync: bool,
}

#[cfg(feature = "json")]
fn application_id<'de, D: serde::Deserializer<'de>>(input: D) -> Result<u32, D::Error> {
    let id = <u32 as serde::Deserialize>::deserialize(input)?;
    if id <= 1 {
        return Err(serde::de::Error::custom("a game ID is required"));
    }
    Ok(id)
}

impl LaunchPlan {
    /// ID 1 represents the desktop. No desktop or session action is eligible.
    pub fn new(
        app_id: u32,
        generation: u64,
        keep_visible: bool,
        disable_renderer_vsync: bool,
    ) -> Option<Self> {
        if app_id <= 1 {
            return None;
        }
        Some(Self {
            app_id,
            generation: NonZeroU64::new(generation)?,
            keep_visible,
            disable_renderer_vsync,
        })
    }

    /// Target only the current launch attempt. Resume keeps its original process.
    pub fn for_stream(
        stream: &StreamInfo,
        keep_visible: bool,
        disable_renderer_vsync: bool,
    ) -> Option<Self> {
        if stream.resuming {
            return None;
        }
        Self::new(
            stream.app_id,
            stream.generation,
            keep_visible,
            disable_renderer_vsync,
        )
    }

    pub fn matches(&self, stream: &StreamInfo) -> bool {
        !stream.resuming
            && self.app_id == stream.app_id
            && self.generation.get() == stream.generation
    }

    pub fn app_id(&self) -> u32 {
        self.app_id
    }

    pub fn generation(&self) -> u64 {
        self.generation.get()
    }

    /// Ask SDL to keep fullscreen windows visible on focus loss.
    pub fn keep_visible(&self) -> bool {
        self.keep_visible
    }

    /// Ask SDL's renderer to skip its own vertical refresh wait.
    pub fn disable_renderer_vsync(&self) -> bool {
        self.disable_renderer_vsync
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::{BitDepth, Chroma, Codec};

    #[test]
    fn launch_plan_requires_the_fresh_game_generation() {
        let mut info = StreamInfo {
            session_id: 10,
            generation: 10,
            resuming: false,
            app_id: 3,
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_bps: 6_000_000,
            codec: Codec::H264,
            bit_depth: BitDepth::Eight,
            chroma: Chroma::Yuv420,
            hdr_requested: false,
            audio: true,
            audio_duration_ms: 5,
            controller: false,
            haptics_pcm: false,
        };
        let plan = LaunchPlan::for_stream(&info, true, false).unwrap();
        assert!(plan.matches(&info));
        info.resuming = true;
        assert!(!plan.matches(&info));
        assert!(LaunchPlan::for_stream(&info, true, false).is_none());
        info.resuming = false;
        info.app_id = 4;
        assert!(!plan.matches(&info));
        info.app_id = 3;
        info.generation += 1;
        assert!(!plan.matches(&info));
        assert!(LaunchPlan::new(1, 1, true, true).is_none());
        assert!(LaunchPlan::new(2, 0, true, true).is_none());
    }

    #[cfg(feature = "json")]
    #[test]
    fn rejects_command_fields_and_unscoped_targets() {
        use serde_json::{from_value, json, to_value};
        let plan = LaunchPlan::new(2, 3, false, true).unwrap();
        let payload = to_value(plan).unwrap();
        assert_eq!(from_value::<LaunchPlan>(payload.clone()).unwrap(), plan);
        for (key, value) in [
            ("app_id", json!(1)),
            ("generation", json!(0)),
            ("command", json!("untrusted")),
            ("environment", json!({"EXAMPLE":"1"})),
            ("keep_visible", json!("yes")),
        ] {
            let mut invalid = payload.clone();
            invalid[key] = value;
            assert!(from_value::<LaunchPlan>(invalid).is_err());
        }
    }
}
