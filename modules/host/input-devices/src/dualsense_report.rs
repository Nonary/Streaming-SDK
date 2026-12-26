//! Portable USB DualSense HID reports for one virtual controller.
//! Transport owners handle connection lifetime, routing, and USB framing.
pub use super::dualsense_usb::{DESCRIPTOR, accepts_sensor_command};
use super::{dualsense_usb as usb, snapshot::Snapshot};
use std::{io, time::Instant};
use vibeshine_sdk::stream::{
    BatteryStatus, GamepadCapabilities, GamepadEffect, InputEvent, MotionSensor, TouchPhase,
};

/// Each device needs its own state, touch contacts and sequence counter.
pub struct DualSenseReport {
    pub(super) address: [u8; 6],
    pub(super) caps: GamepadCapabilities,
    snapshot: Snapshot,
    report: [u8; 64],
    contacts: [Option<u32>; 2],
    next_touch_id: u8,
    started: Instant,
}

impl DualSenseReport {
    /// Address bytes follow the order in USB feature report 0x09.
    pub fn new(address: [u8; 6], caps: GamepadCapabilities) -> Self {
        let now = Instant::now();
        let mut report = [0; 64];
        report[0] = 1;
        report[1..5].fill(128);
        report[8] = 8;
        report[22..24].copy_from_slice(&8192i16.to_le_bytes());
        report[33] = 0x80;
        report[37] = 0x80;
        report[53] = 0x2a;
        report[54] = 0x0c;
        Self {
            snapshot: Snapshot::default(),
            address,
            caps,
            report,
            contacts: [None; 2],
            next_touch_id: 0,
            started: now,
        }
    }

