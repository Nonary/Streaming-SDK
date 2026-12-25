//! One receiver per stream. Input is an authenticated, decrypted GameStream datagram.
//! Sequence and frame comparisons wrap. A frame is never reopened after delivery.
use crate::offer::Framing;
#[repr(C)]
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet {
    pub size: u32,
    pub flags: u32,
}
pub const LOST: u32 = 1;
pub const RECORD_START: u32 = 2;
pub const MAX_PACKETS: usize = 4096;
pub const MAX_BYTES: usize = MAX_PACKETS * 1024;
#[derive(Debug, Default)]
pub struct Frame {
    pub sequence: u32,
    pub rtp: u32,
    pub receive_us: u64,
    pub reassembled_us: u64,
    pub capture_host_us: u64,
    pub processing: u16,
    pub independent: bool,
    pub data: Vec<u8>,
    pub packets: Vec<Packet>,
    pub critical: u32,
}
impl Frame {
    pub fn valid_map(&self) -> bool {
        if self.data.is_empty()
            || self.data.len() > MAX_BYTES
            || self.packets.len() > MAX_PACKETS
            || self.critical as usize > self.packets.len()
        {
            return false;
        }
        if self.packets.is_empty() {
            return true;
        }
        let mut offset = 0usize;
        for (i, p) in self.packets.iter().enumerate() {
            if p.size == 0
                || p.flags > RECORD_START
                || (p.flags == LOST && (i == 0 || i < self.critical as usize))
            {
                return false;
            }
            offset = match offset.checked_add(p.size as usize) {
                Some(n) if n <= self.data.len() => n,
                _ => return false,
            };
        }
        offset == self.data.len()
    }
}
#[derive(Default, Debug)]
pub struct Stats {
    pub invalid: u32,
    pub late: u32,
    pub duplicates: u32,
    pub reordered: u32,
    pub dropped: u32,
}
#[derive(Clone, Copy, Debug)]
pub struct Report {
    pub sequence: u32,
    pub index: u8,
    pub count: u8,
    pub data: u16,
    pub parity: u16,
    pub got_data: u16,
    pub got_parity: u16,
    pub result: u8,
    pub highest: u16,
    pub next: u16,
    pub gaps: u16,
    pub percent: u8,
}
/// Recover marked data slots from full-width shards. The callback runs only
/// for repairable blocks and must leave received data unchanged.
pub type Repair = fn(&mut [Vec<u8>], &[u8], usize) -> bool;
struct Block {
    base: u16,
    data: usize,
    percent: u8,
    high: usize,
    got: usize,
    parity: usize,
    shards: Vec<Vec<u8>>,
}
struct Pending {
    id: u32,
    rtp: u32,
    first: u64,
    expires: u64,
    blocks: Vec<Option<Block>>,
}
pub struct Receiver {
    framing: Option<Framing>,
    width: usize,
    timing: bool,
    pending: Option<Pending>,
    last: Option<u32>,
    repair: Option<Repair>,
    pub stats: Stats,
    pub reports: Vec<Report>,
}
fn le16(p: &[u8]) -> u16 {
    u16::from_le_bytes([p[0], p[1]])
}
fn le32(p: &[u8]) -> u32 {
    u32::from_le_bytes(p[..4].try_into().unwrap())
}
impl Receiver {
    /// packet_size includes the NV header and excludes the 16-byte RTP header.
    pub fn new(
        framing: Option<Framing>,
        packet_size: usize,
        timing: bool,
        repair: Option<Repair>,
    ) -> Option<Self> {
        if !(256..=1392).contains(&packet_size)
            || matches!(framing, Some(Framing::Foundation | Framing::Helios))
        {
            return None;
        }
        Some(Self {
            framing,
            width: packet_size + 16,
            timing,
            pending: None,
            last: None,
            repair,
            stats: Stats::default(),
            reports: Vec::new(),
        })
    }
    pub fn first(&self) -> Option<(u32, u32)> {
        self.pending.as_ref().map(|p| (p.id, p.rtp))
    }
    /// Call after draining available datagrams, also during packet silence.
    pub fn expire(&mut self, now: u64) -> Option<Frame> {
        if self.pending.as_ref().is_some_and(|p| now >= p.expires) {
            self.finish(now)
        } else {
            None
        }
    }
    pub fn push(
        &mut self,
        p: &[u8],
        now: u64,
        deadline: Option<u64>,
        mut start: impl FnMut(u32, u32),
        mut emit: impl FnMut(Frame),
    ) {
        if p.len() <= 32 || p.len() > self.width || p[0] & 0xdf != 0x90 {
            self.stats.invalid += 1;
            return;
        }
        let id = le32(&p[20..]);
        let rtp = u32::from_be_bytes(p[4..8].try_into().unwrap());
        let seq = u16::from_be_bytes([p[2], p[3]]);
        let info = le32(&p[28..]);
        let index = ((info >> 12) & 1023) as usize;
        let data = (info >> 22) as usize;
        let percent = (info >> 4) as u8;
        let count = data + (data * percent as usize).div_ceil(100);
        let block = ((p[27] >> 4) & 3) as usize;
        let total = (p[27] >> 6) as usize + 1;
        if data == 0
            || index >= count
            || block >= total
            || (percent != 0 && count > 255)
            || (index < data && (p[24] & 1 == 0 || (p.len() != self.width && index + 1 != data)))
        {
            self.stats.invalid += 1;
            return;
        }
        if let Some(prev) = self.last {
            if (id.wrapping_sub(prev) as i32) < 0 || (id == prev && self.pending.is_none()) {
                self.stats.late += 1;
                return;
            }
            if id != prev
                && let Some(f) = self.finish(now)
            {
                emit(f);
            }
        }
        if self.pending.is_none() {
            self.last = Some(id);
            self.pending = Some(Pending {
                id,
                rtp,
                first: now,
                expires: now.saturating_add(100_000),
                blocks: (0..total).map(|_| None).collect(),
            });
            start(id, rtp);
        }
        let f = self.pending.as_mut().unwrap();
        if f.rtp != rtp || f.blocks.len() != total {
            self.stats.invalid += 1;
            return;
        }
        let base = seq.wrapping_sub(index as u16);
        let b = f.blocks[block].get_or_insert_with(|| Block {
            base,
            data,
            percent,
            got: 0,
            parity: 0,
            high: 0,
            shards: vec![Vec::new(); count],
        });
        if (b.base, b.data, b.percent) != (base, data, percent) {
            self.stats.invalid += 1;
            return;
        }
        if !b.shards[index].is_empty() {
            self.stats.duplicates += 1;
            return;
        }
        if index < b.high {
            self.stats.reordered += 1;
        }
        b.high = b.high.max(index);
        b.shards[index] = p.to_vec();
        if index < data {
            b.got += 1;
        } else {
            b.parity += 1;
        }
        if self.framing == Some(Framing::Records) && block + 1 == total {
            let tail = b.shards[data - 1].is_empty();
            let grace = if tail { 3000 } else { 1000 };
            let floor = if tail { 1200 } else { 250 };
            f.expires = now
                .saturating_add(grace)
                .min(deadline.unwrap_or(u64::MAX).max(now.saturating_add(floor)));
        }
        if f.blocks
            .iter()
            .all(|b| b.as_ref().is_some_and(|b| b.got + b.parity >= b.data))
            && let Some(f) = self.finish(now)
        {
            emit(f);
        }
    }
    fn finish(&mut self, now: u64) -> Option<Frame> {
        let mut p = self.pending.take()?;
        let mut frame = Frame {
            sequence: p.id,
            rtp: p.rtp,
            receive_us: p.first,
            reassembled_us: now,
            ..Frame::default()
        };
        let report_start = self.reports.len();
        let mut valid = true;
        let mut last_len = 0;
        let mut previous_end = None;
        let total = p.blocks.len();
        for (i, slot) in p.blocks.iter_mut().enumerate() {
            let Some(b) = slot else {
                valid = false;
                continue;
            };
            if previous_end.is_some_and(|n| n != b.base) {
                valid = false;
            }
            previous_end = Some(b.base.wrapping_add(b.shards.len() as u16));
            let mut rep = Report {
                sequence: p.id,
                index: i as u8,
                count: total as u8,
                data: b.data as u16,
                parity: (b.shards.len() - b.data) as u16,
                got_data: b.got as u16,
                got_parity: b.parity as u16,
                result: 1,
                percent: b.percent,
                highest: b.base.wrapping_add(b.high as u16),
                gaps: (b.high + 1 - b.got - b.parity) as u16,
                next: b
                    .base
                    .wrapping_add(b.shards.iter().take_while(|s| !s.is_empty()).count() as u16),
            };
            if b.got < b.data {
                let mut recovered = false;
                if b.got + b.parity >= b.data
                    && let Some(repair) = self.repair
                {
                    let marks: Vec<u8> = b.shards.iter().map(|s| s.is_empty() as u8).collect();
                    for s in &mut b.shards {
                        s.resize(self.width, 0);
                    }
                    recovered = repair(&mut b.shards, &marks, b.data);
                    if !recovered {
                        for (s, &mark) in b.shards.iter_mut().zip(&marks) {
                            if mark != 0 {
                                s.clear();
                            }
                        }
                    }
                }
                rep.result = if recovered {
                    2
                } else if self.framing == Some(Framing::Records) {
                    3
                } else {
                    valid = false;
                    0
                };
            }
            if self.reports.len() < 16 {
                self.reports.push(rep);
            }
            for (j, s) in b.shards[..b.data].iter().enumerate() {
                let lost = s.is_empty();
                let mut skip = 0;
                if i == 0 && j == 0 {
                    let size = if self.timing { 16 } else { 8 };
                    if s.len() < 32 + size || s[32] != 1 {
                        valid = false;
                        break;
                    }
                    let h = &s[32..];
                    skip = size;
                    frame.processing = le16(&h[1..]);
                    frame.independent = h[3] == 2 || self.framing.is_some();
                    last_len = le16(&h[4..]) as usize;
                    if self.framing == Some(Framing::Records) {
                        frame.critical = le16(&h[6..]) as u32;
                    }
                    if self.timing {
                        frame.capture_host_us = u64::from_le_bytes(h[8..16].try_into().unwrap());
                    }
                }
                let last = i + 1 == total && j + 1 == b.data;
                let n = if last && last_len != 0 {
                    last_len
                } else if lost {
                    self.width - 32
                } else {
                    s.len() - 32
                };
                if n <= skip
                    || n > self.width - 32
                    || (!lost && n > s.len() - 32)
                    || frame.data.len() + n - skip > MAX_BYTES
                    || (lost
                        && (frame.packets.len() < frame.critical as usize
                            || self.framing != Some(Framing::Records)))
                {
                    valid = false;
                    break;
                }
                let flags = if lost {
                    LOST
                } else if s[25] & 0x80 != 0 {
                    RECORD_START
                } else {
                    0
                };
                if lost {
                    frame.data.resize(frame.data.len() + n - skip, 0);
                } else {
                    frame.data.extend_from_slice(&s[32 + skip..32 + n]);
                }
                if self.framing.is_some() {
                    frame.packets.push(Packet {
                        size: (n - skip) as u32,
                        flags,
                    });
                }
            }
        }
        if valid && frame.valid_map() {
            Some(frame)
        } else {
            for r in &mut self.reports[report_start..] {
                r.result = 0;
            }
            self.stats.dropped += 1;
            None
        }
    }
}
