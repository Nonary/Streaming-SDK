//! One launch, one RTSP exchange. Never replay a consumed ticket on a second transport.
use super::{Start, stopping, wire};
use crate::control::Result;
use openssl::symm::{Cipher, decrypt_aead, encrypt_aead};
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};
use stream_compat::offer::{Framing, Request, attribute};

const CONTROL: &str = "streamid=control/13/0";
const LIMIT: usize = 65536;
pub(super) struct Negotiated {
    pub audio: Lane,
    pub video: Lane,
    pub control: u16,
    pub token: u32,
    pub packet_size: usize,
    pub framing: Option<Framing>,
    pub full_range: bool,
    pub capture: bool,
    pub features: u32,
    pub encryption: u32,
    pub mapping: Vec<u8>,
}
pub(super) struct Lane {
    pub port: u16,
    pub ping: Option<[u8; 16]>,
}
struct Response {
    headers: BTreeMap<String, String>,
    body: String,
}
impl Response {
    fn parse(data: &[u8], seq: u32) -> Result<Self> {
        let (head, body) = std::str::from_utf8(data)?
            .split_once("\r\n\r\n")
            .ok_or("incomplete RTSP response")?;
        let mut lines = head.lines();
        let status = lines
            .next()
            .and_then(|l| l.strip_prefix("RTSP/1.0 "))
            .and_then(|l| l.split_whitespace().next())
            .ok_or("invalid RTSP status")?
            .parse::<i32>()?;
        if !(100..600).contains(&status) {
            return Err("invalid RTSP status".into());
        }
        if status != 200 {
            return Err(format!("RTSP status {status}").into());
        }
        let mut headers = BTreeMap::new();
        for line in lines {
            let (key, v) = line.split_once(':').ok_or("invalid RTSP header")?;
            if headers
                .insert(key.trim().to_ascii_lowercase(), v.trim().to_owned())
                .is_some()
            {
                return Err("duplicate RTSP header".into());
            }
        }
        if headers
            .get("content-length")
            .is_some_and(|v| v.parse::<usize>() != Ok(body.len()))
            || headers
                .get("cseq")
                .is_some_and(|v| v.parse::<u32>() != Ok(seq))
        {
            return Err("RTSP message mismatch".into());
        }
        Ok(Self {
            headers,
            body: body.into(),
        })
    }
    fn lane(&self, default: u16) -> Result<Lane> {
        let port = self
            .headers
            .get("transport")
            .and_then(|h| {
                h.split(';')
                    .find_map(|s| s.trim().strip_prefix("server_port="))
            })
            .map(|s| s.split('-').next().unwrap_or_default().parse::<u16>())
            .transpose()?
            .unwrap_or(default);
        if port == 0 {
            return Err("invalid stream port".into());
        }
        let ping = self
            .headers
            .get("x-ss-ping-payload")
            .map(|v| v.as_bytes().try_into())
            .transpose()?;
        Ok(Lane { port, ping })
    }
}
struct Handshake<'a> {
    peer: SocketAddr,
    key: Option<&'a [u8; 16]>,
    seq: u32,
    session: Option<String>,
    last_reply: Option<u32>,
}
fn nonce(n: u32, direction: u8) -> [u8; 12] {
    let mut iv = [0; 12];
    iv[..4].copy_from_slice(&n.to_le_bytes());
    iv[10] = direction;
    iv[11] = b'R';
    iv
}
fn sealed(key: &[u8; 16], seq: u32, plain: &[u8]) -> Result<Vec<u8>> {
    let mut tag = [0; 16];
    let data = encrypt_aead(
        Cipher::aes_128_gcm(),
        key,
        Some(&nonce(seq, b'C')),
        &[],
        plain,
        &mut tag,
    )?;
    let mut result = (0x8000_0000 | data.len() as u32).to_be_bytes().to_vec();
    result.extend_from_slice(&seq.to_be_bytes());
    result.extend_from_slice(&tag);
    result.extend(data);
    Ok(result)
}
fn open(key: &[u8; 16], packet: &[u8]) -> Result<Vec<u8>> {
    if packet.len() < 24
        || u32::from_be_bytes(packet[..4].try_into()?) != 0x8000_0000 | (packet.len() - 24) as u32
    {
        return Err("invalid encrypted RTSP envelope".into());
    }
    let seq = u32::from_be_bytes(packet[4..8].try_into()?);
    Ok(decrypt_aead(
        Cipher::aes_128_gcm(),
        key,
        Some(&nonce(seq, b'H')),
        &[],
        &packet[24..],
        &packet[8..24],
    )?)
}
impl Handshake<'_> {
    fn request(&mut self, verb: &str, target: &str, body: &str) -> Result<Response> {
        self.seq += 1;
        let mut plain = format!(
            "{verb} {target} RTSP/1.0\r\nCSeq: {}\r\nX-GS-ClientVersion: 14\r\nHost: {}\r\n",
            self.seq,
            self.peer.ip()
        );
        if let Some(s) = &self.session {
            write!(plain, "Session: {s}\r\n")?;
        }
        match verb {
            "SETUP" => plain.push_str("Transport: unicast;X-GS-ClientPort=50000-50001\r\n"),
            "DESCRIBE" => plain.push_str("Accept: application/sdp\r\n"),
            "ANNOUNCE" => write!(
                plain,
                "Content-type: application/sdp\r\nContent-length: {}\r\n",
                body.len()
            )?,
            _ => (),
        }
        write!(plain, "\r\n{body}")?;
        let bytes = if let Some(key) = self.key {
            sealed(key, self.seq, plain.as_bytes())?
        } else {
            plain.into_bytes()
        };
        let start = Instant::now();
        let slice = Duration::from_millis(100);
        let check = || -> Result<()> {
            if stopping() {
                return Err("cancelled".into());
            }
            if start.elapsed() >= Duration::from_secs(10) {
                return Err("RTSP timeout".into());
            }
            Ok(())
        };
        let mut stream = loop {
            check()?;
            match TcpStream::connect_timeout(&self.peer, slice) {
                Ok(s) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
                Err(e) => return Err(e.into()),
            }
        };
        stream.set_write_timeout(Some(slice))?;
        stream.set_read_timeout(Some(slice))?;
        stream.write_all(&bytes)?;
        let mut buf = [0; 4096];
        let mut data = Vec::new();
        loop {
            check()?;
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    data.extend_from_slice(&buf[..n]);
                    if data.len() > LIMIT {
                        return Err("oversized RTSP response".into());
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }
        if let Some(key) = self.key {
            let plain = open(key, &data)?;
            let sequence = u32::from_be_bytes(data[4..8].try_into()?);
            if self.last_reply.is_some_and(|prev| sequence <= prev) {
                return Err("out-of-order RTSP reply".into());
            }
            self.last_reply = Some(sequence);
            data = plain;
        }
        Response::parse(&data, self.seq)
    }
}
fn number(sdp: &str, name: &str) -> Result<u32> {
    let Some(s) = attribute(sdp, name)? else {
        return Ok(0);
    };
    Ok(if let Some(hex) = s.strip_prefix("0x") {
        u32::from_str_radix(hex, 16)?
    } else {
        s.parse()?
    })
}
fn audio_map(sdp: &str, channels: u32) -> Result<Vec<u8>> {
    if channels == 2 {
        return Ok(vec![1, 1, 0, 1]);
    }
    for s in sdp
        .lines()
        .filter_map(|s| s.strip_prefix("a=fmtp:97 surround-params="))
    {
        let digits: Vec<_> = s.trim().bytes().map(|c| c.wrapping_sub(b'0')).collect();
        if digits.len() == channels as usize + 3
            && digits[0] as u32 == channels
            && u16::from(digits[1]) + u16::from(digits[2]) == channels as u16
            && digits[1] >= digits[2]
            && digits[3..].iter().all(|&v| v < digits[0])
        {
            return Ok(digits[1..].to_vec());
        }
    }
    Err("no matching surround audio mapping".into())
}
pub(super) fn negotiate(req: &Start<'_>) -> Result<Negotiated> {
    let peer = req.peer;
    let url = format!("rtsp://{peer}");
    let mut hs = Handshake {
        peer,
        key: req.sealed.then_some(&req.key),
        seq: 0,
        session: None,
        last_reply: None,
    };
    hs.request("OPTIONS", &url, "")?;
    let sdp = hs.request("DESCRIBE", &url, "")?.body;
    let mask = number(&sdp, "x-ss-general.encryptionSupported")?;
    if mask & 1 == 0 {
        return Err("extended sessions require Sunshine control encryption v2".into());
    }
    let encryption = mask & 7;
    if number(&sdp, "x-ss-general.encryptionRequested")? & !encryption != 0 {
        return Err("unsupported required stream encryption".into());
    }
    let features = number(&sdp, "x-ss-general.featureFlags")?;
    let pyro = req.profile.0 >= 0x10000;
    let mut capture = attribute(&sdp, "x-ss-video.captureTiming").ok().flatten() == Some("1")
        && std::env::var_os("MOONLIGHT_CAPTURE_TIMING").as_deref() != Some("0".as_ref());
    let mut full_range = false;
    let (framing, specific) = if pyro {
        let p = Request {
            codecs: req.codecs,
            ten: req.profile.ten(),
            full: req.profile.full(),
            hdr: req.profile.1,
            link: req.link,
            pace: req.pace,
            legacy: req.legacy
                || (req.legacy_offer
                    && !sdp.lines().any(|line| {
                        line.contains("PYROWAVE/") || line.starts_with("a=x-ss-pyrowave.")
                    })),
            compression: false,
        };
        let (answer, attrs) = p.announce(&sdp)?;
        full_range = answer.full_range;
        if matches!(answer.framing, Framing::Foundation | Framing::Helios) {
            capture = false;
        }
        (Some(answer.framing), attrs)
    } else {
        let format = match req.profile.0 {
            1 | 4 => 0,
            0x100..=0x800 => 1,
            0x1000..=0x8000 => 2,
            _ => return Err("unsupported profile".into()),
        };
        (
            None,
            format!("a=x-nv-vqos[0].bitStreamFormat:{format} \r\n"),
        )
    };
    let reserved = [0x5510u16, 0x5511];
    let plugin = wire::describe(&sdp, if capture { &reserved } else { &[] }, pyro);
    capture &= !plugin.capture_conflict;
    let channels = req.surround & 65535;
    let mapping = audio_map(&sdp, channels)?;
    let a = hs.request("SETUP", "streamid=audio/0/0", "")?;
    let audio = a.lane(48000)?;
    let session = a
        .headers
        .get("session")
        .and_then(|s| s.split(';').next())
        .filter(|s| !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or("missing RTSP session")?;
    hs.session = Some(session.to_owned());
    let video = hs.request("SETUP", "streamid=video/0/0", "")?.lane(47998)?;
    let c = hs.request("SETUP", CONTROL, "")?;
    let control = c.lane(47999)?.port;
    let token = c
        .headers
        .get("x-ss-connect-data")
        .map(|n| n.parse::<u32>())
        .transpose()?
        .unwrap_or(0);
    let packet_size = if encryption & 2 != 0 { 992 } else { 1024 };
    let mut body = format!(
        "v=0\r\no=android 0 14 IN {} {}\r\ns=NVIDIA Streaming Client\r\n{specific}",
        if peer.is_ipv4() { "IPv4" } else { "IPv6" },
        peer.ip()
    );
    let bitrate = (req.bitrate * 4 / 5).min(100000);
    // Motion/input feedback, Steam reports, PCM, and extended DualSense outputs.
    // No microphone is opened or advertised by this provider.
    let native_flags = if cfg!(any(windows, target_os = "linux")) {
        31
    } else {
        0
    };
    let mut field = |key: &str, value: u32| write!(body, "a={key}:{value} \r\n").unwrap();
    for (key, n) in [
        ("x-nv-general.useReliableUdp", 13),
        (
            "x-nv-general.featureFlags",
            if encryption & 4 != 0 { 0xa7 } else { 0x87 },
        ),
        ("x-ml-general.featureFlags", native_flags | plugin.flags),
        ("x-ss-general.encryptionEnabled", encryption),
        ("x-nv-video[0].clientViewportWd", req.width),
        ("x-nv-video[0].clientViewportHt", req.height),
        ("x-nv-video[0].maxFPS", req.fps),
        ("x-nv-video[0].clientRefreshRateX100", 0),
        ("x-nv-video[0].packetSize", packet_size),
        ("x-nv-video[0].videoEncoderSlicesPerFrame", 1),
        ("x-nv-video[0].maxNumReferenceFrames", 1),
        (
            "x-nv-video[0].encoderCscMode",
            (if req.profile.1 { 4 } else { 2 }) | u32::from(full_range),
        ),
        ("x-nv-video[0].dynamicRangeMode", req.profile.ten().into()),
        (
            "x-ss-video[0].chromaSamplingType",
            req.profile.full().into(),
        ),
        ("x-ss-video[0].intraRefresh", 0),
        ("x-nv-vqos[0].fec.enable", 1),
        ("x-nv-vqos[0].fec.minRequiredFecPackets", 2),
        ("x-nv-vqos[0].bw.maximumBitrateKbps", bitrate),
        ("x-nv-vqos[0].bw.minimumBitrateKbps", bitrate),
        ("x-nv-video[0].initialBitrateKbps", bitrate),
        ("x-ml-video.configuredBitrateKbps", req.bitrate),
        ("x-nv-audio.surround.numChannels", channels),
        ("x-nv-audio.surround.channelMask", req.surround >> 16),
        ("x-nv-audio.surround.enable", u32::from(channels > 2)),
        ("x-nv-audio.surround.AudioQuality", 0),
        ("x-nv-aqos.packetDuration", 5),
        ("x-nv-aqos.qosTrafficType", 4),
        ("x-nv-vqos[0].qosTrafficType", 5),
    ] {
        field(key, n);
    }
    if capture {
        field("x-ml-video.captureTiming", 1);
    }
    let level = plugin.max_h264_level;
    if level != 0 && req.profile.0 & 15 != 0 {
        field("x-nv-video[0].maxH264Level", level);
    }
    if !pyro {
        for a in req.attributes {
            field(a.key()?, a.value());
        }
        for (name, n) in plugin.fields {
            write!(body, "a={name}:{n} \r\n")?;
        }
    }
    write!(body, "t=0 0\r\nm=video {}  \r\n", video.port)?;
    hs.request("ANNOUNCE", CONTROL, &body)?;
    hs.request("PLAY", "/", "")?;
    Ok(Negotiated {
        audio,
        video,
        control,
        token,
        packet_size: packet_size as usize,
        framing,
        full_range,
        capture,
        features,
        encryption,
        mapping,
    })
}
