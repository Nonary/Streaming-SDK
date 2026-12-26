// Copyright (c) 2026 Chase Payne
// SPDX-License-Identifier: MIT

//! Valve Steam Controller (2026, wired) native HID reports. Adapted from
//! libvirtualgamepad 5a3e4d2, sc26_usb.h and driver/src/steam_controller.cpp (MIT).
use super::{Identity, Reports};
use crate::{SECOND_TOUCHPAD, snapshot::Snapshot};
use std::{io, time::Instant};
use vibeshine_sdk::stream::{
    BatteryStatus, GamepadCapabilities, GamepadEffect, InputEvent, MotionSensor, TouchPhase,
};

// Only the native FF00 controller collection. Desktop mouse and keyboard
// emulation are deliberately absent, even if Steam restores default mappings.
#[rustfmt::skip]
const DESCRIPTOR: &[u8] = &[
    0x06, 0x00, 0xff, 0x09, 0x01, 0xa1, 0x01, 0x85, 0x42, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08,
    0x95, 0x35, 0x09, 0x42, 0x81, 0x02, 0x85, 0x44, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95,
    0x05, 0x09, 0x44, 0x81, 0x02, 0x85, 0x79, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x01,
    0x09, 0x79, 0x81, 0x02, 0x85, 0x43, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x0e, 0x09,
    0x43, 0x81, 0x02, 0x85, 0x7b, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x0c, 0x09, 0x7b,
    0x81, 0x02, 0x85, 0x45, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x2d, 0x09, 0x45, 0x81,
    0x02, 0x85, 0x80, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x09, 0x09, 0x80, 0x91, 0x02,
    0x85, 0x81, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x07, 0x09, 0x81, 0x91, 0x02, 0x85,
    0x82, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x03, 0x09, 0x82, 0x91, 0x02, 0x85, 0x83,
    0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x09, 0x09, 0x83, 0x91, 0x02, 0x85, 0x84, 0x15,
    0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x08, 0x09, 0x84, 0x91, 0x02, 0x85, 0x85, 0x15, 0x00,
    0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x03, 0x09, 0x85, 0x91, 0x02, 0x85, 0x86, 0x15, 0x00, 0x26,
    0xff, 0x00, 0x75, 0x08, 0x95, 0x03, 0x09, 0x86, 0x91, 0x02, 0x85, 0x87, 0x15, 0x00, 0x26, 0xff,
    0x00, 0x75, 0x08, 0x95, 0x3f, 0x09, 0x87, 0x91, 0x02, 0x85, 0x89, 0x15, 0x00, 0x26, 0xff, 0x00,
    0x75, 0x08, 0x95, 0x3f, 0x09, 0x89, 0x91, 0x02, 0x85, 0x88, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75,
    0x08, 0x95, 0x3f, 0x09, 0x88, 0x91, 0x02, 0x85, 0x01, 0x95, 0x3f, 0x09, 0x01, 0xb1, 0x02, 0x85,
    0x02, 0x95, 0x3f, 0x09, 0x01, 0xb1, 0x02, 0xc0,
];

const PRODUCT: u16 = 0x1302;
const FIRMWARE: u32 = 0x6a4d_85e3;
const BOARD: u32 = 0x4a;
const INPUT: u8 = 0x42;
const SETTING_COUNT: usize = 99;
const DEFAULTS: [u16; SETTING_COUNT] = {
    let mut values = [0; SETTING_COUNT];
    values[9] = 1;
    values
};

pub(super) fn create(address: [u8; 6], caps: GamepadCapabilities) -> Box<dyn Reports> {
    let [a, b, c, d, e, f] = address;
    let mut feature = [0; 64];
    feature[0] = 1;
    Box::new(Steam {
        serial: format!("{a:02X}{b:02X}{c:02X}{d:02X}{e:02X}{f:02X}"),
        rumble: caps.rumble,
        snapshot: Snapshot::default(),
        explicit_sticks: false,
        explicit_triggers: false,
        pads: [None; 2],
        motion: [0, 0, 16384, 0, 0, 0],
        sequence: 0,
        started: Instant::now(),
        settings: DEFAULTS,
        feature,
        battery_level: 100,
        battery: None,
        pending_stops: 0,
    })
}

