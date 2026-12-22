// SPDX-License-Identifier: GPL-3.0-or-later
//! Ported from Vibeshine Canary b8e976613424391de207a79cc8dc6685f312682f,
//! src/pyrowave_policy.cpp and src/pyrowave_bandwidth.h.

use std::collections::HashMap;
use std::time::Instant;
use vibeshine_sdk::encoder::{FrameRate, PyroWaveConfig, PyroWaveFraming};

const BLOCK_HEADER_BYTES: usize = 8;
const SEQUENCE_HEADER_BYTES: usize = 8;
const PADDING_MAGIC: u32 = u32::MAX;
const PADDING_HEADER_BYTES: usize = 8;
const SHARD_OVERHEAD_BYTES: usize = 16;
const WIRE_OVERHEAD_BYTES: usize = 134;
const MAX_REED_SOLOMON_SHARDS: usize = 255;
const MAX_DETAIL_FEC_PERCENTAGE: f64 = 50.0;
pub(crate) const LENGTH_PREFIXED_PACKET_BOUNDARY: usize = 1024;

pub(crate) struct Budget {
    framing: PyroWaveFraming,
    packet_size: usize,
    frame_header: usize,
    critical_percentage: usize,
    min_parity_shards: usize,
    shard_payload: usize,
    frame_capacity: usize,
    bitstream_capacity: usize,
    wire_bitrate_bps: u64,
    stable_frame_size: bool,
    nominal_interval: f64,
    frame_interval: f64,
    last_frame: Option<Instant>,
    last_presentation_ns: Option<u64>,
    presentation_interval: Option<f64>,
    first_frame_since: Option<Instant>,
    bytes: usize,
    framed_bytes: usize,
    detail: DetailFec,
}

pub(crate) struct FrameBudget {
    last_frame: Option<Instant>,
    interval: f64,
    presentation_interval: Option<f64>,
    bytes: usize,
    framed_bytes: usize,
}

impl Budget {
    pub(crate) fn frame_budget(&self) -> FrameBudget {
        FrameBudget {
            last_frame: self.last_frame,
            interval: self.frame_interval,
            presentation_interval: self.presentation_interval,
            bytes: self.bytes,
            framed_bytes: self.framed_bytes,
        }
    }

    pub(crate) fn restore_frame_budget(&mut self, prior: FrameBudget) {
        self.last_frame = prior.last_frame;
        self.frame_interval = prior.interval;
        self.presentation_interval = prior.presentation_interval;
        self.bytes = prior.bytes;
        self.framed_bytes = prior.framed_bytes;
    }

