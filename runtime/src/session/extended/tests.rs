//! Exercise the actual startup worker against a disposable encrypted peer.
//! No pairing keys, user settings, network services or display are needed.
use super::*;
use crate::session::{INGRESS, Queue, tests::TRANSPORT};
use openssl::symm::{Cipher, decrypt_aead, encrypt_aead};
use std::{
    io::{Read, Write},
    net::{TcpListener, UdpSocket},
    time::Instant,
};

#[test]
fn plain_and_enhanced_are_exclusive() {
    assert!(!route("7.1.431.1", Profile::H264, true));
    assert!(!route("7.1.431.-1", Profile::H264, false));
    assert!(route("7.1.431.-1", Profile::H264, true));
    assert!(route(
        "7.1.431.-1",
        Profile::parse("pyrowave").unwrap(),
        false
    ));
}
fn socket() -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    s
}
const KEY: [u8; 16] = [0x27; 16];
#[derive(Clone, Copy)]
struct Host {
    codecs: u32,
    sdp: &'static str,
    format: u32,
    records: bool,
}
impl Host {
    fn helios(self) -> bool {
        self.sdp.contains("fmtp:99 version=1")
    }
    fn full_range(self) -> bool {
        self.sdp.contains("fmtp:99 pyrowave-")
    }
}
fn envelope(mut stream: std::net::TcpStream, sequence: u32, verb: &str, port: u16, host: Host) {
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut header = [0; 24];
    stream.read_exact(&mut header).unwrap();
    assert_eq!(header[4..8], sequence.to_be_bytes());
    let mut iv = [0u8; 12];
    iv[..4].copy_from_slice(&sequence.to_le_bytes());
    iv[10..].copy_from_slice(b"CR");
    let len = u32::from_be_bytes(header[..4].try_into().unwrap()) ^ 0x80000000;
    assert!(len < 65536);
    let mut body = vec![0; len as usize];
    stream.read_exact(&mut body).unwrap();
    let msg = String::from_utf8(
        decrypt_aead(
            Cipher::aes_128_gcm(),
            &KEY,
            Some(&iv),
            &[],
            &body,
            &header[8..],
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(msg.split_ascii_whitespace().next(), Some(verb));
    if sequence > 3 {
        assert!(msg.contains("Session: ticket\r\n"));
    }
    if verb == "ANNOUNCE" {
        assert!(msg.contains(&format!("x-nv-vqos[0].bitStreamFormat:{} ", host.format)));
        assert!(msg.contains("x-ss-general.encryptionEnabled:5"));
        assert_eq!(
            msg.contains("x-ml-pyrowave.payloadVersion:3 "),
            host.format == 65536
        );
        assert!(msg.contains(if host.full_range() {
            "encoderCscMode:3 "
        } else {
            "encoderCscMode:2 "
        }));
        for attr in [
            "x-ss-video[0].pyrowaveFeatures:1",
            "x-ss-video[0].pyrowaveAdaptiveFec:0",
            "x-ss-video[0].pyrowavePaceMbps:975",
        ] {
            assert_eq!(msg.matches(attr).count(), usize::from(host.records));
        }
        assert_eq!(
            msg.contains("a=x-ss-pyrowave.packetSize:976 "),
            host.helios()
        );
    }
    let offer = if verb == "DESCRIBE" {
        format!(
            "v=0\r\ns=Desktop\r\na=x-ss-general.encryptionSupported:5\r\na=x-ss-general.encryptionRequested:1\r\na=x-ss-video.captureTiming:1\r\na=x-ss-general.featureFlags:2\r\n{}",
            host.sdp
        )
    } else {
        String::new()
    };
    let reply = format!(
        "RTSP/1.0 200 OK\r\nCSeq: {sequence}\r\nSession: ticket;timeout=30\r\nTransport: unicast;server_port={port}\r\nX-SS-Ping-Payload: 1234567890abcdef\r\nX-SS-Connect-Data: 45\r\nContent-Length: {}\r\n\r\n{offer}",
        offer.len()
    );
    iv[10] = b'H';
    let mut tag = [0; 16];
    let ciphertext = encrypt_aead(
        Cipher::aes_128_gcm(),
        &KEY,
        Some(&iv),
        &[],
        reply.as_bytes(),
        &mut tag,
    )
    .unwrap();
    header[..4].copy_from_slice(&(0x80000000 | ciphertext.len() as u32).to_be_bytes());
    header[8..].copy_from_slice(&tag);
    stream.write_all(&header).unwrap();
    stream.write_all(&ciphertext).unwrap();
}
fn peer(listener: TcpListener, host: Host) {
    let (audio, video, control) = (socket(), socket(), socket());
    let end = Instant::now() + Duration::from_secs(4);
    listener.set_nonblocking(true).unwrap();
    for (i, verb) in [
        "OPTIONS", "DESCRIBE", "SETUP", "SETUP", "SETUP", "ANNOUNCE", "PLAY",
    ]
    .into_iter()
    .enumerate()
    {
        let listener_socket = loop {
            if let Ok((stream, _)) = listener.accept() {
                // BSD sockets can inherit the nonblocking listener flag.
                stream.set_nonblocking(false).unwrap();
                break stream;
            }
            assert!(Instant::now() < end, "missing {verb}");
            thread::sleep(Duration::from_millis(1));
        };
        let lane = match i {
            2 => &audio,
            3 => &video,
            _ => &control,
        };
        envelope(
            listener_socket,
            i as u32 + 1,
            verb,
            lane.local_addr().unwrap().port(),
            host,
        );
    }
    // Reply to the ENet CONNECT with its negotiated transport limits and connection ID.
    let mut buf = [0; 4096];
    let (n, addr) = control.recv_from(&mut buf).unwrap();
    assert_eq!(n, 52);
    assert_eq!(buf[4], 0x82);
    assert_eq!(buf[48..52], 45u32.to_be_bytes());
    buf[0..2].copy_from_slice(&0x8000u16.to_be_bytes());
    buf[4] = 0x83;
    buf[10..12].fill(0);
    control.send_to(&buf[..48], addr).unwrap();
    let (n, video_client) = video.recv_from(&mut buf).unwrap();
    assert_eq!(n, 20);
    assert_eq!(&buf[..16], b"1234567890abcdef");
    let mut frame = vec![0u8; 1040];
    frame[0] = 0x90;
    frame[4..8].copy_from_slice(&90000u32.to_be_bytes());
    frame[20] = 1;
    frame[24] = 7;
    frame[25] = if host.records { 128 } else { 0 };
    frame[26] = 0x10;
    frame[28..32].copy_from_slice(&(1u32 << 22).to_le_bytes());
    frame[32] = 1;
    frame[35] = 2;
    let capture = std::env::var_os("MOONLIGHT_CAPTURE_TIMING").as_deref() != Some("0".as_ref());
    let pos = if capture {
        frame[40..48].copy_from_slice(&12345u64.to_le_bytes());
        48
    } else {
        40
    };
    frame[36] = pos as u8 - 32 + 4;
    frame[38] = u8::from(host.records);
    frame[pos..pos + 4].copy_from_slice(b"test");
    if host.helios() {
        frame.truncate(32);
        frame.extend_from_slice(b"test");
    } else if host.format == 65536 {
        frame.resize(32 + 64 + 4, 0);
        let p = &mut frame[32..];
        p.fill(0);
        p[..7].copy_from_slice(b"PYRF\x02\x01\x03");
        for (offset, value) in [(8, 64u16), (32, 1), (36, 4), (42, 1), (50, 4)] {
            p[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
        }
        for (offset, value) in [(12, 1u32), (16, 90000), (20, 4), (24, 4)] {
            p[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        }
        p[64..].copy_from_slice(b"test");
    }
    video.send_to(&frame, video_client).unwrap();
    let mut found = false;
    for _ in 0..8 {
        let (n, _) = control.recv_from(&mut buf).unwrap();
        let mut i = if buf[0] & 0x80 != 0 { 4 } else { 2 };
        while i + 4 <= n {
            let cmd = buf[i] & 15;
            if cmd == 1 {
                i += 8;
                continue;
            }
            if cmd != 6 {
                break;
            }
            let length = u16::from_be_bytes([buf[i + 4], buf[i + 5]]) as usize;
            let data = &buf[i + 6..i + 6 + length];
            let mut nonce = [0; 12];
            nonce[..4].copy_from_slice(&data[4..8]);
            nonce[10..].copy_from_slice(b"CC");
            let body = decrypt_aead(
                Cipher::aes_128_gcm(),
                &KEY,
                Some(&nonce),
                &[],
                &data[24..],
                &data[8..24],
            )
            .unwrap();
            if body[..2] == 0x302u16.to_le_bytes() {
                found = true;
                break;
            }
            i += 6 + length;
        }
        if found {
            break;
        }
    }
    assert!(found, "missing encrypted IDR");
    assert!(
        listener.accept().is_err(),
        "unexpected second RTSP exchange"
    );
}
#[test]
fn encrypted_launch_owns_one_session_and_can_restart() {
    let _guard = TRANSPORT.lock().unwrap();
    for host in [
        Host {
            codecs: 1,
            sdp: "a=x-ss-pyrowave.protocolVersion:2\r\na=x-ss-pyrowave.bitstreamVersion:2\r\na=x-ss-pyrowave.payloadVersion:3\r\na=x-ss-pyrowave.capabilityFlags:2047\r\na=x-ss-pyrowave.maxPacketSize:65536\r\n",
            format: 65536,
            records: false,
        },
        Host {
            codecs: 0x800000,
            sdp: "a=rtpmap:99 PYROWAVE/90000\r\na=x-ss-pyrowave.bitstream:186f0393\r\n",
            format: 3,
            records: true,
        },
        Host {
            codecs: 0x40000000,
            sdp: "a=rtpmap:98 AV1/90000\r\na=rtpmap:98 PYROWAVE/90000\r\n",
            format: 64,
            records: false,
        },
        Host {
            codecs: 0x1000000,
            sdp: "a=rtpmap:100 PYROWAVE/90000\r\n",
            format: 3,
            records: false,
        },
        Host {
            codecs: 0x800000,
            sdp: "a=rtpmap:99 PYROWAVE/90000\r\na=fmtp:99 pyrowave-186f0393-sdr420-v1\r\n",
            format: 3,
            records: false,
        },
        Host {
            codecs: 0x800000,
            sdp: "a=rtpmap:99 PYROWAVE/90000\r\na=fmtp:99 version=1\r\n",
            format: 3,
            records: false,
        },
        Host {
            codecs: 0x800000,
            sdp: "",
            format: 3,
            records: false,
        },
        Host {
            codecs: 0x8800000,
            sdp: "a=rtpmap:99 PYROWAVE/90000\r\na=x-ss-pyrowave.version:1\r\na=x-ss-pyrowave.dialects:native-wire-v1 record-framed\r\na=x-ss-pyrowave.announceFormat:100\r\na=x-ss-pyrowave.bitstream:186f0393\r\n",
            format: 100,
            records: true,
        },
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || peer(listener, host));
        *INGRESS.lock().unwrap() = Some(Queue::default());
        let req = Start {
            peer: addr,
            sealed: true,
            key: KEY,
            iv: [0; 16],
            codecs: host.codecs,
            profile: Profile::parse("pyrowave").unwrap(),
            width: 1280,
            height: 720,
            fps: 60,
            bitrate: 200000,
            pace: 975,
            link: 1000,
            legacy: false,
            legacy_offer: true,
            audio: 0,
            surround: 0x30002,
            attributes: &[],
        };
        let result = start(req);
        let until = Instant::now() + Duration::from_secs(2);
        while result.is_ok()
            && INGRESS.lock().unwrap().as_ref().unwrap().empty()
            && Instant::now() < until
        {
            thread::sleep(Duration::from_millis(1));
        }
        stop();
        let unit = INGRESS.lock().unwrap().take().unwrap().pop();
        server.join().unwrap();
        result.unwrap();
        assert!(!active());
        let f = unit.expect("delivery through real stream ingress").1;
        assert_eq!(f.rtp, 90000);
        assert_eq!(f.data, b"test");
        assert_eq!(f.critical_packets, u32::from(host.records));
        assert_eq!(f.full_range, host.full_range());
        if host.records {
            assert_eq!(f.pyro_packets[0].flags, 2);
        }
        if !host.helios()
            && host.format != 65536
            && std::env::var_os("MOONLIGHT_CAPTURE_TIMING").as_deref() != Some("0".as_ref())
        {
            assert_eq!(f.capture_host_us, 12345);
        }
    }
}