    /// Update the device before the next interrupt read. The owner must route
    /// only events for this slot and handle disconnects in the active mask.
    /// Device metadata is supplied at construction.
    pub fn apply(&mut self, event: InputEvent) -> io::Result<()> {
        if let Some(state) = self.snapshot.updated(event)? {
            self.state(state);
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
            } => {
                self.touch(contact, phase, x, y);
            }
            InputEvent::GamepadMotion { sensor, sample, .. } => self.motion(sensor, sample),
            InputEvent::GamepadBattery {
                status, percent, ..
            } => {
                self.battery(status, percent);
            }
            _ => return Err(io::ErrorKind::Unsupported.into()),
        }
        Ok(())
    }

    // Peeking must not advance the device sequence number or clock.
    pub(super) fn current(&self) -> [u8; 64] {
        self.report
    }

    /// Return the next input report including its report ID.
    pub fn input(&mut self) -> [u8; 64] {
        self.input_at(Instant::now())
    }

    pub(super) fn input_at(&mut self, now: Instant) -> [u8; 64] {
        self.report[7] = self.report[7].wrapping_add(1);
        let timestamp = (now.duration_since(self.started).as_nanos() / 333) as u32;
        self.report[28..32].copy_from_slice(&timestamp.to_le_bytes());
        self.report
    }

    /// Return the complete HID feature report (including the ID), if known.
    pub fn feature(&self, id: u8) -> Option<Vec<u8>> {
        let mut data = [0; 64];
        let size = usb::get_feature(id, self.address, &mut data);
        (size > 0).then(|| data[..size].to_vec())
    }

    /// Translate a USB HID output report, including its ID, to client effects.
    /// Unknown and truncated reports produce no feedback.
    pub fn output(&self, report: &[u8]) -> Vec<GamepadEffect> {
        let mut effects = Vec::new();
        output(report, self.caps, &mut effects);
        effects
    }

    pub(super) fn state(&mut self, state: Snapshot) {
        self.snapshot = state;
        self.report[1] = stick(i32::from(state.x));
        self.report[2] = stick(-i32::from(state.y));
        self.report[3] = stick(i32::from(state.rx));
        self.report[4] = stick(-i32::from(state.ry));
        self.report[5] = state.lt;
        self.report[6] = state.rt;
        let (x, y) = state.hat();
        self.report[8] = match (x, y) {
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
        self.report[9] = u8::from(state.lt != 0) << 2 | u8::from(state.rt != 0) << 3;
        self.report[10] = 0;
        for (mask, index, flag) in [
            (0x4000, 8, 0x10),
            (0x1000, 8, 0x20),
            (0x2000, 8, 0x40),
            (0x8000, 8, 0x80),
            (0x100, 9, 1),
            (0x200, 9, 2),
            (0x20, 9, 0x10),
            (0x10, 9, 0x20),
            (0x40, 9, 0x40),
            (0x80, 9, 0x80),
            (0x400, 10, 1),
            (0x100000, 10, 2),
            (0x200000, 10, 4),
        ] {
            if state.buttons & mask != 0 {
                self.report[index] |= flag;
            }
        }
    }

    pub(super) fn touch(&mut self, contact: u32, phase: TouchPhase, x: u16, y: u16) -> bool {
        let existing = self
            .contacts
            .iter()
            .position(|&entry| entry == Some(contact));
        match phase {
            TouchPhase::CancelAll => {
                self.contacts = [None; 2];
                self.report[33] |= 0x80;
                self.report[37] |= 0x80;
            }
            TouchPhase::Up => {
                if let Some(index) = existing {
                    self.contacts[index] = None;
                    self.report[33 + 4 * index] |= 0x80;
                }
            }
            TouchPhase::Down | TouchPhase::Move => {
                let index = existing.or_else(|| {
                    if phase == TouchPhase::Down {
                        self.contacts.iter().position(Option::is_none)
                    } else {
                        None
                    }
                });
                let Some(index) = index else { return false };
                let offset = 33 + 4 * index;
                if existing.is_none() {
                    self.contacts[index] = Some(contact);
                    self.report[offset] = self.next_touch_id;
                    self.next_touch_id = (self.next_touch_id + 1) & 0x7f;
                }
                let x = u32::from(x) * 1919 / 65535;
                let y = u32::from(y) * 1079 / 65535;
                self.report[offset + 1] = x as u8;
                self.report[offset + 2] = ((x >> 8) | (y << 4)) as u8;
                self.report[offset + 3] = (y >> 4) as u8;
            }
        }
        true
    }

    pub(super) fn motion(&mut self, sensor: MotionSensor, sample: [i32; 3]) {
        let (offset, scale) = match sensor {
            MotionSensor::Accelerometer => (22, 8192.0 / 9806.65),
            MotionSensor::Gyroscope => (16, 16.0 / 1000.0),
        };
        for (field, sample) in self.report[offset..offset + 6]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(sample)
        {
            let raw = (f64::from(sample) * scale).round() as i16;
            field.copy_from_slice(&raw.to_le_bytes());
        }
    }

    pub(super) fn battery(&mut self, status: BatteryStatus, percent: Option<u8>) -> bool {
        let state = match status {
            BatteryStatus::Unknown => return false,
            BatteryStatus::Discharging => 0,
            BatteryStatus::Charging => 1,
            BatteryStatus::Full => 2,
        };
        let charge = percent.unwrap_or(100).min(100) / 10;
        self.report[53] = (state << 4) | charge;
        true
    }
}

pub(super) fn output(report: &[u8], caps: GamepadCapabilities, out: &mut Vec<GamepadEffect>) {
    if report.len() < 48 || report[0] != 2 {
        return;
    }
    let flags = report[1];
    if caps.rumble && (flags & 1 != 0 || report[39] & 4 != 0) {
        out.push(GamepadEffect::Rumble {
            low: u16::from(report[4]) * 257,
            high: u16::from(report[3]) * 257,
        });
    } else if caps.rumble && flags == 0 && report[2] == 0 && report[39] == 0 {
        out.push(GamepadEffect::Rumble { low: 0, high: 0 });
    }
    if flags & 0x0c != 0 {
        out.push(GamepadEffect::AdaptiveTriggers {
            left: (flags & 8 != 0).then(|| report[22..33].try_into().unwrap()),
            right: (flags & 4 != 0).then(|| report[11..22].try_into().unwrap()),
        });
    }
    if caps.rgb && report[2] & 4 != 0 {
        out.push(GamepadEffect::Lightbar(report[45..48].try_into().unwrap()));
    }
}