#[derive(Clone, Copy)]
struct Touch {
    contact: u32,
    x: u16,
    y: u16,
}

struct Steam {
    serial: String,
    rumble: bool,
    snapshot: Snapshot,
    explicit_sticks: bool,
    explicit_triggers: bool,
    pads: [Option<Touch>; 2],
    motion: [i16; 6],
    sequence: u8,
    started: Instant,
    settings: [u16; SETTING_COUNT],
    feature: [u8; 64],
    battery_level: u8,
    battery: Option<[u8; 64]>,
    pending_stops: u8,
}

const EXPLICIT: u32 = 0x4000_0000;
const STICK_TOUCH: u32 = 0x0110_0000;

// Moonlight bit index -> wired report bit mask. SDL's Start and Back are
// Valve's View and Menu, respectively. Paddle order is R4, L4, R5, L5.
#[rustfmt::skip]
const BUTTONS: [u32; 30] = [
    0x2000, 0x400, 0x1000, 0x800,              // d-pad
    0x40, 0x4000, 0x8000, 0x20,                // Start, Back, L3, R3
    0x80000, 0x200, 0x10000, 0,                // L, R, Steam, unused
    1, 2, 4, 8,                                // ABXY
    0x80, 0x20000, 0x100, 0x40000,             // paddles
    0, 0x10, 0x2000_0000, 0x1000_0000,         // shared click, QAM, grip touch
    0x0100_0000, 0x0010_0000,                  // stick touch
    0x0400_0000, 0x0040_0000,                  // pad clicks
    0x0800_0000, 0x0080_0000,                  // trigger clicks
];

impl Steam {
    fn buttons(&self) -> u32 {
        let s = self.snapshot;
        let explicit = s.buttons & EXPLICIT != 0;
        let mut held = s.buttons & if explicit { 0x3fff_ffff } else { 0x03ff_ffff };
        let mut bits = 0;
        while held != 0 {
            bits |= BUTTONS[held.trailing_zeros() as usize];
            held &= held - 1;
        }
        let click = !explicit && s.buttons & 0x10_0000 != 0;
        for (i, (x, y, trigger)) in [(s.x, s.y, s.lt), (s.rx, s.ry, s.rt)]
            .into_iter()
            .enumerate()
        {
            let mut side = 0;
            if !self.explicit_sticks && x.unsigned_abs().max(y.unsigned_abs()) > 3276 {
                side |= 1;
            }
            let touched = self.pads[i].is_some();
            if touched {
                side |= 2;
            }
            if click && (touched || (i == 1 && self.pads[0].is_none())) {
                side |= 4;
            }
            if !self.explicit_triggers && trigger >= 0xf0 {
                side |= 8;
            }
            bits |= side << (24 - i * 4);
        }
        bits
    }

    fn battery(&mut self, status: BatteryStatus, percent: Option<u8>) {
        let mut data = [0; 64];
        data[0] = 0x43;
        data[1] = match status {
            BatteryStatus::Unknown => 0,
            BatteryStatus::Discharging => 1,
            BatteryStatus::Charging => 2,
            BatteryStatus::Full => 4,
        };
        self.battery_level = if status == BatteryStatus::Full {
            100
        } else {
            percent.unwrap_or(self.battery_level).min(100)
        };
        data[2] = self.battery_level;
        // The SDK supplies state and charge, so use the reference controller's
        // nominal telemetry for the remaining voltage/current/temperature fields.
        data[3..5].copy_from_slice(&(3522 + u16::from(self.battery_level) * 6).to_le_bytes());
        data[5..7].copy_from_slice(&4160u16.to_le_bytes());
        if matches!(status, BatteryStatus::Full | BatteryStatus::Charging) {
            data[7..9].copy_from_slice(&4980u16.to_le_bytes());
            data[9..11].copy_from_slice(&157u16.to_le_bytes());
            data[11..13].copy_from_slice(&239u16.to_le_bytes());
        }
        data[13..15].copy_from_slice(&0x76edu16.to_le_bytes());
        self.battery = Some(data);
    }
}

