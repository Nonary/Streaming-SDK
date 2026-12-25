//! Session-scoped input, capture and video providers for trusted host adapters.
//! Each provider is initialized, called and dropped on its own thread. Frame
//! ownership crosses threads, so a provider can transfer a native surface or
//! an owned pixel buffer. The host selects providers for the negotiated stream.

pub mod android;
mod blank;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub mod dmabuf;
pub use blank::BlackFrames;

/// Preserve the provider's cause, including an SDK network denial and audit ID.
/// Providers log user-visible failures with their scoped SDK logger before
/// returning. An operation error goes back to the caller for host assessment.
pub type ProviderError = Box<dyn std::error::Error + Send + Sync>;
pub type ProviderResult<T> = Result<T, ProviderError>;

/// One complete Moonlight text packet. Its contents are never included in
/// debug output. Longer strings must be split on UTF-8 character boundaries.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct KeyboardText {
    bytes: [u8; Self::MAX_BYTES],
    len: u8,
}

impl KeyboardText {
    pub const MAX_BYTES: usize = 32;

    /// Reject empty or oversized packets without truncating text.
    pub fn new(text: &str) -> Option<Self> {
        if text.is_empty() || text.len() > Self::MAX_BYTES {
            return None;
        }
        let mut bytes = [0; Self::MAX_BYTES];
        bytes[..text.len()].copy_from_slice(text.as_bytes());
        Some(Self {
            bytes,
            len: text.len() as u8,
        })
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..usize::from(self.len)])
            .expect("KeyboardText contains only complete UTF-8 strings")
    }
}

impl std::fmt::Debug for KeyboardText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyboardText([redacted])")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InputEvent {
    /// USB HID keyboard/keypad usage (page 0x07).
    Key {
        usage: u16,
        pressed: bool,
    },
    /// Committed Unicode text. Requires the same permission as a key event.
    Text(KeyboardText),
    PointerMove {
        dx: i32,
        dy: i32,
    },
    /// USB HID button usage (page 0x09).
    PointerButton {
        usage: u16,
        pressed: bool,
    },
    /// Wheel displacement in units of 1/120 of a detent.
    Scroll {
        horizontal: i32,
        vertical: i32,
    },
    /// A controller was announced without metadata.
    GamepadArrival {
        pad: u8,
    },
    /// Metadata is advisory. Providers expose the features they can fulfill.
    GamepadConnected {
        pad: u8,
        family: GamepadFamily,
        capabilities: GamepadCapabilities,
    },
    GamepadTouch {
        pad: u8,
        contact: u32,
        phase: TouchPhase,
        /// Position normalized to the full u16 range.
        x: u16,
        y: u16,
    },
    GamepadMotion {
        pad: u8,
        sensor: MotionSensor,
        /// Milli-m/s² for acceleration, milli-degrees/s for gyroscope.
        sample: [i32; 3],
    },
    GamepadBattery {
        pad: u8,
        status: BatteryStatus,
        percent: Option<u8>,
    },
    /// Complete controller state and the current 16-controller presence mask.
    /// Stick Y values use the Moonlight convention (positive is up).
    GamepadState {
        pad: u8,
        active_mask: u16,
        buttons: u32,
        left_trigger: u8,
        right_trigger: u8,
        left_x: i16,
        left_y: i16,
        right_x: i16,
        right_y: i16,
    },
    /// USB HID button usage (page 0x09) on the selected gamepad.
    GamepadButton {
        pad: u8,
        usage: u16,
        pressed: bool,
    },
    /// Generic Desktop axis usage (page 0x01), normalized across the i16 range.
    GamepadAxis {
        pad: u8,
        usage: u16,
        value: i16,
    },
}

impl InputEvent {
    /// The client controller slot for all gamepad messages, including
    /// arrival and metadata. Other input has no controller slot.
    pub fn controller_slot(&self) -> Option<u8> {
        match self {
            InputEvent::GamepadArrival { pad }
            | InputEvent::GamepadConnected { pad, .. }
            | InputEvent::GamepadState { pad, .. }
            | InputEvent::GamepadButton { pad, .. }
            | InputEvent::GamepadAxis { pad, .. }
            | InputEvent::GamepadTouch { pad, .. }
            | InputEvent::GamepadMotion { pad, .. }
            | InputEvent::GamepadBattery { pad, .. } => Some(*pad),
            _ => None,
        }
    }

