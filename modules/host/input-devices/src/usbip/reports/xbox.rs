// Copyright (c) 2026 Chase Payne
// SPDX-License-Identifier: MIT

//! Xbox HID profiles adapted from libvirtualgamepad's driver/src/xbox_one.cpp
//! and xbox_series.cpp. The macOS GameController driver expects wired GIP frames inside HID.

use super::{Identity, Reports};
use crate::snapshot::{BUTTONS, Snapshot};
use std::io;
use vibeshine_sdk::stream::{GamepadCapabilities, GamepadEffect, InputEvent};

#[rustfmt::skip]
const INPUT: &[u8] = &[
    // Gamepad, report 1. Left and right sticks on X/Y and Z/Rz.
    0x05, 0x01, 0x09, 0x05, 0xa1, 0x01, 0x85, 0x01, 0x09, 0x01, 0xa1, 0x00,
    0x09, 0x30, 0x09, 0x31, 0x15, 0x00, 0x27, 0xff, 0xff, 0x00, 0x00, 0x95,
    0x02, 0x75, 0x10, 0x81, 0x02, 0xc0, 0x09, 0x01, 0xa1, 0x00, 0x09, 0x32,
    0x09, 0x35, 0x15, 0x00, 0x27, 0xff, 0xff, 0x00, 0x00, 0x95, 0x02, 0x75,
    0x10, 0x81, 0x02, 0xc0,
    // Brake and accelerator, each 10 significant bits and 6 padding bits.
    0x05, 0x02, 0x09, 0xc5, 0x15, 0x00, 0x26, 0xff, 0x03, 0x95, 0x01, 0x75,
    0x0a, 0x81, 0x02, 0x15, 0x00, 0x25, 0x00, 0x75, 0x06, 0x95, 0x01, 0x81,
    0x03, 0x05, 0x02, 0x09, 0xc4, 0x15, 0x00, 0x26, 0xff, 0x03, 0x95, 0x01,
    0x75, 0x0a, 0x81, 0x02, 0x15, 0x00, 0x25, 0x00, 0x75, 0x06, 0x95, 0x01,
    0x81, 0x03,
    // Hat, clockwise 1..8, with null state.
    0x05, 0x01, 0x09, 0x39, 0x15, 0x01, 0x25, 0x08, 0x35, 0x00, 0x46, 0x3b,
    0x01, 0x66, 0x14, 0x00, 0x75, 0x04, 0x95, 0x01, 0x81, 0x42, 0x75, 0x04,
    0x95, 0x01, 0x15, 0x00, 0x25, 0x00, 0x35, 0x00, 0x45, 0x00, 0x65, 0x00,
    0x81, 0x03,
    // Fifteen buttons and one padding bit.
    0x05, 0x09, 0x19, 0x01, 0x29, 0x0f, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01,
    0x95, 0x0f, 0x81, 0x02, 0x15, 0x00, 0x25, 0x00, 0x75, 0x01, 0x95, 0x01,
    0x81, 0x03,
];

// Only Series adds Consumer Record (Share) to report 1.
#[rustfmt::skip]
const SHARE: &[u8] = &[
    0x05, 0x0c, 0x0a, 0xb2, 0x00, 0x15, 0x00, 0x25, 0x01, 0x95, 0x01, 0x75,
    0x01, 0x81, 0x02, 0x15, 0x00, 0x25, 0x00, 0x75, 0x07, 0x95, 0x01, 0x81,
    0x03,
];

// PID Set Effect, report 3. Enable mask, four magnitudes, duration, delay, loops.
#[rustfmt::skip]
const OUTPUT: &[u8] = &[
    0x05, 0x0f, 0x09, 0x21, 0x85, 0x03, 0xa1, 0x02, 0x09, 0x97, 0x15, 0x00,
    0x25, 0x01, 0x75, 0x04, 0x95, 0x01, 0x91, 0x02, 0x15, 0x00, 0x25, 0x00,
    0x75, 0x04, 0x95, 0x01, 0x91, 0x03, 0x09, 0x70, 0x15, 0x00, 0x25, 0x64,
    0x75, 0x08, 0x95, 0x04, 0x91, 0x02, 0x09, 0x50, 0x66, 0x01, 0x10, 0x55,
    0x0e, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x01, 0x91, 0x02,
    0x09, 0xa7, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x01, 0x91,
    0x02, 0x65, 0x00, 0x55, 0x00, 0x09, 0x7c, 0x15, 0x00, 0x26, 0xff, 0x00,
    0x75, 0x08, 0x95, 0x01, 0x91, 0x02, 0xc0, 0xc0,
];

