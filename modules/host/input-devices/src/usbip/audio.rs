//! USB Audio Class 2 playback only. The HID interface stays at index zero.
use super::{STALL, State, copy};
use crate::dualsense_pcm::Pcm;
use std::{sync::Mutex, time::Instant};
use streaming_usbip::Transfer;
use vibeshine_sdk::stream::GamepadEffect;

const RATE: [u8; 4] = 48_000u32.to_le_bytes();
const MAX_PACKET: usize = 49 * 8;

// Clock 4 drives a USB streaming terminal (1), master mute (3), and output
// terminal (2). FL/FR are discarded, BL/BR map to the two actuators.
#[rustfmt::skip]
pub(super) const FUNCTION: &[u8] = &[
    8, 11, 1, 2, 1, 0, 0x20, 0,                  // Audio IAD, interfaces 1 and 2
    9, 4, 1, 0, 0, 1, 1, 0x20, 0,               // AudioControl
    9, 0x24, 1, 0, 2, 1, 72, 0, 0,              // UAC2, speaker category
    8, 0x24, 0x0a, 4, 3, 7, 0, 0,               // Clock source, freq R/W, validity R
    17, 0x24, 2, 1, 1, 1, 0, 4, 4, 0x33, 0, 0, 0, 0, 0, 0, 0,
    26, 0x24, 6, 3, 1, 3, 0, 0, 0,              // Feature unit, master mute R/W
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    12, 0x24, 3, 2, 1, 3, 0, 3, 4, 0, 0, 0,
    9, 4, 2, 0, 0, 1, 2, 0x20, 0,               // AudioStreaming alt 0, idle
    9, 4, 2, 1, 1, 1, 2, 0x20, 0,               // alt 1, one OUT pipe
    16, 0x24, 1, 1, 0, 1, 1, 0, 0, 0, 4, 0x33, 0, 0, 0, 0,
    6, 0x24, 2, 1, 2, 16,                       // Type I, S16LE
    7, 5, 3, 9, 0x88, 1, 1,                     // adaptive OUT, 392 bytes / ms
    8, 0x25, 1, 0, 0, 0, 0, 0,
];

#[derive(Default)]
pub(super) struct Playback {
    active: bool,
    muted: bool,
    pcm: Pcm,
}
impl Playback {
    pub(super) fn stop(&mut self, state: &Mutex<State>) {
        self.pcm = Pcm::default();
        state
            .lock()
            .unwrap()
            .feedback
            .retain(|e| !matches!(e, GamepadEffect::HapticsPcm(_)));
    }

    pub(super) fn control(
        &mut self,
        r: Transfer<'_>,
        buf: &mut [u8],
        state: &Mutex<State>,
    ) -> Result<usize, i32> {
        match r.setup {
            [1, 11, 0, 0, 1, 0, 0, 0] => Ok(0),
            [1, 11, alt @ 0..=1, 0, 2, 0, 0, 0] => {
                self.active = alt == 1;
                self.stop(state);
                Ok(0)
            }
            [0x81, 10, 0, 0, 1, 0, 1, 0] => copy(buf, &[0]),
            [0x81, 10, 0, 0, 2, 0, 1, 0] => copy(buf, &[self.active as u8]),
            [0xa1, 1, 0, 1, 1, 4, _, _] => copy(buf, &RATE),
            [0xa1, 1, 0, 2, 1, 4, _, _] => copy(buf, &[1]),
            [0xa1, 2, 0, 1, 1, 4, _, _] => {
                // One discrete range. The host may query only the count first.
                let mut range = [0; 14];
                range[0] = 1;
                range[2..6].copy_from_slice(&RATE);
                range[6..10].copy_from_slice(&RATE);
                copy(buf, &range)
            }
            [0x21, 1, 0, 1, 1, 4, 4, 0] if r.data == RATE => Ok(4),
            [0xa1, 1, 0, 1, 1, 3, _, _] => copy(buf, &[self.muted as u8]),
            [0x21, 1, 0, 1, 1, 3, 1, 0] if matches!(r.data, [0 | 1]) => {
                self.muted = r.data[0] != 0;
                if self.muted {
                    self.stop(state);
                }
                Ok(1)
            }
            _ => Err(STALL),
        }
    }

    pub(super) fn write(&mut self, data: &[u8], state: &Mutex<State>) -> Result<usize, i32> {
        if !self.active || data.len() > MAX_PACKET || !data.len().is_multiple_of(8) {
            self.pcm = Pcm::default();
            return Err(STALL);
        }
        self.push(data, state)
    }

    pub(super) fn push(&mut self, data: &[u8], state: &Mutex<State>) -> Result<usize, i32> {
        if !self.muted && !data.is_empty() {
            let mut s = state.lock().unwrap();
            // Keep at most 40 ms of time-sensitive feedback. Preserve the
            // newest waveform and leave room for reliable HID output.
            let previous = s.feedback.len();
            self.pcm
                .push(data, Instant::now(), &mut s.feedback)
                .map_err(|_| STALL)?;
            if s.feedback.len() > previous {
                let count = s
                    .feedback
                    .iter()
                    .filter(|e| matches!(e, GamepadEffect::HapticsPcm(_)))
                    .count();
                if (count > 8 || s.feedback.len() > 128)
                    && let Some(i) = s
                        .feedback
                        .iter()
                        .position(|e| matches!(e, GamepadEffect::HapticsPcm(_)))
                {
                    s.feedback.remove(i);
                }
            }
        }
        Ok(data.len())
    }
}
