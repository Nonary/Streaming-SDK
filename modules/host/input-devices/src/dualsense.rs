#![allow(unsafe_code)]

use super::dualsense_pcm::Pcm;
use super::dualsense_report::{DualSenseReport, output};
use super::dualsense_usb as usb;
use super::gamepad::Snapshot;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::time::{Duration, Instant};

use rustix::ioctl::{self, NoArg, Setter, opcode};
use vibeshine_sdk::stream::{
    BatteryStatus, GamepadCapabilities, GamepadEffect, MotionSensor, TouchPhase,
};

const GADGET_SLOTS: u8 = 4;
const GADGET_EVENT_SIZE: usize = 520;
const HID_DATA_MAX: usize = 4096;
const UHID_EVENT_SIZE: usize = 4 + 276 + HID_DATA_MAX;
const UHID_DESTROY: u32 = 1;
const UHID_OUTPUT: u32 = 6;
const UHID_GET_REPORT: u32 = 9;
const UHID_GET_REPORT_REPLY: u32 = 10;
const UHID_CREATE2: u32 = 11;
const UHID_INPUT2: u32 = 12;
const UHID_SET_REPORT: u32 = 13;
const UHID_SET_REPORT_REPLY: u32 = 14;

#[repr(C)]
struct GadgetCreate {
    slot: u32,
    mac: [u8; 6],
    reserved: [u8; 2],
}

const GADGET_CREATE: ioctl::Opcode = opcode::write::<GadgetCreate>(0xb5, 1);
const GADGET_DESTROY: ioctl::Opcode = opcode::none(0xb5, 2);

enum Transport {
    Gadget(File),
    Uhid(File),
}

pub(super) struct DualSense {
    transport: Transport,
    hid: DualSenseReport,
    last_report: Instant,
    pcm: Pcm,
}

