//! Preserve controller ownership and ordering by queueing complete reports.
//! The network worker sends every member of an admitted batch in order.
use super::*;
use stream_compat::controller as pad;
fn packet(kind: u32, body: &[u8], group: u8) -> Message {
    Message {
        kind: 0x206,
        body: pad::input(kind, body),
        group,
        delivery: 1,
    }
}
fn send(kind: u32, body: &[u8], group: u8) -> bool {
    enqueue(vec![packet(kind, body, group)])
}
pub(crate) fn desktop(event: crate::desktop::Message<'_>) -> bool {
    use crate::desktop::Message::*;
    match event {
        Key {
            code,
            down,
            modifiers,
        } => send(
            if down { 3 } else { 4 },
            &[0, code, 0x80, modifiers as u8, 0, 0],
            2,
        ),
        Button { button, down } => send(if down { 8 } else { 9 }, &[button], 3),
        Move { x, y } => send(7, &[x.to_be_bytes(), y.to_be_bytes()].concat(), 3),
        Position {
            x,
            y,
            width,
            height,
        } => send(
            5,
            &[x, y, 0, width.saturating_sub(1), height.saturating_sub(1)]
                .map(i16::to_be_bytes)
                .concat(),
            3,
        ),
        Scroll { x, y } => {
            let mut reports = Vec::new();
            if y != 0 {
                let amt = i16::from(y) * 120;
                reports.push(packet(10, &[amt, amt, 0].map(i16::to_be_bytes).concat(), 3));
            }
            if x != 0 {
                reports.push(packet(0x55000001, &(i16::from(x) * 120).to_be_bytes(), 3));
            }
            reports.is_empty() || enqueue(reports)
        }
        Text { text } => {
            if text.len() > 4096 {
                return false;
            }
            let mut batch = Vec::new();
            for c in text.chars() {
                let mut tmp = [0; 4];
                batch.push(packet(0x17, c.encode_utf8(&mut tmp).as_bytes(), 2));
            }
            enqueue(batch)
        }
        Contact {
            pen,
            phase,
            id,
            x,
            y,
            pressure,
            major,
            minor,
            rotation,
            tool,
            buttons,
            tilt,
        } => {
            if flags() & 1 == 0 {
                return false;
            }
            let mut body = if pen {
                vec![phase, tool, buttons, 0]
            } else {
                vec![phase, 0]
            };
            if !pen {
                body.extend(rotation.to_le_bytes());
                body.extend(id.to_le_bytes());
            }
            for v in [x, y, pressure] {
                body.extend(v.to_le_bytes());
            }
            if pen {
                body.extend(rotation.to_le_bytes());
                body.extend([tilt, 0]);
            }
            for v in [major, minor] {
                body.extend(v.to_le_bytes());
            }
            if pen {
                send(0x55000003, &body, 4)
            } else {
                send(0x55000002, &body, 5)
            }
        }
    }
}
fn report(id: u8, mask: u16, buttons: u32, triggers: [u8; 2], axes: [i16; 4]) -> Message {
    let mut body = [0x1a, u16::from(id), mask, 0x14, buttons as u16]
        .map(u16::to_le_bytes)
        .concat();
    body.extend(triggers);
    for v in axes {
        body.extend(v.to_le_bytes());
    }
    body.extend(
        [0x9c, (buttons >> 16) as u16, 0x55]
            .map(u16::to_le_bytes)
            .concat(),
    );
    packet(12, &body, 16 + id)
}
pub(crate) fn state(id: u8, mask: u16, buttons: u32, triggers: [u8; 2], axes: [i16; 4]) -> bool {
    id < 16 && enqueue(vec![report(id, mask, buttons, triggers, axes)])
}
pub(crate) fn arrive(
    id: u8,
    mask: u16,
    family: u8,
    buttons: u32,
    caps: u16,
    owner: u64,
    attributes: Option<&[u8]>,
) -> bool {
    if id >= 16 || family > 4 || mask & (1 << id) == 0 {
        return false;
    }
    let mut batch = Vec::new();
    let mut caps = caps | 1;
    let mut add = |body| {
        batch.push(Message {
            kind: 0x206,
            body,
            group: 16 + id,
            delivery: 1,
        })
    };
    if family == 2 && caps & 0x4000 != 0 {
        if let Some(binding) = pad::binding(id.into(), owner) {
            add(binding);
        } else {
            caps &= !0x4000;
        }
    } else if family != 4 {
        caps &= !0x4000;
    }
    let mut bytes = vec![id, family];
    bytes.extend(caps.to_le_bytes());
    bytes.extend(buttons.to_le_bytes());
    add(pad::input(0x55000004, &bytes));
    if family == 4 && caps & 0x4000 != 0 {
        let Some(payload) = attributes.and_then(|a| pad::attributes(id.into(), a)) else {
            return false;
        };
        add(payload);
    }
    batch.push(report(id, mask, 0, [0; 2], [0; 4]));
    enqueue(batch)
}
pub(crate) fn battery(id: u8, state: u8, pct: u8) -> bool {
    id < 16 && send(0x55000007, &[id, state, pct, 0], 16 + id)
}
pub(crate) fn motion(kind: u8, xyz: [f32; 3]) -> bool {
    if flags() & 2 == 0 {
        return true;
    }
    if !(1..=2).contains(&kind) {
        return false;
    }
    let mut body = vec![0, kind, 0, 0];
    for v in xyz {
        body.extend(v.to_le_bytes());
    }
    post(0x206, pad::input(0x55000006, &body), 32, 0)
}
pub(crate) fn touch(surface: u8, kind: u8, id: u32, xy: [f32; 3]) -> bool {
    if flags() & 2 == 0 {
        return true;
    }
    let mut body = vec![0, kind, 0, surface];
    body.extend(id.to_le_bytes());
    for v in xy {
        body.extend(v.to_le_bytes());
    }
    send(0x55000005, &body, 16)
}
#[cfg(sdl_controllers)]
unsafe extern "C" {
    fn ml_motors(pad: u16, lo: u16, hi: u16);
    fn ml_triggers(pad: u16, lo: u16, hi: u16);
    fn ml_motion_rate(pad: u16, kind: u8, rate: u16);
    fn ml_pad_light(pad: u16, r: u8, g: u8, b: u8);
    fn ml_pad_output(pad: u16, mask: u16, levels: *const u8);
    fn ml_pad_adaptive(pad: u16, flags: u8, l: u8, r: u8, left: *const u8, right: *const u8);
    fn ml_device_report(pad: u16, n: u8, raw: *const u8);
    fn ml_waveform(pad: u16, seq: u32, p: *const u8, n: u16);
    fn ml_pad_speaker(
        pad: u16,
        owner: u64,
        generation: u32,
        seq: u32,
        position: u64,
        flags: u16,
        p: *const u8,
        n: u16,
    );
    fn m7_pad_effect(kind: u32, low: u16, high: u16, seq: u32, data: *const u8, len: u16) -> i32;
}
pub(super) fn feedback(kind: u16, p: &[u8]) {
    if kind == pad::HapticsPcm::PACKET {
        #[cfg(sdl_controllers)]
        if let Some(packet) = pad::HapticsPcm::decode(p)
            && packet.controller == 0
            && !crate::input::haptics::deliver(packet)
        {
            // SAFETY: decode bounds the borrowed stereo samples to 240 frames.
            // The native endpoint copies them synchronously before returning.
            unsafe {
                ml_waveform(
                    packet.controller,
                    packet.sequence,
                    packet.samples.as_ptr(),
                    (packet.samples.len() / pad::HapticsPcm::FRAME_BYTES) as u16,
                );
            }
        }
        return;
    }
    let Some(id) = pad::feedback(kind, p) else {
        return;
    };
    let u16at = |n: usize| u16::from_le_bytes([p[n], p[n + 1]]);
    let u32at = |n: usize| u32::from_le_bytes(p[n..n + 4].try_into().unwrap());
    let u64at = |n: usize| u64::from_le_bytes(p[n..n + 8].try_into().unwrap());
    // Lengths and device numbers are checked by feedback. These callbacks
    // synchronously copy their borrowed payloads into device mailboxes.
    #[cfg(sdl_controllers)]
    unsafe {
        match kind {
            0x10b => ml_motors(id, u16at(6), u16at(8)),
            0x5500 => ml_triggers(id, u16at(2), u16at(4)),
            0x5501 => ml_motion_rate(id, p[4], u16at(2)),
            0x5502 => ml_pad_light(id, p[2], p[3], p[4]),
            0x5503 => ml_pad_adaptive(id, p[2], p[3], p[4], p[5..].as_ptr(), p[15..].as_ptr()),
            0x5504 => ml_device_report(id, p[2], p[3..].as_ptr()),
            0x5505 if id == 0 => {
                m7_pad_effect(
                    7,
                    p[2].into(),
                    p[3].into(),
                    0,
                    p[4..].as_ptr(),
                    3 * u16::from(p[3]),
                );
            }
            0x5506 => ml_pad_output(id, u16at(4), p[6..].as_ptr()),
            0x5602 => ml_pad_speaker(
                id,
                u64at(24),
                u32at(4),
                u32at(8),
                u64at(12),
                u16at(22),
                p[32..].as_ptr(),
                u16at(20),
            ),
            _ => (),
        }
    }
}

