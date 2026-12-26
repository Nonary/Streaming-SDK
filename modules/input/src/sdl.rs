//! SDL2 GameController and SDL3 Gamepad input, independent of the SDL library.
//! Read one coherent mapped snapshot per controller in the caller's event loop.

/// Physical controller model, independent of the application's SDL bindings.
/// The Moonlight arrival packet carries a family, not this finer distinction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SdlModel {
    #[default]
    Unknown,
    Xbox360,
    XboxOne,
    XboxSeries,
    DualShock3,
    DualShock4,
    DualSense,
    SwitchPro,
    JoyCon,
    Steam,
}

impl SdlModel {
    /// Use SDL_GameControllerGetType, GetVendor and GetProduct from SDL2.
    /// Pass zero for missing IDs. SDL2 and SDL3 type numbers are different.
    pub const fn from_sdl2(kind: i32, vid: u16, pid: u16) -> Self {
        let model = match kind {
            1 => Self::Xbox360,
            2 => Self::XboxOne,
            3 => Self::DualShock3,
            4 => Self::DualShock4,
            5 => Self::SwitchPro,
            7 => Self::DualSense,
            11..=13 => Self::JoyCon,
            _ => Self::Unknown,
        };
        model.with_ids(vid, pid)
    }

    /// Use SDL_GetGamepadType, SDL_GetGamepadVendor and SDL_GetGamepadProduct
    /// from SDL3. Pass zero for missing IDs.
    pub const fn from_sdl3(kind: i32, vid: u16, pid: u16) -> Self {
        let model = match kind {
            2 => Self::Xbox360,
            3 => Self::XboxOne,
            4 => Self::DualShock3,
            5 => Self::DualShock4,
            6 => Self::DualSense,
            7 => Self::SwitchPro,
            8..=10 => Self::JoyCon,
            12 => Self::Steam,
            _ => Self::Unknown,
        };
        model.with_ids(vid, pid)
    }

    // SDL's src/joystick/{usb_ids.h,controller_list.h}. Some drivers expose
    // only a generic mapping. Never infer a model from the vendor alone.
    const fn with_ids(self, vid: u16, pid: u16) -> Self {
        match (vid, pid) {
            // SDL groups Series controllers with Xbox One. Older mappings
            // can also identify a DualSense as an earlier PlayStation pad.
            (0x045e, 0x0b12 | 0x0b13) => Self::XboxSeries,
            (0x054c, 0x0ce6 | 0x0df2) => Self::DualSense,
            // SDL2 has no Steam type. Exclude Steam Input's virtual 0x11ff,
            // which can represent a different physical controller.
            (
                0x28de,
                0x1101
                | 0x1102
                | 0x1105
                | 0x1106
                | 0x1142
                | 0x1201
                | 0x1202
                | 0x1205
                | 0x1302..=0x1305,
            ) => Self::Steam,
            _ if !matches!(self, Self::Unknown) => self,
            (0x045e, 0x028e | 0x02a1 | 0x0719) => Self::Xbox360,
            (
                0x045e,
                0x02d1
                | 0x02dd
                | 0x02e0
                | 0x02e3
                | 0x02ea
                | 0x02fd
                | 0x02ff
                | 0x0b00
                | 0x0b05
                | 0x0b0a
                | 0x0b0c
                | 0x0b20..=0x0b22,
            ) => Self::XboxOne,
            (0x054c, 0x0268) => Self::DualShock3,
            (0x054c, 0x05c4 | 0x05c5 | 0x09cc | 0x0ba0) => Self::DualShock4,
            (0x057e, 0x2009 | 0x2069) => Self::SwitchPro,
            (0x057e, 0x2006..=0x2008 | 0x200e | 0x2066..=0x2068) => Self::JoyCon,
            _ => Self::Unknown,
        }
    }
}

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
    fn sdl_type_numbers_are_version_specific() {
        use SdlModel::*;
        for (sdl2, sdl3, model) in [
            (1, 2, Xbox360),
            (2, 3, XboxOne),
            (3, 4, DualShock3),
            (4, 5, DualShock4),
            (5, 7, SwitchPro),
            (7, 6, DualSense),
            (11, 8, JoyCon),
            (12, 9, JoyCon),
            (13, 10, JoyCon),
        ] {
            assert_eq!(SdlModel::from_sdl2(sdl2, 0, 0), model);
            assert_eq!(SdlModel::from_sdl3(sdl3, 0, 0), model);
        }
        assert_eq!(SdlModel::from_sdl3(12, 0, 0), Steam);
        assert_eq!(SdlModel::from_sdl2(6, 0, 0), Unknown); // virtual
        assert_eq!(SdlModel::from_sdl3(11, 0, 0), Unknown); // GameCube
    }

    #[test]
    fn device_ids_resolve_generic_mappings_and_refine_shared_types() {
        use SdlModel::*;
        for (vid, pid, model) in [
            (0x045e, 0x028e, Xbox360),
            (0x045e, 0x02d1, XboxOne),
            (0x045e, 0x0b12, XboxSeries),
            (0x054c, 0x0268, DualShock3),
            (0x054c, 0x09cc, DualShock4),
            (0x054c, 0x0df2, DualSense),
            (0x057e, 0x2009, SwitchPro),
            (0x057e, 0x2006, JoyCon),
            (0x28de, 0x1205, Steam),
            (0x28de, 0x1302, Steam),
            (0x28de, 0x1303, Steam),
            (0x28de, 0x11ff, Unknown),
            (0x054c, 0x1302, Unknown),
            (0x28de, 0, Unknown),
        ] {
            assert_eq!(SdlModel::from_sdl2(0, vid, pid), model);
            assert_eq!(SdlModel::from_sdl3(1, vid, pid), model);
        }
        assert_eq!(SdlModel::from_sdl2(2, 0x045e, 0x0b13), XboxSeries);
        assert_eq!(SdlModel::from_sdl3(3, 0x045e, 0x0b12), XboxSeries);
        assert_eq!(SdlModel::from_sdl2(4, 0x054c, 0x0ce6), DualSense);
        assert_eq!(SdlModel::from_sdl2(6, 0x28de, 0x1302), Steam);
        assert_eq!(SdlModel::from_sdl2(-1, 0, 0), Unknown);
        assert_eq!(SdlModel::from_sdl3(i32::MAX, 0, 0), Unknown);
    }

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