impl Reports for Steam {
    fn identity(&self) -> Identity {
        Identity {
            vendor: 0x28de,
            product: PRODUCT,
            revision: 0x0307,
            maker: "Valve",
            name: "Steam Controller",
            descriptor: DESCRIPTOR,
            input_id: INPUT,
            length: 54,
        }
    }

    fn apply(&mut self, event: InputEvent) -> io::Result<()> {
        if let Some(s) = self.snapshot.updated(event)? {
            // Once a client has sent explicit bits, a released bit must remain
            // released even with the matching stick or trigger deflected.
            self.explicit_sticks |= s.buttons & (EXPLICIT | 0x0300_0000) != 0;
            self.explicit_triggers |= s.buttons & EXPLICIT != 0;
            self.snapshot = s;
            return Ok(());
        }
        match event {
            InputEvent::GamepadArrival { .. } | InputEvent::GamepadConnected { .. } => {}
            InputEvent::GamepadTouch {
                phase: TouchPhase::CancelAll,
                ..
            } => self.pads.fill(None),
            InputEvent::GamepadTouch {
                contact,
                phase,
                x,
                y,
                ..
            } => {
                // Each surface may send the same pointer ID on the wire.
                // Each pad reports only the first finger until it lifts.
                let point = &mut self.pads[usize::from(contact & SECOND_TOUCHPAD != 0)];
                let active = point.is_some_and(|touch| touch.contact == contact);
                match phase {
                    TouchPhase::Down if point.is_none() || active => {
                        *point = Some(Touch { contact, x, y })
                    }
                    TouchPhase::Move if active => *point = Some(Touch { contact, x, y }),
                    TouchPhase::Up if active => *point = None,
                    _ => {}
                }
            }
            InputEvent::GamepadMotion { sensor, sample, .. } => {
                let (start, scale) = match sensor {
                    MotionSensor::Accelerometer => (0, 9807),
                    MotionSensor::Gyroscope => (3, 1_000_000),
                };
                let [x, y, z] = sample.map(i64::from);
                let axes = [x, -z, y].map(|v| (v * 16384 / scale).clamp(-32768, 32767) as i16);
                self.motion[start..start + 3].copy_from_slice(&axes);
            }
            InputEvent::GamepadBattery {
                status, percent, ..
            } => self.battery(status, percent),
            _ => return Err(io::ErrorKind::Unsupported.into()),
        }
        Ok(())
    }

    fn current(&self) -> [u8; 64] {
        let mut data = [0; 64];
        let s = self.snapshot;
        data[0] = INPUT;
        data[2..6].copy_from_slice(&self.buttons().to_le_bytes());
        let [lt, rt] = [s.lt, s.rt].map(|v| (u32::from(v) * 32767 / 255) as i16);
        for (out, v) in data[6..18]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip([lt, rt, s.x, s.y, s.rx, s.ry])
        {
            out.copy_from_slice(&v.to_le_bytes());
        }
        for (out, pad) in data[18..30]
            .as_chunks_mut::<6>()
            .0
            .iter_mut()
            .zip(self.pads)
        {
            if let Some(Touch { x, y, .. }) = pad {
                out[..2].copy_from_slice(&x.wrapping_sub(32768).to_le_bytes());
                let y = (32768 - i32::from(y)).min(32767) as i16;
                out[2..4].copy_from_slice(&y.to_le_bytes());
                // InputEvent has no pressure, so a touch has binary pressure.
                out[4..6].copy_from_slice(&32767u16.to_le_bytes());
            }
        }
        for (out, v) in data[34..46]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(self.motion)
        {
            out.copy_from_slice(&v.to_le_bytes());
        }
        data[46..48].copy_from_slice(&32767i16.to_le_bytes()); // unit quaternion
        data
    }

    fn edge(&self, before: &[u8; 64], after: &[u8; 64]) -> bool {
        let flags = |d: &[u8; 64]| u32::from_le_bytes(d[2..6].try_into().unwrap());
        let mask = if self.explicit_sticks {
            u32::MAX
        } else {
            !STICK_TOUCH
        };
        (flags(before) ^ flags(after)) & mask != 0
    }

    fn stamp(&mut self, report: &mut [u8; 64]) {
        report[1] = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        report[30..34].copy_from_slice(&(self.started.elapsed().as_micros() as u32).to_le_bytes());
    }

