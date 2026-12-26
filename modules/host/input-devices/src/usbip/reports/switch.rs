// Copyright (c) 2026 Chase Payne
// SPDX-License-Identifier: MIT

//! Wired Pro Controller protocol adapted from libvirtualgamepad 5a3e4d2,
//! driver/src/switch_pro.{h,cpp}, including its HD rumble amplitude table.

use super::{Identity, Reports};
use crate::snapshot::Snapshot;
use std::{collections::VecDeque, io};
use vibeshine_sdk::stream::{
    BatteryStatus, GamepadCapabilities, GamepadEffect, InputEvent, MotionSensor,
};

// Vendor reports use 63 bytes plus the report ID in both directions.
#[rustfmt::skip]
const DESCRIPTOR: &[u8] = &[
    0x05, 0x01, 0x09, 0x05, 0xa1, 0x01, // Generic Desktop, Game Pad
    0x06, 0x01, 0xff, 0x15, 0x00, 0x26, 0xff, 0x00, // vendor page, logical range 0..255
    0x75, 0x08, 0x95, 0x3f,
    0x85, 0x21, 0x09, 0x21, 0x81, 0x02, // subcommand reply
    0x85, 0x30, 0x09, 0x30, 0x81, 0x02, // controller state
    0x85, 0x81, 0x09, 0x81, 0x81, 0x02, // USB reply
    0x85, 0x01, 0x09, 0x01, 0x91, 0x02, // rumble and subcommand
    0x85, 0x10, 0x09, 0x10, 0x91, 0x02, // rumble
    0x85, 0x80, 0x09, 0x80, 0x91, 0x02, // USB command
    0xc0,
];

const MAX_REPLIES: usize = 16;
const CENTER: u16 = 2048;
const RANGE: u16 = 1400;
const ACCEL: i16 = 16384;
const GYRO: i16 = 13371;

const AMPLITUDE: [u16; 101] = [
    0, 514, 775, 921, 1096, 1303, 1550, 1843, 2192, 2606, 3100, 3686, 4383, 5213, 6199, 7372, 7698,
    8039, 8395, 8767, 9155, 9560, 9984, 10426, 10887, 11369, 11873, 12398, 12947, 13520, 14119,
    14744, 15067, 15397, 15734, 16079, 16431, 16790, 17158, 17534, 17918, 18310, 18711, 19121,
    19540, 19967, 20405, 20851, 21308, 21775, 22251, 22739, 23236, 23745, 24265, 24797, 25340,
    25894, 26462, 27041, 27633, 28238, 28856, 29488, 30134, 30794, 31468, 32157, 32861, 33581,
    34316, 35068, 35836, 36620, 37422, 38242, 39079, 39935, 40809, 41703, 42616, 43549, 44503,
    45477, 46473, 47491, 48531, 49593, 50679, 51789, 52923, 54082, 55266, 56476, 57713, 58977,
    60268, 61588, 62936, 64315, 65535,
];

// Keep both frequency bands. SDL can encode the same pair on both sides.
fn rumble(data: &[u8]) -> (u16, u16) {
    let level = |index: u8| AMPLITUDE[usize::from(index.min(100))];
    let low = |c: u8, d: u8| ((d & 0x7f) * 2 + (c >> 7)).saturating_sub(128);
    (
        level(low(data[4], data[5]).max(low(data[8], data[9]))),
        level(data[3].max(data[7]) >> 1),
    )
}

fn packed(x: u16, y: u16) -> [u8; 3] {
    [x as u8, ((x >> 8) | (y << 4)) as u8, (y >> 4) as u8]
}

fn stick(x: i16, y: i16) -> [u8; 3] {
    // The stream and Pro Controller both use positive-up.
    let scale = |axis| (i32::from(CENTER) + i32::from(axis) * i32::from(RANGE) / 32767) as u16;
    packed(scale(x), scale(y))
}

