// Copyright (c) 2026 Chase Payne
// SPDX-License-Identifier: MIT
//! DualShock 4 v2 USB reports. Descriptor and feature replies adapted from
//! Nonary/libvirtualgamepad (5a3e4d2), include/libvirtualgamepad/ds4_usb.h.
//! Input and feedback layouts follow driver/src/dualshock4.cpp.

use super::{Identity, Reports};
use crate::snapshot::Snapshot;
use std::{io, time::Instant};
use vibeshine_sdk::stream::{
    BatteryStatus, GamepadCapabilities, GamepadEffect, InputEvent, MotionSensor, TouchPhase,
};

#[rustfmt::skip]
const DESCRIPTOR: &[u8] = &[
    0x05, 0x01, 0x09, 0x05, 0xa1, 0x01, 0x85, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x32,
    0x09, 0x35, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x04, 0x81, 0x02, 0x09,
    0x39, 0x15, 0x00, 0x25, 0x07, 0x35, 0x00, 0x46, 0x3b, 0x01, 0x65, 0x14, 0x75, 0x04,
    0x95, 0x01, 0x81, 0x42, 0x65, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x0e, 0x15, 0x00,
    0x25, 0x01, 0x75, 0x01, 0x95, 0x0e, 0x81, 0x02, 0x06, 0x00, 0xff, 0x09, 0x20, 0x75,
    0x06, 0x95, 0x01, 0x15, 0x00, 0x25, 0x3f, 0x81, 0x02, 0x05, 0x01, 0x09, 0x33, 0x09,
    0x34, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x02, 0x81, 0x02, 0x06, 0x00,
    0xff, 0x09, 0x21, 0x95, 0x36, 0x81, 0x02, 0x85, 0x05, 0x09, 0x22, 0x95, 0x1f, 0x91,
    0x02, 0x85, 0x04, 0x09, 0x23, 0x95, 0x24, 0xb1, 0x02, 0x85, 0x02, 0x09, 0x24, 0x95,
    0x24, 0xb1, 0x02, 0x85, 0x08, 0x09, 0x25, 0x95, 0x03, 0xb1, 0x02, 0x85, 0x10, 0x09,
    0x26, 0x95, 0x04, 0xb1, 0x02, 0x85, 0x11, 0x09, 0x27, 0x95, 0x02, 0xb1, 0x02, 0x85,
    0x12, 0x06, 0x02, 0xff, 0x09, 0x21, 0x95, 0x0f, 0xb1, 0x02, 0x85, 0x13, 0x09, 0x22,
    0x95, 0x16, 0xb1, 0x02, 0x85, 0x14, 0x06, 0x05, 0xff, 0x09, 0x20, 0x95, 0x10, 0xb1,
    0x02, 0x85, 0x15, 0x09, 0x21, 0x95, 0x2c, 0xb1, 0x02, 0x06, 0x80, 0xff, 0x85, 0x80,
    0x09, 0x20, 0x95, 0x06, 0xb1, 0x02, 0x85, 0x81, 0x09, 0x21, 0x95, 0x06, 0xb1, 0x02,
    0x85, 0x82, 0x09, 0x22, 0x95, 0x05, 0xb1, 0x02, 0x85, 0x83, 0x09, 0x23, 0x95, 0x01,
    0xb1, 0x02, 0x85, 0x84, 0x09, 0x24, 0x95, 0x04, 0xb1, 0x02, 0x85, 0x85, 0x09, 0x25,
    0x95, 0x06, 0xb1, 0x02, 0x85, 0x86, 0x09, 0x26, 0x95, 0x06, 0xb1, 0x02, 0x85, 0x87,
    0x09, 0x27, 0x95, 0x23, 0xb1, 0x02, 0x85, 0x88, 0x09, 0x28, 0x95, 0x3f, 0xb1, 0x02,
    0x85, 0x89, 0x09, 0x29, 0x95, 0x02, 0xb1, 0x02, 0x85, 0x90, 0x09, 0x30, 0x95, 0x05,
    0xb1, 0x02, 0x85, 0x91, 0x09, 0x31, 0x95, 0x03, 0xb1, 0x02, 0x85, 0x92, 0x09, 0x32,
    0x95, 0x03, 0xb1, 0x02, 0x85, 0x93, 0x09, 0x33, 0x95, 0x0c, 0xb1, 0x02, 0x85, 0x94,
    0x09, 0x34, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xa0, 0x09, 0x40, 0x95, 0x06, 0xb1, 0x02,
    0x85, 0xa1, 0x09, 0x41, 0x95, 0x01, 0xb1, 0x02, 0x85, 0xa2, 0x09, 0x42, 0x95, 0x01,
    0xb1, 0x02, 0x85, 0xa3, 0x09, 0x43, 0x95, 0x30, 0xb1, 0x02, 0x85, 0xa4, 0x09, 0x44,
    0x95, 0x0d, 0xb1, 0x02, 0x85, 0xf0, 0x09, 0x47, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xf1,
    0x09, 0x48, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xf2, 0x09, 0x49, 0x95, 0x0f, 0xb1, 0x02,
    0x85, 0xa7, 0x09, 0x4a, 0x95, 0x01, 0xb1, 0x02, 0x85, 0xa8, 0x09, 0x4b, 0x95, 0x01,
    0xb1, 0x02, 0x85, 0xa9, 0x09, 0x4c, 0x95, 0x08, 0xb1, 0x02, 0x85, 0xaa, 0x09, 0x4e,
    0x95, 0x01, 0xb1, 0x02, 0x85, 0xab, 0x09, 0x4f, 0x95, 0x39, 0xb1, 0x02, 0x85, 0xac,
    0x09, 0x50, 0x95, 0x39, 0xb1, 0x02, 0x85, 0xad, 0x09, 0x51, 0x95, 0x0b, 0xb1, 0x02,
    0x85, 0xae, 0x09, 0x52, 0x95, 0x01, 0xb1, 0x02, 0x85, 0xaf, 0x09, 0x53, 0x95, 0x02,
    0xb1, 0x02, 0x85, 0xb0, 0x09, 0x54, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xe0, 0x09, 0x57,
    0x95, 0x02, 0xb1, 0x02, 0x85, 0xb3, 0x09, 0x55, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xb4,
    0x09, 0x55, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xb5, 0x09, 0x56, 0x95, 0x3f, 0xb1, 0x02,
    0x85, 0xd0, 0x09, 0x58, 0x95, 0x3f, 0xb1, 0x02, 0x85, 0xd4, 0x09, 0x59, 0x95, 0x3f,
    0xb1, 0x02, 0xc0,
];