    pub(crate) fn new(
        frame_rate: FrameRate,
        config: &PyroWaveConfig,
    ) -> Result<Self, &'static str> {
        if frame_rate.numerator == 0 || frame_rate.denominator == 0 {
            return Err("PyroWave requires a positive negotiated frame rate");
        }
        let packet_size = config.packet_size as usize;
        let frame_header = config.frame_header_bytes as usize;
        let payload = packet_size.saturating_sub(SHARD_OVERHEAD_BYTES);
        let critical_percentage = usize::from(config.critical_fec_percentage);
        let records = config.framing == PyroWaveFraming::Records;
        let critical_fec = critical_percentage != 0;
        let max_shards: usize = if critical_fec { 3000 } else { 4000 };
        let frame_capacity = max_shards
            .checked_mul(payload)
            .and_then(|bytes| bytes.checked_sub(frame_header))
            .ok_or("PyroWave packet geometry exceeds the frame capacity")?;
        if payload == 0 || frame_header < 8 || frame_header >= payload {
            return Err("PyroWave packet geometry cannot carry the negotiated frame header");
        }
        let bitstream_capacity = if records {
            frame_capacity
        } else {
            // In the worst case, each block has its own packet length prefix.
            (frame_capacity.saturating_sub(4) / (BLOCK_HEADER_BYTES + 4)) * BLOCK_HEADER_BYTES
        } & !3;
        if bitstream_capacity < SEQUENCE_HEADER_BYTES + BLOCK_HEADER_BYTES {
            return Err("PyroWave packet geometry cannot carry a codec frame");
        }
        let shard_payload = if records
            && payload.is_multiple_of(4)
            && frame_header.is_multiple_of(4)
            && payload - frame_header >= SEQUENCE_HEADER_BYTES + PADDING_HEADER_BYTES
        {
            payload
        } else {
            0
        };
        let nominal_interval = f64::from(frame_rate.denominator) / f64::from(frame_rate.numerator);
        let mut budget = Self {
            framing: config.framing,
            packet_size,
            frame_header,
            critical_percentage,
            min_parity_shards: config.min_parity_shards as usize,
            shard_payload,
            frame_capacity,
            bitstream_capacity,
            wire_bitrate_bps: config.wire_bitrate_bps,
            stable_frame_size: records && critical_fec,
            nominal_interval,
            frame_interval: nominal_interval,
            last_frame: None,
            last_presentation_ns: None,
            presentation_interval: None,
            first_frame_since: None,
            bytes: 0,
            framed_bytes: 0,
            detail: DetailFec::default(),
        };
        budget.update();
        Ok(budget)
    }

    pub(crate) fn set_bitrate(&mut self, bps: u64) {
        self.wire_bitrate_bps = bps;
        self.update();
    }

    pub(crate) fn on_frame(&mut self, when: Instant, presentation_ns: Option<u64>) -> usize {
        // For presentation-timed records, scheduler and capture delays do
        // not change the video rate or create room for extra detail parity.
        self.presentation_interval = self
            .last_presentation_ns
            .zip(presentation_ns.filter(|&stamp| stamp != 0))
            .and_then(|(last, current)| current.checked_sub(last))
            .filter(|&delta| delta != 0)
            .map(|delta| delta as f64 / 1_000_000_000.0)
            .filter(|_| self.stable_frame_size);
        let had_accepted_frame = self.last_frame.is_some();
        if let Some(last) = self.last_frame.or(self.first_frame_since) {
            if when <= last {
                self.bytes = 0;
                self.framed_bytes = 0;
                return 0;
            }
            self.frame_interval = self
                .presentation_interval
                .unwrap_or_else(|| when.duration_since(last).as_secs_f64());
        }
        self.last_frame = Some(when);
        self.update();
        if self.bytes < 16 && !had_accepted_frame && self.first_frame_since.is_none() {
            self.first_frame_since = Some(when);
        }
        self.bytes
    }

    pub(crate) fn accept_frame(&mut self, presentation_ns: Option<u64>) {
        self.first_frame_since = None;
        self.last_presentation_ns = presentation_ns.filter(|&stamp| stamp != 0);
    }

    pub(crate) fn bytes_per_frame(&self) -> usize {
        self.bytes
    }

    pub(crate) fn frame_capacity(&self) -> usize {
        self.frame_capacity
    }

    /// Maximum actual length-prefixed output for the current frame interval.
    pub(crate) fn framed_capacity(&self) -> usize {
        self.framed_bytes
    }

    pub(crate) fn frame_records(&self, bitstream: &[u8]) -> Result<(Vec<u8>, usize), &'static str> {
        write_record_frame(bitstream, self.shard_payload, self.bytes, self.frame_header)
    }

    /// Extra parity percentage and total frame allowance in wire bytes. The
    /// packetizer deducts baseline parity and overhead before spending it.
    pub(crate) fn detail_fec(&mut self, frame: &[u8], when: Instant) -> (u8, u64) {
        if self.stable_frame_size {
            self.detail.observe(
                frame,
                when,
                self.presentation_interval,
                self.nominal_interval,
                self.wire_bitrate_bps,
            )
        } else {
            (0, 0)
        }
    }

    fn update(&mut self) {
        let interval = if self.stable_frame_size {
            self.frame_interval.min(self.nominal_interval)
        } else {
            self.frame_interval
        };
        let raw_bytes =
            ((self.wire_bitrate_bps as f64) * interval / 8.0).min(f64::from(u32::MAX)) as usize;
        // Both formats spend a wire allowance: reserve per-packet overhead
        // and the short frame header before budgeting native codec bytes.
        let bytes = if self.framing == PyroWaveFraming::Records {
            self.framed_bytes = 0;
            self.payload_budget(raw_bytes)
        } else {
            // Legacy frames have no critical-prefix or detail parity in this
            // transport. Each native packet adds one length word; the encoder
            // may emit one packet for every eight-byte record. Its readback
            // allocation can contain eight bytes more than the codec budget.
            let packets = raw_bytes / self.packet_size.saturating_add(WIRE_OVERHEAD_BYTES);
            self.framed_bytes = packets
                .saturating_mul(self.packet_size - SHARD_OVERHEAD_BYTES)
                .saturating_sub(self.frame_header)
                .min(self.frame_capacity());
            (self.framed_bytes.saturating_sub(4) / (BLOCK_HEADER_BYTES + 4))
                .saturating_mul(BLOCK_HEADER_BYTES)
                .saturating_sub(SEQUENCE_HEADER_BYTES)
        };
        self.bytes = bytes.min(self.bitstream_capacity) & !3;
        if self.bytes < SEQUENCE_HEADER_BYTES + BLOCK_HEADER_BYTES {
            self.bytes = 0;
        }
    }

    fn protected_data_capacity(&self, packets: usize) -> usize {
        let packets = packets.min(MAX_REED_SOLOMON_SHARDS);
        if self.critical_percentage == 0 || packets <= self.min_parity_shards {
            return 0;
        }
        (packets - self.min_parity_shards).min(packets * 100 / (100 + self.critical_percentage))
    }

    fn payload_budget(&self, wire_bytes: usize) -> usize {
        let packets = wire_bytes / self.packet_size.saturating_add(WIRE_OVERHEAD_BYTES);
        let full = self.protected_data_capacity(MAX_REED_SOLOMON_SHARDS);
        let full_parity = if full != 0 {
            (full * self.critical_percentage)
                .div_ceil(100)
                .max(self.min_parity_shards)
        } else {
            0
        };
        // Reserve at most one full critical FEC block. A smaller frame can use
        // all remaining packets for the smaller critical block and its parity.
        let data_packets = self
            .protected_data_capacity(packets)
            .max(packets.saturating_sub(full_parity));
        data_packets
            .saturating_mul(self.packet_size - SHARD_OVERHEAD_BYTES)
            .saturating_sub(self.frame_header)
            & !3
    }
}