    fn reply(&mut self) -> Option<([u8; 64], usize)> {
        if self.pending_stops != 0 {
            let side = self.pending_stops.trailing_zeros();
            self.pending_stops &= !(1 << side);
            let mut ack = [0; 64];
            ack[..3].copy_from_slice(&[0x44, if side == 0 { 4 } else { 3 }, 2]);
            return Some((ack, 6));
        }
        self.battery.take().map(|data| (data, 15))
    }

    fn feature(&self, id: u8) -> Option<Vec<u8>> {
        (id == 1).then(|| self.feature.to_vec())
    }

    fn set_feature(&mut self, data: &[u8]) -> bool {
        let &[1, command, len, ref rest @ ..] = data else {
            return false;
        };
        if data.len() > 64 || usize::from(len) > rest.len() {
            return false;
        }
        let payload = &rest[..usize::from(len)];
        let mut reply = [0; 64];
        reply[..2].copy_from_slice(&[1, command]);
        let out = &mut reply[3..];
        let size = match command {
            // Steam's mapping, pulse and initialization writes have no data reply.
            0x81 | 0x85 | 0x8f | 0xc1 | 0xdc | 0xe2 => 0,
            0x8e => {
                self.settings = DEFAULTS;
                0
            }
            0x87 => {
                let (writes, tail) = payload.as_chunks::<3>();
                if !tail.is_empty() {
                    return false;
                }
                for &[id, lo, hi] in writes {
                    if let Some(value) = self.settings.get_mut(usize::from(id)) {
                        *value = u16::from_le_bytes([lo, hi]);
                    }
                }
                0
            }
            0x89 | 0x8b | 0x8c => {
                // A zero-length query requests sequential settings. Return at
                // most twenty triples, the capacity of one 64-byte report.
                let count = if payload.is_empty() {
                    20
                } else {
                    payload.len().min(20)
                };
                for (i, record) in out
                    .as_chunks_mut::<3>()
                    .0
                    .iter_mut()
                    .take(count)
                    .enumerate()
                {
                    let id = payload.get(i).copied().unwrap_or(i as u8);
                    let value = match command {
                        0x89 => self.settings.get(usize::from(id)).copied().unwrap_or(0),
                        0x8b => u16::MAX,
                        _ => DEFAULTS.get(usize::from(id)).copied().unwrap_or(0),
                    };
                    record[0] = id;
                    record[1..].copy_from_slice(&value.to_le_bytes());
                }
                count * 3
            }
            0x83 => {
                let attributes = [
                    (1, u32::from(PRODUCT)),
                    (2, 0),
                    (10, 0x68d2_f92e),
                    (4, FIRMWARE),
                    (9, BOARD),
                    (11, 4000),
                ];
                for (record, (tag, value)) in out.as_chunks_mut::<5>().0.iter_mut().zip(attributes)
                {
                    record[0] = tag;
                    record[1..].copy_from_slice(&value.to_le_bytes());
                }
                attributes.len() * 5
            }
            0xae => {
                out[0] = payload.first().copied().unwrap_or(1);
                out[1..13].copy_from_slice(self.serial.as_bytes());
                20
            }
            0xed => usize::from(payload == b"user/wireless_transport\0"), // wired
            0xf2 => {
                out[0] = payload.first().copied().unwrap_or(0);
                match out[0] {
                    0 => {
                        out[1..5].copy_from_slice(&FIRMWARE.to_le_bytes());
                        out[5..9].copy_from_slice(&BOARD.to_le_bytes());
                        out[9..21].fill(b'0');
                        out[25..37].copy_from_slice(self.serial.as_bytes());
                        41
                    }
                    1 => 34,
                    _ => {
                        out[3] = 1;
                        9
                    }
                }
            }
            _ => return false,
        };
        reply[2] = size as u8;
        self.feature = reply;
        true
    }

