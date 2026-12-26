//! Optional application endpoint for player one's actuator samples. Keep
//! callbacks on the viewer thread, outside the transport's critical section.
use super::{Family, Sample};
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};
use stream_compat::controller::HapticsPcm;

/// Send DualSense waveform feedback to an application-owned output in place
/// of the native PCM renderer. Other controller effects retain their routing.
pub struct HapticsOutput {
    callback: Box<dyn FnMut(HapticsPcm<'_>) + Send>,
    virtual_pad: bool,
}

impl HapticsOutput {
    /// Supply a fast callback for the primary PlayStation-family controller.
    /// Playback calls this on the viewer thread. Late samples are discarded.
    pub fn new(callback: impl FnMut(HapticsPcm<'_>) + Send + 'static) -> Self {
        Self {
            callback: Box::new(callback),
            virtual_pad: false,
        }
    }

    /// Select a synthetic neutral PlayStation-family input source for the
    /// stream. No physical gamepad is opened. Useful for hardware-free tests.
    pub fn virtual_pad(mut self) -> Self {
        self.virtual_pad = true;
        self
    }

    pub(super) fn synthetic(&self) -> bool {
        self.virtual_pad
    }

    pub(crate) fn probe() -> Option<Self> {
        let key = crate::application().haptics_probe_env?;
        if std::env::var_os(key).as_deref() != Some("1".as_ref()) {
            return None;
        }
        let mut counters = Probe::default();
        Some(Self::new(move |p| counters.consume(p)).virtual_pad())
    }
}

#[derive(Default)]
struct Probe {
    packets: u64,
    nonzero: u64,
    frames: u64,
}

impl Probe {
    fn consume(&mut self, packet: HapticsPcm<'_>) {
        self.packets += 1;
        self.frames += (packet.samples.len() / HapticsPcm::FRAME_BYTES) as u64;
        if packet.samples.iter().any(|&v| v != 0) {
            self.nonzero += 1;
            if self.nonzero == 1 {
                self.report();
            }
        }
    }

    fn report(&self) {
        println!(
            "[input] haptics probe packets={} nonzero={} frames={}",
            self.packets, self.nonzero, self.frames
        );
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.report();
    }
}

const LIMIT: usize = 8;
const MAX_AGE: Duration = Duration::from_millis(40);
struct Block {
    received: Instant,
    sequence: u32,
    samples: Box<[u8]>,
}

#[derive(Default)]
struct Mailbox {
    latest: Option<u32>,
    pending: VecDeque<Block>,
}

impl Mailbox {
    fn push(&mut self, packet: HapticsPcm<'_>) {
        if packet.controller != 0
            || self
                .latest
                .is_some_and(|last| packet.sequence.wrapping_sub(last) as i32 <= 0)
        {
            return;
        }
        self.latest = Some(packet.sequence);
        if self.pending.len() == LIMIT {
            self.pending.pop_front();
        }
        self.pending.push_back(Block {
            received: Instant::now(),
            sequence: packet.sequence,
            samples: packet.samples.into(),
        });
    }
}

// Like the native SDL callbacks, the active session owns this slot until
// the network worker joins. Never invoke application code under this lock.
static ACTIVE: Mutex<Option<Mailbox>> = Mutex::new(None);

pub(crate) fn deliver(packet: HapticsPcm<'_>) -> bool {
    let Ok(mut active) = ACTIVE.try_lock() else {
        return true;
    };
    let Some(mailbox) = active.as_mut() else {
        return false;
    };
    mailbox.push(packet);
    true
}

pub(super) struct Endpoint(HapticsOutput);

impl Endpoint {
    pub(super) fn attach(
        output: HapticsOutput,
        initial: &mut Sample,
    ) -> crate::control::Result<Self> {
        if initial.family != Family::PlayStation || initial.primary.is_none() {
            return Err("haptics output requires a PlayStation controller or virtual_pad()".into());
        }
        let mut active = ACTIVE.lock().unwrap();
        if active.is_some() {
            return Err("another controller haptics output is active".into());
        }
        *active = Some(Mailbox::default());
        initial.feedback.caps |= HapticsPcm::CAPABILITY;
        Ok(Self(output))
    }

    pub(super) fn drain(&mut self) {
        let mut batch = VecDeque::new();
        {
            let mut active = ACTIVE.lock().unwrap();
            if let Some(mailbox) = active.as_mut() {
                std::mem::swap(&mut mailbox.pending, &mut batch);
            }
        }
        for block in batch {
            if block.received.elapsed() <= MAX_AGE {
                (self.0.callback)(HapticsPcm {
                    controller: 0,
                    sequence: block.sequence,
                    samples: &block.samples,
                });
            }
        }
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        ACTIVE.lock().unwrap().take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn haptics_bounds_backlog_and_rejects_old_and_other_player_packets() {
        let mut queue = Mailbox::default();
        let mut add = |controller, sequence| {
            queue.push(HapticsPcm {
                controller,
                sequence,
                samples: &[1, 0, 2, 0],
            })
        };
        for seq in [u32::MAX, 0, u32::MAX, 0, 1, 2, 3, 4, 5, 6, 7, 8] {
            add(0, seq);
        }
        add(1, 9);
        add(0, 8);
        add(0, 4);
        assert_eq!(queue.pending.len(), LIMIT);
        assert!(queue.pending.iter().map(|b| b.sequence).eq(1..=8));
    }
}