const fn descriptor<const N: usize>(share: &[u8]) -> [u8; N] {
    let mut bytes = [0; N];
    let (input, rest) = bytes.split_at_mut(INPUT.len());
    let (extra, output) = rest.split_at_mut(share.len());
    input.copy_from_slice(INPUT);
    extra.copy_from_slice(share);
    output.copy_from_slice(OUTPUT);
    bytes
}

const ONE: [u8; INPUT.len() + OUTPUT.len()] = descriptor(&[]);
const SERIES: [u8; INPUT.len() + SHARE.len() + OUTPUT.len()] = descriptor(SHARE);

// The two macOS routes use the same wired frames. GameController enumerates a generic
// Xbox HID descriptor too, but only consumes the wired 0x20 state frames.
// GIP sizes include the three bytes after the report ID. Guide is a separate
// virtual-key message. No native USB Xbox interface or system driver needed.
#[rustfmt::skip]
const WIRED: &[u8] = &[
    5, 1, 9, 5, 0xa1, 1, 6, 0, 0xff, 0x15, 0, 0x26, 0xff, 0, 0x75, 8,
    0x85, 0x20, 9, 1, 0x95, 35, 0x81, 2,
    0x85, 0x07, 9, 2, 0x95, 5, 0x81, 2,
    0x85, 0x09, 9, 3, 0x95, 12, 0x91, 2, 0xc0,
];

struct Xbox {
    wired: bool,
    sequence: u8,
    guide: std::collections::VecDeque<bool>,
    series: bool,
    rumble: bool,
    state: Snapshot,
}

pub(super) fn create(caps: GamepadCapabilities, series: bool) -> Box<dyn Reports> {
    make(caps, series, cfg!(target_os = "macos"))
}

fn make(caps: GamepadCapabilities, series: bool, wired: bool) -> Box<dyn Reports> {
    Box::new(Xbox {
        wired,
        sequence: 0,
        guide: Default::default(),
        series,
        rumble: caps.rumble,
        state: Snapshot::default(),
    })
}

impl Xbox {
    fn next(&mut self) -> u8 {
        self.sequence = self.sequence.wrapping_add(1).max(1);
        self.sequence
    }

    fn wired_report(&self) -> [u8; 64] {
        let mut report = [0; 64];
        let s = self.state;
        report[..4].copy_from_slice(&[0x20, 0, 0, 32]);
        report[4] = ((s.buttons >> 8) & 0xf0) as u8 | ((s.buttons >> 2) & 0x0c) as u8;
        report[5] = (s.buttons & 0xcf) as u8 | ((s.buttons >> 4) & 0x30) as u8;
        let trigger = |v: u8| (u32::from(v) * 1023 / 255) as i16;
        let values = [trigger(s.lt), trigger(s.rt), s.x, s.y, s.rx, s.ry];
        for (bytes, axis) in report[6..18].as_chunks_mut::<2>().0.iter_mut().zip(values) {
            bytes.copy_from_slice(&axis.to_le_bytes());
        }
        report[18] = u8::from(self.series && s.buttons & 0x30_0000 != 0);
        report
    }
}

impl Reports for Xbox {
    fn identity(&self) -> Identity {
        let one = Identity {
            vendor: 0x045e,
            product: 0x02ea,
            revision: 0x0408,
            maker: "Microsoft",
            name: "Xbox One S Controller",
            descriptor: &ONE,
            input_id: 1,
            length: 16,
        };
        let hid = if self.series {
            Identity {
                product: 0x0b12,
                revision: 0x0509,
                name: "Xbox Series X Controller",
                descriptor: &SERIES,
                length: 17,
                ..one
            }
        } else {
            one
        };
        if self.wired {
            Identity {
                descriptor: WIRED,
                input_id: 0x20,
                length: 36,
                ..hid
            }
        } else {
            hid
        }
    }

