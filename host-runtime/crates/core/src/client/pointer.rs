//! Moonlight Common C pointer packets. Each connection owns its contact IDs.
//! The host maps normalized coordinates to the selected output and dispatches
//! them through a helper scoped to the input provider.
use super::access::{MOUSE, PEN, TOUCH};

pub const CONTACTS: usize = 10;
pub const ABSOLUTE: u32 = 5;
pub const TOUCH_PACKET: u32 = 0x55000002;
pub const PEN_PACKET: u32 = 0x55000003;

pub use streaming_host_device_output::{Contact, Phase, Sample, Tool};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Position(u16, u16),
    Contact {
        tool: Tool,
        phase: Phase,
        sample: Sample,
    },
}

impl Event {
    pub fn permission(self) -> u32 {
        match self {
            Self::Position(..) => MOUSE,
            Self::Contact {
                tool: Tool::Touch(_),
                ..
            } => TOUCH,
            Self::Contact {
                tool: Tool::Pen { .. },
                ..
            } => PEN,
        }
    }
}

fn axis(bytes: &[u8]) -> Option<u16> {
    let value = f32::from_le_bytes(bytes.try_into().ok()?);
    value
        .is_finite()
        .then(|| (value.clamp(0., 1.) * 65535.).round() as u16)
}

fn optional_axis(bytes: &[u8]) -> Option<u16> {
    let value = f32::from_le_bytes(bytes.try_into().ok()?);
    if !value.is_finite() {
        return Some(0);
    }
    Some((value.clamp(0., 1.) * 65535.).round() as u16)
}

pub fn decode(kind: u32, data: &[u8]) -> Option<Event> {
    if kind == ABSOLUTE {
        let [xh, xl, yh, yl, 0, 0, wh, wl, hh, hl] = *data else {
            return None;
        };
        let scale = |v, size| {
            // The client sends the last pixel index on each axis.
            let max = i32::from(i16::from_be_bytes(size));
            let pos = i32::from(i16::from_be_bytes(v));
            (max > 0).then(|| ((pos.clamp(0, max) * 65535 + max / 2) / max) as u16)
        };
        return Some(Event::Position(
            scale([xh, xl], [wh, wl])?,
            scale([yh, yl], [hh, hl])?,
        ));
    }
    if data.len() != 28 {
        return None;
    }
    let phase = match data[0] {
        0 => Phase::Hover,
        1 => Phase::Down,
        2 => Phase::Up,
        3 => Phase::Move,
        4 => Phase::Cancel,
        5 if kind == PEN_PACKET => Phase::Buttons,
        6 => Phase::Leave,
        7 => Phase::CancelAll,
        _ => return None,
    };
    let (tool, start, angle) = match kind {
        TOUCH_PACKET if data[1] == 0 => (
            Tool::Touch(u32::from_le_bytes(data[4..8].try_into().ok()?)),
            8,
            2,
        ),
        PEN_PACKET if data[1] <= 2 && data[2] <= 7 && data[3] == 0 && data[19] == 0 => (
            Tool::Pen {
                eraser: data[1] == 2,
                buttons: data[2],
            },
            4,
            16,
        ),
        _ => return None,
    };
    // Button and cancellation packets carry no valid coordinates.
    let sample = if matches!(phase, Phase::Cancel | Phase::CancelAll | Phase::Buttons) {
        Sample::default()
    } else {
        let rot = u16::from_le_bytes([data[angle], data[angle + 1]]);
        Sample {
            x: axis(&data[start..start + 4])?,
            y: axis(&data[start + 4..start + 8])?,
            pressure: optional_axis(&data[start + 8..start + 12])?,
            rotation: (rot != u16::MAX).then_some(rot % 360),
            tilt: (kind == PEN_PACKET && data[18] <= 90).then_some(data[18]),
            major: optional_axis(&data[20..24])?,
            minor: optional_axis(&data[24..28])?,
        }
    };
    Some(Event::Contact {
        tool,
        phase,
        sample,
    })
}

#[derive(Default)]
pub struct Contacts {
    touch: [Option<Contact>; CONTACTS],
    pen: [Option<Contact>; 1],
}

/// A platform emits one complete touch frame at a time. The unchanged
/// contacts must remain present. Commit a transition only on acknowledgement.
pub trait Output {
    fn position(&mut self, x: u16, y: u16) -> std::io::Result<()>;
    fn frame(
        &mut self,
        contacts: &[Option<Contact>],
        changed: usize,
        phase: Phase,
    ) -> std::io::Result<()>;
}