pub(super) fn create(address: [u8; 6], caps: GamepadCapabilities) -> Box<dyn Reports> {
    let mut report = [0; 64];
    report[0] = 1;
    report[1..5].fill(128);
    report[5] = 8; // Neutral hat.
    report[12] = 8;
    report[21..23].copy_from_slice(&8192i16.to_le_bytes()); // +1 g on Y.
    report[30] = 8;
    report[33] = 1; // Always include the current touch packet, even on release.
    report[35] = 0x80;
    report[39] = 0x80;
    Box::new(DualShock4 {
        address,
        caps,
        state: Snapshot::default(),
        report,
        contacts: [None; 2],
        next_id: 1,
        sequence: 0,
        started: Instant::now(),
    })
}

struct DualShock4 {
    address: [u8; 6],
    caps: GamepadCapabilities,
    state: Snapshot,
    report: [u8; 64],
    contacts: [Option<u32>; 2],
    next_id: u8,
    sequence: u8,
    started: Instant,
}

impl DualShock4 {
    fn controls(&mut self, state: Snapshot) {
        self.state = state;
        let stick = |v: i32| ((v.clamp(-32768, 32767) + 32768) >> 8) as u8;
        let r = &mut self.report;
        r[1] = stick(i32::from(state.x));
        r[2] = stick(-i32::from(state.y));
        r[3] = stick(i32::from(state.rx));
        r[4] = stick(-i32::from(state.ry));
        r[5] = match state.hat() {
            (0, -1) => 0,
            (1, -1) => 1,
            (1, 0) => 2,
            (1, 1) => 3,
            (0, 1) => 4,
            (-1, 1) => 5,
            (-1, 0) => 6,
            (-1, -1) => 7,
            _ => 8,
        };
        r[6] = u8::from(state.lt != 0) << 2 | u8::from(state.rt != 0) << 3;
        r[7] = 0;
        for (mask, index, flag) in [
            (0x4000, 5, 0x10), // Square
            (0x1000, 5, 0x20), // Cross
            (0x2000, 5, 0x40), // Circle
            (0x8000, 5, 0x80), // Triangle
            (0x100, 6, 1),
            (0x200, 6, 2),
            (0x20, 6, 0x10), // Share
            (0x10, 6, 0x20), // Options
            (0x40, 6, 0x40),
            (0x80, 6, 0x80),
            (0x400, 7, 1),
            (0x300000, 7, 2), // Touchpad or misc
        ] {
            if state.buttons & mask != 0 {
                r[index] |= flag;
            }
        }
        r[8] = state.lt;
        r[9] = state.rt;
    }

