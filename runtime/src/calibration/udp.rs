//! Authenticated announce, token handshake and measured UDP delivery.
use super::{Cancellation, Endpoint, Paired, Result, check};
use crate::control::{document, field};
use socket2::SockRef;
use std::{
    io,
    net::{SocketAddr, UdpSocket},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

// Match the client's stream packet size, not the host's MTU ceiling.
pub(super) const PACKET: u32 = 1024;
pub(super) const WIRE: u32 = PACKET + 134;
const DATAGRAM: usize = PACKET as usize + 48;

#[derive(Debug)]
pub(super) struct Observation {
    pub received: usize,
    pub expected: usize,
    pub passes: bool,
}

pub(super) fn trial(
    host: &Paired,
    ep: Endpoint,
    kbps: u32,
    fps: u32,
    pace: u32,
    stop: &Cancellation,
) -> Result<Observation> {
    check(stop)?;
    let expected = (u64::from(kbps) * 2000 / (8 * u64::from(WIRE))) as usize;
    let udp = UdpSocket::bind("0.0.0.0:0")?;
    // Buffer pressure still contributes to the measured result if the OS caps this.
    let _ = SockRef::from(&udp).set_recv_buffer_size(4 * 1024 * 1024);
    udp.set_read_timeout(Some(Duration::from_millis(20)))?;
    let mut nonce = [0u8; 16];
    openssl::rand::rand_bytes(&mut nonce)?;
    let token = hex::encode(nonce);
    let query = format!(
        "kbps={kbps}&port={}&packetsize={PACKET}&token={token}&handshake=1&fps={fps}&pacekbps={}",
        udp.local_addr()?.port(),
        pace * 1000,
    );
    let done = AtomicBool::new(false);
    let (xml, packets) = thread::scope(|scope| -> Result<_> {
        let mut receiver = None;
        let xml = host.calibration_udp(&query, stop, |port| {
            let peer = SocketAddr::new(ep.0.ip(), port);
            let (udp, token, done) = (&udp, &token, &done);
            receiver = Some(scope.spawn(move || receive(udp, peer, token, expected, done, stop)));
            Ok(())
        });
        done.store(true, Ordering::Release);
        let packets = receiver
            .map(|worker| worker.join())
            .transpose()
            .map_err(|_| "UDP receiver stopped unexpectedly")?;
        Ok((xml?, packets.ok_or("UDP receiver was not started")??))
    })?;
    check(stop)?;
    assess(&xml, &packets, fps)
}

fn receive(
    udp: &UdpSocket,
    peer: SocketAddr,
    token: &str,
    expected: usize,
    done: &AtomicBool,
    stop: &Cancellation,
) -> Result<Vec<bool>> {
    let mut seen = vec![false; expected];
    let mut data = [0u8; 2048];
    let mut received = false;
    let start = Instant::now();
    let mut next_hello = start;
    let mut drain = None;
    while start.elapsed() < Duration::from_secs(5) {
        check(stop)?;
        let now = Instant::now();
        if done.load(Ordering::Acquire)
            && now >= *drain.get_or_insert(now + Duration::from_millis(80))
        {
            break;
        }
        if !received && now >= next_hello && now.duration_since(start) < Duration::from_millis(1500)
        {
            udp.send_to(token.as_bytes(), peer)?;
            next_hello = now + Duration::from_millis(80);
        }
        match udp.recv_from(&mut data) {
            Ok((DATAGRAM, source)) if source == peer && &data[..32] == token.as_bytes() => {
                let seq = u32::from_be_bytes(data[32..36].try_into()?) as usize;
                if let Some(slot) = seen.get_mut(seq) {
                    *slot = true;
                    received = true;
                }
            }
            Ok(_) => (),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionRefused
                ) =>
            {
                ()
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(seen)
}

fn assess(xml: &str, seen: &[bool], fps: u32) -> Result<Observation> {
    let doc = document(xml)?;
    let root = doc.root_element();
    let expected: usize = field(root, "expected")?.parse()?;
    let sent: usize = field(root, "sent")?.parse()?;
    let elapsed: f64 = field(root, "elapsedMs")?.parse()?;
    let received = seen.iter().filter(|&&v| v).count();
    if expected == 0
        || expected != seen.len()
        || sent > expected
        || received > sent
        || !elapsed.is_finite()
    {
        return Err("inconsistent authenticated probe counters".into());
    }
    let frames = fps as usize * 2;
    let mut bad_frames = 0;
    let mut missing_tails = 0;
    for frame in 0..frames {
        let window = &seen[frame * expected / frames..(frame + 1) * expected / frames];
        if let Some(tail) = window.last() {
            bad_frames += usize::from(window.iter().filter(|&&v| !v).count() * 10 > window.len());
            missing_tails += usize::from(!tail);
        }
    }
    Ok(Observation {
        received,
        expected,
        passes: (1990.0..=2100.0).contains(&elapsed)
            && (expected - received) * 200 <= expected
            && bad_frames == 0
            && missing_tails * 100 <= frames,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assess_requires_authenticated_complete_and_well_delivered_measurement() {
        let xml = |sent, elapsed| {
            format!(
                "<root status_code='200'><expected>6000</expected><sent>{sent}</sent><elapsedMs>{elapsed}</elapsedMs></root>"
            )
        };
        let mut prior = vec![true; 6000];
        assert!(assess(&xml(6000, "2000"), &prior, 60).unwrap().passes);
        prior[..10].fill(false); // only 0.17% total loss, but one damaged frame
        assert!(!assess(&xml(6000, "2000"), &prior, 60).unwrap().passes);
        assert!(!assess(&xml(6000, "2101"), &prior, 60).unwrap().passes);
        assert!(assess(&xml(1, "2000"), &prior, 60).is_err());
    }

    #[test]
    fn receiver_ignores_wrong_peer_token_and_duplicates() {
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let unrelated = UdpSocket::bind("127.0.0.1:0").unwrap();
        for socket in [&client, &sender] {
            socket
                .set_read_timeout(Some(Duration::from_millis(50)))
                .unwrap();
        }
        let peer = sender.local_addr().unwrap();
        let token = "0123456789abcdef0123456789abcdef";
        let done = AtomicBool::new(false);
        let stop = Cancellation::default();
        thread::scope(|scope| {
            let worker = scope.spawn(|| receive(&client, peer, token, 5, &done, &stop));
            let mut hello = [0u8; 32];
            let (n, dst) = sender.recv_from(&mut hello).unwrap();
            assert_eq!(&hello[..n], token.as_bytes());
            let mut packet = [0u8; DATAGRAM];
            sender.send_to(&packet, dst).unwrap();
            packet[..32].copy_from_slice(token.as_bytes());
            unrelated.send_to(&packet, dst).unwrap();
            packet[35] = 1;
            sender.send_to(&packet, dst).unwrap();
            sender.send_to(&packet, dst).unwrap();
            packet[35] = 5;
            sender.send_to(&packet, dst).unwrap();
            done.store(true, Ordering::Release);
            assert_eq!(
                worker.join().unwrap().unwrap(),
                [false, true, false, false, false]
            );
        });
    }
}