impl Contacts {
    pub fn deliver(
        &mut self,
        output: &mut impl Output,
        event: Event,
        logger: &streaming_host_sdk::logging::Logger,
    ) -> streaming_host_sdk::outcome::Completion<std::io::Result<()>> {
        use streaming_host_sdk::{
            logging::{FailureAction, Warning},
            outcome::{Completion, Decision},
        };
        Completion::run(|decision| {
            let result = self.apply(output, event);
            match result.as_ref() {
                Ok(_) => decision.fulfill(()),
                Err(error) => {
                    let cause = match error.kind() {
                        std::io::ErrorKind::StorageFull => "All supported contacts are in use",
                        std::io::ErrorKind::InvalidData => "No matching pointer contact is active",
                        std::io::ErrorKind::PermissionDenied => "Desktop input access was denied",
                        std::io::ErrorKind::Unsupported => {
                            "The operating system lacks this pointer interface"
                        }
                        _ => "The selected desktop could not accept this pointer event",
                    };
                    *decision = Decision::explained(
                        logger,
                        Warning::new(
                            "Screen pointer input skipped",
                            cause,
                            "This event is skipped and the remaining input devices stay available",
                        )
                        .for_operation("client.pointer", FailureAction::FailOperation),
                    );
                }
            }
            result
        })
    }

