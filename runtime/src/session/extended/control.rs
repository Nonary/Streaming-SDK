//! Only this thread touches ENet, its sequence number and the control key.
use super::*;
use openssl::symm::{Cipher, decrypt_aead, encrypt_aead};
use std::{
    ffi::{CString, c_char, c_void},
    ptr::NonNull,
    time::Instant,
};
unsafe extern "C" {
    fn ml_net_open(ip: *const c_char, port: u16, token: u32) -> *mut c_void;
    fn ml_net_close(link: *mut c_void);
    fn ml_net_poll(link: *mut c_void, buf: *mut u8, cap: usize, times: *mut u32, wait: u32) -> i32;
    fn ml_net_send(link: *mut c_void, group: u8, mode: u8, data: *const u8, len: usize) -> i32;
    fn ml_clock_probe(now: u64) -> i32;
    fn ml_clock_reply(t0: u64, t1: u64, t2: u64, t3: u64);
}
struct Link(NonNull<c_void>);
impl Drop for Link {
    fn drop(&mut self) {
        unsafe { ml_net_close(self.0.as_ptr()) }
    }
}
struct Channel {
    key: [u8; 16],
    seq: u32,
    seen: u128,
}
fn iv(seq: u32, origin: u8) -> [u8; 12] {
    let mut n = [0; 12];
    n[..4].copy_from_slice(&seq.to_le_bytes());
    n[10] = origin;
    n[11] = b'C';
    n
}
impl Channel {
    fn seal(&mut self, kind: u16, body: &[u8]) -> Result<Vec<u8>> {
        if body.len() > 65500 {
            return Err("control message exceeds packet budget".into());
        }
        let seq = self.seq;
        self.seq = self
            .seq
            .checked_add(1)
            .ok_or("control sequence exhausted")?;
        let mut plain = kind.to_le_bytes().to_vec();
        plain.extend_from_slice(&(body.len() as u16).to_le_bytes());
        plain.extend_from_slice(body);
        let nonce = iv(seq, b'C');
        let mut tag = [0; 16];
        let cipher = encrypt_aead(
            Cipher::aes_128_gcm(),
            &self.key,
            Some(&nonce),
            &[],
            &plain,
            &mut tag,
        )?;
        let mut sealed = vec![1, 0];
        sealed.extend_from_slice(&((20 + cipher.len()) as u16).to_le_bytes());
        sealed.extend_from_slice(&seq.to_le_bytes());
        sealed.extend_from_slice(&tag);
        sealed.extend(cipher);
        Ok(sealed)
    }
    fn open(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        if data.len() < 28
            || data[..2] != [1, 0]
            || u16::from_le_bytes(data[2..4].try_into().ok()?) as usize + 4 != data.len()
        {
            return None;
        }
        let seq = u32::from_le_bytes(data[4..8].try_into().ok()?);
        let nonce = iv(seq, b'H');
        let p = decrypt_aead(
            Cipher::aes_128_gcm(),
            &self.key,
            Some(&nonce),
            &[],
            &data[24..],
            &data[8..24],
        )
        .ok()?;
        if p.len() != 4 + u16::from_le_bytes([p[2], p[3]]) as usize {
            return None;
        }
        // Update only after authentication. Independent ENet channels can arrive out of order.
        if seq > self.seq {
            self.seen = self.seen.checked_shl(seq - self.seq).unwrap_or(0);
            self.seq = seq;
        }
        let slot = 1u128.checked_shl(self.seq - seq)?;
        if self.seen & slot != 0 {
            return None;
        }
        self.seen |= slot;
        Some(p)
    }
}
pub(super) fn run(
    peer: SocketAddr,
    token: u32,
    key: [u8; 16],
    capture: bool,
    rx: mpsc::Receiver<Vec<Message>>,
    ready: mpsc::SyncSender<()>,
) -> Result<()> {
    let name = CString::new(peer.ip().to_string())?;
    let link = Link(
        NonNull::new(unsafe { ml_net_open(name.as_ptr(), peer.port(), token) })
            .ok_or("cannot open control channel")?,
    );
    let raw = link.0.as_ptr();
    let mut channel = Channel {
        key,
        seq: 0,
        seen: 0,
    };
    let mut send = |kind: u16, body: &[u8], group: u8, mode: u8| -> Result<()> {
        let bytes = channel.seal(kind, body)?;
        if unsafe { ml_net_send(raw, group, mode, bytes.as_ptr(), bytes.len()) } == 0 {
            return Err("control send failed".into());
        }
        Ok(())
    };
    let mut incoming = Channel {
        key,
        seq: 0,
        seen: 0,
    };
    let mut buf = vec![0; 65536];
    let mut times = [0; 2];
    let until = Instant::now() + Duration::from_secs(9);
    while !stopping() {
        if Instant::now() > until {
            return Err("control handshake timeout".into());
        }
        match unsafe { ml_net_poll(raw, buf.as_mut_ptr(), buf.len(), times.as_mut_ptr(), 25) } {
            1 => break,
            0 => continue,
            _ => return Err("control handshake failed".into()),
        }
    }
    if stopping() {
        return Ok(());
    }
    send(0x302, &[0, 0], 0, 1)?;
    send(0x307, &[0], 0, 1)?;
    send(0x206, &stream_compat::controller::input(13, &[1, 0]), 0, 1)?;
    ready.send(())?;
    let mut next = 0;
    while !stopping() {
        for batch in rx.try_iter().take(32) {
            for m in batch {
                send(m.kind, &m.body, m.group, m.delivery)?;
            }
        }
        let t = now();
        if t >= next {
            next = t + 100000;
            send(0x200, &[4, 0, 0, 0, 0, 0, 0, 0], 0, 1)?;
            if capture && unsafe { ml_clock_probe(t) } != 0 {
                send(0x5510, &t.to_le_bytes(), 0, 2)?;
            }
            RTT.store(times[0], Ordering::Relaxed);
            VAR.store(times[1], Ordering::Relaxed);
            wire::m7_rtt(times[0], times[1]);
        }
        let n = unsafe { ml_net_poll(raw, buf.as_mut_ptr(), buf.len(), times.as_mut_ptr(), 1) };
        if n < 0 {
            return Err("control peer disconnected".into());
        }
        if n <= 1 {
            continue;
        }
        let stamp = now();
        let Some(plain) = incoming.open(&buf[..n as usize]) else {
            continue;
        };
        let kind = u16::from_le_bytes([plain[0], plain[1]]);
        let p = &plain[4..];
        match kind {
            0x109 => {
                gamestream::ml_terminated(if p.len() >= 4 {
                    i32::from_be_bytes(p[..4].try_into()?)
                } else {
                    -1
                });
                return Ok(());
            }
            0x10e if !p.is_empty() => {
                let mut metadata = [0; 26];
                let len = (p.len() - 1).min(26);
                metadata[..len].copy_from_slice(&p[1..1 + len]);
                *HDR.lock().unwrap() = (p[0] != 0).then_some(metadata);
            }
            0x5511 if capture => {
                if p.len() == 24 {
                    unsafe {
                        ml_clock_reply(
                            u64::from_le_bytes(p[..8].try_into()?),
                            u64::from_le_bytes(p[8..16].try_into()?),
                            u64::from_le_bytes(p[16..].try_into()?),
                            stamp,
                        );
                    }
                }
            }
            0x10b | 0x5500..=0x5506 | 0x5601 | 0x5602 => input::feedback(kind, p),
            _ => wire::message(kind, p),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accept_reordered_authenticated_messages_once() {
        let key = [7; 16];
        let packet = |seq: u32| {
            let mut tag = [0; 16];
            let c = encrypt_aead(
                Cipher::aes_128_gcm(),
                &key,
                Some(&iv(seq, b'H')),
                &[],
                &[2, 0x55, 1, 0, 42],
                &mut tag,
            )
            .unwrap();
            let mut message = vec![1, 0, 25, 0];
            message.extend(seq.to_le_bytes());
            message.extend(tag);
            message.extend(c);
            message
        };
        let mut incoming = Channel {
            key,
            seq: 0,
            seen: 0,
        };
        assert!(incoming.open(&packet(0)).is_some());
        assert!(incoming.open(&packet(0)).is_none());
        let mut invalid = packet(300);
        invalid[8] ^= 1;
        assert!(incoming.open(&invalid).is_none());
        assert!(incoming.open(&packet(2)).is_some());
        assert!(incoming.open(&packet(1)).is_some());
        assert!(incoming.open(&packet(1)).is_none());
        assert!(incoming.open(&packet(300)).is_some());
        assert!(incoming.open(&packet(2)).is_none());
    }
}