    fn apply(&mut self, event: InputEvent) -> io::Result<()> {
        if let Some(state) = self.state.updated(event)? {
            if self.wired && (state.buttons ^ self.state.buttons) & 0x400 != 0 {
                if self.guide.len() == 8 {
                    self.guide.pop_front();
                }
                self.guide.push_back(state.buttons & 0x400 != 0);
            }
            self.state = state;
        } else if !matches!(
            event,
            InputEvent::GamepadArrival { .. }
                | InputEvent::GamepadConnected { .. }
                | InputEvent::GamepadBattery { .. }
        ) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        Ok(())
    }

    fn current(&self) -> [u8; 64] {
        if self.wired {
            return self.wired_report();
        }
        let state = self.state;
        let mut report = [0; 64];
        report[0] = 1;
        // Moonlight Y points up. HID Y points down.
        let x = |v: i16| (32768 + i32::from(v)) as u16;
        let y = |v: i16| (32767 - i32::from(v)) as u16;
        let trigger = |v: u8| (u32::from(v) * 1023 / 255) as u16;
        let axes = [
            x(state.x),
            y(state.y),
            x(state.rx),
            y(state.ry),
            trigger(state.lt),
            trigger(state.rt),
        ];
        for (bytes, axis) in report[1..13].as_chunks_mut::<2>().0.iter_mut().zip(axes) {
            bytes.copy_from_slice(&axis.to_le_bytes());
        }

        // The low nibble is up, down, left, right. Conflicting directions are null.
        const HAT: [u8; 16] = [0, 1, 5, 0, 7, 8, 6, 0, 3, 2, 4, 0, 0, 0, 0, 0];
        report[13] = HAT[(state.buttons & 15) as usize];
        // Xbox leaves HID button usages 3, 6, 9 and 10 vacant.
        const USAGES: [u8; 11] = [1, 2, 4, 5, 7, 8, 11, 12, 13, 14, 15];
        let mut buttons = 0u16;
        for (&(mask, _), usage) in BUTTONS.iter().zip(USAGES) {
            if state.buttons & mask != 0 {
                buttons |= 1 << (usage - 1);
            }
        }
        report[14..16].copy_from_slice(&buttons.to_le_bytes());
        if self.series {
            // SDL Misc/Share and touchpad click both provide a capture button.
            report[16] = u8::from(state.buttons & 0x30_0000 != 0);
        }
        report
    }

    fn edge(&self, before: &[u8; 64], after: &[u8; 64]) -> bool {
        if self.wired {
            before[4..6] != after[4..6] || before[18] != after[18]
        } else {
            before[13..17] != after[13..17]
        }
    }

    fn stamp(&mut self, report: &mut [u8; 64]) {
        if self.wired {
            report[2] = self.next();
        }
    }

    fn reply(&mut self) -> Option<([u8; 64], usize)> {
        let pressed = self.guide.pop_front()?;
        let mut report = [0; 64];
        report[..6].copy_from_slice(&[7, 0x20, self.next(), 2, u8::from(pressed), 0x5b]);
        Some((report, 6))
    }

