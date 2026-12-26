use std::{
    io,
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use streaming_input::sdl::SdlGamepad;
use streaming_usbip::{Client, Request, Transfer, list, serve};
use vibeshine_input_devices::{
    Packet, decode,
    usbip::{Attachment, DualSenseDevice, UsbIpGamepads},
};
use vibeshine_sdk::{logging::Logger, outcome::Decision, stream::*};

fn state(slot: u8, mask: u16) -> InputEvent {
    let body = SdlGamepad {
        buttons: 1,
        axes: [16384, -16384, 0, 0, 32767, 0],
    }
    .moonlight_body(slot, mask)
    .unwrap();
    let Packet::Event(e) = decode(0x0c, &body) else {
        panic!("invalid packet")
    };
    e
}
fn input(endpoint: u8, length: usize, setup: [u8; 8]) -> Transfer<'static> {
    Transfer {
        endpoint,
        input: true,
        setup,
        length,
        data: &[],
        interval: 1,
    }
}
fn output(data: &[u8]) -> Transfer<'_> {
    Transfer {
        endpoint: 2,
        input: false,
        setup: [0; 8],
        length: data.len(),
        data,
        interval: 1,
    }
}
fn device() -> (DualSenseDevice, vibeshine_input_devices::usbip::PadHandle) {
    DualSenseDevice::new(
        0,
        "1-1",
        [1, 2, 3, 4, 5, 6],
        GamepadCapabilities {
            rumble: true,
            ..Default::default()
        },
    )
    .unwrap()
}
#[test]
fn sdl_to_usbip_with_an_independent_importer_and_return_rumble() {
    let (mut d, h) = device();
    let addr = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = addr.local_addr().unwrap();
    let connection = || {
        let stream = TcpStream::connect(endpoint).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream.set_nodelay(true).unwrap();
        stream
    };
    let task = thread::spawn(move || {
        for (advertise, expect) in [
            (true, Some(Request::List)),
            (false, Some(Request::List)),
            (false, None),
            (false, Some(Request::Import)),
        ] {
            let (mut peer, _) = addr.accept().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            peer.set_nodelay(true).unwrap();
            assert_eq!(serve(&mut peer, &mut d, advertise).ok(), expect);
        }
    });
    let info = list(connection()).unwrap();
    assert_eq!(info.len(), 1);
    assert_eq!(info[0].interfaces, [[3, 0, 0]]);
    assert!(list(connection()).unwrap().is_empty());
    assert!(Client::import(connection(), "other").is_err());
    let mut c = Client::import(connection(), &info[0].bus_id).unwrap();
    assert_eq!((c.device().vendor, c.device().product), (0x054c, 0x0ce6));
    let desc = c.submit(input(0, 8, [0x80, 6, 0, 1, 0, 0, 8, 0])).unwrap();
    assert_eq!(desc.data, [18, 1, 0, 2, 0, 0, 0, 64]);
    let config = c
        .submit(input(0, 255, [0x80, 6, 0, 2, 0, 0, 255, 0]))
        .unwrap()
        .data;
    assert_eq!(config.len(), 41);
    assert_eq!([config[29], config[36]], [0x81, 2]);
    let report = c
        .submit(input(0, 512, [0x81, 6, 0, 0x22, 0, 0, 0, 2]))
        .unwrap();
    assert_eq!(
        report.actual,
        usize::from(u16::from_le_bytes([config[25], config[26]]))
    );
    let feature = c
        .submit(input(0, 128, [0xa1, 1, 9, 3, 0, 0, 128, 0]))
        .unwrap();
    assert_eq!(&feature.data[..7], &[9, 1, 2, 3, 4, 5, 6]);
    assert_eq!(
        c.submit(input(0, 64, [0xa1, 1, 255, 3, 0, 0, 64, 0]))
            .unwrap()
            .status,
        -32
    );
    assert!(h.apply(state(1, 2)).is_err());
    assert!(h.apply(state(0, 0)).is_err());
    h.apply(state(0, 1)).unwrap();
    let data = c.submit(input(1, 64, [0; 8])).unwrap().data;
    assert_eq!(&data[..10], &[1, 192, 64, 128, 128, 255, 0, 1, 0x28, 4]);
    assert_eq!(h.reads(), 1);
    assert_eq!(c.submit(output(&[2, 1])).unwrap().status, -32);
    let mut r = [0; 48];
    r[..5].copy_from_slice(&[2, 1, 0, 192, 128]);
    assert_eq!(c.submit(output(&r)).unwrap().actual, 48);
    assert_eq!(
        h.feedback(),
        [GamepadEffect::Rumble {
            low: 32896,
            high: 49344
        }]
    );
    assert!(h.feedback().is_empty());
    drop(c);
    task.join().unwrap();
}