    /// Adjust the two sticks in a complete controller-state message. This
    /// leaves triggers, buttons, controller selection and other input intact.
    pub fn adjust_sticks(&mut self, deadzone: u16, invert_left_y: bool, invert_right_y: bool) {
        if let Self::GamepadState {
            left_x,
            left_y,
            right_x,
            right_y,
            ..
        } = self
        {
            for value in [left_x, &mut *left_y, right_x, &mut *right_y] {
                if value.unsigned_abs() <= deadzone {
                    *value = 0;
                }
            }
            if invert_left_y {
                *left_y = left_y.saturating_neg();
            }
            if invert_right_y {
                *right_y = right_y.saturating_neg();
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GamepadFamily {
    Unknown,
    Xbox,
    PlayStation,
    Nintendo,
    Steam,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GamepadCapabilities {
    pub rumble: bool,
    pub touchpad: bool,
    pub accelerometer: bool,
    pub gyroscope: bool,
    pub rgb: bool,
    pub pcm_haptics: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
    CancelAll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MotionSensor {
    Accelerometer,
    Gyroscope,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatteryStatus {
    Unknown,
    Discharging,
    Charging,
    Full,
}

/// Feedback from a session's virtual controller for the corresponding client slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GamepadFeedback {
    pub pad: u8,
    pub effect: GamepadEffect,
}

/// Five milliseconds of interleaved stereo S16LE at 48 kHz.
pub const GAMEPAD_HAPTICS_BYTES: usize = 240 * 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GamepadEffect {
    Rumble {
        low: u16,
        high: u16,
    },
    AdaptiveTriggers {
        left: Option<[u8; 11]>,
        right: Option<[u8; 11]>,
    },
    MotionRate {
        sensor: MotionSensor,
        hz: u16,
    },
    Lightbar([u8; 3]),
    HapticsPcm(Box<[u8; GAMEPAD_HAPTICS_BYTES]>),
}

impl GamepadEffect {
    /// Attenuate rumble and signed stereo PCM independently. Values above
    /// 100 leave the original signal intact. Other feedback is unchanged.
    pub fn attenuate(&mut self, rumble_percent: u8, haptics_percent: u8) {
        match self {
            Self::Rumble { low, high } if rumble_percent < 100 => {
                for motor in [low, high] {
                    *motor = (u32::from(*motor) * u32::from(rumble_percent) / 100) as u16;
                }
            }
            Self::HapticsPcm(pcm) if haptics_percent < 100 => {
                for sample in pcm.as_chunks_mut::<2>().0 {
                    let original = i16::from_le_bytes(*sample);
                    let scaled = i32::from(original) * i32::from(haptics_percent) / 100;
                    *sample = (scaled as i16).to_le_bytes();
                }
            }
            _ => {}
        }
    }
}

/// The observable result crossing a capture/video wrapper.
pub fn frame_observation<T>(result: &ProviderResult<Option<T>>) -> Option<bool> {
    result.as_ref().ok().map(Option::is_some)
}

pub trait InputProvider {
    /// Called once on the layer thread after helpers exit, including on
    /// operation panic. Report a log-safe warning if resource release fails.
    fn cleanup(&mut self) -> crate::lifecycle::CleanupResult {
        Ok(())
    }

    /// Apply one event in submission order. Release held inputs at teardown.
    fn apply(
        &mut self,
        event: InputEvent,
        decision: &mut crate::outcome::Decision,
    ) -> ProviderResult<()>;

    /// Return the available feedback without blocking. An empty batch is idle.
    fn poll_feedback(
        &mut self,
        decision: &mut crate::outcome::Decision,
    ) -> ProviderResult<Vec<GamepadFeedback>> {
        decision.fulfill(());
        Ok(Vec::new())
    }
}

pub trait CaptureProvider {
    /// Called once on the layer thread after helpers exit, including on
    /// operation panic. Report a log-safe warning if resource release fails.
    fn cleanup(&mut self) -> crate::lifecycle::CleanupResult {
        Ok(())
    }

    /// Include any timestamps, format information and synchronization needed by
    /// the paired video provider. A native surface must stay valid until released.
    type Frame: Send + 'static;

    /// Acquire from the configured source. Return None when no frame is ready.
    fn capture(
        &mut self,
        decision: &mut crate::outcome::Decision,
    ) -> ProviderResult<Option<Self::Frame>>;
}

pub trait VideoProvider<Frame> {
    /// Called once on the layer thread after helpers exit, including on
    /// operation panic. Report a log-safe warning if resource release fails.
    fn cleanup(&mut self) -> crate::lifecycle::CleanupResult {
        Ok(())
    }

    /// For example, an encoded access unit with timing and keyframe metadata.
    type Output: Send + 'static;

    /// A codec that buffers the frame may return None until it has output.
    fn encode(
        &mut self,
        frame: Frame,
        decision: &mut crate::outcome::Decision,
    ) -> ProviderResult<Option<Self::Output>>;
}

/// Hooks for the corresponding stream provider call, in outermost-first order.
pub type CaptureHooks<F> = crate::hooks::Hooks<(), ProviderResult<Option<F>>>;
pub type InputHooks = crate::hooks::Hooks<InputEvent, ProviderResult<()>>;
/// Hooks for feedback in the opposite direction, from host to client. Compose
/// with [`InputHooks`] using `feedback.wrap(input.wrap(device))`.
pub type FeedbackHooks = crate::hooks::Hooks<(), ProviderResult<Vec<GamepadFeedback>>>;
pub type VideoHooks<F, O> = crate::hooks::Hooks<F, ProviderResult<Option<O>>>;

/// Install hooks inside the existing layer factory, on the provider's thread.
/// The layer owns the resulting adapter and runs the original cleanup hook.
/// Hook factories can use the same ProviderContext to register release steps.
pub struct Hooked<P, I, O> {
    provider: P,
    hooks: crate::hooks::Hooks<I, O>,
}

impl<I, O> crate::hooks::Hooks<I, O> {
    pub fn wrap<P>(self, provider: P) -> Hooked<P, I, O> {
        Hooked {
            provider,
            hooks: self,
        }
    }
}

impl<P: CaptureProvider> CaptureProvider for Hooked<P, (), ProviderResult<Option<P::Frame>>> {
    type Frame = P::Frame;

    fn capture(
        &mut self,
        decision: &mut crate::outcome::Decision,
    ) -> ProviderResult<Option<Self::Frame>> {
        self.hooks
            .run((), decision, frame_observation, |(), inner| {
                self.provider.capture(inner)
            })
    }

    fn cleanup(&mut self) -> crate::lifecycle::CleanupResult {
        self.provider.cleanup()
    }
}

impl<P: InputProvider> InputProvider for Hooked<P, InputEvent, ProviderResult<()>> {
    fn apply(
        &mut self,
        event: InputEvent,
        decision: &mut crate::outcome::Decision,
    ) -> ProviderResult<()> {
        self.hooks
            .run(event, decision, Result::is_ok, |event, inner| {
                self.provider.apply(event, inner)
            })
    }

    fn cleanup(&mut self) -> crate::lifecycle::CleanupResult {
        self.provider.cleanup()
    }

    fn poll_feedback(
        &mut self,
        decision: &mut crate::outcome::Decision,
    ) -> ProviderResult<Vec<GamepadFeedback>> {
        self.provider.poll_feedback(decision)
    }
}

impl<F, P: VideoProvider<F>> VideoProvider<F> for Hooked<P, F, ProviderResult<Option<P::Output>>> {
    type Output = P::Output;

    fn encode(
        &mut self,
        frame: F,
        decision: &mut crate::outcome::Decision,
    ) -> ProviderResult<Option<Self::Output>> {
        self.hooks
            .run(frame, decision, frame_observation, |frame, inner| {
                self.provider.encode(frame, inner)
            })
    }

    fn cleanup(&mut self) -> crate::lifecycle::CleanupResult {
        self.provider.cleanup()
    }
}

impl<P: InputProvider> InputProvider for Hooked<P, (), ProviderResult<Vec<GamepadFeedback>>> {
    fn apply(
        &mut self,
        event: InputEvent,
        decision: &mut crate::outcome::Decision,
    ) -> ProviderResult<()> {
        self.provider.apply(event, decision)
    }

    fn poll_feedback(
        &mut self,
        decision: &mut crate::outcome::Decision,
    ) -> ProviderResult<Vec<GamepadFeedback>> {
        self.hooks.run(
            (),
            decision,
            |result| result.as_ref().ok().map(Vec::is_empty),
            |(), inner| self.provider.poll_feedback(inner),
        )
    }

    fn cleanup(&mut self) -> crate::lifecycle::CleanupResult {
        self.provider.cleanup()
    }
}

#[cfg(test)]
mod hook_tests {
    use super::*;

    #[test]
    fn feedback_scaling_preserves_sign_sequence_and_unrelated_effects() {
        let mut pcm = Box::new([0; GAMEPAD_HAPTICS_BYTES]);
        pcm[..2].copy_from_slice(&i16::MIN.to_le_bytes());
        pcm[2..4].copy_from_slice(&i16::MAX.to_le_bytes());
        let mut effect = GamepadEffect::HapticsPcm(pcm);
        effect.attenuate(0, 50);
        let GamepadEffect::HapticsPcm(data) = effect else {
            unreachable!()
        };
        assert_eq!(i16::from_le_bytes(data[..2].try_into().unwrap()), -16384);
        assert_eq!(i16::from_le_bytes(data[2..4].try_into().unwrap()), 16383);
        assert!(data[4..].iter().all(|v| *v == 0));
        let color = GamepadEffect::Lightbar([1, 2, 3]);
        let mut effect = color.clone();
        effect.attenuate(0, 0);
        assert_eq!(effect, color);
        let mut effect = GamepadEffect::Rumble {
            low: 1,
            high: u16::MAX,
        };
        effect.attenuate(255, 0);
        assert_eq!(
            effect,
            GamepadEffect::Rumble {
                low: 1,
                high: u16::MAX
            }
        );
    }
}