    fn output(&mut self, data: &[u8]) -> Option<Vec<GamepadEffect>> {
        if data.len() > 64 {
            return None;
        }
        match data {
            [0x80, _, _, _, l0, l1, _, r0, r1, _, ..] if self.rumble => {
                return Some(vec![GamepadEffect::Rumble {
                    low: u16::from_le_bytes([*l0, *l1]),
                    high: u16::from_le_bytes([*r0, *r1]),
                }]);
            }
            [0x81, side @ 0..=1, 0, 0, 0, 0, 0, 0, ..] => self.pending_stops |= 1 << side,
            // The SDK has no finite-duration pulse or haptic script effect.
            // Avoid turning UI clicks into latched motor commands.
            [0x80 | 0x83, ..] if data.len() >= 10 => {}
            [0x81, 0..=1, ..] if data.len() >= 8 => {}
            [0x82 | 0x85 | 0x86, ..] if data.len() >= 4 => {}
            [0x84, ..] if data.len() >= 9 => {}
            [0x87..=0x89, ..] if data.len() == 64 => {}
            _ => return None,
        }
        Some(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(buttons: u32) -> InputEvent {
        InputEvent::GamepadState {
            pad: 0,
            active_mask: 1,
            buttons,
            left_trigger: 255,
            right_trigger: 239,
            left_x: i16::MIN,
            left_y: 10,
            right_x: 42,
            right_y: 3276,
        }
    }

    #[test]
    fn wired_state_preserves_button_positions_and_explicit_releases() {
        let mut pad = create([0; 6], GamepadCapabilities::default());
        let mut before = pad.current();
        assert_eq!(before[0], 0x42);
        pad.apply(state(0x1000 | 0x10 | 0x10000)).unwrap();
        let mut data = pad.current();
        assert_eq!(&data[2..6], &0x0900_00c1u32.to_le_bytes());
        assert_eq!(&data[6..8], &[255, 127]);
        assert_eq!(&data[10..14], &[0, 128, 10, 0]);
        assert!(pad.edge(&before, &data));
        pad.stamp(&mut before);
        pad.stamp(&mut data);
        assert_eq!(data[1], before[1].wrapping_add(1));
        pad.apply(state(EXPLICIT | 0x20 | 0x80000 | 0x2000_0000))
            .unwrap();
        assert_eq!(&pad.current()[2..6], &0x0084_4000u32.to_le_bytes());
        pad.apply(state(0)).unwrap();
        assert_eq!(&pad.current()[2..6], &[0; 4]);
    }

    #[test]
    fn wire_touchpads_keep_equal_finger_ids_independent() {
        use crate::{Packet, decode};
        let mut pad = create([0; 6], GamepadCapabilities::default());
        let touch = |surface: u8, finger: u32, phase: u8, x: f32| {
            let mut packet = [0; 20];
            packet[..4].copy_from_slice(&[0, phase, 0, surface]);
            packet[4..8].copy_from_slice(&finger.to_le_bytes());
            packet[8..12].copy_from_slice(&x.to_le_bytes());
            let Packet::Event(event) = decode(0x55000005, &packet) else {
                panic!("touch rejected")
            };
            event
        };
        let left = touch(0, 1, 1, 0.0);
        let right = touch(1, 1, 1, 1.0);
        assert!(matches!(left, InputEvent::GamepadTouch { contact: 1, .. }));
        assert!(
            matches!(right, InputEvent::GamepadTouch { contact, .. } if contact == SECOND_TOUCHPAD | 1)
        );
        pad.apply(left).unwrap();
        pad.apply(right).unwrap();
        assert_eq!(&pad.current()[18..20], &[0, 128]);
        assert_eq!(&pad.current()[24..26], &[255, 127]);
        pad.apply(touch(1, 0, 1, 0.0)).unwrap();
        pad.apply(touch(1, 0, 2, 0.0)).unwrap();
        pad.apply(touch(0, 1, 2, 0.0)).unwrap();
        assert_eq!(&pad.current()[18..24], &[0; 6]);
        assert_eq!(&pad.current()[24..26], &[255, 127]);
        pad.apply(touch(1, 1, 2, 0.0)).unwrap();
        assert_eq!(&pad.current()[24..30], &[0; 6]);
        for (reserved, surface) in [(0, 2), (1, 0)] {
            let mut packet = [0; 20];
            packet[..4].copy_from_slice(&[0, 1, reserved, surface]);
            assert!(matches!(decode(0x55000005, &packet), Packet::Invalid));
        }
    }

    #[test]
    fn touch_motion_and_battery_are_independent() {
        let mut pad = create([0; 6], GamepadCapabilities::default());
        pad.apply(state(0x10_0000)).unwrap();
        let touch = |phase| InputEvent::GamepadTouch {
            pad: 0,
            contact: 0,
            phase,
            x: 0,
            y: 0,
        };
        pad.apply(touch(TouchPhase::Move)).unwrap();
        assert_eq!(pad.current()[5], 0x09);
        pad.apply(touch(TouchPhase::Down)).unwrap();
        assert_eq!(pad.current()[5], 0x0f);
        assert_eq!(&pad.current()[18..22], &[0, 128, 255, 127]);
        pad.apply(touch(TouchPhase::CancelAll)).unwrap();
        assert_eq!(&pad.current()[18..30], &[0; 12]);
        pad.apply(InputEvent::GamepadMotion {
            pad: 0,
            sensor: MotionSensor::Gyroscope,
            sample: [1_000_000, -1_000_000, i32::MIN],
        })
        .unwrap();
        assert_eq!(&pad.current()[40..46], &[0, 64, 255, 127, 0, 192]);
        pad.apply(InputEvent::GamepadBattery {
            pad: 0,
            status: BatteryStatus::Charging,
            percent: Some(54),
        })
        .unwrap();
        let (battery, len) = pad.reply().unwrap();
        assert_eq!(len, 15);
        assert_eq!(&battery[..3], &[0x43, 2, 54]);
        assert!(pad.reply().is_none());
    }

    #[test]
    fn feature_handshake_is_bounded_and_per_controller() {
        let mut one = create([1; 6], GamepadCapabilities::default());
        let mut two = create([2; 6], GamepadCapabilities::default());
        assert!(one.set_feature(&[1, 0x83, 0]));
        assert_eq!(
            &one.feature(1).unwrap()[..8],
            &[1, 0x83, 30, 1, 2, 0x13, 0, 0]
        );
        assert!(one.set_feature(&[1, 0xae, 1, 1]));
        assert!(two.set_feature(&[1, 0xae, 1, 1]));
        let serial = one.feature(1).unwrap();
        assert_ne!(serial, two.feature(1).unwrap());
        assert!(one.set_feature(&[1, 0xf2, 1, 0]));
        assert_eq!(&one.feature(1).unwrap()[28..40], &serial[4..16]);
        assert!(one.set_feature(&[1, 0x87, 3, 48, 3, 0]));
        assert!(!one.set_feature(&[1, 0x87, 4, 48, 0, 0]));
        assert!(one.set_feature(&[1, 0x89, 1, 48]));
        assert!(two.set_feature(&[1, 0x89, 1, 48]));
        assert_eq!(&one.feature(1).unwrap()[..6], &[1, 0x89, 3, 48, 3, 0]);
        assert_eq!(two.feature(1).unwrap()[4], 0);
        assert!(one.set_feature(&[1, 0x89, 0]));
        assert_eq!(one.feature(1).unwrap()[2], 60);
    }

    #[test]
    fn rumble_speeds_and_stop_acknowledgements() {
        let data = [0x80, 1, 0, 0, 0x34, 0x12, 0, 0xcd, 0xab, 0];
        let mut pad = create([0; 6], GamepadCapabilities::default());
        assert_eq!(pad.output(&data), Some(vec![]));
        let mut pad = create(
            [0; 6],
            GamepadCapabilities {
                rumble: true,
                ..Default::default()
            },
        );
        assert!(pad.output(&data[..9]).is_none());
        assert_eq!(
            pad.output(&data),
            Some(vec![GamepadEffect::Rumble {
                low: 0x1234,
                high: 0xabcd
            }])
        );
        assert_eq!(
            pad.output(&[0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Some(vec![GamepadEffect::Rumble { low: 0, high: 0 }])
        );
        for (side, tag) in [(1, 3), (0, 4)] {
            assert_eq!(pad.output(&[0x81, side, 0, 0, 0, 0, 0, 0]), Some(vec![]));
            let (ack, len) = pad.reply().unwrap();
            assert_eq!(&ack[..len], &[0x44, tag, 2, 0, 0, 0]);
        }
    }
}