    fn touch(&mut self, id: u32, phase: TouchPhase, x: u16, y: u16) {
        let existing = self.contacts.iter().position(|&c| c == Some(id));
        match phase {
            TouchPhase::CancelAll => {
                self.contacts = [None; 2];
                self.report[35] |= 0x80;
                self.report[39] |= 0x80;
            }
            TouchPhase::Up => {
                if let Some(index) = existing {
                    self.contacts[index] = None;
                    self.report[35 + 4 * index] |= 0x80;
                }
            }
            TouchPhase::Down | TouchPhase::Move => {
                let index = match existing {
                    Some(index) => index,
                    None if phase == TouchPhase::Move => return,
                    None => {
                        let Some(index) = self.contacts.iter().position(Option::is_none) else {
                            return;
                        };
                        // A long-lived contact can outlast the 7-bit counter.
                        if self.next_id == self.report[35 + 4 * (1 - index)] {
                            self.next_id = (self.next_id + 1) & 0x7f;
                        }
                        self.report[35 + 4 * index] = self.next_id;
                        self.next_id = (self.next_id + 1) & 0x7f;
                        self.contacts[index] = Some(id);
                        index
                    }
                };
                let offset = 35 + 4 * index;
                let x = u32::from(x) * 1919 / 65535;
                let y = u32::from(y) * 941 / 65535;
                self.report[offset + 1] = x as u8;
                self.report[offset + 2] = ((x >> 8) | (y << 4)) as u8;
                self.report[offset + 3] = (y >> 4) as u8;
            }
        }
    }
}

impl Reports for DualShock4 {
    fn identity(&self) -> Identity {
        Identity {
            vendor: 0x054c,
            product: 0x09cc,
            revision: 0x0100,
            maker: "Sony Interactive Entertainment",
            name: "Wireless Controller",
            descriptor: DESCRIPTOR,
            input_id: 1,
            length: 64,
        }
    }

    fn apply(&mut self, event: InputEvent) -> io::Result<()> {
        if let Some(state) = self.state.updated(event)? {
            self.controls(state);
            return Ok(());
        }
        match event {
            InputEvent::GamepadArrival { .. } | InputEvent::GamepadConnected { .. } => {}
            InputEvent::GamepadTouch {
                contact,
                phase,
                x,
                y,
                ..
            } => self.touch(contact, phase, x, y),
            InputEvent::GamepadMotion { sensor, sample, .. } => {
                let (offset, scale) = match sensor {
                    MotionSensor::Accelerometer => (19, 8192.0 / 9806.65),
                    MotionSensor::Gyroscope => (13, 16.0 / 1000.0),
                };
                for (field, value) in self.report[offset..offset + 6]
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(sample)
                {
                    let value = (f64::from(value) * scale).round() as i16;
                    field.copy_from_slice(&value.to_le_bytes());
                }
            }
            InputEvent::GamepadBattery {
                status, percent, ..
            } => {
                if let Some(percent) = percent {
                    self.report[12] = percent.min(100) / 10;
                }
                self.report[30] = match status {
                    BatteryStatus::Charging => 0x10 | self.report[12],
                    BatteryStatus::Full => 0x1b,
                    BatteryStatus::Discharging | BatteryStatus::Unknown => self.report[12],
                };
            }
            _ => return Err(io::ErrorKind::Unsupported.into()),
        }
        Ok(())
    }