fn read_word(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().expect("validated header size"))
}

fn read_record(bytes: &[u8], allow_padding: bool) -> Option<(usize, Option<u32>)> {
    if bytes.len() < BLOCK_HEADER_BYTES {
        return None;
    }
    let header = read_word(bytes);
    let second_word = read_word(&bytes[4..]);
    let (size, index) = if header == PADDING_MAGIC && allow_padding {
        (
            (second_word as usize)
                .checked_mul(4)?
                .checked_add(PADDING_HEADER_BYTES)?,
            None,
        )
    } else {
        if header >> 31 != 0 {
            return None;
        }
        (
            (((header >> 16) & 0xfff) as usize) * 4,
            Some(second_word >> 8),
        )
    };
    (size >= BLOCK_HEADER_BYTES && size <= bytes.len()).then_some((size, index))
}

fn append_padding(out: &mut Vec<u8>, bytes: usize) {
    debug_assert!(bytes >= PADDING_HEADER_BYTES && bytes.is_multiple_of(4));
    let end = out.len() + bytes;
    out.extend_from_slice(&PADDING_MAGIC.to_le_bytes());
    out.extend_from_slice(&((bytes / 4 - 2) as u32).to_le_bytes());
    out.resize(end, 0);
}

fn coarse_block_count(width: u32, height: u32) -> u32 {
    // Four bands and three components at the coarsest of five wavelet levels.
    width.div_ceil(1024) * height.div_ceil(1024) * 12
}

fn write_record_frame(
    bitstream: &[u8],
    shard: usize,
    limit: usize,
    frame_header: usize,
) -> Result<(Vec<u8>, usize), &'static str> {
    if bitstream.len() > limit {
        return Err("PyroWave bitstream exceeded the negotiated frame budget");
    }
    if bitstream.len() < SEQUENCE_HEADER_BYTES {
        return Err("PyroWave bitstream omitted the sequence header");
    }
    let sequence = read_word(bitstream);
    if sequence >> 31 == 0 || sequence == PADDING_MAGIC {
        return Err("PyroWave bitstream has an invalid sequence header");
    }
    let coarse_count = coarse_block_count((sequence & 0x3fff) + 1, ((sequence >> 14) & 0x3fff) + 1);
    let (mut coarse, mut fine) = (Vec::new(), Vec::new());
    let mut bytes = &bitstream[SEQUENCE_HEADER_BYTES..];
    while !bytes.is_empty() {
        let Some((size, Some(index))) = read_record(bytes, false) else {
            return Err("PyroWave bitstream has a malformed block record");
        };
        let (record, rest) = bytes.split_at(size);
        if index < coarse_count {
            coarse.push(record);
        } else {
            fine.push(record);
        }
        bytes = rest;
    }
    if shard == 0 {
        return Ok((bitstream.to_vec(), 0));
    }

    // Leave space for alignment without reserving the whole wire budget
    // on simple pictures. A small amount of padding otherwise copies the
    // entire completed frame when the last record grows the vector.
    let mut out = Vec::with_capacity(limit.min(bitstream.len() + 2 * shard));
    out.extend_from_slice(&bitstream[..SEQUENCE_HEADER_BYTES]);
    // Every record must be sent, so only the unused allowance can fund
    // padding. Stop packing as soon as the unpadded layout is inevitable.
    let mut slack = limit - bitstream.len();
    if append_group(&mut out, &coarse, shard, frame_header, &mut slack).is_some() {
        let critical_bytes = out.len();
        if append_group(&mut out, &fine, shard, frame_header, &mut slack).is_some() {
            return Ok((out, critical_bytes));
        }
    }
    // Padding would exceed the cap. Retain the coarse prefix for baseline FEC.
    out.truncate(SEQUENCE_HEADER_BYTES);
    for record in coarse {
        out.extend_from_slice(record);
    }
    let critical_bytes = out.len();
    for record in fine {
        out.extend_from_slice(record);
    }
    Ok((out, critical_bytes))
}