#[cfg(all(test, sdl_controllers))]
#[test]
fn virtual_haptics_receives_only_valid_primary_pcm_on_the_viewer_thread() {
    use crate::input::Capture;
    use std::sync::{Arc, Mutex};

    let received = Arc::new(Mutex::new(Vec::new()));
    let record = received.clone();
    let output = crate::HapticsOutput::new(move |pcm| {
        record
            .lock()
            .unwrap()
            .push((pcm.sequence, pcm.samples.to_vec()));
    })
    .virtual_pad();
    let (mut capture, _, _, launch) =
        Capture::open(Default::default(), true, None, None, Some(output)).unwrap();
    assert_eq!(
        (launch.connected, launch.playstation, launch.haptics_pcm),
        (1, 1, true)
    );
    let mut packet = [1, 1, 0, 0, 7, 0, 0, 0, 1, 0, 0, 0, 1, 2, 3, 4];
    feedback(0x5601, &packet[..15]);
    feedback(0x5601, &packet);
    feedback(0x5601, &packet);
    packet[2] = 1;
    packet[4] = 8;
    feedback(0x5601, &packet);
    assert!(received.lock().unwrap().is_empty());
    capture.refresh(true, 0).unwrap();
    assert_eq!(*received.lock().unwrap(), [(7, vec![1, 2, 3, 4])]);
    drop(capture);
    assert!(!crate::input::haptics::deliver(
        pad::HapticsPcm::decode(&packet).unwrap()
    ));
}
