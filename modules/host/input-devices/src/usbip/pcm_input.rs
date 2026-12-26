//! An application may supply the four-channel game output itself. This keeps
//! native HID attachment independent from an OS receiver's ISO support.
use super::{
    DEVICE, STALL, State,
    audio::{FUNCTION, Playback},
    copy,
};
use std::{
    collections::BTreeMap,
    io,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};
use streaming_usbip::{Device, DeviceInfo, Transfer};

struct Route {
    state: Arc<Mutex<State>>,
    info: DeviceInfo,
    busy: AtomicBool,
}
type Slots = Mutex<BTreeMap<u8, Arc<Route>>>;

/// The provider is the sole owner. Dropping it closes all writers, including
/// a writer that still has an old slot number after the controller reconnects.
#[derive(Default)]
pub(super) struct Routes(Arc<Slots>);
impl Routes {
    pub(super) fn handle(&self) -> SessionPcm {
        SessionPcm(Arc::downgrade(&self.0))
    }
    pub(super) fn remove(&self, pad: u8) {
        self.0.lock().unwrap().remove(&pad);
    }
    pub(super) fn register(&self, pad: u8, state: Arc<Mutex<State>>, mut info: DeviceInfo) {
        // Use a different local bus for playback. No HID endpoint or USB
        // report is reachable from the audio-only side.
        info.bus = 2;
        info.bus_id = format!("2-{}", info.bus_id.trim_start_matches("1-"));
        info.path = format!("/sys/devices/virtual/usb/{}", info.bus_id);
        info.class = [0xef, 2, 1];
        info.interfaces = vec![[1, 1, 0x20], [1, 2, 0x20]];
        self.0.lock().unwrap().insert(
            pad,
            Arc::new(Route {
                state,
                info,
                busy: AtomicBool::new(false),
            }),
        );
    }
}

/// Session-scoped access for game audio supplied by the host application.
/// Retaining this handle never keeps a session or controller alive.
#[derive(Clone)]
pub struct SessionPcm(Weak<Slots>);
impl SessionPcm {
    /// Open a single writer for a connected, authorized PCM-capable pad.
    /// Returns NotFound before arrival, AlreadyExists if a writer owns the
    /// pad, and BrokenPipe once the session's provider has closed.
    pub fn open(&self, pad: u8) -> io::Result<PcmInput> {
        let routes = self.0.upgrade().ok_or(io::ErrorKind::BrokenPipe)?;
        let slots = routes.lock().unwrap();
        let route = slots.get(&pad).ok_or(io::ErrorKind::NotFound)?;
        if route.busy.swap(true, Ordering::AcqRel) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Ok(PcmInput {
            route: Arc::downgrade(route),
            info: route.info.clone(),
            playback: Playback::default(),
            configured: true,
        })
    }
}

/// One controller incarnation. Supply 48 kHz interleaved four-channel S16LE
/// via write_quad, or serve as a playback-only USB/IP device on an authorized
/// app-owned transport. Do not interleave both methods on the same writer.
pub struct PcmInput {
    route: Weak<Route>,
    info: DeviceInfo,
    playback: Playback,
    configured: bool,
}
impl Drop for PcmInput {
    fn drop(&mut self) {
        if let Some(route) = self.route.upgrade() {
            route.busy.store(false, Ordering::Release);
        }
    }
}
impl PcmInput {
    /// Front speaker channels are discarded. Each 240 frames produces one
    /// waveform effect. Incomplete frames are rejected before any conversion.
    pub fn write_quad(&mut self, data: &[u8]) -> io::Result<()> {
        let route = self.route.upgrade().ok_or(io::ErrorKind::BrokenPipe)?;
        if !data.len().is_multiple_of(8) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        for packet in data.chunks(384) {
            self.playback
                .push(packet, &route.state)
                .map_err(|_| io::ErrorKind::InvalidData)?;
        }
        Ok(())
    }
}

// The same Audio function without the preceding HID interface. Renumber the
// IAD and interface descriptors. Terminal and clock identifiers stay intact.
fn audio_config() -> Vec<u8> {
    let mut config = vec![9, 2, 0, 0, 2, 1, 0, 0x80, 100];
    config.extend_from_slice(FUNCTION);
    let total = config.len() as u16;
    config[2..4].copy_from_slice(&total.to_le_bytes());
    let mut cursor = 9;
    while cursor < config.len() {
        if matches!(config[cursor + 1], 4 | 11) {
            config[cursor + 2] -= 1;
        }
        cursor += usize::from(config[cursor]);
    }
    config
}
impl Device for PcmInput {
    fn info(&self) -> DeviceInfo {
        self.info.clone()
    }
    fn transfer(&mut self, mut r: Transfer<'_>, buf: &mut [u8]) -> Result<usize, i32> {
        let route = self.route.upgrade().ok_or(-19)?;
        match (r.endpoint, r.input) {
            (3, false) if self.configured && r.length == r.data.len() => {
                return self.playback.write(r.data, &route.state);
            }
            (0, _) => {}
            _ => return Err(STALL),
        }
        let [kind, _, _, _, _, _, a, b] = r.setup;
        let len = usize::from(u16::from_le_bytes([a, b]));
        if r.input != (kind & 128 != 0) || (!r.input && (len != r.length || len != r.data.len())) {
            return Err(STALL);
        }
        let n = len.min(buf.len()).min(r.length);
        let buf = &mut buf[..n];
        match r.setup {
            [0x80, 6, 0, 1, 0, 0, _, _] => {
                let mut device = DEVICE;
                device[4..7].copy_from_slice(&self.info.class);
                device[14..17].fill(0);
                copy(buf, &device)
            }
            [0x80, 6, 0, 2, 0, 0, _, _] => copy(buf, &audio_config()),
            [0x80..=0x82, 0, 0, 0, _, _, 2, 0] => copy(buf, &[0, 0]),
            [0x80, 8, 0, 0, 0, 0, 1, 0] => copy(buf, &[self.configured as u8]),
            [0, 5, 0..=127, 0, 0, 0, 0, 0] => Ok(0),
            [0, 9, value @ 0..=1, 0, 0, 0, 0, 0] => {
                self.configured = value != 0;
                self.playback = Playback::default();
                self.playback.stop(&route.state);
                Ok(0)
            }
            [1 | 0x81 | 0x21 | 0xa1, _, _, _, 0..=1, _, _, _] if self.configured => {
                r.setup[4] += 1;
                self.playback.control(r, buf, &route.state)
            }
            _ => Err(STALL),
        }
    }
}
