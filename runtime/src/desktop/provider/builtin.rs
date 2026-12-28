//! The desktop worker returns one bounded map per session. No keystrokes,
//! device identifiers, clipboard contents or raw coordinates cross the pipe.
use super::{Capture, DesktopEvent, Event, Intent, Report, Result};
use crate::plugins::{
    authority,
    sdk_worker::{Builtin, desktop as wire},
};
use streaming_input::policy;

// The SDK also accepts signed SDL key maps covering extended scancodes.
const KEY_COUNT: usize = 512;

pub(crate) struct Mapping {
    keys: [u8; KEY_COUNT],
    buttons: [u8; wire::BUTTONS],
    wheel: [i8; wire::WHEEL],
    touch: [u8; 4],
}

impl Mapping {
    pub(in crate::desktop) fn load(p: Intent) -> Result<Self> {
        let mut worker = Builtin::new(Capture::MODULE.id)?;
        let reply = worker.request(
            &[1, p.swap.into(), p.reverse.into(), p.trackpad.into()],
            wire::BYTES,
        )?;
        let mut map = Self::decode(&reply).ok_or("invalid desktop mapping")?;
        // Resolve signed data before input starts. The map replaces all keys,
        // including scancodes absent from the signed snapshot.
        map.override_keys(streaming_input::vk_override);
        Ok(map)
    }

    fn override_keys(&mut self, lookup: impl Fn(u32) -> Option<Option<u8>>) {
        for (scancode, code) in self.keys.iter_mut().enumerate() {
            if let Some(mapped) = lookup(scancode as u32) {
                *code = mapped.unwrap_or_default();
            }
        }
    }

    fn decode(reply: &[u8]) -> Option<Self> {
        let (keys, reply) = reply.split_first_chunk::<{ wire::SCANCODES }>()?;
        let (buttons, reply) = reply.split_first_chunk::<{ wire::BUTTONS }>()?;
        let (wheel, reply) = reply.split_first_chunk::<{ wire::WHEEL }>()?;
        let touch = <[u8; 4]>::try_from(reply).ok()?;
        // Only keyboard VKs, a left/right swap, reversible scroll and balanced
        // touch gestures. A reply cannot request a shortcut or other action.
        let wheel = wheel.map(|d| d as i8);
        let direction = wheel[128];
        if !keys.iter().all(|&k| {
            matches!(k,
            0 | 8 | 9 | 13 | 19 | 20 | 27 | 32..=40 | 44..=46 | 48..=57 | 65..=93 |
            96..=123 | 144 | 145 | 160..=165 | 186..=192 | 219..=222)
        }) || !matches!(*buttons, [1, 2, 3, 4, 5] | [3, 2, 1, 4, 5])
            || !matches!(direction, -1 | 1)
            || wheel
                .iter()
                .zip(-127i8..=127)
                .any(|(&v, d)| v != d * direction)
            || !matches!(touch, wire::DIRECT | wire::TRACKPAD)
        {
            return None;
        }
        let mut table = [0; KEY_COUNT];
        table[..wire::SCANCODES].copy_from_slice(keys);
        Some(Self {
            keys: table,
            buttons: *buttons,
            wheel,
            touch,
        })
    }

    fn scroll(&self, d: i32) -> i32 {
        self.wheel[(d.clamp(-127, 127) + 127) as usize] as i32
    }
}

