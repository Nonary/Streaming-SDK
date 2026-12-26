//! Emulate a wired DualSense from ordinary SDK controller events.
//! The application retains control over authorization and the USB/IP transport.
use crate::dualsense_report::{DESCRIPTOR, DualSenseReport, accepts_sensor_command};
use std::{
    collections::VecDeque,
    io,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use streaming_usbip::{Device, DeviceInfo, Transfer};
use vibeshine_sdk::stream::{GamepadCapabilities, GamepadEffect, InputEvent};

mod audio;
#[cfg(any(target_os = "macos", all(unix, test)))]
mod native_pcm;
mod pcm_input;
pub use pcm_input::{PcmInput, SessionPcm};

const STALL: i32 = -32;
const DEVICE: [u8; 18] = [
    18, 1, 0, 2, 0, 0, 0, 64, 0x4c, 0x05, 0xe6, 0x0c, 0, 1, 1, 2, 3, 1,
];
const REPORT_LEN: [u8; 2] = (DESCRIPTOR.len() as u16).to_le_bytes();
// Full speed, one HID interface, interrupt IN and OUT. Optional audio follows these descriptors.
#[rustfmt::skip]
const CONFIG: [u8; 41] = [
    9, 2, 41, 0, 1, 1, 0, 0x80, 100, // configuration
    9, 4, 0, 0, 2, 3, 0, 0, 0,       // interface
    9, 0x21, 0x11, 1, 0, 1, 0x22, REPORT_LEN[0], REPORT_LEN[1],
    7, 5, 0x81, 3, 64, 0, 1,         // IN
    7, 5, 0x02, 3, 64, 0, 1,         // OUT
];

struct State {
    codec: DualSenseReport,
    feedback: Vec<GamepadEffect>,
    reads: u64,
    edges: VecDeque<[u8; 64]>,
    unsent_edge: bool,
}
/// One session slot. The input thread and the USB worker share only report state.
#[derive(Clone)]
pub struct PadHandle {
    pad: u8,
    state: Arc<Mutex<State>>,
}
impl PadHandle {
    /// Feed an app-owned SDL controller directly, without a Moonlight connection.
    /// The caller owns attachment and must close the export on disconnect.
    pub fn apply_sdl(&self, sample: streaming_input::sdl::SdlGamepad) -> io::Result<()> {
        let mapped = sample.moonlight();
        let [left_x, left_y, right_x, right_y] = mapped.sticks;
        let [left_trigger, right_trigger] = mapped.triggers;
        self.apply(InputEvent::GamepadState {
            pad: self.pad,
            active_mask: 1 << self.pad,
            buttons: mapped.buttons,
            left_trigger,
            right_trigger,
            left_x,
            left_y,
            right_x,
            right_y,
        })
    }

    /// Accept only authorized events for this slot. Drop the export on disconnect.
    pub fn apply(&self, event: InputEvent) -> io::Result<()> {
        if event.controller_slot() != Some(self.pad)
            || matches!(event, InputEvent::GamepadState { active_mask, .. } if active_mask & (1 << self.pad) == 0)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut state = self.state.lock().unwrap();
        let before = state.codec.current();
        state.codec.apply(event)?;
        let after = state.codec.current();
        // Preserve short button presses and touch contacts between USB polls.
        // Coalesce analog updates and avoid replaying input from enumeration.
        if state.reads != 0
            && (before[8..11] != after[8..11] || before[33] != after[33] || before[37] != after[37])
        {
            if state.unsent_edge {
                if state.edges.len() == 8 {
                    state.edges.pop_front();
                }
                state.edges.push_back(before);
            }
            state.unsent_edge = true;
        }
        Ok(())
    }
    pub fn feedback(&self) -> Vec<GamepadEffect> {
        std::mem::take(&mut self.state.lock().unwrap().feedback)
    }
    /// Number of interrupt reads serviced, independent of game recognition.
    pub fn reads(&self) -> u64 {
        self.state.lock().unwrap().reads
    }
}

/// One virtual device for use with streaming_usbip::serve.
pub struct DualSenseDevice {
    info: DeviceInfo,
    serial: String,
    state: Arc<Mutex<State>>,
    last: Option<Instant>,
    idle: u8,
    configuration: u8,
    descriptors: Vec<u8>,
    audio: Option<Box<audio::Playback>>,
}
impl DualSenseDevice {
    pub fn new(
        pad: u8,
        bus_id: &str,
        address: [u8; 6],
        caps: GamepadCapabilities,
    ) -> io::Result<(Self, PadHandle)> {
        if pad >= 16
            || bus_id.is_empty()
            || bus_id.len() > 31
            || !bus_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let state = Arc::new(Mutex::new(State {
            codec: DualSenseReport::new(address, caps),
            feedback: Vec::new(),
            reads: 0,
            edges: VecDeque::new(),
            unsent_edge: false,
        }));
        let mut descriptors = CONFIG.to_vec();
        let mut interfaces = vec![[3, 0, 0]];
        let audio = caps.pcm_haptics.then(|| {
            descriptors.extend_from_slice(audio::FUNCTION);
            let total = descriptors.len() as u16;
            descriptors[2..4].copy_from_slice(&total.to_le_bytes());
            descriptors[4] = 3;
            interfaces.extend([[1, 1, 0x20], [1, 2, 0x20]]);
            Box::<audio::Playback>::default()
        });
        let info = DeviceInfo {
            path: format!("/sys/devices/virtual/usb/{bus_id}"),
            bus_id: bus_id.into(),
            bus: 1,
            number: u16::from(pad) + 1,
            speed: 2,
            vendor: 0x054c,
            product: 0x0ce6,
            revision: 0x0100,
            class: if audio.is_some() {
                [0xef, 2, 1]
            } else {
                [0; 3]
            },
            configuration: 1,
            configurations: 1,
            interfaces,
        };
        let serial = address.iter().rev().map(|b| format!("{b:02X}")).collect();
        Ok((
            Self {
                info,
                descriptors,
                audio,
                serial,
                state: state.clone(),
                last: None,
                idle: 0,
                configuration: 1,
            },
            PadHandle { pad, state },
        ))
    }
    fn output(&mut self, data: &[u8]) -> Result<usize, i32> {
        if data.len() < 48 || data.len() > 64 || data[0] != 2 {
            return Err(STALL);
        }
        let mut s = self.state.lock().unwrap();
        let effects = s.codec.output(data);
        if s.feedback.len() + effects.len() > 128 {
            return Err(-16);
        }
        s.feedback.extend(effects);
        Ok(data.len())
    }
    fn control(&mut self, r: Transfer<'_>, buf: &mut [u8]) -> Result<usize, i32> {
        let [kind, req, lo, hi, index, idx_hi, a, b] = r.setup;
        let len = u16::from_le_bytes([a, b]) as usize;
        if r.input != (kind & 128 != 0) || (!r.input && len != r.length) {
            return Err(STALL);
        }
        let n = len.min(buf.len());
        let buf = &mut buf[..n];
        match (kind, req, hi, lo) {
            (0x80, 6, 1, 0) => {
                let mut device = DEVICE;
                device[4..7].copy_from_slice(&self.info.class);
                copy(buf, &device)
            }
            (0x80, 6, 2, 0) => copy(buf, &self.descriptors),
            (0x80, 6, 3, 0) => copy(buf, &[4, 3, 9, 4]),
            (0x80, 6, 3, n) => {
                let text = match n {
                    1 => "Sony Interactive Entertainment",
                    2 => "Wireless Controller",
                    3 => &self.serial,
                    _ => return Err(STALL),
                };
                let mut bytes = vec![2 + 2 * text.len() as u8, 3];
                bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
                copy(buf, &bytes)
            }
            (0x81, 6, 0x21, 0) if index == 0 => copy(buf, &CONFIG[18..27]),
            (0x81, 6, 0x22, 0) if index == 0 => copy(buf, DESCRIPTOR),
            (0x80..=0x82, 0, 0, 0) => copy(buf, &[0, 0]),
            (0x80, 8, 0, 0) => copy(buf, &[self.configuration]),
            (0, 9, 0, n @ 0..=1) => {
                if let Some(audio) = &mut self.audio {
                    **audio = audio::Playback::default();
                    audio.stop(&self.state);
                }
                self.configuration = n;
                Ok(0)
            }
            (0, 5, 0, _) | (2, 1, 0, 0) => Ok(0),
            _ if matches!(kind, 0x01 | 0x81 | 0x21 | 0xa1)
                && index != 0
                && self.configuration == 1 =>
            {
                self.audio
                    .as_mut()
                    .ok_or(STALL)?
                    .control(r, buf, &self.state)
            }
            (1, 11, 0, 0) if index == 0 && idx_hi == 0 && len == 0 && self.configuration == 1 => {
                Ok(0)
            }
            (0x81, 10, 0, 0) if index == 0 && idx_hi == 0 && self.configuration == 1 => {
                copy(buf, &[0])
            }
            _ if index != 0 || idx_hi != 0 => Err(STALL),
            (0xa1, 1, 3, id) => copy(
                buf,
                &self.state.lock().unwrap().codec.feature(id).ok_or(STALL)?,
            ),
            (0xa1, 1, 1, 1) => copy(buf, &self.state.lock().unwrap().codec.input()),
            (0x21, 9, 2, 2) => self.output(r.data),
            (0x21, 9, 3, 8) if accepts_sensor_command(r.data) => Ok(r.data.len()),
            (0x21, 10, rate, _) => {
                self.idle = rate;
                Ok(0)
            }
            (0xa1, 2, 0, _) => copy(buf, &[self.idle]),
            _ => Err(STALL),
        }
    }
}
fn copy(buf: &mut [u8], data: &[u8]) -> Result<usize, i32> {
    let n = buf.len().min(data.len());
    buf[..n].copy_from_slice(&data[..n]);
    Ok(n)
}
impl Device for DualSenseDevice {
    fn info(&self) -> DeviceInfo {
        self.info.clone()
    }
    fn transfer(&mut self, r: Transfer<'_>, buf: &mut [u8]) -> Result<usize, i32> {
        match (r.endpoint, r.input) {
            (0, _) => self.control(r, buf),
            (1, true) if self.configuration == 1 && !buf.is_empty() => {
                // Limit a continuously queued interrupt pipe to the descriptor's 1 ms.
                if let Some(t) = self.last {
                    let remaining = Duration::from_millis(1).saturating_sub(t.elapsed());
                    if !remaining.is_zero() {
                        std::thread::sleep(remaining);
                    }
                }
                self.last = Some(Instant::now());
                let mut s = self.state.lock().unwrap();
                s.reads = s.reads.saturating_add(1);
                let latest = s.codec.input();
                if let Some(mut edge) = s.edges.pop_front() {
                    // Sequence and timestamp always reflect the current poll.
                    edge[7] = latest[7];
                    edge[28..32].copy_from_slice(&latest[28..32]);
                    copy(buf, &edge)
                } else {
                    s.unsent_edge = false;
                    copy(buf, &latest)
                }
            }
            (2, false) if self.configuration == 1 => self.output(r.data),
            (3, false) if self.configuration == 1 && r.length == r.data.len() => {
                self.audio.as_mut().ok_or(STALL)?.write(r.data, &self.state)
            }
            _ => Err(STALL),
        }
    }
}

mod provider;
pub use provider::*;