// Handle split and overlapping SPI reads. Erased user data selects factory calibration.
fn read_spi(start: u32, dest: &mut [u8]) {
    for (i, byte) in dest.iter_mut().enumerate() {
        let address = start.saturating_add(i as u32);
        *byte = match address {
            0x6020..=0x6025 | 0x602c..=0x6031 => 0, // IMU offsets
            0x6026..=0x602b => ACCEL.to_le_bytes()[address as usize % 2],
            0x6032..=0x6037 => GYRO.to_le_bytes()[address as usize % 2],
            0x603d..=0x604e => {
                // Left stick stores above, center, below. Right stores center, below, above.
                let offset = (address - 0x603d) as usize;
                let value = [RANGE, CENTER, RANGE, CENTER, RANGE, RANGE][offset / 3];
                packed(value, value)[offset % 3]
            }
            0x6050..=0x6052 => 0x20,
            0x6053..=0x6055 => 0xe6,
            _ => 0xff,
        };
    }
}

struct Switch {
    address: [u8; 6],
    state: Snapshot,
    battery: u8,
    timer: u8,
    lights: u8,
    imu: bool,
    sample: [i16; 6],
    vibration: bool,
    rumbling: bool,
    caps: GamepadCapabilities,
    replies: VecDeque<[u8; 64]>,
}

pub(super) fn create(address: [u8; 6], caps: GamepadCapabilities) -> Box<dyn Reports> {
    Box::new(Switch {
        address,
        state: Snapshot::default(),
        battery: 0x81,
        timer: 0,
        lights: 1,
        imu: false,
        sample: [0, 0, ACCEL / 4, 0, 0, 0],
        vibration: true,
        rumbling: false,
        caps,
        replies: VecDeque::new(),
    })
}

impl Switch {
    fn motion(&mut self, sensor: MotionSensor, sample: [i32; 3]) {
        // Convert SDL coordinates to the sensor frame and invert factory scaling.
        let [x, y, z] = sample.map(i64::from);
        let (offset, scale, divisor) = match sensor {
            MotionSensor::Accelerometer => (0, ACCEL / 4, 9807),
            MotionSensor::Gyroscope => (3, GYRO, 936000),
        };
        for (axis, value) in [-z, -x, y].into_iter().enumerate() {
            let raw = value * i64::from(scale) / divisor;
            self.sample[offset + axis] = raw.clamp(i16::MIN.into(), i16::MAX.into()) as i16;
        }
    }

    fn subcommand(&mut self, cmd: u8, args: &[u8]) -> Option<[u8; 64]> {
        let mut reply = [0; 64];
        reply[0] = 0x21;
        reply[13] = 0x80;
        reply[14] = cmd;
        match cmd {
            0x02 => {
                reply[13] = 0x82;
                reply[15..19].copy_from_slice(&[4, 0x21, 3, 2]);
                // USB status uses the little-endian bus address. Device info uses network order.
                reply[19..25].copy_from_slice(&self.address);
                reply[19..25].reverse();
                reply[25..27].copy_from_slice(&[1, 1]);
            }
            0x10 => {
                let header = args.first_chunk::<5>()?;
                let start = u32::from_le_bytes(header[..4].try_into().ok()?);
                reply[13] = 0x90;
                reply[15..20].copy_from_slice(header);
                read_spi(start, reply.get_mut(20..20 + usize::from(header[4]))?);
            }
            0x30 => self.lights = *args.first()?,
            0x31 => {
                reply[13] = 0xb0;
                reply[15] = self.lights;
            }
            0x40 => self.imu = *args.first()? != 0,
            0x48 => self.vibration = *args.first()? != 0,
            // The regular interrupt stream already sends full mode (0x30).
            // Mode selection, shipment state and home LED need only an ACK.
            _ => {}
        }
        Some(reply)
    }
}

