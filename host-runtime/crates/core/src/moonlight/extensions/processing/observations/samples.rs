//! Only the final paired input and pre-Opus mix boundaries can offer samples.
//! Keep one sequence per resource across endpoint reopens in a single PLAY.
use super::*;
use crate::client::stream::Session;
use std::sync::{Mutex, Weak};
use streaming_host_sdk::stream::{FeedbackHooks, GamepadEffect, InputEvent, InputHooks};

pub(super) struct Source {
    session: Weak<Session>,
    controllers: bool,
    slots: u16,
    counters: Mutex<[u64; 16]>,
    pub(super) retired: AtomicBool,
}

impl Source {
    pub(super) fn for_play(
        subject: &Subject,
        session: &Weak<Session>,
        controllers: bool,
        slots: u16,
    ) -> Option<Arc<Self>> {
        let client = session.upgrade()?;
        if subject.client.as_ref() != Some(&client.client.id)
            || (controllers && !client.controller_allowed())
            || (!controllers && client.input_only)
        {
            return None;
        }
        Some(Arc::new(Self {
            session: session.clone(),
            controllers,
            slots,
            counters: Mutex::default(),
            retired: AtomicBool::new(false),
        }))
    }
}

impl Availability {
    pub(super) fn can_offer(&self) -> bool {
        let Some(source) = &self.source else {
            return false;
        };
        #[cfg(windows)]
        if self.desktop.get().is_none() {
            return false;
        }
        !source.retired.load(Ordering::Acquire)
            && self.active()
            && source.session.upgrade().is_some_and(|session| {
                session.live()
                    && if source.controllers {
                        session.controller_allowed()
                            && !session
                                .controller_observation_retired
                                .load(Ordering::Acquire)
                    } else {
                        !session.input_only
                    }
            })
    }
}

impl Observers {
    pub(in crate::moonlight::extensions) fn start_samples(
        &mut self,
        stream: StreamInfo,
        subject: &Subject,
        live: Arc<AtomicBool>,
        session: &Weak<Session>,
        controllers: bool,
    ) {
        if self.pending.is_empty() {
            return;
        }
        let slots = self
            .pending
            .iter()
            .flat_map(|d| &d.leases)
            .fold(0, |mask, l| mask | l.slots());
        let Some(source) = Source::for_play(subject, session, controllers, slots) else {
            self.pending.clear();
            return;
        };
        self.start_with(stream, subject, live, Some(source));
    }

    pub(in crate::moonlight::extensions) fn pcm(
        &self,
    ) -> Option<impl Fn(&[[i16; 2]]) + Send + use<>> {
        let sender = self.sender.clone()?;
        let source = sender.live.source.clone()?;
        Some(move |block: &[[i16; 2]]| {
            if !sender.live.can_offer() {
                return;
            }
            let Ok(mut counters) = source.counters.try_lock() else {
                sender.missed.store(true, Ordering::Release);
                return;
            };
            let mut first_frame = counters[0];
            counters[0] = first_frame.saturating_add(block.len() as u64);
            // Even a malformed local source cannot enqueue more than one queue.
            for chunk in block.chunks(PcmObservation::MAX_FRAMES).take(CAPACITY) {
                let count = chunk.len();
                let mut samples = [[0; 2]; PcmObservation::MAX_FRAMES];
                samples[..count].copy_from_slice(chunk);
                if !sender.offer(Record::Pcm {
                    first_frame,
                    count,
                    samples,
                }) {
                    return;
                }
                first_frame += count as u64;
            }
            if block.len() > CAPACITY * PcmObservation::MAX_FRAMES {
                sender.missed.store(true, Ordering::Release);
            }
        })
    }

