//! DualSense wired playback is 48 kHz, four-channel S16LE. Only channels
//! three and four drive actuators. One Moonlight effect carries 5 ms.
use std::{
    io,
    time::{Duration, Instant},
};
use vibeshine_sdk::stream::{GAMEPAD_HAPTICS_BYTES, GamepadEffect};

pub(super) struct Pcm {
    samples: [u8; GAMEPAD_HAPTICS_BYTES],
    used: usize,
    last: Option<Instant>,
}

impl Default for Pcm {
    fn default() -> Self {
        Self {
            samples: [0; GAMEPAD_HAPTICS_BYTES],
            used: 0,
            last: None,
        }
    }
}

impl Pcm {
    pub(super) fn push(
        &mut self,
        data: &[u8],
        now: Instant,
        out: &mut Vec<GamepadEffect>,
    ) -> io::Result<()> {
        let (frames, tail) = data.as_chunks::<8>();
        if !tail.is_empty() {
            self.used = 0;
            return Err(io::ErrorKind::InvalidData.into());
        }
        if self
            .last
            .is_some_and(|last| now.duration_since(last) > Duration::from_millis(20))
        {
            self.used = 0;
        }
        self.last = Some(now);
        for frame in frames {
            self.samples[self.used..self.used + 4].copy_from_slice(&frame[4..]);
            self.used += 4;
            if self.used == self.samples.len() {
                out.push(GamepadEffect::HapticsPcm(Box::new(self.samples)));
                self.used = 0;
            }
        }
        Ok(())
    }
}