#[derive(Default)]
struct Desktop(usize);
impl InputProvider for Desktop {
    fn apply(&mut self, e: InputEvent, d: &mut Decision) -> ProviderResult<()> {
        assert!(e.controller_slot().is_none());
        self.0 += 1;
        d.fulfill(());
        Ok(())
    }
}
struct Receiver(Arc<Mutex<Option<DualSenseDevice>>>);
impl Attachment for Receiver {
    fn finished(&self) -> bool {
        self.0.lock().unwrap().is_none()
    }
    fn close(&mut self) -> io::Result<()> {
        self.0.lock().unwrap().take();
        Ok(())
    }
}

#[test]
fn slots_disconnect_independently_and_late_samples_do_not_recreate_devices() {
    let devices = std::cell::RefCell::new(Vec::new());
    let mut p = UsbIpGamepads::new(Desktop::default(), Logger::new(|_| Ok(())), |dev| {
        let d = Arc::new(Mutex::new(Some(dev)));
        devices.borrow_mut().push(d.clone());
        Ok(Receiver(d))
    });
    let mut d = Decision::default();
    p.apply(InputEvent::PointerMove { dx: 1, dy: 1 }, &mut d)
        .unwrap();
    assert_eq!(d, Decision::fulfilled());
    p.apply(state(0, 1), &mut d).unwrap();
    assert!(d.explanation().is_some());
    p.apply(state(1, 2), &mut d).unwrap();
    p.apply(state(0, 0), &mut d).unwrap();
    p.apply(
        InputEvent::GamepadMotion {
            pad: 0,
            sensor: MotionSensor::Gyroscope,
            sample: [1; 3],
        },
        &mut d,
    )
    .unwrap();
    assert!(d.explanation().is_some());
    assert_eq!(devices.borrow().len(), 2);
    assert!(devices.borrow()[0].lock().unwrap().is_none());
    assert!(devices.borrow()[1].lock().unwrap().is_some());
    p.cleanup().unwrap();
    p.cleanup().unwrap();
    p.apply(state(1, 2), &mut d).unwrap();
    assert!(d.explanation().is_some());
    assert!(devices.borrow()[1].lock().unwrap().is_none());
}
#[test]
fn failed_attach_degrades_only_gamepad_and_disconnect_resets_backoff() {
    let mut attempts = 0;
    let mut p = UsbIpGamepads::new(Desktop::default(), Logger::new(|_| Ok(())), |_| {
        attempts += 1;
        Err::<Receiver, _>(io::ErrorKind::NotFound.into())
    });
    let mut d = Decision::default();
    for _ in 0..2 {
        p.apply(state(0, 1), &mut d).unwrap();
        assert!(d.explanation().is_some());
    }
    p.apply(InputEvent::PointerMove { dx: 1, dy: 1 }, &mut d)
        .unwrap();
    assert_eq!(d, Decision::fulfilled());
    p.apply(state(0, 0), &mut d).unwrap();
    p.apply(state(0, 1), &mut d).unwrap();
    assert_eq!(attempts, 2);
}

#[test]
fn direct_sdl_tap_between_polls_preserves_press_and_release() {
    use streaming_usbip::Device;
    let (mut d, h) = device();
    let mut buf = [0; 64];
    let mut poll = || {
        assert_eq!(d.transfer(input(1, 64, [0; 8]), &mut buf), Ok(64));
        (buf[7], buf[8])
    };
    assert_eq!(poll(), (1, 8));
    h.apply_sdl(SdlGamepad {
        buttons: 1,
        ..Default::default()
    })
    .unwrap();
    h.apply_sdl(SdlGamepad::default()).unwrap();
    assert_eq!(poll(), (2, 0x28));
    assert_eq!(poll(), (3, 8));
    assert_eq!(poll(), (4, 8));
}

fn audio_device() -> (DualSenseDevice, vibeshine_input_devices::usbip::PadHandle) {
    DualSenseDevice::new(
        0,
        "1-1",
        [1, 2, 3, 4, 5, 6],
        GamepadCapabilities {
            pcm_haptics: true,
            rumble: true,
            ..Default::default()
        },
    )
    .unwrap()
}

fn control_out(setup: [u8; 8], data: &[u8]) -> Transfer<'_> {
    Transfer {
        endpoint: 0,
        setup,
        ..output(data)
    }
}

fn audio_out(data: &[u8]) -> Transfer<'_> {
    Transfer {
        endpoint: 3,
        ..output(data)
    }
}

