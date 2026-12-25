//! Socket ownership, presentation handoff and GameStream audio. Both lanes
//! are connected to the paired host and retire before the session lease drops.
use super::*;
use crate::session::provider::StreamIo;
use openssl::symm::{self, Cipher};
use std::{
    io,
    net::{IpAddr, UdpSocket},
    time::Instant,
};
use stream_compat::{
    Video,
    video::{Frame, Report},
};

unsafe extern "C" {
    fn ml_audio_format(size: i32);
    fn ml_audio_packet(data: *const u8, len: i32);
    fn ml_local_format(
        ch: i32,
        streams: i32,
        coupled: i32,
        samples: i32,
        rate: i32,
        mask: u32,
        map: *const u8,
        len: usize,
    );
    fn ml_local_packet(data: *const u8, len: i32);
    #[cfg(linux_pyrowave)]
    fn ml_start_frame(seq: u32, rtp: u32);
    #[cfg(any(windows, target_os = "linux"))]
    fn ml_stats_input(
        now: u64,
        seq: u32,
        rtp: u32,
        live: i32,
        host: u32,
        rtt: u32,
        var: u32,
        bytes: u32,
        first: u64,
        assembled: u64,
    );
}
struct Socket {
    udp: UdpSocket,
    token: Option<[u8; 16]>,
    counter: u32,
    next: Instant,
}
impl Socket {
    fn new(ip: IpAddr, lane: rtsp::Lane, video: bool) -> Result<Self> {
        let remote = SocketAddr::new(ip, lane.port);
        let udp = UdpSocket::bind(if remote.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        })?;
        udp.connect(remote)?;
        let sock = socket2::SockRef::from(&udp);
        let size = if video { 8 * 1024 * 1024 } else { 256 * 1024 };
        if sock.set_recv_buffer_size(size).is_err() || sock.recv_buffer_size().unwrap_or(0) < size {
            eprintln!("stream receive buffer below {size} bytes, bursts may drop packets");
        }
        udp.set_read_timeout(Some(Duration::from_millis(if video { 1 } else { 5 })))?;
        let mut s = Self {
            udp,
            token: lane.ping,
            counter: 0,
            next: Instant::now(),
        };
        s.ping()?;
        Ok(s)
    }
    fn ping(&mut self) -> Result<()> {
        if Instant::now() < self.next {
            return Ok(());
        }
        self.next = Instant::now() + Duration::from_millis(500);
        if let Some(token) = self.token {
            self.counter = self.counter.wrapping_add(1);
            let mut buf = [0; 20];
            buf[..16].copy_from_slice(&token);
            buf[16..].copy_from_slice(&self.counter.to_be_bytes());
            self.udp.send(&buf)?;
        } else {
            self.udp.send(b"PING")?;
        }
        Ok(())
    }
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.ping()?;
        match self.udp.recv(buf) {
            Ok(n) => Ok(n),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(0)
            }
            Err(e) => Err(e.into()),
        }
    }
}
pub(super) fn start(live: &mut Running, req: Start<'_>, n: rtsp::Negotiated) -> Result<()> {
    let ip = req.peer.ip();
    let mut rx =
        Video::new(n.framing, n.packet_size, n.capture).ok_or("unsupported packet layout")?;
    let mut video = Socket::new(ip, n.video, true)?;
    let mut audio = Socket::new(ip, n.audio, false)?;
    let key = req.key;
    let hdr = req.profile.1;
    let full_range = n.full_range;
    let fps = req.fps.max(1);
    live.workers.push(
        thread::Builder::new()
            .name("session-video".into())
            .spawn(move || {
                let mut buf = [0u8; 2048];
                let mut last = Instant::now();
                let mut previous = None;
                let mut ticks = 0u64;
                let mut deadline = None;
                let mut need_idr = true;
                let mut last_refresh = now();
                while !stopping() {
                    let Ok(len) = video.read(&mut buf) else {
                        failed("video receive failed");
                        break;
                    };
                    let stamp = now();
                    if last.elapsed() > Duration::from_secs(10) {
                        failed("no valid video for ten seconds");
                        break;
                    }
                    let plain;
                    let packet = if len > 0 {
                        wire::m7_count(0, len as u32);
                        if n.encryption & 2 != 0 {
                            if len <= 32 {
                                wire::m7_count(1, 1);
                                continue;
                            }
                            let Ok(data) = symm::decrypt_aead(
                                Cipher::aes_128_gcm(),
                                &key,
                                Some(&buf[..12]),
                                &[],
                                &buf[32..len],
                                &buf[16..32],
                            ) else {
                                wire::m7_count(1, 1);
                                continue;
                            };
                            plain = data;
                            &plain[..]
                        } else {
                            &buf[..len]
                        }
                    } else {
                        &[]
                    };
                    let due = match (&rx, packet.get(20..24)) {
                        (Video::Nv(r), Some(bytes))
                            if r.first().map(|f| f.0)
                                == Some(u32::from_le_bytes(bytes.try_into().unwrap())) =>
                        {
                            deadline
                        }
                        _ => None,
                    };
                    rx.push(
                        packet,
                        stamp,
                        due,
                        |_id, _rtp| {
                            deadline = Some(stamp + 1_000_000 / u64::from(fps));
                            #[cfg(linux_pyrowave)]
                            if n.framing.is_some() {
                                unsafe {
                                    ml_start_frame(_id, _rtp);
                                }
                            }
                        },
                        |frame| {
                            last = Instant::now();
                            if let Some((id, rtp)) = previous {
                                if frame.sequence != u32::wrapping_add(id, 1) {
                                    need_idr = true;
                                }
                                ticks += u64::from(frame.rtp.wrapping_sub(rtp));
                            }
                            previous = Some((frame.sequence, frame.rtp));
                            if frame.independent {
                                need_idr = false;
                            }
                            if !need_idr {
                                need_idr = !deliver(frame, ticks * 100 / 9, hdr, full_range);
                            }
                        },
                    );
                    if let Video::Nv(inner) = &mut rx {
                        for r in inner.reports.drain(..) {
                            report(r);
                        }
                        let s = std::mem::take(&mut inner.stats);
                        for (kind, count) in [
                            (1, s.invalid),
                            (2, s.late),
                            (3, s.reordered),
                            (4, s.duplicates),
                        ] {
                            if count != 0 {
                                wire::m7_count(kind, count);
                            }
                        }
                        if s.dropped != 0 && n.framing.is_none() {
                            need_idr = true;
                        }
                    }
                    if need_idr
                        && n.framing.is_none()
                        && stamp.saturating_sub(last_refresh) > 100_000
                    {
                        refresh();
                        last_refresh = stamp;
                    }
                }
            })?,
    );
    let id = u32::from_be_bytes(req.iv[..4].try_into()?);
    let mode = req.audio;
    let surround = req.surround;
    live.workers.push(
        thread::Builder::new()
            .name("session-audio".into())
            .spawn(move || {
                let mut buf = [0; 2048];
                let mut group = Group::default();
                let mapping = n.mapping;
                if mode == 2 {
                    unsafe {
                        ml_local_format(
                            (surround & 65535) as i32,
                            mapping[0].into(),
                            mapping[1].into(),
                            240,
                            48000,
                            surround >> 16,
                            mapping[2..].as_ptr(),
                            mapping.len() - 2,
                        );
                    }
                } else if mode != 0 {
                    unsafe {
                        ml_audio_format(240);
                    }
                }
                let mut output = |seq: u16, data: &[u8]| {
                    let plain;
                    let opus = if !data.is_empty() && n.encryption & 4 != 0 {
                        let mut iv = [0; 16];
                        iv[..4].copy_from_slice(&id.wrapping_add(seq as u32).to_be_bytes());
                        plain = symm::decrypt(Cipher::aes_128_cbc(), &key, Some(&iv), data)
                            .unwrap_or_default();
                        &plain[..]
                    } else {
                        data
                    };
                    if opus.len() > 1275 {
                        return;
                    }
                    unsafe {
                        if mode == 2 {
                            ml_local_packet(opus.as_ptr(), opus.len() as i32);
                        } else {
                            ml_audio_packet(opus.as_ptr(), opus.len() as i32);
                        }
                    }
                };
                while !stopping() {
                    let Ok(n) = audio.read(&mut buf) else {
                        eprintln!("audio receive failed, continuing video");
                        break;
                    };
                    if mode != 0 {
                        group.push(&buf[..n], &mut output);
                    }
                }
            })?,
    );
    Ok(())
}
fn deliver(f: Frame, source_us: u64, hdr: bool, full_range: bool) -> bool {
    let rtt = RTT.load(Ordering::Relaxed);
    let var = VAR.load(Ordering::Relaxed);
    #[cfg(linux_pyrowave)]
    crate::video::trace_ingress(f.sequence, f.rtp, f.processing, f.data.len());
    let lead = u64::from(f.processing) * 100 + u64::from(rtt) * 500;
    let modeled_lead_us = if f.processing > 0 && rtt > 0 && lead < 5000000 {
        lead as u32
    } else {
        0
    };
    #[cfg(any(windows, target_os = "linux"))]
    unsafe {
        ml_stats_input(
            now(),
            f.sequence,
            f.rtp,
            1,
            f.processing.into(),
            rtt,
            var,
            f.data.len() as u32,
            f.receive_us,
            f.reassembled_us,
        );
    }
    StreamIo::ingest(f.data.len(), f.independent, f.packets.len(), || {
        Some(crate::video::AccessUnit {
            data: f.data,
            pyro_packets: f.packets,
            critical_packets: f.critical,
            idr: f.independent,
            sequence: f.sequence,
            rtp: f.rtp,
            source_us,
            receive_us: f.receive_us,
            reassembled_us: f.reassembled_us,
            capture_host_us: f.capture_host_us,
            modeled_lead_us,
            hdr,
            full_range,
            #[cfg(linux_pyrowave)]
            mastering: if hdr { super::mastering() } else { None },
            arrived: Instant::now(),
        })
    })
}
fn report(r: Report) {
    wire::m7_block(
        r.sequence,
        r.index.into(),
        r.count.into(),
        r.data.into(),
        r.parity.into(),
        r.got_data.into(),
        r.got_parity.into(),
        r.result.into(),
    );
    if r.got_data == r.data {
        return;
    }
    let mut p = r.sequence.to_be_bytes().to_vec();
    for value in [
        r.highest,
        r.next,
        r.gaps,
        r.data,
        r.parity,
        r.got_data,
        r.got_parity,
    ] {
        p.extend_from_slice(&value.to_be_bytes());
    }
    p.extend_from_slice(&[r.percent, r.index, r.count]);
    post(0x5502, p, 0, 2);
}
// Deliver contiguous audio immediately. Only a hole waits for the two parity
// packets. Recovery operates on the wire bytes before AES-CBC decryption.
#[derive(Default)]
struct Group {
    base: Option<u16>,
    shards: [Vec<u8>; 6],
    next: usize,
}
impl Group {
    fn push(&mut self, p: &[u8], emit: &mut impl FnMut(u16, &[u8])) {
        if p.len() <= 12 || p[0] != 0x80 {
            return;
        }
        let (base, i, payload) = match p[1] & 127 {
            97 => {
                let seq = u16::from_be_bytes([p[2], p[3]]);
                (seq & !3, (seq & 3) as usize, &p[12..])
            }
            127 if p.len() > 24 && p[12] < 2 && p[13] == 97 => (
                u16::from_be_bytes([p[14], p[15]]),
                4 + p[12] as usize,
                &p[24..],
            ),
            _ => return,
        };
        if payload.len() > 1400 || base & 3 != 0 {
            return;
        }
        if let Some(old) = self.base
            && old != base
        {
            if (base.wrapping_sub(old) as i16) <= 0 {
                return;
            }
            for (j, shard) in self.shards[..4].iter().enumerate().skip(self.next) {
                emit(old.wrapping_add(j as u16), shard);
            }
            *self = Self::default();
        }
        self.base = Some(base);
        if self.next == 4 || !self.shards[i].is_empty() {
            return;
        }
        self.shards[i] = payload.to_vec();
        if self.shards.iter().filter(|s| !s.is_empty()).count() >= 4
            && self.shards[..4].iter().any(Vec::is_empty)
            && self
                .shards
                .iter()
                .all(|s| s.is_empty() || s.len() == payload.len())
        {
            let marks = self.shards.each_ref().map(|s| s.is_empty() as u8);
            for s in &mut self.shards {
                s.resize(payload.len(), 0);
            }
            let matrix = [[0x77, 0x40, 0x38, 0x0e], [0xc7, 0xa7, 0x0d, 0x6c]];
            if !stream_compat::fec::recover(&mut self.shards, &marks, 4, |r, c| matrix[r][c]) {
                for (s, missing) in self.shards.iter_mut().zip(marks) {
                    if missing != 0 {
                        s.clear();
                    }
                }
            }
        }
        while self.next < 4 && !self.shards[self.next].is_empty() {
            emit(base.wrapping_add(self.next as u16), &self.shards[self.next]);
            self.next += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Group;
    #[test]
    fn audio_recovers_two_losses_before_playout_across_wrap() {
        // Each payload is a row of the identity matrix, so the wire parity
        // is the host's fixed Opus coefficient matrix itself.
        let mut rx = Group::default();
        let mut out = Vec::new();
        let mut push = |p: &[u8]| rx.push(p, &mut |id, data| out.push((id, data.to_vec())));
        for i in [3u16, 0, 3] {
            let mut p = [0; 16];
            p[..2].copy_from_slice(&[0x80, 97]);
            p[2..4].copy_from_slice(&(65532 + i).to_be_bytes());
            p[12 + i as usize] = 1;
            push(&p);
        }
        for (i, row) in [[0x77, 0x40, 0x38, 0x0e], [0xc7, 0xa7, 0x0d, 0x6c]]
            .iter()
            .enumerate()
        {
            let mut p = [0; 28];
            p[..2].copy_from_slice(&[0x80, 127]);
            p[12..16].copy_from_slice(&[i as u8, 97, 255, 252]);
            p[24..].copy_from_slice(row);
            push(&p);
        }
        let mut next = [0; 16];
        next[..2].copy_from_slice(&[0x80, 97]);
        next[12] = 1;
        push(&next);
        assert_eq!(out.len(), 5);
        for (i, (id, bytes)) in out.iter().enumerate() {
            assert_eq!(*id, 65532u16.wrapping_add(i as u16));
            let mut expected = [0; 4];
            expected[i % 4] = 1;
            assert_eq!(bytes, &expected);
        }
    }
}