    pub(in crate::moonlight::extensions) fn attach_feedback(
        &self,
        hooks: &mut FeedbackHooks,
        pcm: bool,
    ) {
        let Some(sender) = self.sender.clone() else {
            return;
        };
        let Some(source) = sender.live.source.clone() else {
            return;
        };
        hooks.push_named("host.input.haptics-observe", move |(), next, _| {
            let messages = next.call(())?;
            if sender.live.can_offer() {
                for msg in messages.iter().take(CAPACITY) {
                    if msg.pad < 16 && source.slots & (1 << msg.pad) != 0 {
                        sender.feedback(&source, msg.pad, &msg.effect, pcm);
                    }
                }
                if messages.len() > CAPACITY {
                    sender.missed.store(true, Ordering::Release);
                }
            }
            Ok(messages)
        });
    }

    pub(in crate::moonlight::extensions) fn attach_pad(&self, hooks: &mut InputHooks) {
        let Some(sender) = self.sender.clone() else {
            return;
        };
        let Some(source) = sender.live.source.clone() else {
            return;
        };
        hooks.push_named("host.input.gamepad-observe", move |event, next, _| {
            if let Some(slot) = event.controller_slot().filter(|&p| p < 16)
                && source.slots & (1 << slot) != 0
                && sender.live.can_offer()
            {
                sender.pad(&source, slot, &event);
            }
            next.call(event)
        });
    }
}

impl Sender {
    fn offer(&self, report: Record) -> bool {
        if self.queue.try_send((Instant::now(), report)).is_err() {
            self.missed.store(true, Ordering::Release);
            return false;
        }
        true
    }

    fn feedback(&self, source: &Source, slot: u8, effect: &GamepadEffect, pcm: bool) {
        if !matches!(effect, GamepadEffect::Rumble { .. })
            && !(pcm && matches!(effect, GamepadEffect::HapticsPcm(_)))
        {
            return;
        }
        let Some(sequence) = self.next_sequence(source, slot) else {
            return;
        };
        match effect {
            GamepadEffect::Rumble { low, high } => {
                self.offer(Record::Rumble {
                    sequence,
                    slot,
                    low: *low,
                    high: *high,
                });
            }
            GamepadEffect::HapticsPcm(bytes) => {
                const N: usize = PcmObservation::MAX_FRAMES;
                for (i, frames) in bytes.as_chunks::<{ N * 4 }>().0.iter().enumerate() {
                    let mut samples = [[0; 2]; N];
                    for (pair, f) in samples.iter_mut().zip(frames.as_chunks::<4>().0) {
                        *pair = [
                            i16::from_le_bytes([f[0], f[1]]),
                            i16::from_le_bytes([f[2], f[3]]),
                        ];
                    }
                    if !self.offer(Record::Haptics {
                        sequence,
                        slot,
                        first_frame: (i * N) as u16,
                        samples,
                    }) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    fn next_sequence(&self, source: &Source, slot: u8) -> Option<u64> {
        let Ok(mut counters) = source.counters.try_lock() else {
            self.missed.store(true, Ordering::Release);
            return None;
        };
        let sequence = &mut counters[usize::from(slot)];
        *sequence = sequence.checked_add(1)?;
        Some(*sequence)
    }

    fn pad(&self, source: &Source, slot: u8, event: &InputEvent) {
        let control = match *event {
            InputEvent::GamepadState {
                active_mask,
                buttons,
                left_trigger,
                right_trigger,
                left_x,
                left_y,
                right_x,
                right_y,
                ..
            } if active_mask & (1 << slot) != 0 => GamepadControl::State {
                buttons,
                triggers: [left_trigger, right_trigger],
                sticks: [[left_x, left_y], [right_x, right_y]],
            },
            InputEvent::GamepadButton { usage, pressed, .. } => {
                GamepadControl::Button { usage, pressed }
            }
            InputEvent::GamepadAxis { usage, value, .. } => GamepadControl::Axis { usage, value },
            _ => return,
        };
        let Some(sequence) = self.next_sequence(source, slot) else {
            return;
        };
        self.offer(Record::Pad {
            sequence,
            slot,
            control,
        });
    }
}