const PLAY: [u8; 8] = [1, 11, 1, 0, 2, 0, 0, 0];
const IDLE: [u8; 8] = [1, 11, 0, 0, 2, 0, 0, 0];
const RATE: [u8; 8] = [0x21, 1, 0, 1, 1, 4, 4, 0];
const MUTE: [u8; 8] = [0x21, 1, 0, 1, 1, 3, 1, 0];

#[test]
fn audio_requires_transport_and_controller_support_and_rechecks_on_reconnect() {
    use streaming_usbip::Device;
    for negotiated in [false, true] {
        let devices = std::cell::RefCell::new(Vec::new());
        let mut p = UsbIpGamepads::new(Desktop::default(), Logger::new(|_| Ok(())), |dev| {
            devices.borrow_mut().push(dev.info().interfaces);
            Ok(Receiver(Arc::new(Mutex::new(Some(dev)))))
        })
        .with_pcm(negotiated);
        let mut decision = Decision::default();
        for capable in [false, true, false] {
            p.apply(
                InputEvent::GamepadConnected {
                    pad: 0,
                    family: GamepadFamily::PlayStation,
                    capabilities: GamepadCapabilities {
                        pcm_haptics: capable,
                        ..Default::default()
                    },
                },
                &mut decision,
            )
            .unwrap();
            let seen = devices.borrow();
            let interfaces = seen.last().unwrap();
            if negotiated && capable {
                assert_eq!(interfaces, &[[3, 0, 0], [1, 1, 0x20], [1, 2, 0x20]]);
            } else {
                assert_eq!(interfaces, &[[3, 0, 0]]);
            }
        }
        p.cleanup().unwrap();
    }
    let (mut hid, _) = device();
    assert_eq!(hid.transfer(control_out(PLAY, &[]), &mut []), Err(-32));
    assert_eq!(hid.transfer(audio_out(&[0; 384]), &mut []), Err(-32));
}

#[test]
fn playback_only_descriptors_and_controls_preserve_hid() {
    use streaming_usbip::Device;
    let (mut d, h) = audio_device();
    let mut buf = [0; 255];
    let size = d
        .transfer(input(0, 255, [0x80, 6, 0, 2, 0, 0, 255, 0]), &mut buf)
        .unwrap();
    assert_eq!(size, u16::from_le_bytes([buf[2], buf[3]]) as usize);
    assert_eq!(buf[4], 3);
    let mut endpoints = Vec::new();
    let mut descriptors = &buf[..size];
    while !descriptors.is_empty() {
        assert!(descriptors[0] >= 2);
        let (desc, rest) = descriptors.split_at(descriptors[0] as usize);
        if desc[1] == 5 {
            endpoints.push((desc[2], desc[3], u16::from_le_bytes([desc[4], desc[5]])));
        }
        descriptors = rest;
    }
    assert_eq!(endpoints, [(0x81, 3, 64), (2, 3, 64), (3, 9, 392)]);
    assert_eq!(
        d.transfer(input(0, 2, [0xa1, 2, 0, 1, 1, 4, 2, 0]), &mut buf),
        Ok(2)
    );
    assert_eq!(buf[..2], [1, 0]);
    assert_eq!(
        d.transfer(input(0, 14, [0xa1, 2, 0, 1, 1, 4, 14, 0]), &mut buf),
        Ok(14)
    );
    assert_eq!(
        buf[..14],
        [1, 0, 0x80, 0xbb, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0, 0]
    );
    assert_eq!(
        d.transfer(control_out(RATE, &44100u32.to_le_bytes()), &mut []),
        Err(-32)
    );
    assert_eq!(
        d.transfer(control_out(RATE, &48000u32.to_le_bytes()), &mut []),
        Ok(4)
    );
    assert_eq!(
        d.transfer(control_out([1, 11, 2, 0, 2, 0, 0, 0], &[]), &mut []),
        Err(-32)
    );
    let packet = [0x12; 384];
    assert_eq!(d.transfer(audio_out(&packet), &mut []), Err(-32));
    assert_eq!(d.transfer(control_out(PLAY, &[]), &mut []), Ok(0));
    assert_eq!(
        d.transfer(input(0, 1, [0x81, 10, 0, 0, 2, 0, 1, 0]), &mut buf),
        Ok(1)
    );
    assert_eq!(buf[0], 1);
    assert_eq!(d.transfer(audio_out(&[0; 400]), &mut []), Err(-32));
    assert_eq!(d.transfer(audio_out(&[0; 383]), &mut []), Err(-32));
    assert_eq!(d.transfer(input(3, 64, [0; 8]), &mut buf[..64]), Err(-32));
    assert_eq!(d.transfer(input(1, 64, [0; 8]), &mut buf[..64]), Ok(64));
    assert_eq!(h.reads(), 1);
    for _ in 0..6 {
        d.transfer(audio_out(&packet), &mut []).unwrap();
    }
    let mut rumble = [0; 48];
    rumble[..5].copy_from_slice(&[2, 1, 0, 192, 128]);
    d.transfer(output(&rumble), &mut []).unwrap();
    d.transfer(control_out(MUTE, &[1]), &mut []).unwrap();
    for _ in 0..5 {
        d.transfer(audio_out(&packet), &mut []).unwrap();
    }
    d.transfer(control_out(MUTE, &[0]), &mut []).unwrap();
    for _ in 0..4 {
        d.transfer(audio_out(&packet), &mut []).unwrap();
    }
    assert_eq!(
        h.feedback(),
        [GamepadEffect::Rumble {
            low: 32896,
            high: 49344
        }]
    );
    d.transfer(control_out(IDLE, &[]), &mut []).unwrap();
    assert_eq!(d.transfer(audio_out(&packet), &mut []), Err(-32));
    d.transfer(control_out(PLAY, &[]), &mut []).unwrap();
    d.transfer(audio_out(&packet), &mut []).unwrap();
    assert!(h.feedback().is_empty());
    d.transfer(control_out([0, 9, 0, 0, 0, 0, 0, 0], &[]), &mut [])
        .unwrap();
    assert_eq!(d.transfer(control_out(PLAY, &[]), &mut []), Err(-32));
    assert_eq!(d.transfer(audio_out(&packet), &mut []), Err(-32));
}

