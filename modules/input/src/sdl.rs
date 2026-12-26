//! SDL2 GameController and SDL3 Gamepad input, independent of the SDL library.
//! Read one coherent mapped snapshot per controller in the caller's event loop.

/// A snapshot in SDL's logical ordering. Raw joystick indices are device specific.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SdlGamepad {
    /// Bit N corresponds to SDL button enum value N (south/A is bit 0).
    /// SDL3 MISC2 and later buttons have no Moonlight representation and are ignored.
    pub buttons: u32,
    /// Left X/Y, right X/Y, left/right triggers. Y increases downwards.
    /// Sticks use the full signed range and triggers use 0 through 32767.
    pub axes: [i16; 6],
}

// SDL2 and SDL3 share these logical indices through touchpad click.
const BUTTON_FLAGS: [u32; 21] = [
    0x1000, 0x2000, 0x4000, 0x8000, // south, east, west, north
    0x20, 0x400, 0x10, // back, guide, start
    0x40, 0x80, 0x100, 0x200, // stick clicks and shoulders
    1, 2, 4, 8,         // d-pad up, down, left, right
    0x20_0000, // misc (share/mute)
    0x01_0000, 0x02_0000, 0x04_0000, 0x08_0000, // paddles
    0x10_0000, // touchpad click
];

/// Controller state ready for an existing Moonlight transport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MoonlightGamepad {
    pub buttons: u32,
    pub triggers: [u8; 2],
    pub sticks: [i16; 4],
}

impl SdlGamepad {
    pub fn moonlight(self) -> MoonlightGamepad {
        let mut buttons = 0u32;
        for (i, flag) in BUTTON_FLAGS.iter().enumerate() {
            if self.buttons & (1 << i) != 0 {
                buttons |= flag;
            }
        }

        let [lx, ly, rx, ry, lt, rt] = self.axes;
        let trigger = |value: i16| ((i32::from(value).max(0) * 255 + 16383) / 32767) as u8;
        MoonlightGamepad {
            buttons,
            triggers: [trigger(lt), trigger(rt)],
            sticks: [lx, ly.saturating_neg(), rx, ry.saturating_neg()],
        }
    }

    /// Encode the 26-byte body of a Moonlight multi-controller packet (kind 0x0c).
    /// Use a stable session slot in 0..16, independent of the SDL instance ID.
    /// Invalid slots return None. Clearing this slot in the active mask sends a
    /// neutral disconnect even if the last sample still held a button.
    pub fn moonlight_body(self, pad: u8, active_mask: u16) -> Option<[u8; 26]> {
        let bit = 1u16.checked_shl(u32::from(pad))?;
        let sample = if active_mask & bit != 0 {
            self
        } else {
            Self::default()
        };
        let MoonlightGamepad {
            buttons,
            triggers,
            sticks: [lx, ly, rx, ry],
        } = sample.moonlight();
        let words = [
            0x1a,
            u16::from(pad),
            active_mask,
            0x14,
            buttons as u16,
            u16::from_le_bytes(triggers),
            lx as u16,
            ly as u16,
            rx as u16,
            ry as u16,
            0x9c,
            (buttons >> 16) as u16,
            0x55,
        ];
        let mut body = [0; 26];
        for (field, value) in body.as_chunks_mut::<2>().0.iter_mut().zip(words) {
            field.copy_from_slice(&value.to_le_bytes());
        }
        Some(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_layout_matches_moonlight_with_extended_buttons_and_extreme_axes() {
        let sample = SdlGamepad {
            buttons: 1 | 1 << 5 | 1 << 11 | 1 << 15 | 1 << 17 | 1 << 20,
            axes: [16384, i16::MIN, i16::MIN, i16::MAX, 16384, i16::MAX],
        };
        assert_eq!(
            sample.moonlight_body(15, 0x8001),
            Some([
                26, 0, 15, 0, 1, 0x80, 20, 0, 1, 0x14, 128, 255, 0, 0x40, 255, 0x7f, 0, 0x80, 1,
                0x80, 0x9c, 0, 0x32, 0, 0x55, 0,
            ])
        );
    }

    #[test]
    fn inactive_reports_release_controls_and_invalid_slots_never_wrap() {
        let held = SdlGamepad {
            buttons: u32::MAX,
            axes: [i16::MAX; 6],
        };
        assert_eq!(
            held.moonlight_body(1, 1),
            SdlGamepad::default().moonlight_body(1, 1)
        );
        assert_eq!(held.moonlight_body(16, 1), None);
        assert_eq!(held.moonlight_body(255, 1), None);
    }

    #[test]
    fn unsupported_buttons_and_negative_triggers_do_not_create_input() {
        let sample = SdlGamepad {
            buttons: u32::MAX << 21,
            axes: [0, 0, 0, 0, -1, i16::MIN],
        };
        assert_eq!(
            sample.moonlight_body(0, 1),
            SdlGamepad::default().moonlight_body(0, 1)
        );
    }
}
