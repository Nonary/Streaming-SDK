//! Normalize whole Moonlight reports and individual SDK HID controls to
//! the same snapshot before handing them to a controller backend.
use std::io;
use vibeshine_sdk::stream::InputEvent;

// Moonlight bit and Linux evdev key, indexed by one-based SDK usage.
pub const BUTTONS: &[(u32, u16)] = &[
    (0x1000, 0x130),
    (0x2000, 0x131),
    (0x4000, 0x133),
    (0x8000, 0x134),
    (0x100, 0x136),
    (0x200, 0x137),
    (0x20, 0x13a),
    (0x10, 0x13b),
    (0x400, 0x13c),
    (0x40, 0x13d),
    (0x80, 0x13e),
];

#[derive(Clone, Copy, Default)]
pub struct Snapshot {
    pub buttons: u32,
    pub lt: u8,
    pub rt: u8,
    pub x: i16,
    pub y: i16,
    pub rx: i16,
    pub ry: i16,
}

impl Snapshot {
    #[cfg(target_os = "linux")]
    pub fn hat(self) -> (i32, i32) {
        (
            i32::from(self.buttons & 8 != 0) - i32::from(self.buttons & 4 != 0),
            i32::from(self.buttons & 2 != 0) - i32::from(self.buttons & 1 != 0),
        )
    }

    pub fn updated(mut self, event: InputEvent) -> io::Result<Option<Self>> {
        match event {
            InputEvent::GamepadState {
                buttons,
                left_trigger,
                right_trigger,
                left_x,
                left_y,
                right_x,
                right_y,
                ..
            } => {
                self = Snapshot {
                    buttons,
                    lt: left_trigger,
                    rt: right_trigger,
                    x: left_x,
                    y: left_y,
                    rx: right_x,
                    ry: right_y,
                };
            }
            InputEvent::GamepadButton { usage, pressed, .. } => {
                let (bit, _) = BUTTONS
                    .get(usize::from(usage).wrapping_sub(1))
                    .ok_or(io::ErrorKind::Unsupported)?;
                self.buttons = (self.buttons & !bit) | if pressed { *bit } else { 0 };
            }
            InputEvent::GamepadAxis { usage, value, .. } => {
                let trigger = || ((i32::from(value) + 32768) * 255 / 65535) as u8;
                match usage {
                    0x30 => self.x = value,
                    0x31 => self.y = (-i32::from(value)).min(32767) as i16,
                    0x32 => self.lt = trigger(),
                    0x33 => self.rx = value,
                    0x34 => self.ry = (-i32::from(value)).min(32767) as i16,
                    0x35 => self.rt = trigger(),
                    _ => return Err(io::ErrorKind::Unsupported.into()),
                }
            }
            _ => return Ok(None),
        }
        Ok(Some(self))
    }
}