    fn current(&self) -> [u8; 64] {
        self.report
    }

    fn edge(&self, before: &[u8; 64], after: &[u8; 64]) -> bool {
        before[5..7] != after[5..7]
            || (before[7] ^ after[7]) & 3 != 0
            || before[35] != after[35]
            || before[39] != after[39]
    }

    fn stamp(&mut self, report: &mut [u8; 64]) {
        self.sequence = self.sequence.wrapping_add(1);
        report[7] = (report[7] & 3) | (self.sequence << 2);
        // DS4 sensor clock ticks at 3/16 MHz.
        let ticks = (self.started.elapsed().as_micros() * 3 / 16) as u16;
        report[10..12].copy_from_slice(&ticks.to_le_bytes());
        report[34] = self.sequence;
    }

    fn feature(&self, id: u8) -> Option<Vec<u8>> {
        let mut data = match id {
            0x02 => {
                // Zero bias, +/-8192 counts at +/-512 deg/s or +/-1 g.
                let mut data = vec![0; 37];
                for offset in [7, 11, 15, 23, 27, 31] {
                    data[offset..offset + 4].copy_from_slice(&[0, 0x20, 0, 0xe0]);
                }
                data[19..23].copy_from_slice(&[0, 2, 0, 2]);
                data
            }
            0x12 => {
                let mut data = vec![0; 16];
                data[1..7].copy_from_slice(&self.address);
                data[7..10].copy_from_slice(&[8, 0x25, 0]);
                data
            }
            0x14 => {
                let mut data = vec![0; 17];
                data[1] = 2;
                data
            }
            0xa3 => {
                let mut data = vec![0; 49];
                data[34..38].copy_from_slice(&[1, 0, 0x43, 3]);
                data[41] = 0x51;
                data[43] = 5;
                data[46..48].copy_from_slice(&[0x80, 3]);
                data
            }
            _ => return None,
        };
        data[0] = id;
        Some(data)
    }

    fn set_feature(&mut self, data: &[u8]) -> bool {
        // Sensors are already enabled. Accept only the enable command.
        (17..=64).contains(&data.len())
            && data.starts_with(&[0x14, 2])
            && data[2..].iter().all(|&v| v == 0)
    }

