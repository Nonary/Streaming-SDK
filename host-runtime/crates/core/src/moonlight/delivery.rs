//! What a client's control messages say about the pictures it received.
//! Ordinary GameStream clients already report losses, repairs and long-term
//! reference acknowledgements. Only the hosted viewer receives this summary.
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Host to viewer. Sent only after the viewer accepts the offer.
pub const REPORT: u16 = 0x5512;
// Four seconds at 120 pictures per second, past any useful recovery.
const HISTORY: usize = 512;
const WINDOW: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Message {
    Keyframe,
    /// Pictures the client could not decode, including those that arrived
    /// intact but depend on a lost one.
    Lost {
        first: u32,
        last: u32,
    },
    /// The client received this long-term reference.
    Received(u32),
    /// Parity rebuilt the missing packets of this picture.
    Repaired(u32),
}

impl Message {
    pub fn parse(kind: u16, body: &[u8]) -> Option<Self> {
        let little = |at: usize| Some(u32::from_le_bytes(body.get(at..at + 4)?.try_into().ok()?));
        match kind {
            0x0302 => Some(Self::Keyframe),
            // A client that cannot name the loss still needs a new picture.
            0x0301 => Some(match (little(0), little(8)) {
                (Some(first), Some(last)) if first <= last => Self::Lost { first, last },
                _ => Self::Keyframe,
            }),
            0x0350 => little(0).map(Self::Received),
            0x5502 => {
                let count =
                    |at: usize| Some(u16::from_be_bytes(body.get(at..at + 2)?.try_into().ok()?));
                let (needed, data, parity) = (count(10)?, count(14)?, count(16)?);
                // The client reports an unrepairable picture as a loss too.
                (data < needed && u32::from(data) + u32::from(parity) >= u32::from(needed))
                    .then(|| Some(u32::from_be_bytes(body.get(..4)?.try_into().ok()?)))
                    .flatten()
                    .map(Self::Repaired)
            }
            _ => None,
        }
    }
}

/// One second of one connection. Counts cover pictures, not packets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub window_ms: u32,
    pub sent: u32,
    pub unusable: u32,
    pub repaired: u32,
    pub recoveries: u32,
    pub keyframe_requests: u32,
    pub acknowledged: u32,
    /// Mean time from sending a long-term reference to its acknowledgement.
    pub delivery_us: Option<u32>,
    pub round_trip_us: Option<u32>,
}

impl Report {
    pub const BYTES: usize = 36;

    /// Little-endian fields in declaration order. `u32::MAX` means unknown.
    pub fn body(&self) -> [u8; Self::BYTES] {
        let mut body = [0; Self::BYTES];
        let fields = [
            self.window_ms,
            self.sent,
            self.unusable,
            self.repaired,
            self.recoveries,
            self.keyframe_requests,
            self.acknowledged,
            self.delivery_us.unwrap_or(u32::MAX),
            self.round_trip_us.unwrap_or(u32::MAX),
        ];
        for (bytes, field) in body.as_chunks_mut::<4>().0.iter_mut().zip(fields) {
            *bytes = field.to_le_bytes();
        }
        body
    }
}

struct Picture {
    index: u32,
    sent: Instant,
    acknowledged: bool,
    unusable: bool,
    repaired: bool,
}

#[derive(Default)]
pub(super) struct Receipts {
    pictures: VecDeque<Picture>,
    since: Option<Instant>,
    report: Report,
    delivery: Duration,
}

impl Receipts {
    pub fn sent(&mut self, index: u32, now: Instant, recovered: bool) {
        self.report.sent += 1;
        self.report.recoveries += u32::from(recovered);
        if self.pictures.len() == HISTORY {
            self.pictures.pop_front();
        }
        self.pictures.push_back(Picture {
            index,
            sent: now,
            acknowledged: false,
            unusable: false,
            repaired: false,
        });
    }
    fn position(&self, index: u32) -> Option<usize> {
        let offset = index.checked_sub(self.pictures.front()?.index)? as usize;
        (offset < self.pictures.len()).then_some(offset)
    }

    pub fn observe(&mut self, messages: Vec<Message>, now: Instant) {
        for message in messages {
            match message {
                Message::Keyframe => self.report.keyframe_requests += 1,
                Message::Lost { first, last } => {
                    for picture in &mut self.pictures {
                        if (first..=last).contains(&picture.index)
                            && !std::mem::replace(&mut picture.unusable, true)
                        {
                            self.report.unusable += 1;
                        }
                    }
                }
                Message::Received(index) => {
                    if let Some(at) = self.position(index)
                        && !std::mem::replace(&mut self.pictures[at].acknowledged, true)
                    {
                        self.report.acknowledged += 1;
                        self.delivery += now.saturating_duration_since(self.pictures[at].sent);
                    }
                }
                Message::Repaired(index) => {
                    if let Some(at) = self.position(index)
                        && !std::mem::replace(&mut self.pictures[at].repaired, true)
                    {
                        self.report.repaired += 1;
                    }
                }
            }
        }
    }
    /// The finished window, about once per second.
    pub fn report(&mut self, now: Instant, round_trip: Option<Duration>) -> Option<Report> {
        let elapsed = now.saturating_duration_since(*self.since.get_or_insert(now));
        if elapsed < WINDOW {
            return None;
        }
        self.since = Some(now);
        let report = std::mem::take(&mut self.report);
        let delivery = std::mem::take(&mut self.delivery);
        let micros = |time: Duration| time.as_micros().min(u128::from(u32::MAX - 1)) as u32;
        Some(Report {
            window_ms: elapsed.as_millis().min(u128::from(u32::MAX)) as u32,
            delivery_us: (report.acknowledged != 0).then(|| micros(delivery / report.acknowledged)),
            round_trip_us: round_trip.map(micros),
            ..report
        })
    }
}

#[test]
fn repeats_count_once_and_unknown_pictures_do_not_contribute() {
    let mut receipts = Receipts::default();
    let now = Instant::now();
    receipts.sent(1, now, false);
    receipts.sent(2, now, false);
    assert!(receipts.report(now, None).is_none());
    for _ in 0..2 {
        receipts.observe(
            vec![
                Message::Received(1),
                Message::Repaired(1),
                Message::Lost { first: 2, last: 9 },
            ],
            now + Duration::from_millis(12),
        );
    }
    let report = receipts
        .report(now + WINDOW, Some(Duration::from_millis(10)))
        .unwrap();
    assert_eq!(
        (
            report.sent,
            report.unusable,
            report.repaired,
            report.acknowledged
        ),
        (2, 1, 1, 1)
    );
    assert_eq!(report.delivery_us, Some(12000));
    assert_eq!(&report.body()[32..], &10000u32.to_le_bytes());
}