fn stick(sample: i32) -> u8 {
    ((sample.clamp(-32768, 32767) + 32768) >> 8) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_and_incremental_controls_preserve_other_fields() {
        let mut pad = DualSenseReport::new([0; 6], GamepadCapabilities::default());
        let idle = pad.input();
        assert_eq!(&idle[..9], &[1, 128, 128, 128, 128, 0, 0, 1, 8]);
        pad.apply(InputEvent::GamepadState {
            pad: 0,
            active_mask: 1,
            buttons: 0x1009, // A and diagonal up-right
            left_trigger: 32,
            right_trigger: 0,
            left_x: i16::MIN,
            left_y: i16::MAX,
            right_x: i16::MAX,
            right_y: i16::MIN,
        })
        .unwrap();
        assert_eq!(&pad.input()[..10], &[1, 0, 0, 255, 255, 32, 0, 2, 0x21, 4]);
        pad.apply(InputEvent::GamepadButton {
            pad: 0,
            usage: 1,
            pressed: false,
        })
        .unwrap();
        pad.apply(InputEvent::GamepadAxis {
            pad: 0,
            usage: 0x35,
            value: i16::MAX,
        })
        .unwrap();
        assert_eq!(
            pad.apply(InputEvent::GamepadButton {
                pad: 0,
                usage: 0,
                pressed: true
            })
            .unwrap_err()
            .kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(&pad.input()[..10], &[1, 0, 0, 255, 255, 32, 255, 3, 1, 12]);
    }

    #[test]
    fn motion_battery_and_touch_are_device_local() {
        let mut pad = DualSenseReport::new([1; 6], GamepadCapabilities::default());
        let mut other = DualSenseReport::new([2; 6], GamepadCapabilities::default());
        let touch = |contact, phase| InputEvent::GamepadTouch {
            pad: 0,
            contact,
            phase,
            x: u16::MAX,
            y: u16::MAX,
        };
        pad.apply(touch(1, TouchPhase::Down)).unwrap();
        pad.apply(touch(2, TouchPhase::Down)).unwrap();
        pad.apply(touch(3, TouchPhase::Down)).unwrap();
        pad.apply(InputEvent::GamepadMotion {
            pad: 0,
            sensor: MotionSensor::Gyroscope,
            sample: [1000, -1000, 0],
        })
        .unwrap();
        pad.apply(InputEvent::GamepadBattery {
            pad: 0,
            status: BatteryStatus::Charging,
            percent: Some(30),
        })
        .unwrap();
        let state = pad.input();
        assert_eq!(&state[33..41], &[0, 0x7f, 0x77, 0x43, 1, 0x7f, 0x77, 0x43]);
        assert_eq!(&state[16..22], &[16, 0, 240, 255, 0, 0]);
        assert_eq!(state[53], 0x13);
        assert_eq!(other.input()[33], 0x80);
        pad.apply(touch(1, TouchPhase::CancelAll)).unwrap();
        let state = pad.input();
        assert_eq!((state[33], state[37]), (0x80, 0x81));
    }

    #[test]
    fn feature_and_output_reports_validate_the_id_and_size() {
        let address = [1, 2, 3, 4, 5, 6];
        let pad = DualSenseReport::new(address, GamepadCapabilities::default());
        assert_eq!(&pad.feature(9).unwrap()[1..7], &address);
        assert_eq!(pad.feature(5).unwrap().len(), 41);
        assert_eq!(pad.feature(0x20).unwrap().len(), 64);
        assert!(pad.feature(0xff).is_none());
        assert!(pad.output(&[2; 47]).is_empty());
        assert!(pad.output(&[1; 48]).is_empty());
        let mut rumble = [0; 48];
        rumble[..5].copy_from_slice(&[2, 1, 0, 1, 1]);
        assert!(pad.output(&rumble).is_empty());
    }

    #[test]
    fn dualsense_usb_hid_report_separates_rumble_and_each_trigger() {
        let caps = GamepadCapabilities {
            rumble: true,
            rgb: true,
            ..Default::default()
        };
        let mut report = [0; 64];
        report[..5].copy_from_slice(&[2, 5, 4, 1, 128]);
        report[11..14].copy_from_slice(&[0x26, 0x11, 0x22]);
        report[22] = 0x21; // Left trigger is absent from the validity mask.
        report[45..48].copy_from_slice(&[2, 3, 4]);
        let effects = DualSenseReport::new([0; 6], caps).output(&report);
        let mut right = [0; 11];
        right[..3].copy_from_slice(&[0x26, 0x11, 0x22]);
        assert_eq!(
            effects,
            [
                GamepadEffect::Rumble {
                    low: 32896,
                    high: 257
                },
                GamepadEffect::AdaptiveTriggers {
                    left: None,
                    right: Some(right)
                },
                GamepadEffect::Lightbar([2, 3, 4]),
            ]
        );
    }
}
