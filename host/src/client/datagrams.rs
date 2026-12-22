//! Per-picture observations. The SDK owns the compact representation shared
//! by the host and router. It never crosses the peer connection.
use super::{FrameSent, MAX_PACKET};

/// One locally accepted video datagram. Times bracket the successful send
/// call on a monotonic clock relative to this connection. They do not
/// measure transmission by the NIC, reception, decoding or presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SentDatagram {
    pub sequence: u16,
    /// UDP payload including transport headers, excluding UDP and IP headers.
    pub udp_bytes: u16,
    pub repair: bool,
    pub keyframe: bool,
    pub begin_ns: u64,
    pub end_ns: u64,
}

// Sequence is implicit in the complete, contiguous, wrapping range.
// Even the largest four-block picture fits a single bounded transfer.
const ROW: usize = 8 + 4 + 2 + 1;
const MAX_ROWS: usize = 4 * 1023;
const _: () = assert!(MAX_ROWS * ROW <= MAX_PACKET);

impl FrameSent {
    fn rows(self) -> usize {
        usize::from(self.last_sequence.wrapping_sub(self.first_sequence)) + 1
    }

    /// Transport adapter only. Reject gaps and incomplete observations.
    #[doc(hidden)]
    pub fn encode_datagrams(self, packets: &[SentDatagram]) -> Option<Vec<u8>> {
        if packets.len() != self.rows() || packets.len() > MAX_ROWS {
            return None;
        }
        let mut bytes = Vec::with_capacity(packets.len() * ROW);
        let mut previous = 0;
        for (i, p) in packets.iter().enumerate() {
            if p.sequence != self.first_sequence.wrapping_add(i as u16)
                || p.udp_bytes == 0
                || p.begin_ns < previous
                || p.keyframe != packets[0].keyframe
            {
                return None;
            }
            let duration = u32::try_from(p.end_ns.checked_sub(p.begin_ns)?).ok()?;
            bytes.extend(p.begin_ns.to_le_bytes());
            bytes.extend(duration.to_le_bytes());
            bytes.extend(p.udp_bytes.to_le_bytes());
            bytes.push(u8::from(p.repair) | (u8::from(p.keyframe) << 1));
            previous = p.end_ns;
        }
        Some(bytes)
    }
}

#[cfg(feature = "worker")]
impl super::ActionRequest {
    pub(super) fn unpack_datagrams(&mut self) -> Result<(), crate::interfaces::InterfaceError> {
        use crate::interfaces::InterfaceError::InvalidPayload;
        let Some(frame) = self.frame else {
            return Ok(());
        };
        if self.body.is_empty() && self.size == 0 {
            return Ok(()); // Identity-only subscription.
        }
        if !self.control
            || self.connection.is_none()
            || frame.rows() > MAX_ROWS
            || self.body.len() != self.size
            || self.size != frame.rows() * ROW
        {
            return Err(InvalidPayload);
        }
        let mut packets = Vec::with_capacity(frame.rows());
        let mut previous = 0;
        for (i, row) in self.body.as_chunks::<ROW>().0.iter().enumerate() {
            let begin_ns = u64::from_le_bytes(row[..8].try_into().unwrap());
            let duration = u32::from_le_bytes(row[8..12].try_into().unwrap());
            let udp_bytes = u16::from_le_bytes(row[12..14].try_into().unwrap());
            let flags = row[14];
            if flags > 3 || flags & 2 != self.body[14] & 2 || udp_bytes == 0 || begin_ns < previous
            {
                return Err(InvalidPayload);
            }
            let end_ns = begin_ns
                .checked_add(u64::from(duration))
                .ok_or(InvalidPayload)?;
            packets.push(SentDatagram {
                sequence: frame.first_sequence.wrapping_add(i as u16),
                udp_bytes,
                repair: flags & 1 != 0,
                keyframe: flags & 2 != 0,
                begin_ns,
                end_ns,
            });
            previous = end_ns;
        }
        self.datagrams = packets;
        self.body = Vec::new();
        self.size = 0;
        Ok(())
    }
}

#[cfg(all(test, feature = "worker"))]
mod tests {
    use super::*;
    use crate::client::ActionRequest;

    #[test]
    fn datagrams_are_complete_ordered_and_scoped_to_a_picture() {
        let frame = FrameSent {
            index: 20,
            rtp_timestamp: 35,
            first_sequence: u16::MAX,
            last_sequence: 0,
        };
        let first = SentDatagram {
            sequence: u16::MAX,
            udp_bytes: 1280,
            begin_ns: 9,
            end_ns: 12,
            repair: false,
            keyframe: true,
        };
        let last = SentDatagram {
            sequence: 0,
            repair: true,
            begin_ns: 15,
            end_ns: 15,
            ..first
        };
        let rows = [first, last];
        let encoded = frame.encode_datagrams(&rows).unwrap();
        let request = |body: Vec<u8>| ActionRequest {
            frame: Some(frame),
            control: true,
            connection: Some("play".into()),
            size: body.len(),
            body,
            ..Default::default()
        };
        assert!(frame.encode_datagrams(&rows[..1]).is_none());
        for invalid in [
            SentDatagram {
                sequence: 1,
                ..last
            },
            SentDatagram {
                keyframe: false,
                ..last
            },
            SentDatagram {
                begin_ns: 11,
                ..last
            },
            SentDatagram { end_ns: 14, ..last },
            SentDatagram {
                end_ns: u64::MAX,
                ..last
            },
            SentDatagram {
                udp_bytes: 0,
                ..last
            },
        ] {
            assert!(frame.encode_datagrams(&[first, invalid]).is_none());
        }
        for (index, value) in [(12, 0), (14, 4), (ROW, 1), (ROW + 14, 1)] {
            let mut broken = request(encoded.clone());
            broken.body[index] = value;
            if index == 12 {
                broken.body[13] = 0;
            }
            assert!(broken.unpack_datagrams().is_err());
            assert!(broken.datagrams.is_empty());
        }
        // A byte cap alone would let four additional shards through.
        let mut oversized = request(encoded[ROW..].repeat(MAX_ROWS + 1));
        let too_many = FrameSent {
            first_sequence: 0,
            last_sequence: MAX_ROWS as u16,
            ..frame
        };
        oversized.frame = Some(too_many);
        assert!(oversized.unpack_datagrams().is_err());
        let packets: Vec<_> = (0..=too_many.last_sequence)
            .map(|sequence| SentDatagram { sequence, ..last })
            .collect();
        assert!(too_many.encode_datagrams(&packets).is_none());
        let mut overflow = request(encoded.clone());
        overflow.body[..8].fill(255);
        assert!(overflow.unpack_datagrams().is_err());
        assert!(request(encoded[..ROW].to_vec()).unpack_datagrams().is_err());
        let mut unbound = request(encoded.clone());
        unbound.connection = None;
        assert!(unbound.unpack_datagrams().is_err());
        let mut control = request(encoded.clone());
        control.frame = None;
        control.unpack_datagrams().unwrap();
        assert_eq!(control.body, encoded);
        assert!(control.datagrams.is_empty());
        let mut valid = request(encoded);
        valid.unpack_datagrams().unwrap();
        assert_eq!(valid.datagrams, rows);
        assert!(valid.body.is_empty() && valid.size == 0);
    }
}