impl DualSense {
    pub fn open_gadget(pad: u8, caps: GamepadCapabilities) -> io::Result<Self> {
        // Try each physical gadget slot. The ioctl atomically claims a free
        // slot and forbids teardown by a file that does not own the slot.
        let file = open_device("/dev/vibeshine-ds5")?;
        for offset in 0..GADGET_SLOTS {
            let slot = (pad + offset) % GADGET_SLOTS;
            let mut address = [slot, 0x53, 0x50, 0x47, 0x56, 2];
            address.reverse();
            let create = GadgetCreate {
                slot: u32::from(slot),
                mac: address,
                reserved: [0; 2],
            };
            // SAFETY: The checked character device copies the fixed UAPI record.
            match unsafe { ioctl::ioctl(&file, Setter::<GADGET_CREATE, _>::new(create)) } {
                Ok(_) => {
                    address.reverse();
                    return Ok(Self::new(Transport::Gadget(file), address, caps));
                }
                Err(rustix::io::Errno::BUSY) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(io::Error::from_raw_os_error(libc::EBUSY))
    }

    pub fn open_uhid(pad: u8, caps: GamepadCapabilities) -> io::Result<Self> {
        let mut file = open_device("/dev/uhid")?;
        // Separate the UHID and gadget address ranges even while both are in use.
        let address = [pad, 0x54, 0x50, 0x47, 0x56, 2];
        let mut request = [0; UHID_EVENT_SIZE];
        request[..4].copy_from_slice(&UHID_CREATE2.to_ne_bytes());
        let name = format!("Amaterasu DualSense {pad}");
        request[4..4 + name.len()].copy_from_slice(name.as_bytes());
        let unique = format!("02:56:47:50:54:{pad:02x}");
        request[132..132 + unique.len()].copy_from_slice(unique.as_bytes());
        request[196..196 + unique.len()].copy_from_slice(unique.as_bytes());
        request[260..262].copy_from_slice(&(usb::DESCRIPTOR.len() as u16).to_ne_bytes());
        request[262..264].copy_from_slice(&3u16.to_ne_bytes()); // BUS_USB
        request[264..268].copy_from_slice(&0x054cu32.to_ne_bytes());
        request[268..272].copy_from_slice(&0x0ce6u32.to_ne_bytes());
        request[272..276].copy_from_slice(&0x8111u32.to_ne_bytes());
        request[280..280 + usb::DESCRIPTOR.len()].copy_from_slice(usb::DESCRIPTOR);
        write_record(&mut file, &request[..280 + usb::DESCRIPTOR.len()])?;
        Ok(Self::new(Transport::Uhid(file), address, caps))
    }

    fn new(transport: Transport, address: [u8; 6], caps: GamepadCapabilities) -> Self {
        Self {
            transport,
            hid: DualSenseReport::new(address, caps),
            last_report: Instant::now() - Duration::from_millis(10),
            pcm: Pcm::default(),
        }
    }

    pub fn state(&mut self, state: Snapshot) -> io::Result<()> {
        self.hid.state(state);
        self.send_input(Instant::now())
    }

    pub fn touch(&mut self, contact: u32, phase: TouchPhase, x: u16, y: u16) -> io::Result<()> {
        if self.hid.touch(contact, phase, x, y) {
            self.send_input(Instant::now())?;
        }
        Ok(())
    }

    pub fn motion(&mut self, sensor: MotionSensor, sample: [i32; 3]) -> io::Result<()> {
        self.hid.motion(sensor, sample);
        self.send_input(Instant::now())
    }

    pub fn battery(&mut self, status: BatteryStatus, percent: Option<u8>) -> io::Result<()> {
        if self.hid.battery(status, percent) {
            self.send_input(Instant::now())?;
        }
        Ok(())
    }

    fn send_input(&mut self, now: Instant) -> io::Result<()> {
        let report = self.hid.input_at(now);
        self.last_report = now;
        match &mut self.transport {
            Transport::Gadget(file) => write_record(file, &report),
            Transport::Uhid(file) => {
                let mut packet = [0; 70];
                packet[..4].copy_from_slice(&UHID_INPUT2.to_ne_bytes());
                packet[4..6].copy_from_slice(&64u16.to_ne_bytes());
                packet[6..].copy_from_slice(&report);
                write_record(file, &packet)
            }
        }
    }

    pub fn poll(&mut self, out: &mut Vec<GamepadEffect>) -> io::Result<()> {
        let now = Instant::now();
        match &mut self.transport {
            Transport::Gadget(file) => {
                for _ in 0..32 {
                    let mut event = [0; GADGET_EVENT_SIZE];
                    let Some(count) = read_record(file, &mut event)? else {
                        break;
                    };
                    if count != event.len() {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    let size = native_u32(&event[4..8]) as usize;
                    let data = event.get(8..8 + size).ok_or(io::ErrorKind::InvalidData)?;
                    match native_u32(&event[..4]) {
                        1 => output(data, self.hid.caps, out),
                        2 if self.hid.caps.pcm_haptics => self.pcm.push(data, now, out)?,
                        _ => {}
                    }
                }
            }
            Transport::Uhid(file) => {
                for _ in 0..16 {
                    let mut event = [0; UHID_EVENT_SIZE];
                    let Some(count) = read_record(file, &mut event)? else {
                        break;
                    };
                    if count < 4 {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    uhid_reply(file, &event, self.hid.address, self.hid.caps, out)?;
                }
            }
        }
        if now.duration_since(self.last_report) >= Duration::from_millis(10) {
            self.send_input(now)?;
        }
        Ok(())
    }

    pub fn destroy(&mut self) -> io::Result<()> {
        match &mut self.transport {
            Transport::Gadget(file) => {
                // SAFETY: This releases only the claim held by this descriptor.
                unsafe {
                    ioctl::ioctl(file, NoArg::<GADGET_DESTROY>::new())?;
                }
                Ok(())
            }
            Transport::Uhid(file) => write_record(file, &UHID_DESTROY.to_ne_bytes()),
        }
    }
}

fn uhid_reply(
    file: &mut File,
    event: &[u8; UHID_EVENT_SIZE],
    address: [u8; 6],
    caps: GamepadCapabilities,
    out: &mut Vec<GamepadEffect>,
) -> io::Result<()> {
    match native_u32(&event[..4]) {
        UHID_OUTPUT if event[4102] == 1 => {
            let size = usize::from(u16::from_ne_bytes([event[4100], event[4101]]));
            output(event.get(4..4 + size.min(HID_DATA_MAX)).unwrap(), caps, out);
        }
        UHID_GET_REPORT => {
            let mut reply = [0; 12 + 64];
            reply[..4].copy_from_slice(&UHID_GET_REPORT_REPLY.to_ne_bytes());
            reply[4..8].copy_from_slice(&event[4..8]);
            let size = if event[9] == 0 {
                usb::get_feature(event[8], address, &mut reply[12..])
            } else {
                0
            };
            if size == 0 {
                reply[8..10].copy_from_slice(&(libc::EINVAL as u16).to_ne_bytes());
            }
            reply[10..12].copy_from_slice(&(size as u16).to_ne_bytes());
            write_record(file, &reply[..12 + size])?;
        }
        UHID_SET_REPORT => {
            let size = usize::from(u16::from_ne_bytes([event[10], event[11]]));
            let data = &event[12..12 + size.min(HID_DATA_MAX)];
            let accepted = match (event[8], event[9]) {
                (2, 1) if data.len() >= 48 && data[0] == 2 => {
                    output(data, caps, out);
                    true
                }
                (8, 0) => usb::accepts_sensor_command(data),
                _ => false,
            };
            let mut reply = [0; 10];
            reply[..4].copy_from_slice(&UHID_SET_REPORT_REPLY.to_ne_bytes());
            reply[4..8].copy_from_slice(&event[4..8]);
            if !accepted {
                reply[8..10].copy_from_slice(&(libc::EINVAL as u16).to_ne_bytes());
            }
            write_record(file, &reply)?;
        }
        _ => {}
    }
    Ok(())
}

fn native_u32(field: &[u8]) -> u32 {
    u32::from_ne_bytes(field.try_into().unwrap())
}

fn open_device(path: &str) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.file_type().is_char_device() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

fn read_record(file: &mut File, buffer: &mut [u8]) -> io::Result<Option<usize>> {
    loop {
        match file.read(buffer) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => return Ok(Some(count)),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(error),
        }
    }
}

fn write_record(file: &mut File, record: &[u8]) -> io::Result<()> {
    loop {
        match file.write(record) {
            Ok(count) if count == record.len() => return Ok(()),
            Ok(_) => return Err(io::ErrorKind::WriteZero.into()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires the Linux DualSense USB gadget, hidraw access, and aplay"]
    fn dualsense_usb_kernel_device_delivers_hid_and_actuator_audio() {
        use crate::LinuxInput;
        use std::{
            collections::BTreeSet,
            path::PathBuf,
            process::{Command, Stdio},
            thread,
        };
        use vibeshine_sdk::{
            outcome::Decision,
            stream::{GamepadFamily, InputEvent, InputProvider},
        };

        fn hid_nodes() -> BTreeSet<PathBuf> {
            std::fs::read_dir("/sys/class/hidraw")
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .map(|node| node.path())
                .collect()
        }

        let logger = vibeshine_sdk::logging::Logger::stderr("dualsense kernel test");
        let initial = hid_nodes();
        let mut input = LinuxInput::open(logger, true).unwrap();
        let mut decision = Decision::fulfilled();
        input
            .apply(
                InputEvent::GamepadConnected {
                    pad: 3,
                    family: GamepadFamily::PlayStation,
                    capabilities: GamepadCapabilities {
                        rumble: true,
                        pcm_haptics: true,
                        ..Default::default()
                    },
                },
                &mut decision,
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(4);
        let (raw, card) = loop {
            let mut matching = None;
            for raw in hid_nodes().difference(&initial) {
                let Ok(path) = raw.canonicalize() else {
                    continue;
                };
                for device in path.ancestors() {
                    let ids = [device.join("idVendor"), device.join("idProduct")]
                        .map(std::fs::read_to_string);
                    if !matches!(&ids, [Ok(vendor), Ok(product)] if vendor.trim() == "054c" && product.trim() == "0ce6")
                    {
                        continue;
                    }
                    for card in std::fs::read_dir("/sys/class/sound").unwrap().flatten() {
                        if let Ok(path) = card.path().canonicalize()
                            && path.starts_with(device)
                            && let Some(number) = card
                                .file_name()
                                .to_str()
                                .and_then(|name| name.strip_prefix("card"))
                        {
                            let control = format!("/dev/snd/controlC{number}");
                            let playback = format!("/dev/snd/pcmC{number}D0p");
                            let node = PathBuf::from("/dev").join(raw.file_name().unwrap());
                            if File::open(control).is_ok()
                                && std::fs::metadata(playback).is_ok()
                                && let Ok(raw) = OpenOptions::new()
                                    .read(true)
                                    .write(true)
                                    .custom_flags(libc::O_NONBLOCK)
                                    .open(node)
                            {
                                matching = Some((raw, number.to_string()));
                            }
                            break;
                        }
                    }
                }
            }
            if let Some(pair) = matching {
                break pair;
            }
            assert!(
                Instant::now() < deadline,
                "DualSense USB HID and audio did not enumerate"
            );
            input.poll_feedback(&mut decision).unwrap();
            thread::sleep(Duration::from_millis(5));
        };

        let mut raw = raw;
        input
            .apply(
                InputEvent::GamepadState {
                    pad: 3,
                    active_mask: 8,
                    buttons: 0x1000,
                    left_trigger: 128,
                    right_trigger: 255,
                    left_x: i16::MAX,
                    left_y: i16::MAX,
                    right_x: 0,
                    right_y: 0,
                },
                &mut decision,
            )
            .unwrap();
        let mut report = [0; 64];
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if read_record(&mut raw, &mut report).unwrap().is_some()
                && report[..7] == [1, 255, 0, 128, 128, 128, 255]
            {
                assert_eq!(report[8] & 0x20, 0x20);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "controller state did not reach hidraw"
            );
            input.poll_feedback(&mut decision).unwrap();
            thread::sleep(Duration::from_millis(4));
        }

        let mut report = [0; 48];
        report[..5].copy_from_slice(&[2, 0x09, 0, 0x13, 0x27]);
        report[22..25].copy_from_slice(&[0x21, 0x31, 0x41]);
        raw.write_all(&report).unwrap();

        let mut audio = Command::new("aplay")
            .args([
                "-q",
                "-D",
                &format!("hw:{card},0"),
                "-t",
                "raw",
                "-f",
                "S16_LE",
                "-r",
                "48000",
                "-c",
                "4",
            ])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        audio
            .stdin
            .take()
            .unwrap()
            .write_all(&[1, 2, 3, 4, 0x00, 0x10, 0x00, 0xf0].repeat(480))
            .unwrap();

        let (mut rumble, mut trigger, mut wave) = (false, false, false);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !(rumble && trigger && wave) {
            for event in input.poll_feedback(&mut decision).unwrap() {
                assert_eq!(event.pad, 3);
                match event.effect {
                    GamepadEffect::Rumble {
                        low: 10023,
                        high: 4883,
                    } => rumble = true,
                    GamepadEffect::AdaptiveTriggers {
                        left: Some(left),
                        right: None,
                    } if left[..3] == [0x21, 0x31, 0x41] => trigger = true,
                    GamepadEffect::HapticsPcm(samples) => {
                        wave |= samples.as_chunks::<4>().0.contains(&[0, 0x10, 0, 0xf0]);
                    }
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(4));
        }
        assert!(
            rumble && trigger && wave,
            "rumble={rumble}, trigger={trigger}, waveform={wave}"
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        let status = loop {
            if let Some(status) = audio.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = audio.kill();
                break audio.wait().unwrap();
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success(), "ALSA playback failed: {status}");
        drop(raw);
        input.cleanup().unwrap();
    }

    #[test]
    fn dualsense_usb_audio_uses_the_actuator_channels_and_preserves_signed_samples() {
        let mut pcm = Pcm::default();
        let now = Instant::now();
        let mut effects = Vec::new();
        let frame = [1, 2, 3, 4, 0, 0x80, 0xff, 0x7f];
        pcm.push(&frame.repeat(120), now, &mut effects).unwrap();
        assert!(effects.is_empty());
        pcm.push(&frame.repeat(120), now, &mut effects).unwrap();
        assert_eq!(effects.len(), 1);
        let GamepadEffect::HapticsPcm(samples) = &effects[0] else {
            panic!("missing PCM")
        };
        assert!(
            samples
                .as_chunks::<4>()
                .0
                .iter()
                .all(|&sample| sample == [0, 0x80, 0xff, 0x7f])
        );
        pcm.push(&frame.repeat(120), now, &mut effects).unwrap();
        pcm.push(
            &frame.repeat(120),
            now + Duration::from_millis(21),
            &mut effects,
        )
        .unwrap();
        assert_eq!(effects.len(), 1);
    }
}
