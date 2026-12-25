//! Foundation's versioned PYRF packets have their own frame number and XOR groups.
//! Each decrypted NV video payload carries exactly one inner packet.
use crate::{
    offer::{Answer, Framing, Request, attribute},
    video::{Frame, MAX_BYTES, MAX_PACKETS, Packet},
};
use std::fmt::Write;
fn field(sdp: &str, name: &str) -> Result<u32, &'static str> {
    attribute(sdp, &format!("x-ss-pyrowave.{name}"))?
        .and_then(|v| v.parse().ok())
        .ok_or("invalid PYRF offer")
}
fn flags(r: Request, full_range: bool) -> u32 {
    0x20b | if full_range { 32 } else { 256 } | if r.hdr { 64 } else { 16 }
}
pub(crate) fn select(r: Request, sdp: &str) -> Result<Answer, &'static str> {
    let offered = field(sdp, "capabilityFlags")?;
    let full_range = offered & 256 == 0;
    let required = flags(r, full_range);
    if r.full
        || r.ten != r.hdr
        || field(sdp, "protocolVersion")? != 2
        || field(sdp, "bitstreamVersion")? != 2
        || field(sdp, "payloadVersion")? != 3
        || offered & required != required
        || !(65..=65536).contains(&field(sdp, "maxPacketSize")?)
    {
        return Err("incompatible PYRF profile");
    }
    Ok(Answer {
        format: 65536,
        framing: Framing::Foundation,
        compression: false,
        full_range,
    })
}
pub(crate) fn announce(
    r: Request,
    full_range: bool,
    sdp: &str,
    out: &mut String,
) -> Result<(), &'static str> {
    for (name, n) in [
        ("protocolVersion", 2),
        ("bitstreamVersion", 2),
        ("payloadVersion", 3),
        ("capabilityFlags", flags(r, full_range)),
        ("maxPacketSize", field(sdp, "maxPacketSize")?),
    ] {
        write!(out, "a=x-ml-pyrowave.{name}:{n} \r\n").unwrap();
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
struct Layout {
    id: u32,
    rtp: u32,
    bytes: usize,
    metadata: usize,
    metadata_flags: usize,
    width: usize,
    data: usize,
    parity: usize,
}
struct Picture {
    layout: Layout,
    first: u64,
    shards: Vec<Option<Vec<u8>>>,
    left: usize,
}
#[derive(Default)]
pub struct Receiver {
    current: Option<Picture>,
    last: Option<u32>,
}
impl Receiver {
    pub fn push(
        &mut self,
        packet: &[u8],
        now: u64,
        mut start: impl FnMut(u32, u32),
    ) -> Option<Frame> {
        let p = packet.get(32..)?;
        if packet[0] & 0xdf != 0x90
            || p.len() < 65
            || p.len() > 65536
            || &p[..5] != b"PYRF\x02"
            || p[5] > 2
            || p[7] != 0
        {
            return None;
        }
        let u16at = |o: usize| u16::from_be_bytes([p[o], p[o + 1]]) as usize;
        let u32at = |o: usize| u32::from_be_bytes(p[o..o + 4].try_into().unwrap());
        let layout = Layout {
            id: u32at(12),
            rtp: u32at(16),
            bytes: u32at(20) as usize,
            metadata: u16at(28),
            metadata_flags: u16at(10),
            data: u16at(32),
            parity: u16at(34),
            width: u16at(36),
        };
        let Layout {
            id,
            rtp,
            bytes,
            metadata,
            metadata_flags,
            data,
            parity,
            width,
        } = layout;
        let i = u16at(40);
        // The bridge can discard optional metadata after XOR recovery. A
        // required metadata contract must never silently become optional.
        if id == 0
            || u16at(8) != 64
            || metadata_flags & !7 != 0
            || (metadata != 0) != (p[6] & 16 != 0)
            || (metadata == 0 && metadata_flags != 0)
            || (metadata > 0 && metadata_flags & 1 == 0)
            || bytes == 0
            || bytes > MAX_BYTES
            || width == 0
            || width > 1392
            || data == 0
            || data > MAX_PACKETS
            || bytes.checked_add(metadata)? != u32at(24) as usize
            || (bytes + metadata).div_ceil(width) != data
            || u16at(42) != data + parity
            || p.len() != 64 + u16at(50)
            || u16at(50) > width
            || !match p[30] {
                0 => parity == 0 && p[44..49] == [0; 5],
                1 => parity == data.div_ceil(16),
                _ => false,
            }
            || p[6] & !31 != 0
            || p[31] != 0
            || u16at(38) != 0
            || p[49] != 0
            || p[52..64] != [0; 12]
        {
            return None;
        }
        if p[5] == 0 {
            if i != 0 || p[6] & 11 != 1 || u16at(50) != width || p[44..49] != [0; 5] {
                return None;
            }
        } else {
            if (i == 0 && p[6] & 1 == 0) || (i + 1 == data && p[6] & 2 == 0) {
                return None;
            }
            if i >= data + parity || (i >= data) != (p[5] == 2) || (p[6] & 8 != 0) != (i >= data) {
                return None;
            }
            let n = if i == data - 1 {
                bytes + metadata - i * width
            } else {
                width
            };
            if u16at(50) < n {
                return None;
            }
            if parity > 0 {
                let group = if i < data { i / 16 } else { i - data };
                let size = 16.min(data - group * 16);
                if u16at(44) != group
                    || p[46] as usize != size
                    || p[47] != 1
                    || p[48] as usize != if i < data { i % 16 } else { size }
                {
                    return None;
                }
            }
        }
        if self.last.is_some_and(|last| {
            (id.wrapping_sub(last) as i32) < 0 || last == id && self.current.is_none()
        }) {
            return None;
        }
        if self.last != Some(id) {
            self.last = Some(id);
            self.current = Some(Picture {
                layout: Layout { ..layout },
                first: now,
                shards: vec![None; data + parity],
                left: data,
            });
            start(id, rtp);
        }
        let f = self.current.as_mut()?;
        if f.layout != layout || p[5] == 0 || f.shards[i].is_some() {
            return None;
        }
        if now.saturating_sub(f.first) > 100_000 {
            self.current = None;
            return None;
        }
        let mut piece = p[64..].to_vec();
        piece.resize(width, 0);
        f.shards[i] = Some(piece);
        if i < data {
            f.left -= 1;
        }
        let group = if i < data { i / 16 } else { i - data };
        if parity > 0 && f.shards[data + group].is_some() {
            let range = group * 16..data.min(group * 16 + 16);
            let mut missing = range.clone().filter(|&j| f.shards[j].is_none());
            if let Some(hole) = missing.next()
                && missing.next().is_none()
            {
                let mut recovered = f.shards[data + group].take()?;
                for j in range {
                    if let Some(other) = &f.shards[j] {
                        for (a, b) in recovered.iter_mut().zip(other) {
                            *a ^= b;
                        }
                    }
                }
                f.shards[hole] = Some(recovered);
                f.left -= 1;
            }
        }
        if f.left != 0 {
            return None;
        }
        let f = self.current.take()?;
        let mut frame = Frame {
            sequence: id,
            rtp,
            independent: true,
            receive_us: f.first,
            reassembled_us: now,
            ..Frame::default()
        };
        for (j, slot) in f.shards.into_iter().take(data).enumerate() {
            let from = metadata.saturating_sub(j * width).min(width);
            let to = (bytes + metadata - j * width).min(width);
            if to > from {
                frame.data.extend_from_slice(&slot?[from..to]);
                frame.packets.push(Packet {
                    size: (to - from) as u32,
                    flags: 0,
                });
            }
        }
        Some(frame)
    }
}