    fn output(&mut self, data: &[u8]) -> Option<Vec<GamepadEffect>> {
        if !(32..=64).contains(&data.len()) || data[0] != 5 {
            return None;
        }
        let mut effects = Vec::new();
        if self.caps.rumble && data[1] & 1 != 0 {
            effects.push(GamepadEffect::Rumble {
                low: u16::from(data[5]) * 257,
                high: u16::from(data[4]) * 257,
            });
        }
        if self.caps.rgb && data[1] & 2 != 0 {
            effects.push(GamepadEffect::Lightbar([data[6], data[7], data[8]]));
        }
        Some(effects)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_state_and_sequence_keep_button_edges_intact() {
        let mut pad = create([0; 6], Default::default());
        let idle = pad.current();
        assert_eq!(&idle[..10], &[1, 128, 128, 128, 128, 8, 0, 0, 0, 0]);
        pad.apply(InputEvent::GamepadState {
            pad: 0,
            active_mask: 1,
            buttons: 0x101409, // Touch click, Cross, PS and up-right.
            left_trigger: 32,
            right_trigger: 0,
            left_x: i16::MIN,
            left_y: i16::MAX,
            right_x: i16::MAX,
            right_y: i16::MIN,
        })
        .unwrap();
        let mut pressed = pad.current();
        assert_eq!(&pressed[..10], &[1, 0, 0, 255, 255, 0x21, 4, 3, 32, 0]);
        assert!(pad.edge(&idle, &pressed));
        pad.stamp(&mut pressed);
        assert_eq!(pressed[7], 7);
        assert_eq!(pressed[34], 1);
        assert!(!pad.edge(&pad.current(), &pressed));
        pad.apply(InputEvent::GamepadButton {
            pad: 0,
            usage: 1,
            pressed: false,
        })
        .unwrap();
        assert_eq!(&pad.current()[5..10], &[1, 4, 3, 32, 0]);
        assert!(pad.edge(&pressed, &pad.current()));
    }

    #[test]
    fn two_contacts_use_ds4_dimensions_and_release_independently() {
        let mut pad = create([0; 6], Default::default());
        let touch = |contact, phase| InputEvent::GamepadTouch {
            pad: 0,
            contact,
            phase,
            x: u16::MAX,
            y: u16::MAX,
        };
        for id in 1..=3 {
            pad.apply(touch(id, TouchPhase::Down)).unwrap();
        }
        let both = pad.current();
        assert_eq!(&both[35..43], &[1, 0x7f, 0xd7, 0x3a, 2, 0x7f, 0xd7, 0x3a]);
        pad.apply(touch(1, TouchPhase::Up)).unwrap();
        pad.apply(touch(3, TouchPhase::Move)).unwrap();
        assert_eq!(pad.current()[35], 0x81);
        assert_eq!(pad.current()[39], 2);
        assert!(pad.edge(&both, &pad.current()));
        pad.apply(touch(0, TouchPhase::CancelAll)).unwrap();
        assert_eq!(pad.current()[39], 0x82);
    }

    #[test]
    fn sensors_match_usb_calibration_and_battery_flags() {
        let mut pad = create([1, 2, 3, 4, 5, 6], Default::default());
        assert_eq!(pad.identity().descriptor.len(), 507);
        assert_eq!(
            &pad.feature(0x12).unwrap()[..10],
            &[0x12, 1, 2, 3, 4, 5, 6, 8, 0x25, 0]
        );
        assert_eq!(pad.feature(0xa3).unwrap().len(), 49);
        let mut control = pad.feature(0x14).unwrap();
        assert!(pad.set_feature(&control));
        control[2] = 1;
        assert!(!pad.set_feature(&control));
        assert!(!pad.set_feature(&[]));
        let calibration = pad.feature(2).unwrap();
        assert_eq!(calibration.len(), 37);
        pad.apply(InputEvent::GamepadMotion {
            pad: 0,
            sensor: MotionSensor::Gyroscope,
            sample: [512_000, -512_000, i32::MAX],
        })
        .unwrap();
        pad.apply(InputEvent::GamepadBattery {
            pad: 0,
            status: BatteryStatus::Charging,
            percent: Some(49),
        })
        .unwrap();
        let r = pad.current();
        assert_eq!(&r[13..17], &calibration[7..11]);
        assert_eq!(&r[17..19], &i16::MAX.to_le_bytes());
        assert_eq!(&r[21..23], &calibration[27..29]);
        assert_eq!((r[12], r[30]), (4, 0x14));
    }

    #[test]
    fn output_uses_independent_rumble_and_lightbar_flags() {
        let mut pad = create(
            [0; 6],
            GamepadCapabilities {
                rumble: true,
                rgb: true,
                ..Default::default()
            },
        );
        let mut output = [0; 32];
        output[..9].copy_from_slice(&[5, 3, 0, 0, 1, 255, 2, 3, 4]);
        assert_eq!(
            pad.output(&output).unwrap(),
            [
                GamepadEffect::Rumble {
                    low: 65535,
                    high: 257
                },
                GamepadEffect::Lightbar([2, 3, 4]),
            ]
        );
        output[1] = 2;
        assert_eq!(
            pad.output(&output).unwrap(),
            [GamepadEffect::Lightbar([2, 3, 4])]
        );
        assert!(pad.output(&output[..31]).is_none());
        assert!(
            create([0; 6], Default::default())
                .output(&output)
                .unwrap()
                .is_empty()
        );
    }
}