impl Capture {
    pub(crate) fn map_builtin(&mut self, e: &Event) -> bool {
        let Some(input) = DesktopEvent::from_sdl(e, self.w.size(), self.p) else {
            return false;
        };
        let Some(map) = self.builtin.as_ref() else {
            return true;
        };
        if !self.input_focused() || !self.link.live() {
            self.release();
            return true;
        }
        let mut report = Report::default();
        match input.kind {
            1 | 2 => {
                let Some(&code) = map.keys.get(input.code as usize) else {
                    return true;
                };
                if code == 0 {
                    return true;
                }
                report.kind = 1;
                report.modifiers = input.modifiers;
                report.x = code.into();
                report.y = (input.kind == 1).into();
            }
            3 | 4 => {
                report.kind = 2;
                let button = if authority::isolated() {
                    map.buttons[input.code as usize - 1]
                } else {
                    let Some(button) = policy::button(input.code as u8, self.p.swap) else {
                        return false;
                    };
                    button
                };
                report.x = button.into();
                report.y = (input.kind == 3).into();
            }
            5 if self.p.absolute => {
                report.kind = 4;
                (report.x, report.y) = (input.x, input.y);
            }
            5 => {
                // SDL 3 also reports motion below one unit.
                if (input.dx, input.dy) == (0, 0) {
                    return true;
                }
                report.kind = 3;
                (report.x, report.y) = (input.dx, input.dy);
            }
            6 => {
                report.kind = 5;
                let scroll = |delta| {
                    if authority::isolated() {
                        map.scroll(delta)
                    } else {
                        policy::wheel(delta, self.p.reverse)
                    }
                };
                (report.x, report.y) = (scroll(input.dx), scroll(input.dy));
            }
            7..=9 => {
                // Only the first contact owns the mouse until release.
                let action = match (input.kind, self.finger) {
                    (7, None) => {
                        self.finger = Some((input.finger, false));
                        map.touch[0]
                    }
                    (9, Some((id, _))) if id == input.finger => {
                        self.finger = Some((id, true));
                        map.touch[1]
                    }
                    (8, Some((id, moved))) if id == input.finger => {
                        self.finger = None;
                        map.touch[if moved { 2 } else { 3 }]
                    }
                    _ => return false,
                };
                if action & wire::POSITION != 0 {
                    self.position(input.x, input.y);
                }
                if action & wire::DELTA != 0 {
                    self.link.use_active(|h| {
                        h.output
                            .relative(super::short(input.dx), super::short(input.dy))
                    });
                }
                if action & wire::PRESS != 0 {
                    self.click(1, true);
                }
                if action & wire::RELEASE != 0 {
                    self.click(1, false);
                }
                return true;
            }
            _ => return false,
        }
        self.forward(&report);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_keep_independent_desktop_preferences_after_setup() {
        let ordinary = Mapping::load(Intent::default()).unwrap();
        let customized = Mapping::load(Intent {
            swap: true,
            reverse: true,
            trackpad: true,
            ..Intent::default()
        })
        .unwrap();
        assert_eq!(ordinary.keys[sdl3::keyboard::Scancode::A as usize], 65);
        assert_eq!(customized.keys, ordinary.keys);
        assert_eq!((ordinary.buttons[0], customized.buttons[0]), (1, 3));
        assert_eq!((ordinary.scroll(-5), customized.scroll(-5)), (-5, 5));
        assert_eq!(ordinary.touch, wire::DIRECT);
        assert_eq!(customized.touch, wire::TRACKPAD);
    }

    #[test]
    fn signed_layout_is_a_replacement_including_extended_scancodes() {
        let bytes = wire::request(&[1, 0, 0, 0]).unwrap();
        let mut map = Mapping::decode(&bytes).unwrap();
        map.override_keys(|_| None);
        assert_eq!(map.keys[4], 65);
        map.override_keys(|s| Some((s == 300).then_some(66)));
        assert_eq!(map.keys[4], 0);
        assert_eq!(map.keys[300], 66);
    }

    #[test]
    fn validates_the_complete_table_before_use() {
        let bytes = wire::request(&[1, 1, 1, 1]).unwrap();
        let mapping = Mapping::decode(&bytes).unwrap();
        assert_eq!(mapping.keys[4], 65);
        assert_eq!(mapping.buttons[0], 3);
        assert_eq!(mapping.scroll(i32::MIN), 127);
        assert_eq!(mapping.scroll(i32::MAX), -127);
        assert_eq!(mapping.touch, wire::TRACKPAD);
        assert!(Mapping::decode(&bytes[1..]).is_none());
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(Mapping::decode(&longer).is_none());
        for i in [
            4,
            wire::SCANCODES,
            wire::SCANCODES + wire::BUTTONS,
            wire::BYTES - 1,
        ] {
            let mut bad = bytes.clone();
            bad[i] = 255;
            assert!(Mapping::decode(&bad).is_none());
        }
    }
}