fn append_group(
    out: &mut Vec<u8>,
    records: &[&[u8]],
    shard: usize,
    frame_header: usize,
    slack: &mut usize,
) -> Option<()> {
    let remaining = |position| shard - (position + frame_header) % shard;
    let mut ordinary = Vec::with_capacity(records.len());
    for &record in records {
        if record.len() + PADDING_HEADER_BYTES <= shard {
            ordinary.push(record);
            continue;
        }
        // Large records can span shards. Shift a record if it would leave a
        // four-byte remainder that cannot fit the smallest padding record.
        if record.len() % shard == remaining(out.len()) - 4 {
            *slack = slack.checked_sub(PADDING_HEADER_BYTES)?;
            append_padding(out, PADDING_HEADER_BYTES);
        }
        out.extend_from_slice(record);
    }

    if ordinary.is_empty() {
        return Some(());
    }
    let mut index = FitIndex::new(&ordinary);
    for _ in 0..ordinary.len() {
        let room = remaining(out.len());
        let first = index.earliest();
        let mut chosen = if ordinary[first].len() <= room {
            first
        } else {
            index.first_fit(room / 4)
        };
        if chosen != usize::MAX && room - ordinary[chosen].len() == 4 {
            let exact = index.exact(room / 4);
            let with_padding = index.first_fit(room.saturating_sub(PADDING_HEADER_BYTES) / 4);
            chosen = exact.min(with_padding);
        }
        if chosen == usize::MAX {
            *slack = slack.checked_sub(room)?;
            append_padding(out, room);
            chosen = index.first_fit(shard / 4);
        }
        let record = ordinary[chosen];
        index.remove(record.len() / 4);
        out.extend_from_slice(record);
    }
    Some(())
}

/// Count-sort record indices by size. The segment tree stores the earliest
/// remaining record in each bucket and supports first-fit prefix queries.
struct FitIndex {
    heads: Vec<usize>,
    order: Vec<usize>,
    ends: Vec<usize>,
    first: Vec<usize>,
}

impl FitIndex {
    fn new(records: &[&[u8]]) -> Self {
        // Oversized records were already emitted. Size the index for the
        // remaining records rather than the codec's entire 12-bit range.
        let largest = records.iter().map(|record| record.len() / 4).max().unwrap();
        let leaves = (largest + 1).next_power_of_two();
        let mut heads = vec![0; leaves + 1];
        for record in records {
            heads[record.len() / 4 + 1] += 1;
        }
        for bucket in 0..leaves {
            heads[bucket + 1] += heads[bucket];
        }
        let ends = heads[1..].to_vec();
        heads.truncate(leaves);
        let mut next = heads.clone();
        let mut order = vec![0; records.len()];
        for (index, record) in records.iter().enumerate() {
            let bucket = record.len() / 4;
            order[next[bucket]] = index;
            next[bucket] += 1;
        }
        let mut first = vec![usize::MAX; leaves * 2];
        for (bucket, (&head, &end)) in heads.iter().zip(&ends).enumerate() {
            if head < end {
                first[leaves + bucket] = order[head];
            }
        }
        for branch in (1..leaves).rev() {
            first[branch] = first[branch * 2].min(first[branch * 2 + 1]);
        }
        Self {
            heads,
            order,
            ends,
            first,
        }
    }

    fn earliest(&self) -> usize {
        self.first[1]
    }

    fn first_fit(&self, words: usize) -> usize {
        let leaves = self.heads.len();
        if words >= leaves - 1 {
            return self.earliest();
        }
        let (mut start, mut end) = (leaves, leaves + words + 1);
        let mut first = usize::MAX;
        while start < end {
            if start % 2 != 0 {
                first = first.min(self.first[start]);
                start += 1;
            }
            if end % 2 != 0 {
                end -= 1;
                first = first.min(self.first[end]);
            }
            start /= 2;
            end /= 2;
        }
        first
    }

    fn exact(&self, words: usize) -> usize {
        if words < self.heads.len() {
            self.first[self.heads.len() + words]
        } else {
            usize::MAX
        }
    }

    fn remove(&mut self, words: usize) {
        self.heads[words] += 1;
        let head = self.heads[words];
        let mut node = self.heads.len() + words;
        self.first[node] = if head < self.ends[words] {
            self.order[head]
        } else {
            usize::MAX
        };
        while node > 1 {
            node /= 2;
            self.first[node] = self.first[node * 2].min(self.first[node * 2 + 1]);
        }
    }
}

