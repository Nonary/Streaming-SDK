//! Helios sends one unpadded codec packet per datagram, without the NV
//! short frame header. Its 10-bit FEC counts overflow on large frames.
use crate::video::{Frame, MAX_BYTES, MAX_PACKETS};
use std::collections::HashMap;

#[derive(Default)]
pub struct Receiver {
    last: Option<u32>,
    pending: Option<Pending>,
}

#[derive(Default)]
struct Pending {
    frame: Frame,
    parts: HashMap<u16, Vec<u8>>,
    first: Option<u16>,
    end: Option<u16>,
    bytes: usize,
}

impl Receiver {
    pub fn push(&mut self, p: &[u8], now: u64, mut start: impl FnMut(u32, u32)) -> Option<Frame> {
        if !(36..=1408).contains(&p.len())
            || !p.len().is_multiple_of(4)
            || p[0] != 0x90
            || p[24] & !6 != 1
            || p[26] != 0x10
            || p[27] != 0
        {
            return None;
        }
        let id = u32::from_le_bytes(p[20..24].try_into().ok()?);
        let seq = u16::from_be_bytes(p[2..4].try_into().ok()?);
        let rtp = u32::from_be_bytes(p[4..8].try_into().ok()?);
        if self.last != Some(id) {
            if self
                .last
                .is_some_and(|last| id.wrapping_sub(last) as i32 <= 0)
            {
                return None;
            }
            start(id, rtp);
            self.last = Some(id);
            self.pending = Some(Pending {
                frame: Frame {
                    sequence: id,
                    rtp,
                    independent: true,
                    receive_us: now,
                    processing: u16::from_le_bytes([p[12], p[13]]),
                    ..Frame::default()
                },
                ..Pending::default()
            });
        }
        let f = self.pending.as_mut()?;
        if f.frame.rtp != rtp || f.parts.contains_key(&seq) {
            return None;
        }
        if f.parts.len() == MAX_PACKETS
            || f.bytes + p.len() - 32 > MAX_BYTES
            || (p[24] & 4 != 0 && f.first.replace(seq).is_some())
            || (p[24] & 2 != 0 && f.end.replace(seq).is_some())
        {
            self.pending = None;
            return None;
        }
        f.bytes += p.len() - 32;
        f.parts.insert(seq, p[32..].to_vec());
        let first = f.first?;
        let count = usize::from(f.end?.wrapping_sub(first)) + 1;
        if count != f.parts.len() {
            return None;
        }
        let mut f = self.pending.take()?;
        f.frame.data.reserve(f.bytes);
        for index in 0..count {
            f.frame
                .data
                .extend_from_slice(f.parts.get(&first.wrapping_add(index as u16))?);
        }
        f.frame.reassembled_us = now;
        Some(f.frame)
    }
}