impl Reports for Switch {
    fn identity(&self) -> Identity {
        Identity {
            vendor: 0x057e,
            product: 0x2009,
            revision: 0x0200,
            maker: "Nintendo Co., Ltd.",
            name: "Pro Controller",
            descriptor: DESCRIPTOR,
            input_id: 0x30,
            length: 64,
        }
    }

    fn apply(&mut self, event: InputEvent) -> io::Result<()> {
        if let Some(state) = self.state.updated(event)? {
            self.state = state;
            return Ok(());
        }
        match event {
            InputEvent::GamepadArrival { .. } | InputEvent::GamepadConnected { .. } => {}
            InputEvent::GamepadMotion { sensor, sample, .. } => self.motion(sensor, sample),
            InputEvent::GamepadBattery {
                status, percent, ..
            } => {
                let level = percent.map_or(self.battery & 0xe0, |n| n.min(100).div_ceil(25) * 0x20);
                self.battery = level
                    | match status {
                        BatteryStatus::Charging => 0x11,
                        BatteryStatus::Full => 1,
                        _ => 0,
                    };
            }
            _ => return Err(io::ErrorKind::Unsupported.into()),
        }
        Ok(())
    }

    fn current(&self) -> [u8; 64] {
        let mut report = [0; 64];
        report[0] = 0x30;
        report[2] = self.battery;
        let s = self.state;
        let bit = |mask: u32, value| if s.buttons & mask != 0 { value } else { 0 };
        // Match physical positions. South maps to B, east to A, west to Y, north to X.
        report[3] = bit(0x1000, 4)
            | bit(0x2000, 8)
            | bit(0x4000, 1)
            | bit(0x8000, 2)
            | bit(0x200, 0x40)
            | (u8::from(s.rt > 0) << 7);
        report[4] = bit(0x20, 1)
            | bit(0x10, 2)
            | bit(0x80, 4)
            | bit(0x40, 8)
            | bit(0x400, 0x10)
            | bit(0x30_0000, 0x20);
        report[5] = bit(2, 1)
            | bit(1, 2)
            | bit(8, 4)
            | bit(4, 8)
            | bit(0x100, 0x40)
            | (u8::from(s.lt > 0) << 7);
        report[6..9].copy_from_slice(&stick(s.x, s.y));
        report[9..12].copy_from_slice(&stick(s.rx, s.ry));
        report[12] = 0x0c;
        if self.imu {
            // The stream supplies one sample at a time. Repeat it for all three slots.
            for (pair, value) in report[13..49]
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(self.sample.into_iter().cycle())
            {
                *pair = value.to_le_bytes();
            }
        }
        report
    }

    fn edge(&self, before: &[u8; 64], after: &[u8; 64]) -> bool {
        before[3..6] != after[3..6]
    }

    fn stamp(&mut self, report: &mut [u8; 64]) {
        self.timer = self.timer.wrapping_add(1);
        report[1] = self.timer;
    }

    fn reply(&mut self) -> Option<([u8; 64], usize)> {
        let mut reply = self.replies.pop_front()?;
        if reply[0] == 0x21 {
            // Hosts also consume buttons and sticks from command replies.
            reply[2..13].copy_from_slice(&self.current()[2..13]);
            self.stamp(&mut reply);
        }
        Some((reply, 64))
    }

