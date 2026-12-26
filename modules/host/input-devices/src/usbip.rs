//! Emulate a wired USB gamepad from ordinary SDK controller events.
//! The application retains control over authorization and the USB/IP transport.
mod reports;
pub use reports::GamepadProfile;
use reports::{Identity, Reports};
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
// Full speed, one HID interface, interrupt IN and OUT. Optional audio follows these descriptors.
#[rustfmt::skip]
const CONFIG: [u8; 41] = [
    9, 2, 41, 0, 1, 1, 0, 0x80, 100, // configuration
    9, 4, 0, 0, 2, 3, 0, 0, 0,       // interface
    9, 0x21, 0x11, 1, 0, 1, 0x22, 0, 0,
    7, 5, 0x81, 3, 64, 0, 1,         // IN
    7, 5, 0x02, 3, 64, 0, 1,         // OUT
];

struct State {
    codec: Box<dyn Reports>,
    feedback: Vec<GamepadEffect>,
    reads: u64,
    edges: VecDeque<[u8; 64]>,
    unsent_edge: bool,
}
impl State {
    fn new(codec: Box<dyn Reports>) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            codec,
            feedback: Vec::new(),
            reads: 0,
            edges: VecDeque::new(),
            unsent_edge: false,
        }))
    }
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
        if state.reads != 0 && state.codec.edge(&before, &after) {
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

/// Choose the macOS API that consumes a virtual Xbox pad. Both routes use
/// wired input reports. SDL's Xbox HID driver can also send motor output.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MacXboxRoute {
    #[default]
    Sdl,
    GameController,
}

impl MacXboxRoute {
    // SDL delegates the usual wired product IDs to GameController on macOS.
    // That path can report success without submitting a rumble transfer.
    // These alternate Xbox identities select SDL HIDAPI. The transport
    // remains USB, so SDL still sends wired GIP, not Bluetooth reports.
    fn product(self, profile: GamepadProfile, original: u16) -> u16 {
        match (self, profile) {
            (Self::Sdl, GamepadProfile::XboxOne) => 0x02fd,
            (Self::Sdl, GamepadProfile::XboxSeries) => 0x0b13,
            _ => original,
        }
    }
}

/// One virtual device for use with streaming_usbip::serve.
pub struct GamepadDevice {
    profile: GamepadProfile,
    identity: Identity,
    info: DeviceInfo,
    address: [u8; 6],
    state: Arc<Mutex<State>>,
    last: Option<Instant>,
    idle: u8,
    configuration: u8,
    descriptors: Vec<u8>,
    audio: Option<Box<audio::Playback>>,
}
/// Compatibility name for existing DualSense-only callers.
pub type DualSenseDevice = GamepadDevice;
impl GamepadDevice {
    /// Create a DualSense. Use with_profile to select another USB layout.
    pub fn new(
        pad: u8,
        bus_id: &str,
        address: [u8; 6],
        caps: GamepadCapabilities,
    ) -> io::Result<(Self, PadHandle)> {
        Self::with_profile(GamepadProfile::DualSense, pad, bus_id, address, caps)
    }

    /// Select the consumer before attachment. Other models are unchanged.
    #[cfg(target_os = "macos")]
    pub fn with_mac_xbox_route(mut self, route: MacXboxRoute) -> Self {
        self.info.product = route.product(self.profile, self.identity.product);
        self
    }

    pub fn profile(&self) -> GamepadProfile {
        self.profile
    }

    /// Attach one device. For a local SDL source use GamepadProfile::from_sdl
    /// and feed each mapped snapshot into PadHandle::apply_sdl.
    pub fn with_profile(
        profile: GamepadProfile,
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
        let caps = profile.capabilities(caps);
        let codec = profile.create(address, caps);
        let identity = codec.identity();
        let state = State::new(codec);
        let mut descriptors = CONFIG.to_vec();
        descriptors[25..27].copy_from_slice(&(identity.descriptor.len() as u16).to_le_bytes());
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
            vendor: identity.vendor,
            product: if cfg!(target_os = "macos") {
                MacXboxRoute::default().product(profile, identity.product)
            } else {
                identity.product
            },
            revision: identity.revision,
            class: if audio.is_some() {
                [0xef, 2, 1]
            } else {
                [0; 3]
            },
            configuration: 1,
            configurations: 1,
            interfaces,
        };
        Ok((
            Self {
                info,
                profile,
                identity,
                descriptors,
                audio,
                address,
                state: state.clone(),
                last: None,
                idle: 0,
                configuration: 1,
            },
            PadHandle { pad, state },
        ))
    }
    fn output(&mut self, data: &[u8]) -> Result<usize, i32> {
        if data.is_empty() || data.len() > 64 {
            return Err(STALL);
        }
        let mut s = self.state.lock().unwrap();
        let effects = s.codec.output(data).ok_or(STALL)?;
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
                device[8..10].copy_from_slice(&self.info.vendor.to_le_bytes());
                device[10..12].copy_from_slice(&self.info.product.to_le_bytes());
                device[12..14].copy_from_slice(&self.info.revision.to_le_bytes());
                copy(buf, &device)
            }
            (0x80, 6, 2, 0) => copy(buf, &self.descriptors),
            (0x80, 6, 3, 0) => copy(buf, &[4, 3, 9, 4]),
            (0x80, 6, 3, n) => {
                let serial: String;
                let text = match n {
                    1 => self.identity.maker,
                    2 => self.identity.name,
                    3 => {
                        serial = self
                            .address
                            .iter()
                            .rev()
                            .map(|b| format!("{b:02X}"))
                            .collect();
                        &serial
                    }
                    _ => return Err(STALL),
                };
                let mut bytes = vec![2 + 2 * text.len() as u8, 3];
                bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
                copy(buf, &bytes)
            }
            (0x81, 6, 0x21, 0) if index == 0 => copy(buf, &self.descriptors[18..27]),
            (0x81, 6, 0x22, 0) if index == 0 => copy(buf, self.identity.descriptor),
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
            (0xa1, 1, 1, id) if id == self.identity.input_id => {
                let mut state = self.state.lock().unwrap();
                let mut report = state.codec.current();
                state.codec.stamp(&mut report);
                copy(buf, &report[..self.identity.length])
            }
            (0x21, 9, 2, id) if r.data.first() == Some(&id) => self.output(r.data),
            (0x21, 9, 3, id)
                if r.data.first() == Some(&id)
                    && self.state.lock().unwrap().codec.set_feature(r.data) =>
            {
                Ok(r.data.len())
            }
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
impl Device for GamepadDevice {
    fn begin_detach(&mut self) -> bool {
        // Never reuse a PadHandle, queued button edge, motion sample, or
        // output route once the slot was removed. Preserve the USB identity
        // and descriptors until macOS can disconnect the configured port.
        self.state = State::new(self.profile.create(self.address, Default::default()));
        if let Some(audio) = &mut self.audio {
            **audio = audio::Playback::default();
        }
        true
    }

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
                if let Some((reply, length)) = s.codec.reply() {
                    return copy(buf, &reply[..length]);
                }
                let mut report = s.edges.pop_front().unwrap_or_else(|| {
                    s.unsent_edge = false;
                    s.codec.current()
                });
                s.codec.stamp(&mut report);
                copy(buf, &report[..self.identity.length])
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