#[test]
fn usbip_iso_playback_returns_only_the_actuator_channels() {
    let (mut d, h) = audio_device();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream.set_nodelay(true).unwrap();
    let task = thread::spawn(move || {
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        peer.set_nodelay(true).unwrap();
        assert_eq!(serve(&mut peer, &mut d, false).unwrap(), Request::Import);
    });
    let mut c = Client::import(stream, "1-1").unwrap();
    assert_eq!(c.submit(control_out(PLAY, &[])).unwrap().status, 0);
    let mut data = Vec::new();
    let mut expected = Vec::new();
    for sample in 0..240u8 {
        let actuators = [sample, 0, 255 - sample, 0xff];
        data.extend([1, 2, 3, 4]);
        data.extend(actuators);
        expected.extend(actuators);
    }
    let lengths = [376, 392, 384, 384, 384];
    let (result, packets) = c.submit_iso(audio_out(&data), 0, &lengths).unwrap();
    assert_eq!((result.status, result.actual), (0, data.len()));
    assert_eq!(packets, lengths.map(|n| (n as usize, 0)));
    let effects = h.feedback();
    let [GamepadEffect::HapticsPcm(pcm)] = effects.as_slice() else {
        panic!("expected a single 5 ms actuator waveform")
    };
    assert_eq!(pcm.as_slice(), expected);
    drop(c);
    task.join().unwrap();
}

fn announce(pad: u8, pcm_haptics: bool) -> InputEvent {
    InputEvent::GamepadConnected {
        pad,
        family: GamepadFamily::PlayStation,
        capabilities: GamepadCapabilities {
            pcm_haptics,
            ..Default::default()
        },
    }
}

fn hid_only(device: DualSenseDevice) -> io::Result<Receiver> {
    use streaming_usbip::Device;
    assert_eq!(device.info().interfaces, [[3, 0, 0]]);
    Ok(Receiver(Arc::new(Mutex::new(Some(device)))))
}