    fn apply(&mut self, output: &mut impl Output, event: Event) -> std::io::Result<()> {
        use std::io::ErrorKind;
        let (tool, phase, sample) = match event {
            Event::Position(x, y) => return output.position(x, y),
            Event::Contact {
                tool,
                phase,
                sample,
            } => (tool, phase, sample),
        };
        let (slots, existing): (&mut [Option<Contact>], _) = match tool {
            Tool::Touch(_) => {
                let id = self
                    .touch
                    .iter()
                    .position(|c| c.is_some_and(|c| c.tool == tool));
                (&mut self.touch, id)
            }
            Tool::Pen { .. } => {
                let id = self.pen[0].map(|_| 0);
                (&mut self.pen, id)
            }
        };
        if phase == Phase::CancelAll {
            let mut result = Ok(());
            for index in 0..slots.len() {
                if slots[index].is_some() {
                    match output.frame(slots, index, Phase::Cancel) {
                        Ok(()) => slots[index] = None,
                        Err(e) => result = Err(e),
                    }
                }
            }
            return result;
        }
        let index = match existing {
            Some(i) => i,
            None if phase.ends() => return Ok(()), // already released
            None if matches!(phase, Phase::Down | Phase::Hover) => slots
                .iter()
                .position(Option::is_none)
                .ok_or(ErrorKind::StorageFull)?,
            _ => return Err(ErrorKind::InvalidData.into()),
        };
        let old = slots[index];
        let touching = old.is_some_and(|c| c.touching);
        let phase = match phase {
            Phase::Down if touching => Phase::Move,
            Phase::Move if !touching => return Err(ErrorKind::InvalidData.into()),
            p => p,
        };
        slots[index] = Some(match phase {
            Phase::Buttons => Contact {
                tool,
                ..old.ok_or(ErrorKind::InvalidData)?
            },
            Phase::Cancel | Phase::Leave => old.ok_or(ErrorKind::InvalidData)?,
            _ => Contact {
                tool,
                sample,
                touching: matches!(phase, Phase::Down | Phase::Move),
            },
        });
        match output.frame(slots, index, phase) {
            Ok(()) => {
                if phase.ends() {
                    slots[index] = None
                }
                Ok(())
            }
            Err(error) => {
                slots[index] = old;
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use streaming_host_sdk::logging::Logger;

    #[test]
    fn apollo_pointer_packets_have_independent_grants_and_finite_coordinates() {
        let mut payload = [0; 28];
        payload[0] = 1;
        payload[2..4].copy_from_slice(&355u16.to_le_bytes());
        payload[4..8].copy_from_slice(&42u32.to_le_bytes());
        payload[8..12].copy_from_slice(&0.5f32.to_le_bytes());
        payload[12..16].copy_from_slice(&1f32.to_le_bytes());
        let touch = decode(TOUCH_PACKET, &payload).unwrap();
        assert_eq!(touch.permission(), TOUCH);
        assert!(matches!(
            touch,
            Event::Contact {
                tool: Tool::Touch(42),
                phase: Phase::Down,
                sample: Sample {
                    x: 32768,
                    y: 65535,
                    rotation: Some(355),
                    ..
                }
            }
        ));
        // Non-finite optional telemetry (iPadOS/VoidLink UITouch) clamps to 0 instead of dropping Phase::Down.
        let mut nan_telemetry = payload;
        nan_telemetry[16..20].copy_from_slice(&f32::NAN.to_le_bytes());
        nan_telemetry[20..24].copy_from_slice(&f32::INFINITY.to_le_bytes());
        nan_telemetry[24..28].copy_from_slice(&f32::NEG_INFINITY.to_le_bytes());
        assert!(matches!(
            decode(TOUCH_PACKET, &nan_telemetry),
            Some(Event::Contact {
                tool: Tool::Touch(42),
                phase: Phase::Down,
                sample: Sample {
                    x: 32768,
                    y: 65535,
                    pressure: 0,
                    major: 0,
                    minor: 0,
                    ..
                }
            })
        ));
        payload[8..12].copy_from_slice(&f32::NAN.to_le_bytes());
        assert_eq!(decode(TOUCH_PACKET, &payload), None);
        payload[0] = 4;
        assert!(matches!(
            decode(TOUCH_PACKET, &payload),
            Some(Event::Contact {
                phase: Phase::Cancel,
                ..
            })
        ));
        let mut pen = [0; 28];
        pen[0] = 3;
        pen[1] = 2;
        pen[2] = 4;
        pen[18] = 60;
        pen[16..18].copy_from_slice(&90u16.to_le_bytes());
        pen[12..16].copy_from_slice(&0.25f32.to_le_bytes());
        let stylus = decode(PEN_PACKET, &pen).unwrap();
        assert_eq!(stylus.permission(), PEN);
        assert!(
            matches!(stylus, Event::Contact{sample,tool:Tool::Pen{eraser:true,buttons:4},..}
            if sample.pressure==16384 && sample.tilt_axes()==Some([-60,0]))
        );
        assert!(decode(PEN_PACKET, &pen[..27]).is_none());
        assert_eq!(decode(ABSOLUTE, &[0; 10]), None);
        let abs = decode(ABSOLUTE, &[0, 5, 0, 10, 0, 0, 0, 10, 0, 10]).unwrap();
        assert_eq!(abs, Event::Position(32768, 65535));
        assert_eq!(abs.permission(), MOUSE);
    }

    #[derive(Default)]
    struct Sink {
        frames: Vec<(usize, Phase)>,
        refuse: Option<usize>,
    }
    impl Output for Sink {
        fn position(&mut self, _: u16, _: u16) -> io::Result<()> {
            Ok(())
        }
        fn frame(&mut self, _: &[Option<Contact>], id: usize, phase: Phase) -> io::Result<()> {
            if self.refuse == Some(id) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            self.frames.push((id, phase));
            Ok(())
        }
    }

    #[test]
    fn apollo_rejected_frame_preserves_slots_and_cancel_continues_after_failure() {
        let log = Logger::with_diagnostics(|_| Err(io::Error::other("unavailable")));
        let mut sink = Sink::default();
        let mut device = Contacts::default();
        let mut send = |sink: &mut Sink, id, phase, ok| {
            let result = device.deliver(
                sink,
                Event::Contact {
                    tool: Tool::Touch(id),
                    phase,
                    sample: Sample::default(),
                },
                &log,
            );
            assert_eq!(result.result.is_ok(), ok);
            assert!(result.decision.check_result(ok).is_ok());
        };
        sink.refuse = Some(0);
        send(&mut sink, 100, Phase::Down, false);
        sink.refuse = None;
        send(&mut sink, 100, Phase::Move, false);
        for id in 0..CONTACTS {
            send(&mut sink, id as u32, Phase::Down, true);
        }
        send(&mut sink, 100, Phase::Down, false);
        sink.refuse = Some(1);
        send(&mut sink, 0, Phase::CancelAll, false);
        assert_eq!(
            sink.frames
                .iter()
                .filter(|(_, p)| *p == Phase::Cancel)
                .count(),
            CONTACTS - 1
        );
        sink.refuse = None;
        send(&mut sink, 0, Phase::CancelAll, true);
        assert_eq!(sink.frames.last(), Some(&(1, Phase::Cancel)));
        send(&mut sink, 100, Phase::Down, true);
        assert_eq!(sink.frames.last(), Some(&(0, Phase::Down)));
    }
}