pub(crate) fn write_length_prefixed_frame<'a>(
    packets: impl ExactSizeIterator<Item = &'a [u8]>,
    limit: usize,
) -> Result<Vec<u8>, &'static str> {
    let count = u32::try_from(packets.len())
        .ok()
        .filter(|&count| {
            (1..=i32::MAX as u32).contains(&count) && count as usize <= limit.saturating_sub(4) / 5
        })
        .ok_or("Invalid PyroWave packet count")?;
    let mut out = Vec::new();
    out.extend_from_slice(&count.to_le_bytes());
    for packet in packets {
        let len = u32::try_from(packet.len())
            .ok()
            .filter(|&len| len != 0)
            .ok_or("Invalid PyroWave packet length")?;
        if packet.len() > limit.saturating_sub(out.len()).saturating_sub(4) {
            return Err("PyroWave packets exceeded the negotiated frame capacity");
        }
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(packet);
    }
    Ok(out)
}

#[derive(Default)]
struct DetailFec {
    previous_blocks: HashMap<u32, u64>,
    previous_record_bytes: usize,
    previous_format: u64,
    previous_time: Option<Instant>,
    interval: f64,
    stable_seconds: f64,
}

impl DetailFec {
    fn observe(
        &mut self,
        frame: &[u8],
        when: Instant,
        presentation_interval: Option<f64>,
        nominal: f64,
        bitrate: u64,
    ) -> (u8, u64) {
        let elapsed = presentation_interval.unwrap_or_else(|| {
            self.previous_time
                .and_then(|last| when.checked_duration_since(last))
                .map_or(0.0, |interval| interval.as_secs_f64())
        });
        if elapsed > 0.0 && elapsed <= nominal * 1.01 {
            *self = Self {
                previous_time: Some(when),
                interval: elapsed,
                ..Self::default()
            };
            return (0, 0);
        }
        let Some(similar) = self.compare_records(frame) else {
            *self = Self::default();
            return (0, 0);
        };
        self.previous_time = Some(when);
        if elapsed <= 0.0 || elapsed > 0.25 {
            self.interval = 0.0;
            self.stable_seconds = 0.0;
            return (0, 0);
        }
        self.interval = if self.interval > 0.0 {
            self.interval + (elapsed / (0.25 + elapsed)) * (elapsed - self.interval)
        } else {
            elapsed
        };
        let cadence = self.interval.min(elapsed);
        self.stable_seconds = if similar && cadence > nominal * 1.01 {
            self.stable_seconds + elapsed.min(0.05)
        } else {
            0.0
        };
        if self.stable_seconds < 0.25 {
            return (0, 0);
        }
        (
            (100.0 * (cadence / nominal - 1.0)).clamp(0.0, MAX_DETAIL_FEC_PERCENTAGE) as u8,
            (bitrate as f64 * cadence.min(0.05) / 8.0) as u64,
        )
    }