#[test]
fn app_pcm_writers_cannot_outlive_controller_or_cross_session_boundaries() {
    let make_provider =
        || UsbIpGamepads::new(Desktop::default(), Logger::new(|_| Ok(())), hid_only);
    let (mut disabled, disabled_source) = make_provider().with_pcm_input(false);
    let mut d = Decision::default();
    disabled.apply(announce(0, true), &mut d).unwrap();
    assert!(disabled_source.open(0).is_err());
    let (mut p, source) = make_provider().with_pcm_input(true);
    assert!(matches!(source.open(0), Err(e) if e.kind() == io::ErrorKind::NotFound));
    p.apply(announce(0, false), &mut d).unwrap();
    assert!(source.open(0).is_err());
    p.apply(announce(0, true), &mut d).unwrap();
    let mut first = source.open(0).unwrap();
    assert!(matches!(source.clone().open(0), Err(e) if e.kind() == io::ErrorKind::AlreadyExists));
    assert!(source.open(1).is_err());
    let (mut other, other_source) = make_provider().with_pcm_input(true);
    other.apply(announce(0, true), &mut d).unwrap();
    let mut second = other_source.open(0).unwrap();
    let quad = [1, 2, 3, 4, 5, 6, 7, 8].repeat(240);
    assert_eq!(
        first.write_quad(&quad[..15]).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    first.write_quad(&quad).unwrap();
    assert!(other.poll_feedback(&mut d).unwrap().is_empty());
    let out = p.poll_feedback(&mut d).unwrap();
    let [
        GamepadFeedback {
            pad: 0,
            effect: GamepadEffect::HapticsPcm(pcm),
        },
    ] = out.as_slice()
    else {
        panic!("expected one effect on session one")
    };
    assert_eq!(pcm.as_slice(), [5, 6, 7, 8].repeat(240));
    p.apply(state(0, 0), &mut d).unwrap();
    p.apply(announce(0, true), &mut d).unwrap();
    assert_eq!(
        first.write_quad(&quad).unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
    let mut reconnected = source.open(0).unwrap();
    drop(first);
    assert!(source.open(0).is_err());
    reconnected.write_quad(&quad).unwrap();
    p.apply(announce(0, false), &mut d).unwrap();
    assert!(reconnected.write_quad(&quad).is_err());
    assert!(p.poll_feedback(&mut d).unwrap().is_empty());
    second.write_quad(&quad).unwrap();
    assert_eq!(other.poll_feedback(&mut d).unwrap().len(), 1);
    other.cleanup().unwrap();
    assert!(second.write_quad(&quad).is_err());
    assert!(matches!(other_source.open(0), Err(e) if e.kind() == io::ErrorKind::BrokenPipe));
    drop(p);
    assert!(matches!(source.open(0), Err(e) if e.kind() == io::ErrorKind::BrokenPipe));
}

#[test]
fn detached_playback_usb_device_cannot_access_hid_and_keeps_newest_pcm() {
    use streaming_usbip::Device;
    let (mut p, wave) = UsbIpGamepads::new(Desktop::default(), Logger::new(|_| Ok(())), hid_only)
        .with_pcm_input(true);
    let mut decision = Decision::default();
    p.apply(announce(1, true), &mut decision).unwrap();
    let mut sink = wave.open(1).unwrap();
    let mut buf = [0; 255];
    assert_eq!(sink.info().interfaces, [[1, 1, 0x20], [1, 2, 0x20]]);
    let n = sink
        .transfer(input(0, 255, [0x80, 6, 0, 2, 0, 0, 255, 0]), &mut buf)
        .unwrap();
    assert_eq!(n, u16::from_le_bytes([buf[2], buf[3]]) as usize);
    assert_eq!(buf[4], 2);
    let mut descriptors = &buf[..n];
    let mut interfaces = Vec::new();
    while !descriptors.is_empty() {
        let (desc, rest) = descriptors.split_at(descriptors[0] as usize);
        match desc[1] {
            4 => interfaces.push((desc[2], desc[3], desc[5])),
            11 => assert_eq!(desc[2], 0),
            5 => assert_eq!(desc[2], 3),
            _ => (),
        }
        descriptors = rest;
    }
    assert_eq!(interfaces, [(0, 0, 1), (1, 0, 1), (1, 1, 1)]);
    assert_eq!(
        sink.transfer(input(1, 64, [0; 8]), &mut buf[..64]),
        Err(-32)
    );
    assert_eq!(sink.transfer(output(&[2; 48]), &mut []), Err(-32));
    assert_eq!(
        sink.transfer(input(0, 128, [0xa1, 1, 9, 3, 0, 0, 128, 0]), &mut buf),
        Err(-32)
    );
    assert_eq!(sink.transfer(control_out(PLAY, &[]), &mut []), Err(-32));
    sink.transfer(control_out([1, 11, 1, 0, 1, 0, 0, 0], &[]), &mut [])
        .unwrap();
    for value in 0..10 {
        for _ in 0..5 {
            sink.transfer(audio_out(&[value; 384]), &mut []).unwrap();
        }
    }
    let effects = p.poll_feedback(&mut decision).unwrap();
    assert_eq!(effects.len(), 8);
    for (i, feedback) in effects.iter().enumerate() {
        assert_eq!(feedback.pad, 1);
        let GamepadEffect::HapticsPcm(pcm) = &feedback.effect else {
            panic!("expected PCM")
        };
        assert!(pcm.iter().all(|&v| usize::from(v) == i + 2));
    }
    p.cleanup().unwrap();
    assert_eq!(sink.transfer(audio_out(&[1; 384]), &mut []), Err(-19));
}
