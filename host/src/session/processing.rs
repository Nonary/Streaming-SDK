//! Bounded, independently approved processing for a single PLAY.
//! An operation can abstain with Ok(None). The broker binds the result to
//! that signed worker and its layers. A plan never provides raw device or
//! process access, and cannot change the selected application or endpoint.

mod audio;
mod gamepad;
mod input;
mod launch;

pub use audio::AudioPlan;
pub use gamepad::GamepadPlan;
pub use input::InputPlan;
pub use launch::LaunchPlan;

#[cfg(feature = "interfaces")]
use super::StreamInfo;
#[cfg(feature = "interfaces")]
use crate::interfaces::extensions::Hook;

/// Stereo PCM gain on the authorized audio stream before Opus.
#[cfg(feature = "interfaces")]
pub const AUDIO_PLAN: Hook<StreamInfo, Option<AudioPlan>> = Hook::new("session.audio_plan.v1");
/// Relative pointer motion only. The host still checks each input grant.
#[cfg(feature = "interfaces")]
pub const INPUT_PLAN: Hook<StreamInfo, Option<InputPlan>> = Hook::new("session.input_plan.v1");
/// Stick and feedback limits for selected local slots on this stream.
#[cfg(feature = "interfaces")]
pub const GAMEPAD_PLAN: Hook<StreamInfo, Option<GamepadPlan>> =
    Hook::new("session.gamepad_plan.v1");
/// Hints for the authorized game process on a fresh launch.
#[cfg(feature = "interfaces")]
pub const LAUNCH_PLAN: Hook<StreamInfo, Option<LaunchPlan>> = Hook::new("session.launch_plan.v1");