    fn output(&mut self, data: &[u8]) -> Option<Vec<GamepadEffect>> {
        if data.len() > 64 {
            return None;
        }
        match data {
            [0x80, command, ..] => {
                if !(1..=4).contains(command) {
                    // Timeout disable (0x05) is acknowledged by silence.
                    return Some(Vec::new());
                }
                if self.replies.len() >= MAX_REPLIES {
                    return None;
                }
                let mut reply = [0; 64];
                reply[0] = 0x81;
                reply[1] = *command;
                if *command == 1 {
                    reply[3] = 3;
                    reply[4..10].copy_from_slice(&self.address);
                }
                self.replies.push_back(reply);
                return Some(Vec::new());
            }
            [0x01, ..] if self.replies.len() < MAX_REPLIES => {
                let reply = self.subcommand(*data.get(10)?, &data[11..])?;
                self.replies.push_back(reply);
            }
            [0x10, ..] if data.len() >= 10 => {}
            _ => return None,
        }
        let mut effects = Vec::new();
        if self.caps.rumble {
            let (low, high) = if self.vibration { rumble(data) } else { (0, 0) };
            let active = low != 0 || high != 0;
            if active || self.rumbling {
                effects.push(GamepadEffect::Rumble { low, high });
            }
            self.rumbling = active;
        }
        Some(effects)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn controller() -> Box<dyn Reports> {
        create(
            [6, 5, 4, 3, 2, 1],
            GamepadCapabilities {
                rumble: true,
                accelerometer: true,
                gyroscope: true,
                ..Default::default()
            },
        )
    }

    fn command(cmd: u8, args: &[u8]) -> Vec<u8> {
        let mut data = vec![0x01, 0, 0, 1, 0x40, 0x40, 0, 1, 0x40, 0x40, cmd];
        data.extend_from_slice(args);
        data
    }

    #[test]
    fn usb_handshake_and_subcommands_share_identity_and_preserve_order() {
        let mut pad = controller();
        let id = pad.identity();
        assert_eq!((id.vendor, id.product), (0x057e, 0x2009));
        for cmd in [1, 2, 3, 2, 4, 5] {
            assert_eq!(pad.output(&[0x80, cmd]), Some(vec![]));
        }
        assert_eq!(pad.output(&command(2, &[])), Some(vec![]));
        assert_eq!(pad.output(&command(3, &[0x30])), Some(vec![]));
        let (status, size) = pad.reply().unwrap();
        assert_eq!(size, 64);
        assert_eq!(&status[..10], &[0x81, 1, 0, 3, 6, 5, 4, 3, 2, 1]);
        for cmd in [2, 3, 2, 4] {
            assert_eq!(&pad.reply().unwrap().0[..2], &[0x81, cmd]);
        }
        let info = pad.reply().unwrap().0;
        assert_eq!(info[0], 0x21);
        assert_eq!(&info[13..19], &[0x82, 2, 4, 0x21, 3, 2]);
        assert_eq!(&info[19..25], &[1, 2, 3, 4, 5, 6]);
        let mode = pad.reply().unwrap().0;
        assert_eq!(&mode[13..15], &[0x80, 3]);
        assert_eq!(mode[1], info[1].wrapping_add(1));
        assert!(pad.reply().is_none());
        assert_eq!(pad.current()[0], 0x30);
    }

    #[test]
    fn state_and_individual_controls_match_factory_stick_calibration() {
        let mut pad = controller();
        pad.output(&command(0x10, &[0x3d, 0x60, 0, 0, 18])).unwrap();
        let spi = pad.reply().unwrap().0;
        assert_eq!(&spi[13..20], &[0x90, 0x10, 0x3d, 0x60, 0, 0, 18]);
        assert_eq!(&spi[20..26], &[0x78, 0x85, 0x57, 0, 8, 0x80]);
        let idle = pad.current();
        assert_eq!(&idle[6..9], &spi[23..26]);
        assert_eq!(&idle[9..12], &spi[29..32]);
        pad.apply(InputEvent::GamepadState {
            pad: 0,
            active_mask: 1,
            buttons: 0x20_1511, // capture, south, home, L, plus, up
            left_trigger: 0,
            right_trigger: 1,
            left_x: i16::MIN,
            left_y: i16::MAX,
            right_x: 0,
            right_y: 0,
        })
        .unwrap();
        let pressed = pad.current();
        assert_eq!(&pressed[3..6], &[0x84, 0x32, 0x42]);
        assert_eq!(&pressed[6..9], &[0x88, 0x82, 0xd7]);
        assert!(pad.edge(&idle, &pressed));
        pad.apply(InputEvent::GamepadAxis {
            pad: 0,
            usage: 0x34,
            value: i16::MIN,
        })
        .unwrap();
        assert!(!pad.edge(&pressed, &pad.current()));
        assert_eq!(&pad.current()[9..12], &[0, 0x88, 0xd7]);
        pad.apply(InputEvent::GamepadButton {
            pad: 0,
            usage: 1,
            pressed: false,
        })
        .unwrap();
        assert_eq!(pad.current()[3], 0x80);
    }

    #[test]
    fn motion_requires_enable_and_uses_factory_scaling_and_axes() {
        let mut pad = controller();
        pad.apply(InputEvent::GamepadMotion {
            pad: 0,
            sensor: MotionSensor::Accelerometer,
            sample: [9807, 0, i32::MIN],
        })
        .unwrap();
        pad.apply(InputEvent::GamepadMotion {
            pad: 0,
            sensor: MotionSensor::Gyroscope,
            sample: [0, 936000, 0],
        })
        .unwrap();
        pad.apply(InputEvent::GamepadBattery {
            pad: 0,
            status: BatteryStatus::Charging,
            percent: Some(26),
        })
        .unwrap();
        assert_eq!(&pad.current()[13..49], &[0; 36]);
        pad.output(&command(0x40, &[1])).unwrap();
        let input = pad.current();
        assert_eq!(input[2], 0x51);
        assert_eq!(&pad.reply().unwrap().0[2..13], &input[2..13]);
        for sample in input[13..49].as_chunks::<12>().0 {
            assert_eq!(sample, &[0xff, 0x7f, 0, 0xf0, 0, 0, 0, 0, 0, 0, 0x3b, 0x34]);
        }
        pad.output(&command(0x10, &[0x31, 0x60, 0, 0, 3])).unwrap();
        assert_eq!(&pad.reply().unwrap().0[20..23], &[0, 0x3b, 0x34]);
        pad.output(&command(0x10, &[0x10, 0x80, 0, 0, 2])).unwrap();
        assert_eq!(&pad.reply().unwrap().0[20..22], &[0xff, 0xff]);
    }

    #[test]
    fn rumble_decodes_each_band_and_stops_on_disable() {
        let mut pad = controller();
        let data = [0x10, 0, 0, 200, 0, 0x40, 0, 0, 0x80, 0x40];
        assert_eq!(
            pad.output(&data),
            Some(vec![GamepadEffect::Rumble {
                low: 514,
                high: 65535
            }])
        );
        assert_eq!(
            pad.output(&command(0x48, &[0])),
            Some(vec![GamepadEffect::Rumble { low: 0, high: 0 }])
        );
        assert_eq!(pad.output(&data), Some(vec![]));
        let mut quiet = create([0; 6], GamepadCapabilities::default());
        assert_eq!(quiet.output(&data), Some(vec![]));
    }

    #[test]
    fn invalid_and_unqueueable_commands_have_no_side_effects() {
        let mut pad = controller();
        assert!(pad.output(&[0x01; 10]).is_none());
        assert!(pad.output(&[0x10; 9]).is_none());
        assert!(pad.output(&command(0x10, &[0; 4])).is_none());
        assert!(pad.output(&command(0x10, &[0, 0, 0, 0, 45])).is_none());
        assert!(pad.output(&command(0x40, &[])).is_none());
        assert!(pad.reply().is_none());
        for _ in 0..MAX_REPLIES {
            pad.output(&[0x80, 2]).unwrap();
        }
        assert!(pad.output(&command(0x30, &[7])).is_none());
        for _ in 0..MAX_REPLIES {
            pad.reply().unwrap();
        }
        pad.output(&command(0x31, &[])).unwrap();
        assert_eq!(&pad.reply().unwrap().0[13..16], &[0xb0, 0x31, 1]);
    }
}