    fn output(&mut self, data: &[u8]) -> Option<Vec<GamepadEffect>> {
        let (mask, low, high) = match *data {
            // GameController powers on both wired models before polling.
            [5, 0x20, _, 1, 0] if self.wired => return Some(Vec::new()),
            [3, mask, _, _, low, high, _, _, _] if !self.wired => (mask, low, high),
            [9, 0, _, 9, 0, mask, _, _, low, high, _, _, _] if self.wired => (mask, low, high),
            _ => return None,
        };
        if !self.rumble {
            return Some(Vec::new());
        }
        // The first pair drives trigger motors, which are independent of body rumble.
        let magnitude = |bit: u8, percent: u8| {
            if mask & bit != 0 {
                (u32::from(percent.min(100)) * 65535 / 100) as u16
            } else {
                0
            }
        };
        Some(vec![GamepadEffect::Rumble {
            low: magnitude(8, low),
            high: magnitude(4, high),
        }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create(caps: GamepadCapabilities, series: bool) -> Box<dyn Reports> {
        make(caps, series, false)
    }

    #[test]
    fn wired_gamecontroller_uses_gip_buttons_axes_and_feedback() {
        for series in [false, true] {
            let mut pad = make(
                GamepadCapabilities {
                    rumble: true,
                    ..Default::default()
                },
                series,
                true,
            );
            assert_eq!(pad.identity().length, 36);
            let before = pad.current();
            pad.apply(InputEvent::GamepadState {
                pad: 0,
                active_mask: 1,
                buttons: 0x20_f7f9,
                left_trigger: 128,
                right_trigger: 255,
                left_x: i16::MIN,
                left_y: i16::MAX,
                right_x: i16::MAX,
                right_y: i16::MIN,
            })
            .unwrap();
            let (key, n) = pad.reply().unwrap();
            assert_eq!(&key[..n], &[7, 32, 1, 2, 1, 0x5b]);
            let mut state = pad.current();
            assert!(pad.edge(&before, &state));
            pad.stamp(&mut state);
            assert_eq!(
                &state[..18],
                &[
                    32, 0, 2, 32, 0xfc, 0xf9, 1, 2, 255, 3, 0, 128, 255, 127, 255, 127, 0, 128
                ]
            );
            assert_eq!(state[18], u8::from(series));
            assert_eq!(
                pad.output(&[9, 0, 1, 9, 0, 15, 0, 0, 50, 100, 255, 0, 235]),
                Some(vec![GamepadEffect::Rumble {
                    low: 32767,
                    high: 65535
                }])
            );
            assert_eq!(pad.output(&[5, 0x20, 1, 1, 0]), Some(vec![]));
            assert_eq!(pad.output(&[9; 12]), None);
        }
    }

    #[test]
    fn one_and_series_use_the_same_axes_and_buttons_but_only_series_has_share() {
        for series in [false, true] {
            let mut pad = create(GamepadCapabilities::default(), series);
            let identity = pad.identity();
            assert_eq!(identity.product, if series { 0x0b12 } else { 0x02ea });
            assert_eq!(identity.length, if series { 17 } else { 16 });
            assert_eq!(
                identity.descriptor.windows(SHARE.len()).any(|w| w == SHARE),
                series
            );
            pad.apply(InputEvent::GamepadState {
                pad: 0,
                active_mask: 1,
                buttons: 0x20_f7f9, // all buttons, Share and up-right
                left_trigger: 128,
                right_trigger: 255,
                left_x: i16::MIN,
                left_y: i16::MAX,
                right_x: i16::MAX,
                right_y: i16::MIN,
            })
            .unwrap();
            let report = pad.current();
            assert_eq!(
                &report[..16],
                &[
                    1, 0, 0, 0, 0, 255, 255, 255, 255, 1, 2, 255, 3, 2, 0xdb, 0x7c
                ],
            );
            assert_eq!(report[16], u8::from(series));
            let mut released = report;
            released[16] = 0;
            assert_eq!(pad.edge(&report, &released), series);
        }
    }

    #[test]
    fn incremental_updates_keep_button_gaps_and_coalesce_analog_motion() {
        let mut pad = create(GamepadCapabilities::default(), true);
        let neutral = pad.current();
        pad.apply(InputEvent::GamepadAxis {
            pad: 0,
            usage: 0x30,
            value: 123,
        })
        .unwrap();
        let moved = pad.current();
        assert!(!pad.edge(&neutral, &moved));
        pad.apply(InputEvent::GamepadButton {
            pad: 0,
            usage: 3,
            pressed: true,
        })
        .unwrap();
        let pressed = pad.current();
        assert_eq!(pressed[14], 8);
        assert_eq!(&pressed[1..3], &32891u16.to_le_bytes());
        assert!(pad.edge(&moved, &pressed));
    }

    #[test]
    fn rumble_scales_enabled_body_motors_and_respects_client_capabilities() {
        let mut one = create(
            GamepadCapabilities {
                rumble: true,
                ..Default::default()
            },
            false,
        );
        let mut series = create(GamepadCapabilities::default(), true);
        let packet = [3, 15, 80, 90, 50, 150, 255, 0, 235];
        assert_eq!(series.output(&packet), Some(vec![]));
        assert_eq!(
            one.output(&packet),
            Some(vec![GamepadEffect::Rumble {
                low: 32767,
                high: 65535
            }])
        );
        assert_eq!(
            one.output(&[3, 4, 0, 0, 100, 0, 0, 0, 0]),
            Some(vec![GamepadEffect::Rumble { low: 0, high: 0 }])
        );
        assert_eq!(one.output(&packet[..8]), None);
        assert_eq!(one.output(&[2; 9]), None);
    }
}