    fn compare_records(&mut self, frame: &[u8]) -> Option<bool> {
        let mut records = frame.get(SEQUENCE_HEADER_BYTES..)?;
        let first = read_word(frame);
        let second = read_word(&frame[4..]);
        let count = (second & 0xffffff) as usize;
        if first >> 31 == 0
            || first == PADDING_MAGIC
            || (second >> 24) & 3 != 0
            || count == 0
            || count > records.len() / BLOCK_HEADER_BYTES
        {
            return None;
        }
        let format = (u64::from(first & 0x8fffffff) << 32) | u64::from(second & 0xff000000);
        let mut hashes = HashMap::with_capacity(count);
        let (mut unchanged, mut record_bytes) = (0, 0);
        while !records.is_empty() {
            let (size, index) = read_record(records, true)?;
            let (record, rest) = records.split_at(size);
            records = rest;
            if let Some(index) = index {
                // The three sequence bits can change while content is stable.
                let hash = record.iter().enumerate().fold(
                    14695981039346656037u64,
                    |hash, (offset, byte)| {
                        let value = if offset == 3 { byte & 0x8f } else { *byte };
                        (hash ^ u64::from(value)).wrapping_mul(1099511628211)
                    },
                );
                if hashes.insert(index, hash).is_some() {
                    return None;
                }
                if format == self.previous_format && self.previous_blocks.get(&index) == Some(&hash)
                {
                    unchanged += size;
                }
                record_bytes += size;
            }
        }
        if hashes.len() != count {
            return None;
        }
        let similar =
            unchanged as f64 >= 0.75 * record_bytes.max(self.previous_record_bytes) as f64;
        self.previous_blocks = hashes;
        self.previous_format = format;
        self.previous_record_bytes = record_bytes;
        Some(similar)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const SHARD: usize = 1376;

    fn config() -> PyroWaveConfig {
        PyroWaveConfig {
            wire_bitrate_bps: 800_000_000,
            packet_size: 1392,
            frame_header_bytes: 8,
            min_parity_shards: 2,
            critical_fec_percentage: 20,
            framing: PyroWaveFraming::Records,
            peer_link_bps: 0,
            peer_pace_bps: 0,
        }
    }

    fn fps(numerator: u32) -> FrameRate {
        FrameRate {
            numerator,
            denominator: 1,
        }
    }

    fn bitstream(words: &[u32]) -> Vec<u8> {
        let mut frame = Vec::new();
        frame.extend_from_slice(&(0x8000_0000u32 | 1919 | (1079 << 14)).to_le_bytes());
        frame.extend_from_slice(&(words.len() as u32).to_le_bytes());
        for (index, &words) in words.iter().enumerate() {
            frame.extend_from_slice(&(0x5a5a | (words << 16)).to_le_bytes());
            frame.extend_from_slice(&(7 | ((index as u32) << 8)).to_le_bytes());
            for marker in 2..words {
                frame.extend_from_slice(&(((index as u32) << 12) | marker).to_le_bytes());
            }
        }
        frame
    }

    fn inspect(frame: &[u8]) -> impl Iterator<Item = (usize, &[u8], Option<u32>)> {
        let mut position = 8;
        std::iter::from_fn(move || {
            let tail = &frame[position..];
            if tail.is_empty() {
                return None;
            }
            let (size, index) = read_record(tail, true).expect("valid record");
            let offset = position;
            position += size;
            Some((offset, &tail[..size], index))
        })
    }

    #[test]
    fn negotiated_wire_and_frame_limits_match_canary() {
        let start = Instant::now();
        let mut budget = Budget::new(fps(120), &config()).unwrap();
        assert_eq!(budget.on_frame(start, None), 692_120);
        assert_eq!(budget.frame_capacity(), 3000 * SHARD - 8);
        assert_eq!(
            budget.on_frame(start + Duration::from_secs(10), None),
            692_120
        );
        budget.set_bitrate(400_000_000);
        assert_eq!(budget.bytes_per_frame(), 316_472);
        let later = start + Duration::from_secs(10) + Duration::from_millis(4);
        assert_eq!(budget.on_frame(later, None), 109 * SHARD - 8);
        assert_eq!(budget.on_frame(later, None), 0);
        assert_eq!(budget.on_frame(start, None), 0);

        let mut transport = config();
        transport.frame_header_bytes = 72;
        let reserve = Budget::new(fps(120), &transport).unwrap();
        assert_eq!(reserve.bytes_per_frame(), 692_120 - 64);
        transport.packet_size = 16;
        assert!(Budget::new(fps(120), &transport).is_err());
    }

    #[test]
    fn stable_presentations_use_one_budget_despite_encoder_handoff_jitter() {
        let start = Instant::now();
        let mut budget = Budget::new(fps(116), &config()).unwrap();
        let first_ns = 1_000_000_000;
        let period_ns = 8_620_690;
        let records = bitstream(&[12; 10]);
        let base_budget = budget.on_frame(start, Some(first_ns));
        budget.accept_frame(Some(first_ns));

        for (i, handoff_ms) in [5, 19, 25, 37, 41, 51].into_iter().enumerate() {
            let presentation_ns = first_ns + (i as u64 + 1) * period_ns;
            let when = start + Duration::from_millis(handoff_ms);
            assert_eq!(budget.on_frame(when, Some(presentation_ns)), base_budget);
            assert_eq!(budget.detail_fec(&records, when), (0, 0));
            budget.accept_frame(Some(presentation_ns));
        }
        let reset = start + Duration::from_millis(55);
        assert!(budget.on_frame(reset, Some(1)) < base_budget);
    }

    #[test]
    fn a_busy_source_retry_preserves_the_last_accepted_frame_rate() {
        let start = Instant::now();
        let mut budget = Budget::new(fps(120), &config()).unwrap();
        budget.on_frame(start, None);
        let prior = budget.frame_budget();
        let retry = start + Duration::from_millis(8);
        budget.on_frame(retry - Duration::from_millis(1), None);
        budget.restore_frame_budget(prior);
        let mut uninterrupted = Budget::new(fps(120), &config()).unwrap();
        uninterrupted.on_frame(start, None);
        assert_eq!(
            budget.on_frame(retry, None),
            uninterrupted.on_frame(retry, None)
        );
    }

    #[test]
    fn a_low_budget_busy_retry_preserves_the_next_frame_allowance() {
        let mut transport = config();
        transport.framing = PyroWaveFraming::LengthPrefixed;
        transport.critical_fec_percentage = 0;
        transport.wire_bitrate_bps = 800_000;
        let mut budget = Budget::new(fps(60), &transport).unwrap();
        let start = Instant::now();
        assert!(budget.on_frame(start, None) >= 16);

        let prior = budget.frame_budget();
        assert_eq!(budget.on_frame(start + Duration::from_millis(1), None), 0);
        budget.restore_frame_budget(prior);

        assert!(budget.on_frame(start + Duration::from_millis(16), None) >= 16);
    }

    #[test]
    fn low_budget_retries_before_the_first_accepted_frame_accumulate_elapsed_allowance() {
        let mut transport = config();
        transport.framing = PyroWaveFraming::LengthPrefixed;
        transport.critical_fec_percentage = 0;
        transport.wire_bitrate_bps = 800_000;
        let mut budget = Budget::new(fps(60), &transport).unwrap();
        assert!(budget.bytes_per_frame() >= 16);

        // A valid session can receive a bitrate reduction before its first
        // submission. With no accepted-frame timestamp, retry rollback must
        // retain the start of the low-budget interval.
        budget.set_bitrate(80_000);
        let start = Instant::now();
        let prior = budget.frame_budget();
        assert_eq!(budget.on_frame(start, None), 0);
        budget.restore_frame_budget(prior);

        let retry = start + Duration::from_millis(170);
        assert!(budget.on_frame(retry, None) >= 16);
        budget.accept_frame(None);

        // Once a frame is accepted, the next allowance follows normal frame
        // cadence instead of reusing the accumulated startup interval.
        assert_eq!(budget.on_frame(retry + Duration::from_millis(17), None), 0);
    }

    #[test]
    fn length_prefixed_layout_and_capacity_are_bounded() {
        let mut transport = config();
        transport.framing = PyroWaveFraming::LengthPrefixed;
        transport.wire_bitrate_bps = 600_000_000;
        let mut budget = Budget::new(fps(120), &transport).unwrap();
        let start = Instant::now();
        assert!(budget.on_frame(start, None) < 625_000);
        budget.set_bitrate(300_000_000);
        assert!(budget.bytes_per_frame() < 312_500);
        let next = start + Duration::from_micros(16_667);
        assert!(budget.on_frame(next, None) < 625_012);
        assert_eq!(budget.frame_capacity(), 3000 * SHARD - 8);
        let packets = [&[1, 2, 3, 4][..], &[5, 6, 7, 8, 9, 10][..]];
        let frame = [
            2, 0, 0, 0, 4, 0, 0, 0, 1, 2, 3, 4, 6, 0, 0, 0, 5, 6, 7, 8, 9, 10,
        ];
        assert_eq!(
            write_length_prefixed_frame(packets.into_iter(), frame.len()),
            Ok(frame.to_vec())
        );
        assert!(write_length_prefixed_frame(packets.into_iter(), frame.len() - 1).is_err());
    }

    #[test]
    fn length_prefixed_worst_case_records_fit_actual_wire_allowance() {
        for packet_size in [256, 1024, 1392] {
            for frame_header_bytes in [8, 24] {
                for rate in [800_000, 100_000_000, 800_000_000] {
                    for frame_rate in [60, 120] {
                        let mut transport = config();
                        transport.framing = PyroWaveFraming::LengthPrefixed;
                        transport.packet_size = packet_size;
                        transport.frame_header_bytes = frame_header_bytes;
                        transport.wire_bitrate_bps = rate;
                        let mut budget = Budget::new(fps(frame_rate), &transport).unwrap();
                        let codec = budget.on_frame(Instant::now(), None);
                        if codec == 0 {
                            assert_eq!(budget.framed_capacity(), 0);
                            continue;
                        }
                        // The native ABI can return up to one packet per eight
                        // bytes in a codec allocation of budget + eight bytes.
                        let record = [0u8; 8];
                        let count = (codec + 8) / record.len();
                        let framed = write_length_prefixed_frame(
                            std::iter::repeat_n(record.as_slice(), count),
                            budget.framed_capacity(),
                        )
                        .unwrap();
                        let payload = packet_size as usize - 16;
                        let shards = (framed.len() + frame_header_bytes as usize).div_ceil(payload);
                        let charged_wire = shards * (packet_size as usize + 134);
                        assert!(
                            charged_wire as u64 <= rate / u64::from(frame_rate) / 8,
                            "packet_size={packet_size} header={frame_header_bytes} rate={rate} fps={frame_rate}"
                        );
                        assert_eq!(budget.wire_bitrate_bps, rate);
                    }
                }
            }
        }
    }

    #[test]
    fn record_framing_is_ordered_for_partial_decoding_and_pads_to_wire_shards() {
        let mut words = vec![10; 52];
        words[3] = 1000;
        words[50] = 1000;
        let bitstream = bitstream(&words);
        let frame_header = 16;
        let (frame, critical_bytes) =
            write_record_frame(&bitstream, SHARD, 5 * SHARD + bitstream.len(), frame_header)
                .unwrap();
        let input: HashMap<_, _> = inspect(&bitstream)
            .map(|(_, bytes, index)| (index.unwrap(), bytes))
            .collect();
        let mut output = HashMap::new();
        for (offset, bytes, index) in inspect(&frame) {
            let on_wire = offset + frame_header;
            if bytes.len() + PADDING_HEADER_BYTES <= SHARD {
                assert_eq!(on_wire / SHARD, (on_wire + bytes.len() - 1) / SHARD);
            }
            if let Some(index) = index {
                assert_eq!(index < 48, offset < critical_bytes);
                assert!(output.insert(index, bytes).is_none());
            }
        }
        assert_eq!(output, input);
        assert_eq!(read_word(&frame[12..]) >> 8, 3);
        let first_fine =
            inspect(&frame).find(|(offset, _, index)| *offset >= critical_bytes && index.is_some());
        assert_eq!(first_fine.unwrap().2, Some(50));
    }

    #[test]
    fn framing_drops_padding_at_capacity_and_rejects_a_truncated_record() {
        let mut bitstream = bitstream(&[250, 250]);
        let (frame, critical) =
            write_record_frame(&bitstream, SHARD, bitstream.len() + SHARD, 8).unwrap();
        assert_eq!(frame.len(), SHARD - 8 + 1000);
        assert_eq!(critical, frame.len());
        let (frame, critical) = write_record_frame(&bitstream, SHARD, bitstream.len(), 8).unwrap();
        assert_eq!(frame, bitstream);
        assert_eq!(critical, bitstream.len());
        bitstream.pop();
        assert!(write_record_frame(&bitstream, SHARD, bitstream.len(), 8).is_err());
    }

    #[test]
    fn packing_charges_padding_across_both_groups_before_copying_more_records() {
        // With 16 bytes of headers, the first record leaves 12 bytes.
        // The second coarse record needs a new shard. The fine record
        // then needs another 16 bytes of padding.
        let mut words = vec![9, 12];
        words.resize(48, 16);
        words.push(10);
        let input = bitstream(&words);
        let (padded, critical) = write_record_frame(&input, 64, input.len() + 28, 8).unwrap();
        assert_eq!(padded.len(), input.len() + 28);
        assert_eq!(critical, input.len() - 40 + 12);
        let (plain, critical) = write_record_frame(&input, 64, input.len() + 24, 8).unwrap();
        assert_eq!(plain, input);
        assert_eq!(critical, input.len() - 40);

        let mut out = vec![0; 8];
        let mut slack = 8;
        assert_eq!(
            append_group(&mut out, &[&[0; 36], &[0; 48]], 64, 8, &mut slack),
            None
        );
        assert_eq!(out.len(), 8 + 36);
    }

    #[test]
    fn compact_index_matches_frame_order_at_bucket_boundaries() {
        for max in [2, 3, 4, 7, 8, 31, 32, 342] {
            let bytes = vec![0; max * 4];
            let mut words = [max, 2, max, max - 1, 2];
            let mut index = FitIndex::new(&words.map(|size| &bytes[..size * 4]));
            for remove in [2, max, max - 1, max, 2] {
                for room in 0..=max + 4 {
                    let find = |exact: bool| {
                        words
                            .iter()
                            .position(|&w| w == room || (!exact && w < room))
                            .unwrap_or(usize::MAX)
                    };
                    assert_eq!(index.first_fit(room), find(false));
                    assert_eq!(index.exact(room), find(true));
                }
                index.remove(remove);
                let position = words.iter().position(|&w| w == remove).unwrap();
                words[position] = usize::MAX;
            }
            assert_eq!(index.earliest(), usize::MAX);
        }
    }

    #[test]
    fn detail_fec_uses_spare_wire_budget_only_during_sustained_slow_cadence() {
        let mut budget = Budget::new(fps(120), &config()).unwrap();
        let frame = bitstream(&[12; 10]);
        let mut now = Instant::now();
        assert_eq!(budget.detail_fec(&frame, now), (0, 0));
        let cadence = Duration::from_micros(16_667);
        for _ in 0..14 {
            now += cadence;
            assert_eq!(budget.detail_fec(&frame, now), (0, 0));
        }
        now += cadence;
        assert_eq!(budget.detail_fec(&frame, now), (50, 1_666_700));
        now += Duration::from_micros(8_334);
        assert_eq!(budget.detail_fec(&frame, now), (0, 0));
        now += Duration::from_secs(1);
        assert_eq!(budget.detail_fec(&frame, now), (0, 0));
    }
}
