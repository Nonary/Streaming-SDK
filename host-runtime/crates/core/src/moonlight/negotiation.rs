use std::collections::BTreeMap;

use streaming_host_sdk::encoder::{
    BitDepth, Chroma, Codec, ColorInfo, ColorRange, ColorSpace, PyroWaveFraming,
};
use streaming_host_sdk::logging::Logger;
use streaming_host_sdk::rtsp::{RtspRequest, RtspResponse};
use streaming_host_services::RtspRefusal;

const CONTROL: &str = "streamid=control/13/0";
const DESCRIPTOR: &str = concat!(
    "v=0\r\ns=Desktop\r\nt=0 0\r\n",
    "a=x-ss-general.encryptionSupported:5\r\n",
    "a=x-ss-general.encryptionRequested:1\r\n",
    "a=x-ss-video.captureTiming:1\r\n",
    "a=x-ss-general.featureFlags:2\r\n",
    "m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n",
);
const PYROWAVE_DESCRIPTOR: &str = concat!(
    "a=rtpmap:99 PYROWAVE/90000\r\na=x-ss-pyrowave.bitstream:186f0393\r\n",
    "a=x-ss-pyrowave.version:1\r\na=x-ss-pyrowave.announceFormat:100\r\n",
    "a=x-ss-pyrowave.dialects:native-wire-v1 record-framed\r\n",
    "a=x-ss-pyrowave.profiles:",
);
const AUDIO_DESCRIPTOR: &str = "m=audio 0 RTP/AVP 97\r\na=rtpmap:97 opus/48000/2\r\n";
// ServerCodecModeSupport values from Moonlight Common C's Limelight.h.
pub(crate) const HEVC_420: u32 = 0x0000_0100;
pub(crate) const HEVC_10_420: u32 = 0x0000_0200;
pub(crate) const AV1_420: u32 = 0x0001_0000;
pub(crate) const AV1_10_420: u32 = 0x0002_0000;
pub(crate) const HEVC_444: u32 = 0x0008_0000;
pub(crate) const HEVC_10_444: u32 = 0x0010_0000;
pub(crate) const AV1_444: u32 = 0x0020_0000;
pub(crate) const AV1_10_444: u32 = 0x0040_0000;
const STANDARD_CODEC_PROFILES: u32 = HEVC_PROFILES | AV1_PROFILES;
const HEVC_PROFILES: u32 = HEVC_420 | HEVC_10_420 | HEVC_444 | HEVC_10_444;
const AV1_PROFILES: u32 = AV1_420 | AV1_10_420 | AV1_444 | AV1_10_444;
const PYROWAVE_420: u32 = 0x0080_0000;
const PYROWAVE_444: u32 = 0x0100_0000;
const PYROWAVE_10_420: u32 = 0x0200_0000;
const PYROWAVE_10_444: u32 = 0x0400_0000;
// Foundation PYRF v2 needs reassembly, deadlines, XOR groups and metadata.
const PYRF_FORMAT: u32 = 0x1_0000;
const PYRF_BASE: u32 = 0x20b;
const PYRF_SDR: u32 = 1 << 4;
const PYRF_FULL: u32 = 1 << 5;
const PYRF_HDR10: u32 = 1 << 6;
const PYRF_LIMITED: u32 = 1 << 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Mode {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl Mode {
    pub fn parse(value: &str) -> Option<Self> {
        let mut parts = value.split('x');
        let mode = Self {
            width: parts.next()?.parse().ok()?,
            height: parts.next()?.parse().ok()?,
            fps: parts.next()?.parse().ok()?,
        };
        (parts.next().is_none() && mode.representable()).then_some(mode)
    }

    // Core needs nonzero dimensions, a representable packed frame and a
    // millihertz clock. Alignment and supported modes belong to providers.
    pub(super) fn representable(self) -> bool {
        self.width != 0
            && self.height != 0
            && self
                .width
                .checked_mul(self.height)
                .and_then(|pixels| pixels.checked_mul(4))
                .is_some()
            && self.fps != 0
            && self.fps.checked_mul(1000).is_some()
    }
}

#[derive(Clone, Copy)]
pub(super) struct Config {
    pub mode: Mode,
    /// Exact fractional pacing for the encoder. Layout and profile checks
    /// still use the negotiated launch mode.
    pub encoding_millihz: Option<u32>,
    pub bitrate_bps: u64,
    pub packet_size: usize,
    pub min_fec: u8,
    pub fec_percentage: u8,
    pub ping_token: [u8; 16],
    pub connect_data: u32,
    pub audio_duration_ms: u32,
    pub audio_encrypted: bool,
    pub haptics_pcm: bool,
    pub capture_timing: bool,
    pub delivery_reports: bool,
    /// The client requested HDR-capable launch; actual output color depends on
    /// the display and captured frame, not on this flag or bit depth alone.
    pub hdr_requested: bool,
    pub(super) rtx_hdr: Option<streaming_host_sdk::encoder::RtxHdrSettings>,
    pub video: VideoProfile,
    pub pyrowave: Option<PyroWaveNegotiation>,
}

impl Config {
    pub(super) fn encoding_fps(self) -> u32 {
        self.encoding_millihz
            .map_or(self.mode.fps, |rate| (rate + 500) / 1000)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct VideoProfile {
    pub codec: Codec,
    pub chroma: Chroma,
    pub bit_depth: BitDepth,
    pub color: ColorInfo,
}

impl Default for VideoProfile {
    fn default() -> Self {
        Self {
            codec: Codec::H264,
            chroma: Chroma::Yuv420,
            bit_depth: BitDepth::Eight,
            color: ColorInfo::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PyroWire {
    LengthPrefixed,
    Records,
    Native,
    Foundation,
}

impl PyroWire {
    fn select(
        attributes: &BTreeMap<&str, Option<&str>>,
        format: u32,
        profile: u32,
        offered: u32,
        color: ColorInfo,
        packet_size: usize,
    ) -> Result<Self, &'static str> {
        const CONFLICT: &str =
            "The requested PyroWave framing conflicts with the offered transport";
        let field = |key: &str| match attributes.get(key) {
            None => Ok(None),
            Some(Some(value)) if !value.is_empty() => Ok(Some(*value)),
            _ => Err(CONFLICT),
        };
        let number = |key| {
            field(key)?
                .map(|value| value.parse::<u32>().map_err(|_| CONFLICT))
                .transpose()
        };
        let features = number("x-ss-video[0].pyrowaveFeatures")?.unwrap_or(0);
        let adaptive = number("x-ss-video[0].pyrowaveAdaptiveFec")?;
        let records = adaptive.is_some() || features & 1 != 0;
        let dialect = field("x-ss-pyrowave.dialect")?;
        let version = field("x-ss-pyrowave.version")?;
        if adaptive.is_some_and(|v| v > 1)
            || field("x-ss-pyrowave.bitstream")?.is_some_and(|v| v != "186f0393")
            || version.is_some_and(|v| v != "1")
            || field("x-ss-pyrowave.fecBlocks")?.is_some()
            || (records && version.is_some())
            || !matches!(
                (dialect, records, version),
                (None, _, _)
                    | (Some("record-framed"), true, None)
                    | (Some("native-wire-v1"), false, Some("1"))
            )
            || (format == 64 && (records || profile != PYROWAVE_420))
        {
            return Err(CONFLICT);
        }

        if format == PYRF_FORMAT {
            let range = if color.range == ColorRange::Full {
                PYRF_FULL
            } else {
                PYRF_LIMITED
            };
            let (transfer, space) = match profile {
                PYROWAVE_420 => (PYRF_SDR, ColorSpace::Bt709),
                PYROWAVE_10_420 => (PYRF_HDR10, ColorSpace::Bt2020),
                _ => return Err(CONFLICT),
            };
            let required = PYRF_BASE | range | transfer;
            if offered & PYROWAVE_420 == 0
                || color.space != space
                || records
                || version.is_some()
                || number("x-ml-pyrowave.protocolVersion")? != Some(2)
                || number("x-ml-pyrowave.bitstreamVersion")? != Some(2)
                || number("x-ml-pyrowave.payloadVersion")? != Some(3)
                || number("x-ml-pyrowave.capabilityFlags")?.unwrap_or(0) & required != required
                || !number("x-ml-pyrowave.maxPacketSize")?
                    .is_some_and(|size| (packet_size as u32 - 16..=65536).contains(&size))
            {
                return Err("The client did not negotiate a compatible Foundation PYRF profile");
            }
            return Ok(Self::Foundation);
        }

        // The original client uses untagged format 3 for a packet list.
        // Resolution, color and unrelated bandwidth options cannot identify
        // a different decoder. Keep those clients on their existing wire.
        Ok(if records {
            Self::Records
        } else if version.is_some() || format != 3 {
            Self::Native
        } else {
            Self::LengthPrefixed
        })
    }

    // Complete-frame transports unwrap the encoder's existing packet list
    // at the wire boundary. No backend or plugin needs another SDK mode.
    pub(super) fn encoder_framing(self) -> PyroWaveFraming {
        match self {
            Self::Records => PyroWaveFraming::Records,
            Self::LengthPrefixed | Self::Native | Self::Foundation => {
                PyroWaveFraming::LengthPrefixed
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PyroWaveNegotiation {
    pub wire_bitrate_bps: u64,
    pub transport: PyroWire,
    pub min_parity_shards: u8,
    pub peer_link_bps: u64,
    pub peer_pace_bps: u64,
    pub host_link_bps: u64,
    pub color: ColorInfo,
    pub chroma: Chroma,
    pub bit_depth: BitDepth,
}

#[derive(Clone, Copy)]
struct Timing {
    encoding_millihz: u32,
    multiplier: u8,
}

impl Timing {
    fn select(rules: &[streaming_host_sdk::client::RateRule], maximum: u32) -> Option<Self> {
        use streaming_host_sdk::client::EncodingRate;
        let fractional = maximum > 4000;
        let announced = if fractional { maximum } else { maximum * 1000 };
        let rule = rules.iter().find(|r| {
            (!r.fractional_only || fractional)
                && (r.minimum_millihz..=r.maximum_millihz).contains(&announced)
        })?;
        let encoding_millihz = match rule.encoding {
            EncodingRate::Fixed(rate) => rate,
            EncodingRate::Announced => announced,
            EncodingRate::PreferAnnounced { .. } => {
                // Encoding at the decoder rate needs no Warp budget adjustment.
                return Some(Self {
                    encoding_millihz: announced,
                    multiplier: 1,
                });
            }
        };
        Some(Self {
            encoding_millihz,
            multiplier: rule.budget_multiplier,
        })
    }

    // Restore the wire budget before accounting for parity, audio and
    // control traffic. The host applies its normal final cap afterwards.
    fn video_kbps(
        self,
        maximum: u32,
        configured: Option<u32>,
        fec_percent: u8,
        stereo: bool,
    ) -> u32 {
        if self.multiplier == 1 && configured.is_none() {
            return maximum;
        }
        let mut kbps = u64::from(configured.unwrap_or(maximum)) * u64::from(self.multiplier);
        if fec_percent <= 80 {
            kbps = kbps * u64::from(100 - fec_percent) / 100;
        }
        if stereo {
            kbps -= 192.min(kbps / 5);
        }
        kbps -= 500.min(kbps / 10);
        kbps.clamp(128, u64::from(u32::MAX)) as u32
    }
}

pub(super) struct Negotiator {
    launch_mode: Mode,
    pub(super) channels: std::sync::Arc<crate::client::channels::Channels>,
    rates: Vec<streaming_host_sdk::client::RateRule>,
    direct_pointers: bool,
    pub(super) delivery_reports: bool,
    ports: [u16; 3],
    next: Step,
    previous: Option<NegotiatedStep>,
    token: [u8; 16],
    session: String,
    connect_data: u32,
    config: Option<Config>,
    standard_codec_profiles: u32,
    pyrowave_profiles: u32,
    hdr_requested: bool,
    pub(super) rtx_hdr: Option<streaming_host_sdk::encoder::RtxHdrSettings>,
    host_link_bps: u64,
    audio_enabled: bool,
}

/// Only the immediately preceding, successfully negotiated step can be
/// repeated on a newly authenticated envelope. Keep the bounded fields
/// that determine the response. The writer supplies the current CSeq.
struct NegotiatedStep {
    step: Step,
    method: &'static str,
    target: String,
    session: Option<String>,
    body: Vec<u8>,
}

#[derive(Clone, Copy)]
enum Step {
    Options,
    Describe,
    Audio,
    Video,
    Control,
    Announce,
    Play,
}

impl Step {
    fn label(self) -> &'static str {
        match self {
            Self::Options => "OPTIONS",
            Self::Describe => "DESCRIBE",
            Self::Audio => "SETUP audio",
            Self::Video => "SETUP video",
            Self::Control => "SETUP control",
            Self::Announce => "ANNOUNCE",
            Self::Play => "PLAY",
        }
    }
}

pub(super) struct Reply {
    pub response: RtspResponse,
    pub play: Option<Config>,
}

impl Negotiator {
    // Only log host-defined steps. Targets, headers and bodies can contain secrets.
    pub(super) fn progress(&self) -> String {
        let last = self.previous.as_ref().map_or("none", |p| p.step.label());
        format!("last accepted={last}; waiting for {}", self.next.label())
    }

    pub fn new(mode: Mode, ports: [u16; 3], seed: [u8; 24]) -> Self {
        let mut token = [0; 16];
        for (byte, source) in token.iter_mut().zip(seed) {
            // The client copies an exact 16-byte header value into its UDP probe.
            *byte = b"0123456789abcdefghijklmnopqrstuvwxyz"[usize::from(source) % 36];
        }
        let id = u32::from_be_bytes(seed[16..20].try_into().expect("four-byte session ID"));
        Self {
            launch_mode: mode,
            channels: Default::default(),
            rates: Vec::new(),
            direct_pointers: false,
            delivery_reports: false,
            ports,
            next: Step::Options,
            previous: None,
            token,
            session: format!("{id:08x}"),
            connect_data: u32::from_be_bytes(
                seed[20..].try_into().expect("four-byte connect token"),
            ),
            config: None,
            standard_codec_profiles: 0,
            pyrowave_profiles: 0,
            hdr_requested: false,
            rtx_hdr: None,
            host_link_bps: 0,
            audio_enabled: true,
        }
    }

    pub fn enable_direct_pointers(&mut self) {
        self.direct_pointers = true;
    }

    pub fn set_rates(&mut self, rates: Vec<streaming_host_sdk::client::RateRule>) {
        self.rates = rates;
    }

    /// The per-launch snapshot used by DESCRIBE and ANNOUNCE.
    pub fn set_standard_codec_profiles(&mut self, profiles: u32) {
        // The presence of a DESCRIBE codec marker tells stock clients that
        // they can choose its baseline profile when no advanced bit matches.
        let mut qualified = profiles & STANDARD_CODEC_PROFILES;
        for (baseline, codec) in [(HEVC_420, HEVC_PROFILES), (AV1_420, AV1_PROFILES)] {
            if qualified & baseline == 0 {
                qualified &= !codec;
            }
        }
        self.standard_codec_profiles = qualified;
    }

    /// Only profiles verified by the trusted encoder preflight may be offered.
    #[cfg(any(test, not(target_os = "macos")))]
    pub fn set_pyrowave_profiles(&mut self, profiles: u32) {
        self.pyrowave_profiles =
            profiles & (PYROWAVE_420 | PYROWAVE_444 | PYROWAVE_10_420 | PYROWAVE_10_444);
    }

    /// Preserve the client's launch request separately from negotiated depth.
    pub fn set_hdr_requested(&mut self, requested: bool) {
        self.hdr_requested = requested;
    }

    /// Zero denotes an unknown routed physical transmit link speed.
    pub fn set_host_link_bps(&mut self, link_bps: u64) {
        self.host_link_bps = link_bps;
    }

    pub fn set_audio_enabled(&mut self, audio_enabled: bool) {
        self.audio_enabled = audio_enabled;
    }

    pub fn advance(
        &mut self,
        request: &RtspRequest,
        logger: &Logger,
    ) -> Result<Reply, RtspRefusal> {
        let mut sessions = request
            .headers
            .iter()
            .filter(|header| header.name().eq_ignore_ascii_case("Session"));
        let session = sessions.next().map(|header| header.value());
        if sessions.next().is_some() || session.is_some_and(|value| value != self.session) {
            return Err(RtspRefusal::Unauthorized(
                "The RTSP Session value is ambiguous or belongs to another launch",
            ));
        }
        let repeated = self.previous.as_ref().filter(|prior| {
            request.method == prior.method
                && request.target == prior.target
                && session == prior.session.as_deref()
                && request.body == prior.body
        });
        let step = repeated.map_or(self.next, |prior| prior.step);
        let (method, target, next) = match step {
            Step::Options => ("OPTIONS", None, Step::Describe),
            Step::Describe => ("DESCRIBE", None, Step::Audio),
            Step::Audio => ("SETUP", Some("streamid=audio/0/0"), Step::Video),
            Step::Video => ("SETUP", Some("streamid=video/0/0"), Step::Control),
            Step::Control => ("SETUP", Some(CONTROL), Step::Announce),
            Step::Announce => ("ANNOUNCE", Some(CONTROL), Step::Play),
            Step::Play => ("PLAY", Some("/"), Step::Play),
        };
        if request.method != method || target.is_some_and(|target| request.target != target) {
            return Err(RtspRefusal::Invalid(
                "Unexpected Moonlight RTSP method or target",
            ));
        }
        if matches!(
            step,
            Step::Video | Step::Control | Step::Announce | Step::Play
        ) && session.is_none()
        {
            return Err(RtspRefusal::Unauthorized(
                "The RTSP Session value does not belong to the pending launch",
            ));
        }
        let mut play = None;
        let response = match step {
            Step::Options => header(
                RtspResponse::ok(),
                "Public",
                "OPTIONS, DESCRIBE, SETUP, ANNOUNCE, PLAY",
            ),
            Step::Describe => {
                // Common C groups direct pen and touch under bit 0. The
                // actual permissions remain independent on every message.
                let mut descriptor = if self.direct_pointers {
                    DESCRIPTOR.replace("featureFlags:2", "featureFlags:3")
                } else {
                    String::from(DESCRIPTOR)
                };
                if self.delivery_reports {
                    descriptor.push_str("a=x-ss-video.deliveryReports:1\r\n");
                }
                if self.standard_codec_profiles & HEVC_PROFILES != 0 {
                    // GameStream clients use this legacy marker to detect HEVC.
                    descriptor.push_str("sprop-parameter-sets=AAAAAU\r\n");
                }
                if self.standard_codec_profiles & AV1_PROFILES != 0 {
                    descriptor.push_str("a=rtpmap:98 AV1/90000\r\n");
                }
                if self.pyrowave_profiles != 0 {
                    descriptor.push_str(PYROWAVE_DESCRIPTOR);
                    let mut space = "";
                    for (bit, profile) in [
                        (PYROWAVE_420, "420-sdr8"),
                        (PYROWAVE_10_420, "420-hdr10"),
                        (PYROWAVE_444, "444-sdr8"),
                        (PYROWAVE_10_444, "444-hdr10"),
                    ] {
                        if self.pyrowave_profiles & bit != 0 {
                            descriptor.push_str(space);
                            descriptor.push_str(profile);
                            space = " ";
                        }
                    }
                    descriptor.push_str("\r\n");
                    if self.pyrowave_profiles & PYROWAVE_420 != 0 {
                        let flags = PYRF_BASE
                            | PYRF_SDR
                            | PYRF_FULL
                            | PYRF_LIMITED
                            | if self.pyrowave_profiles & PYROWAVE_10_420 != 0 {
                                PYRF_HDR10
                            } else {
                                0
                            };
                        descriptor.push_str(&format!(
                            "a=x-ss-pyrowave.protocolVersion:2\r\na=x-ss-pyrowave.bitstreamVersion:2\r\n\
                             a=x-ss-pyrowave.payloadVersion:3\r\na=x-ss-pyrowave.capabilityFlags:{flags}\r\n\
                             a=x-ss-pyrowave.maxPacketSize:65536\r\n"
                        ));
                    }
                }
                self.channels.describe(&mut descriptor);
                descriptor.push_str(AUDIO_DESCRIPTOR);
                header(RtspResponse::ok(), "Content-Type", "application/sdp")
                    .with_body(descriptor.as_bytes())
                    .expect("bounded SDP")
            }
            Step::Audio => self.setup(0),
            Step::Video => self.setup(1),
            Step::Control => self.setup(2),
            Step::Announce => {
                if repeated.is_none() {
                    self.config = Some(self.announce(&request.body, logger)?);
                }
                RtspResponse::ok()
            }
            Step::Play => {
                play = self.config;
                RtspResponse::ok()
            }
        };
        if repeated.is_none() {
            self.previous = (!matches!(step, Step::Play)).then(|| NegotiatedStep {
                step,
                method,
                target: request.target.clone(),
                session: session.map(str::to_owned),
                body: request.body.clone(),
            });
            self.next = next;
        }
        Ok(Reply { response, play })
    }

    fn setup(&self, lane: usize) -> RtspResponse {
        let reply = header(
            header(
                RtspResponse::ok(),
                "Session",
                &format!("{};timeout=30", self.session),
            ),
            "Transport",
            &format!("unicast;server_port={}", self.ports[lane]),
        );
        if lane == 2 {
            header(reply, "X-SS-Connect-Data", &self.connect_data.to_string())
        } else {
            header(
                reply,
                "X-SS-Ping-Payload",
                std::str::from_utf8(&self.token).expect("ASCII token"),
            )
        }
    }

    fn announce(&self, body: &[u8], logger: &Logger) -> Result<Config, RtspRefusal> {
        let invalid = || RtspRefusal::Invalid("Moonlight ANNOUNCE contains invalid SDP");
        let mut attributes = BTreeMap::new();
        // Stock SDP may include one trailing C string terminator.
        let text =
            std::str::from_utf8(body.strip_suffix(&[0]).unwrap_or(body)).map_err(|_| invalid())?;
        for line in text.lines().filter_map(|line| line.strip_prefix("a=")) {
            if let Some((key, value)) = line.split_once(':') {
                // SDP allows repeated attributes (for example, rtpmap). Never
                // choose a winner for a duplicated single-valued parameter.
                attributes
                    .entry(key)
                    .and_modify(|v| *v = None)
                    .or_insert(Some(value.trim()));
            }
        }
        let number = |name: &str| {
            attributes
                .get(name)
                .map(|value| {
                    value
                        .ok_or_else(invalid)?
                        .parse::<u32>()
                        .map_err(|_| invalid())
                })
                .transpose()
        };
        let get = |name| number(name)?.ok_or_else(invalid);
        let optional = |name, default| number(name).map(|value| value.unwrap_or(default));
        let max_fps = get("x-nv-video[0].maxFPS")?;
        let timing = Timing::select(&self.rates, max_fps);
        let encoding_millihz = timing.map(|t| t.encoding_millihz);
        let mode = Mode {
            width: get("x-nv-video[0].clientViewportWd")?,
            height: get("x-nv-video[0].clientViewportHt")?,
            // Only a validated client rate can differ from the launch mode.
            fps: timing.map_or(max_fps, |_| self.launch_mode.fps),
        };
        let packet_size = get("x-nv-video[0].packetSize")? as usize;
        let min_fec = optional("x-nv-vqos[0].fec.minRequiredFecPackets", 0)?;
        let fec_percentage = optional("x-nv-vqos[0].fec.repairPercent", 20)?;
        let encryption = optional("x-ss-general.encryptionEnabled", 0)?;
        // The legacy flags can require audio encryption. Never default a
        // malformed flag word while this launch will actually send audio.
        let feature_flags = if self.audio_enabled {
            optional("x-nv-general.featureFlags", 0)?
        } else {
            0
        };
        let audio_duration_ms = if self.audio_enabled {
            optional("x-nv-aqos.packetDuration", 5)?
        } else {
            5
        };
        let bitrate = get("x-nv-vqos[0].bw.maximumBitrateKbps")?;
        let format = optional("x-nv-vqos[0].bitStreamFormat", 0)?;
        let depth = optional("x-nv-video[0].dynamicRangeMode", 0)?;
        let chroma = optional("x-ss-video[0].chromaSamplingType", 0)?;
        if encryption & 1 == 0 {
            return Err(RtspRefusal::EncryptionRequired(
                "The Moonlight profile requires encrypted control",
            ));
        }
        if mode != self.launch_mode
            || !(256..=1392).contains(&packet_size)
            || min_fec > 4
            || !(5..=50).contains(&fec_percentage)
            || bitrate < 128
            || depth > 1
            || chroma > 1
            || !matches!(format, 0..=3 | 16 | 64 | 100 | PYRF_FORMAT)
            || (format == 0 && (chroma != 0 || depth != 0))
            || get("x-nv-general.useReliableUdp")? != 13
            || encryption & !5 != 0
            || (self.audio_enabled && get("x-nv-audio.surround.numChannels")? != 2)
            || !matches!(audio_duration_ms, 5 | 10)
        {
            return Err(RtspRefusal::IncompatibleProfile(
                "The selected parameters do not match an advertised video and stereo profile",
            ));
        }
        let color = color_info(optional("x-nv-video[0].encoderCscMode", 0)?)?;
        let mut video = VideoProfile {
            color,
            ..VideoProfile::default()
        };
        let profile_depth = if depth == 0 {
            BitDepth::Eight
        } else {
            BitDepth::Ten
        };
        let profile_chroma = if chroma == 0 {
            Chroma::Yuv420
        } else {
            Chroma::Yuv444
        };
        if matches!(format, 1 | 2) {
            let (codec, required_profile) = match (format, depth, chroma) {
                (1, 0, 0) => (Codec::Hevc, HEVC_420),
                (1, 0, 1) => (Codec::Hevc, HEVC_444),
                (1, 1, 0) => (Codec::Hevc, HEVC_10_420),
                (1, 1, 1) => (Codec::Hevc, HEVC_10_444),
                (2, 0, 0) => (Codec::Av1, AV1_420),
                (2, 0, 1) => (Codec::Av1, AV1_444),
                (2, 1, 0) => (Codec::Av1, AV1_10_420),
                (2, 1, 1) => (Codec::Av1, AV1_10_444),
                _ => unreachable!("validate standard format, depth and chroma above"),
            };
            if self.standard_codec_profiles & required_profile == 0 {
                let cause = "The selected codec, bit depth and chroma profile was not verified for this launch";
                let _ = logger.log_warning(
                    "Moonlight video profile is unavailable",
                    cause,
                    "The host refuses this profile. The client can start another launch.",
                );
                return Err(RtspRefusal::IncompatibleProfile(cause));
            }
            video = VideoProfile {
                codec,
                chroma: profile_chroma,
                bit_depth: profile_depth,
                color,
            };
        }
        let pyrowave = if matches!(format, 3 | 16 | 64 | 100 | PYRF_FORMAT) {
            let required_profile = match (profile_depth, profile_chroma) {
                (BitDepth::Eight, Chroma::Yuv420) => PYROWAVE_420,
                (BitDepth::Eight, Chroma::Yuv444) => PYROWAVE_444,
                (BitDepth::Ten, Chroma::Yuv420) => PYROWAVE_10_420,
                (BitDepth::Ten, Chroma::Yuv444) => PYROWAVE_10_444,
            };
            if self.pyrowave_profiles & required_profile == 0 {
                return Err(RtspRefusal::IncompatibleProfile(
                    "The selected PyroWave profile was not offered",
                ));
            }
            if optional("x-ss-video[0].pyrowaveHybrid", 0)? != 0
                || optional("x-ss-video[0].pyrowaveCompression", 0)? != 0
            {
                return Err(RtspRefusal::IncompatibleProfile(
                    "The requested PyroWave transport is unavailable",
                ));
            }
            let rate_hint = |name, warning, outcome| match number(name) {
                Ok(None) => 0,
                Ok(Some(rate @ 1..=400_000)) => u64::from(rate) * 1_000_000,
                _ => {
                    let _ = logger.log_warning(
                        warning,
                        "The peer did not provide a single rate between 1 and 400000 Mbps",
                        outcome,
                    );
                    0
                }
            };
            let peer_link_bps = rate_hint(
                "x-ss-video[0].pyrowaveLinkMbps",
                "Ignoring the PyroWave link hint",
                "The requested wire budget remains subject to the known host link limit",
            );
            let peer_pace_bps = rate_hint(
                "x-ss-video[0].pyrowavePaceMbps",
                "Ignoring the PyroWave pacing hint",
                "The sender derives pacing from the negotiated rate and known link speed",
            );
            let configured = optional("x-ml-video.configuredBitrateKbps", 0)?;
            let requested = u64::from(if configured == 0 { bitrate } else { configured }) * 1000;
            let link_bps = match (self.host_link_bps, peer_link_bps) {
                (0, peer) => peer,
                (host, 0) => host,
                (host, peer) => host.min(peer),
            };
            let capped = if link_bps == 0 {
                requested
            } else {
                requested.min(link_bps)
            };
            // Keep the control reserve and charge stereo, including parity,
            // only when this launch will use audio.
            let audio_overhead = if self.audio_enabled { 288_000 } else { 0 };
            let Some(wire_bitrate_bps) = capped
                .checked_sub(500_000 + audio_overhead)
                .filter(|rate| *rate > 0)
            else {
                let cause = if self.audio_enabled {
                    "The PyroWave wire budget leaves no room for video after the stereo audio and control reserves"
                } else {
                    "The PyroWave wire budget leaves no room for video after the control reserve"
                };
                let _ = logger.log_warning(
                    "The PyroWave wire budget cannot carry the requested profile",
                    cause,
                    "The host refuses this profile. The client can start a new launch.",
                );
                return Err(RtspRefusal::IncompatibleProfile(cause));
            };
            if capped < requested {
                let _ = logger.log_warning(
                    "PyroWave bandwidth was capped",
                    "The requested wire rate exceeds the known routed link rate",
                    "The host uses the reduced wire rate for this profile",
                );
            }
            let transport = PyroWire::select(
                &attributes,
                format,
                required_profile,
                self.pyrowave_profiles,
                color,
                packet_size,
            )
            .map_err(|cause| {
                let _ = logger.log_warning(
                    "PyroWave negotiation failed",
                    cause,
                    "The client must request a compatible PyroWave stream",
                );
                RtspRefusal::IncompatibleProfile(cause)
            })?;
            video = VideoProfile {
                codec: Codec::PyroWave,
                chroma: profile_chroma,
                bit_depth: profile_depth,
                color,
            };
            Some(PyroWaveNegotiation {
                wire_bitrate_bps,
                transport,
                min_parity_shards: (min_fec as u8).max(2),
                peer_link_bps,
                peer_pace_bps,
                host_link_bps: self.host_link_bps,
                color: video.color,
                chroma: video.chroma,
                bit_depth: video.bit_depth,
            })
        } else {
            None
        };
        let haptics_pcm = match number("x-ml-general.featureFlags") {
            Ok(flags) => flags.unwrap_or(0) & 4 != 0,
            Err(_) => {
                let _ = logger.log_warning(
                    "Moonlight waveform haptics were skipped",
                    "The client did not supply an unambiguous PCM opt-in",
                    "The host continues without sending PCM haptics",
                );
                false
            }
        };
        // All mandatory checks have passed. Resolve channel conflicts before
        // using any negotiated preference in the initial video budget.
        self.channels.accept(&attributes, haptics_pcm, logger);
        let initial = self.channels.video(pyrowave.is_none(), &attributes, logger);
        let fec_percentage = initial.repair_percent.unwrap_or(fec_percentage as u8);
        let bitrate = if pyrowave.is_none()
            && let Some(timing) = timing
        {
            let configured = match number("x-ml-video.configuredBitrateKbps") {
                Ok(None | Some(0)) => None,
                Ok(Some(value)) if value >= 128 => Some(value),
                _ => {
                    let _ = logger.log_warning(
                        "Client bitrate preference ignored",
                        "The configured bitrate is invalid or ambiguous",
                        "The host uses the negotiated maximum video bitrate",
                    );
                    None
                }
            };
            timing.video_kbps(bitrate, configured, fec_percentage, self.audio_enabled)
        } else {
            bitrate
        };
        const MAX_BITRATE_KBPS: u32 = 100_000;
        if pyrowave.is_none() && bitrate > MAX_BITRATE_KBPS {
            let _ = logger.log_warning(
                "Moonlight video bitrate was capped",
                "The requested bitrate exceeds this streaming profile's 100 Mbps video limit",
                "The stream can start with the capped video bitrate",
            );
        }
        let bitrate = bitrate.min(initial.ceiling_kbps.unwrap_or(u32::MAX));
        let capture_timing = match number("x-ml-video.captureTiming") {
            Ok(Some(1)) if format == PYRF_FORMAT => {
                let _ = logger.log_warning(
                    "Moonlight capture timing was skipped",
                    "Foundation PYRF has its own frame header",
                    "The video stream omits capture timestamps",
                );
                false
            }
            Ok(Some(1)) => true,
            Ok(None | Some(0)) => false,
            _ => {
                let _ = logger.log_warning(
                    "Moonlight capture timing was skipped",
                    "The client did not provide a single valid timing preference",
                    "The video stream omits capture timestamps",
                );
                false
            }
        };
        if self.hdr_requested && video.bit_depth != BitDepth::Ten {
            let _ = logger.log_warning(
                "Moonlight HDR capture was skipped",
                "The selected eight-bit video profile cannot carry HDR",
                "The host continues with SDR on the negotiated profile",
            );
        }
        Ok(Config {
            mode,
            encoding_millihz,
            packet_size,
            min_fec: min_fec as u8,
            fec_percentage,
            bitrate_bps: pyrowave.map_or(u64::from(bitrate.min(MAX_BITRATE_KBPS)) * 1000, |p| {
                p.wire_bitrate_bps
            }),
            ping_token: self.token,
            connect_data: self.connect_data,
            audio_duration_ms,
            audio_encrypted: encryption & 4 != 0 || feature_flags & 0x20 != 0,
            haptics_pcm,
            capture_timing,
            delivery_reports: self.delivery_reports
                && matches!(number("x-ml-video.deliveryReports"), Ok(Some(1))),
            // A launch can advertise HDR-capable formats even when the peer
            // ultimately selects an 8-bit profile. Only 10-bit profiles can
            // use HDR capture, and may still carry SDR when it is unavailable.
            hdr_requested: self.hdr_requested && video.bit_depth == BitDepth::Ten,
            rtx_hdr: self.rtx_hdr.filter(|_| {
                self.hdr_requested
                    && video.bit_depth == BitDepth::Ten
                    && (cfg!(windows)
                        || pyrowave.is_some_and(|wire| wire.bit_depth == BitDepth::Ten))
            }),
            video,
            pyrowave,
        })
    }
}

fn color_info(mode: u32) -> Result<ColorInfo, RtspRefusal> {
    let space = match mode >> 1 {
        0 => ColorSpace::Bt601,
        1 => ColorSpace::Bt709,
        2 => ColorSpace::Bt2020,
        _ => {
            return Err(RtspRefusal::IncompatibleProfile(
                "The video color mode is unsupported",
            ));
        }
    };
    Ok(ColorInfo {
        space,
        range: if mode & 1 == 0 {
            ColorRange::Limited
        } else {
            ColorRange::Full
        },
        hdr: None,
    })
}

fn header(response: RtspResponse, name: &str, value: &str) -> RtspResponse {
    response
        .with_header(name, value)
        .expect("valid host-generated RTSP header")
}

#[cfg(test)]
pub(super) const TEST_SDP: &str = concat!(
    "v=0\r\n",
    "a=x-nv-video[0].clientViewportWd:1280\r\n",
    "a=x-nv-video[0].clientViewportHt:720\r\n",
    "a=x-nv-video[0].maxFPS:60\r\n",
    "a=x-nv-video[0].packetSize:1360\r\n",
    "a=x-nv-vqos[0].bw.maximumBitrateKbps:100000\r\n",
    "a=x-ss-general.encryptionEnabled:1\r\n",
    "a=x-nv-general.useReliableUdp:13\r\n",
    "a=x-nv-audio.surround.numChannels:2\r\n",
);

#[cfg(test)]
mod tests {
    use super::*;

    use super::TEST_SDP as SDP;

    #[cfg(target_os = "linux")]
    #[test]
    fn video_preferences_only_narrow_valid_negotiation() {
        let peers = crate::tests::client_protocol::probe::Peers::new();
        peers.allow_plan();
        let client = peers
            .pairing()
            .request_client(Some(peers.cert()), "/launch", |_| None)
            .unwrap();
        let logger = Logger::stderr("negotiation-test");
        let mut channels = crate::client::channels::Channels::default();
        channels.set_video(
            &client.profile,
            streaming_host_sdk::client::InitialVideo {
                ceiling_kbps: Some(24_000),
                repair_percent: Some(35),
            },
            None,
            &logger,
        );
        let mut n = negotiator(0);
        n.channels = std::sync::Arc::new(channels);
        for bad in ["0", "51", "65535", "bogus"] {
            let wire = format!(
                "{SDP}a=x-nv-vqos[0].fec.repairPercent:{bad}
"
            );
            assert!(n.announce(wire.as_bytes(), &logger).is_err());
        }
        let budget = |value: &str| n.announce(SDP.replace("100000", value).as_bytes(), &logger);
        assert!(budget("127").is_err());
        for (v, expected) in [("1024", 1_024_000), ("25000", 24_000_000)] {
            let video = budget(v).unwrap();
            assert_eq!((video.bitrate_bps, video.fec_percentage), (expected, 35));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn initial_repair_requires_the_granted_channel_and_recovers_after_bad_input() {
        use crate::client::{channels::Channels, stream::Session};
        use std::sync::{Arc, atomic::AtomicBool};
        use streaming_host_sdk::{client as api, logging::Diagnostic};
        let peers = crate::tests::client_protocol::probe::Peers::new();
        let (send, records) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            if let Diagnostic::Warning(w) = event {
                send.send(w.clone()).unwrap();
            }
            Err(std::io::ErrorKind::BrokenPipe.into())
        });
        let launch = |key: &str| {
            let client = peers
                .pairing()
                .request_client(Some(peers.cert()), "/launch", |_| None)
                .unwrap();
            let input = api::Agreement::Unsigned {
                key: "x-sample.percent".into(),
                min: 4,
                max: 300,
            };
            // An unrelated channel accepts the same input without the version gate.
            let other = api::Channel {
                name: "statistics".into(),
                require: vec![input.clone()],
                ..Default::default()
            };
            let protection = api::Channel {
                name: "protection".into(),
                require: vec![
                    api::Agreement::Exact(api::Attribute {
                        key: "x-sample.version".into(),
                        value: "1".into(),
                    }),
                    input,
                ],
                ..Default::default()
            };
            let mut channels = Channels::compile(&client.profile, vec![other, protection]).unwrap();
            channels.set_video(
                &client.profile,
                api::InitialVideo {
                    repair_percent: Some(25),
                    ..Default::default()
                },
                Some(&api::NegotiatedValue {
                    channel: "protection".into(),
                    key: key.into(),
                }),
                &logger,
            );
            let mut session = Session::new(client, Arc::new(AtomicBool::new(false)));
            session.channels = Arc::new(channels);
            let mut n = negotiator(PYROWAVE_420);
            n.channels = session.channels.clone();
            (session, n)
        };
        let key = "x-sample.percent";
        let request = |n: &Negotiator, extra: &str| {
            n.announce(format!("{SDP}a={key}:30\r\n{extra}").as_bytes(), &logger)
                .unwrap()
                .fec_percentage
        };
        let version = "a=x-sample.version:1\r\n";
        assert_eq!(request(&launch(key).1, version), 20);
        assert!(records.try_recv().unwrap().reason.contains("no grant"));
        peers.allow_plan();
        assert_eq!(request(&launch("x-sample.version").1, version), 25);
        assert!(records.try_recv().unwrap().reason.contains("unsigned"));

        let (session, n) = launch(key);
        assert_eq!(request(&n, version), 30);
        assert_eq!(request(&n, ""), 25);
        assert_eq!(n.channels.numbers()[key], 30);
        assert_eq!(request(&n, &format!("{version}a={key}:30\r\n")), 25);
        for bad in ["private-input", "+30", "4", "51", "286", "301"] {
            let wire = format!("{SDP}{version}a={key}:{bad}\r\n");
            assert_eq!(
                n.announce(wire.as_bytes(), &logger).unwrap().fec_percentage,
                25
            );
        }
        let warnings = records.try_iter().collect::<Vec<_>>();
        assert!(warnings.iter().any(|w| w.reason.contains("matching input")));
        assert!(
            warnings
                .iter()
                .any(|w| w.reason.contains("supported range"))
        );
        assert!(warnings.iter().all(|w| !w.outcome.is_empty()));
        assert!(!format!("{warnings:?}").contains("private-input"));
        assert_eq!(request(&n, version), 30);
        assert!(records.try_recv().is_err());
        let pyro = format!("{version}a=x-nv-vqos[0].bitStreamFormat:3\r\n");
        assert_eq!(request(&n, &pyro), 20);
        assert!(records.try_recv().unwrap().reason.contains("codec"));
        session.update(session.grants());
        assert_eq!(request(&n, version), 20);
        assert!(records.try_recv().unwrap().reason.contains("policy"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn initial_repair_from_the_launch_plan_sets_the_budget_and_first_picture() {
        use super::super::video::{VideoConfig, VideoPacketizer};
        let peers = crate::tests::client_protocol::probe::Peers::new();
        peers.allow_plan();
        let slot = peers.launch_repair().lock();
        let n = &slot.as_ref().unwrap().negotiation;
        let request = |extra: &str| {
            announce(
                n,
                &format!("a=x-ml-video.configuredBitrateKbps:10000\r\n{extra}"),
            )
            .unwrap()
        };
        assert_eq!(request("").fec_percentage, 20);
        assert_eq!(request("a=x-ml-video.fecPercent:51\r\n").fec_percentage, 20);
        // Ten data shards. Inspect the first picture's actual parity and the
        // receiver's percentage, including the negotiated minimum shard count.
        let mut frame = vec![0, 0, 1, 0x67, 0x80, 0, 0, 1, 0x68, 0x80, 0, 0, 1, 0x65];
        frame.resize(12_500, 0x80);
        for (percent, floor, bps, parity, wire) in [
            (10, 0, 8_308_000, 1, 10),
            (30, 0, 6_308_000, 3, 30),
            (10, 4, 8_308_000, 4, 31),
        ] {
            let config = request(&format!(
                "a=x-ml-video.fecPercent:{percent}\r\na=x-nv-vqos[0].fec.minRequiredFecPackets:{floor}\r\n"
            ));
            assert_eq!((config.fec_percentage, config.bitrate_bps), (percent, bps));
            let packets = VideoPacketizer::new(VideoConfig {
                packet_size: config.packet_size,
                capture_timing: config.capture_timing,
                fec_percentage: config.fec_percentage,
                min_parity_shards: config.min_fec,
                max_fec_blocks: 4,
            })
            .unwrap()
            .packetize_standard(config.video.codec, &frame, true, 1, 1, 1)
            .unwrap();
            assert_eq!(packets.len(), 10 + parity);
            for packet in packets {
                let info = u32::from_le_bytes(packet[28..32].try_into().unwrap());
                assert_eq!((info >> 22, (info >> 4) & 255), (10, wire));
            }
        }
    }

    fn negotiator(profiles: u32) -> Negotiator {
        let mut n = Negotiator::new(Mode::parse("1280x720x60").unwrap(), [0; 3], [0; 24]);
        n.set_pyrowave_profiles(profiles);
        n
    }

    fn announce(n: &Negotiator, attributes: &str) -> Result<Config, RtspRefusal> {
        n.announce(
            format!("{SDP}{attributes}").as_bytes(),
            &Logger::stderr("negotiation-test"),
        )
    }

    #[test]
    fn refused_announce_releases_its_claim_if_cleanup_cannot_start() {
        use super::super::tests::{reserve_desktop, sessions_fixture};
        use std::sync::atomic::Ordering;
        use streaming_host_sdk::rtsp::Header;
        use streaming_host_services::RtspExchangeReply;

        let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
        let (sessions, _) = sessions_fixture();
        reserve_desktop(&sessions, &pairing)
            .unwrap_or_else(|_| panic!("initial launch was refused"))
            .sent();
        let (generation, session) = {
            let mut slot = sessions.lock();
            let launch = slot.as_mut().unwrap();
            launch.negotiation.next = Step::Announce;
            (launch.cancelled.clone(), launch.negotiation.session.clone())
        };
        let announce = RtspRequest {
            method: "ANNOUNCE".into(),
            target: CONTROL.into(),
            cseq: 6,
            headers: vec![Header::new("Session", &session).unwrap()],
            body: SDP
                .replace("encryptionEnabled:1", "encryptionEnabled:0")
                .into_bytes(),
        };
        let reply = sessions
            .exchange(
                &pairing,
                sessions.bind.ip(),
                sessions.primary.clone(),
                generation.clone(),
                &announce,
                sessions.host.manage_request(|_| {}),
            )
            .unwrap();
        let RtspExchangeReply::Refusal {
            failure: RtspRefusal::EncryptionRequired(_),
            on_authorized,
        } = reply
        else {
            panic!("an unencrypted profile must be refused");
        };
        assert!(!generation.load(Ordering::Acquire));
        assert!(sessions.lock().is_some());
        // A failed thread start drops the closure without executing its body.
        drop(on_authorized);
        assert!(generation.load(Ordering::Acquire));
        assert!(reserve_desktop(&sessions, &pairing).is_ok());
    }

    #[test]
    fn progress_tracks_accepted_steps_not_rejected_or_replayed_input() {
        let mut n = negotiator(0);
        let log = Logger::stderr("negotiation-test");
        let mut request = RtspRequest {
            method: "OPTIONS".into(),
            target: "rtsp://private/ticket".into(),
            cseq: 1,
            headers: vec![],
            body: vec![],
        };
        assert_eq!(n.progress(), "last accepted=none; waiting for OPTIONS");
        for _ in 0..2 {
            n.advance(&request, &log).unwrap();
            assert_eq!(n.progress(), "last accepted=OPTIONS; waiting for DESCRIBE");
        }
        request.method = "PLAY".into();
        assert!(n.advance(&request, &log).is_err());
        assert_eq!(n.progress(), "last accepted=OPTIONS; waiting for DESCRIBE");
        request.method = "DESCRIBE".into();
        n.advance(&request, &log).unwrap();
        assert_eq!(
            n.progress(),
            "last accepted=DESCRIBE; waiting for SETUP audio"
        );
    }

    fn describe(mut n: Negotiator) -> String {
        n.next = Step::Describe;
        let request = RtspRequest {
            method: "DESCRIBE".into(),
            target: "/".into(),
            cseq: 1,
            headers: vec![],
            body: vec![],
        };
        let reply = n
            .advance(&request, &Logger::stderr("negotiation-test"))
            .unwrap();
        std::str::from_utf8(reply.response.body())
            .unwrap()
            .to_owned()
    }

    #[test]
    fn apollo_screen_contacts_are_offered_only_to_eligible_connections() {
        let mut session = negotiator(0);
        assert!(describe(negotiator(0)).contains("a=x-ss-general.featureFlags:2\r\n"));
        session.enable_direct_pointers();
        let text = describe(session);
        assert!(text.contains("a=x-ss-general.featureFlags:3\r\n"));
        assert_eq!(text.matches("x-ss-general.featureFlags:").count(), 1);
    }

    #[test]
    fn describe_offers_standard_codecs_only_after_their_baseline_profile_passes() {
        for (mask, hevc, av1) in [
            (0, false, false),
            (HEVC_10_420 | AV1_444, false, false),
            (HEVC_420 | AV1_10_420, true, false),
            (AV1_420 | HEVC_444, false, true),
            (HEVC_420 | AV1_420 | PYROWAVE_420, true, true),
        ] {
            let mut n = negotiator(0);
            n.set_standard_codec_profiles(mask);
            let body = describe(n);
            assert_eq!(body.contains("sprop-parameter-sets=AAAAAU"), hevc);
            assert_eq!(body.contains("a=rtpmap:98 AV1/90000"), av1);
            assert!(!body.contains("PYROWAVE/90000"));
        }
    }

    #[test]
    fn apollo_fractional_rate_cap_and_warp_keep_the_launch_cadence_and_profile() {
        let mut n = negotiator(0);
        let logger = Logger::stderr("apollo-sdp");
        let request = |n: &Negotiator, fps, sdp: &str| {
            n.announce(
                sdp.replace("maxFPS:60", &format!("maxFPS:{fps}"))
                    .as_bytes(),
                &logger,
            )
        };
        assert!(request(&n, 59940, SDP).is_err());
        n.set_rates(
            streaming_host_apollo::Pacing {
                launch_millihz: 60000,
                active: false,
                limit_framerate: true,
            }
            .rules(),
        );
        assert_eq!(
            request(&n, 59940, SDP).unwrap().encoding_millihz,
            Some(59940)
        );
        assert!(request(&n, 59, SDP).is_err());
        n.set_rates(
            streaming_host_apollo::Pacing {
                launch_millihz: 59940,
                active: true,
                limit_framerate: true,
            }
            .rules(),
        );
        for rate in [59940, 60, 59, 118, 119880, 120, 239760, 240] {
            let cfg = request(&n, rate, SDP).unwrap();
            assert_eq!(cfg.mode.fps, 60);
            assert_eq!(cfg.encoding_millihz, Some(59940));
        }
        for rate in [0, 1, 24, 55, 61, 12345, u32::MAX] {
            assert!(request(&n, rate, SDP).is_err());
        }
        for altered in [
            SDP.replace("Wd:1280", "Wd:720"),
            SDP.replace("encryptionEnabled:1", "encryptionEnabled:0"),
            format!("{SDP}a=x-nv-video[0].maxFPS:60\r\n"),
        ] {
            assert!(request(&n, 59940, &altered).is_err());
        }
        assert!(request(&n, 59940, SDP).is_ok());
    }

    #[test]
    fn launch_and_announce_defer_mode_support_to_media_providers() {
        let logger = Logger::stderr("mode-negotiation");
        for value in [
            "5120x1440x240",
            "2880x2560x144",
            "255x177x10",
            "7680x4320x60",
        ] {
            let mode = Mode::parse(value).unwrap();
            let (_db, pairing) = crate::tests::moonlight_pairing_fixture();
            let (sessions, _) = super::super::tests::sessions_fixture();
            super::super::tests::reserve_desktop_with(&sessions, &pairing, &[("mode", value)])
                .unwrap_or_else(|_| panic!("launch refused for {value}"))
                .sent();
            let mut slot = sessions.lock();
            let n = &mut slot.as_mut().unwrap().negotiation;
            assert_eq!(n.launch_mode, mode);
            let sdp = SDP
                .replace("Wd:1280", &format!("Wd:{}", mode.width))
                .replace("Ht:720", &format!("Ht:{}", mode.height))
                .replace("maxFPS:60", &format!("maxFPS:{}", mode.fps));
            assert!(n.announce(SDP.as_bytes(), &logger).is_err());
            assert_eq!(n.announce(sdp.as_bytes(), &logger).unwrap().mode, mode);
            let pacing = streaming_host_apollo::Pacing {
                launch_millihz: mode.fps * 1000,
                active: false,
                limit_framerate: true,
            };
            n.set_rates(pacing.rules());
            let rate = mode.fps * 1000 - 120;
            let fractional =
                sdp.replace(&format!("maxFPS:{}", mode.fps), &format!("maxFPS:{rate}"));
            assert_eq!(
                n.announce(fractional.as_bytes(), &logger)
                    .unwrap()
                    .encoding_millihz,
                Some(rate)
            );
        }
        for value in [
            "0x720x60",
            "1280x0x60",
            "1280x720x0",
            "1280x720x60x1",
            "4294967295x720x60",
            "1280x720x4294967295",
        ] {
            assert!(Mode::parse(value).is_none());
        }
    }

    #[test]
    fn apollo_warp_restores_the_wire_budget_and_keeps_host_limits() {
        let mut n = negotiator(0);
        let logger = Logger::stderr("apollo-warp");
        let request = |n: &Negotiator, fps, budget: &str| {
            let sdp = SDP
                .replace("maxFPS:60", &format!("maxFPS:{fps}"))
                .replace("maximumBitrateKbps:100000", "maximumBitrateKbps:5000");
            n.announce(format!("{sdp}{budget}").as_bytes(), &logger)
                .unwrap()
        };
        let budget = "a=x-ml-video.configuredBitrateKbps:6000\r\n";
        assert_eq!(request(&n, 60, budget).bitrate_bps, 5_000_000);
        let pacing = streaming_host_apollo::Pacing {
            launch_millihz: 60000,
            active: true,
            limit_framerate: true,
        };
        n.set_rates(pacing.rules());
        n.set_audio_enabled(true);
        // 6000 Kbps at 2x, less 20% parity, 192 Kbps stereo and 500 Kbps overhead.
        let cfg = request(&n, 120, budget);
        assert_eq!(cfg.bitrate_bps, 8_908_000);
        assert_eq!(cfg.encoding_fps(), 60);
        assert_eq!(request(&n, 240, budget).bitrate_bps, 18_508_000);
        assert_eq!(request(&n, 120, "").bitrate_bps, 7_308_000);
        assert_eq!(request(&n, 60, &budget.repeat(2)).bitrate_bps, 5_000_000);
        assert_eq!(
            request(&n, 240, "a=x-ml-video.configuredBitrateKbps:4294967295\r\n").bitrate_bps,
            100_000_000
        );
        n.set_rates(
            streaming_host_apollo::Pacing {
                limit_framerate: false,
                ..pacing
            }
            .rules(),
        );
        let cfg = request(&n, 120, budget);
        assert_eq!(cfg.mode.fps, 60);
        assert_eq!(cfg.encoding_fps(), 120);
        assert_eq!(cfg.bitrate_bps, 4_148_000);
        assert_eq!(request(&n, 119880, budget).encoding_millihz, Some(119880));
        let cfg = request(&n, 240, budget);
        assert_eq!(cfg.encoding_fps(), 240);
        assert_eq!(cfg.bitrate_bps, 4_148_000);
        n.set_audio_enabled(false);
        assert_eq!(request(&n, 59, budget).bitrate_bps, 4_320_000);
    }

    #[test]
    fn h264_announce_keeps_the_client_matrix_and_range() {
        let n = negotiator(0);
        for (attribute, space, range) in [
            ("", ColorSpace::Bt601, ColorRange::Limited),
            (
                "a=x-nv-video[0].encoderCscMode:2\r\n",
                ColorSpace::Bt709,
                ColorRange::Limited,
            ),
            (
                "a=x-nv-video[0].encoderCscMode:3\r\n",
                ColorSpace::Bt709,
                ColorRange::Full,
            ),
        ] {
            let config = announce(&n, attribute).unwrap();
            assert_eq!(config.video.codec, Codec::H264);
            assert_eq!(config.video.color.space, space);
            assert_eq!(config.video.color.range, range);
        }
        assert!(matches!(
            announce(&n, "a=x-nv-video[0].encoderCscMode:6\r\n"),
            Err(RtspRefusal::IncompatibleProfile(_))
        ));
    }

    #[test]
    fn standard_announce_selects_only_the_verified_codec_depth_and_chroma() {
        for (format, codec, baseline, profiles) in [
            (
                1,
                Codec::Hevc,
                HEVC_420,
                [HEVC_420, HEVC_444, HEVC_10_420, HEVC_10_444],
            ),
            (
                2,
                Codec::Av1,
                AV1_420,
                [AV1_420, AV1_444, AV1_10_420, AV1_10_444],
            ),
        ] {
            let mut n = negotiator(0);
            for (index, profile) in profiles.into_iter().enumerate() {
                let depth = index / 2;
                let chroma = index % 2;
                let attributes = format!(
                    concat!(
                        "a=x-nv-vqos[0].bitStreamFormat:{}\r\n",
                        "a=x-nv-video[0].dynamicRangeMode:{}\r\n",
                        "a=x-ss-video[0].chromaSamplingType:{}\r\n",
                        "a=x-nv-video[0].encoderCscMode:3\r\n",
                    ),
                    format, depth, chroma
                );
                n.set_standard_codec_profiles(if profile == baseline { 0 } else { baseline });
                assert!(matches!(
                    announce(&n, &attributes),
                    Err(RtspRefusal::IncompatibleProfile(_))
                ));
                assert_eq!(
                    announce(&n, "").unwrap().video,
                    VideoProfile {
                        color: color_info(0).unwrap(),
                        ..VideoProfile::default()
                    }
                );

                n.set_standard_codec_profiles(baseline | profile);
                n.set_hdr_requested(false);
                let config = announce(&n, &attributes).unwrap();
                assert_eq!(
                    config.video,
                    VideoProfile {
                        codec,
                        bit_depth: if depth == 0 {
                            BitDepth::Eight
                        } else {
                            BitDepth::Ten
                        },
                        chroma: if chroma == 0 {
                            Chroma::Yuv420
                        } else {
                            Chroma::Yuv444
                        },
                        color: ColorInfo {
                            range: ColorRange::Full,
                            ..ColorInfo::default()
                        },
                    }
                );
                assert!(config.pyrowave.is_none());
                assert!(!config.hdr_requested);
                n.set_hdr_requested(true);
                assert_eq!(announce(&n, &attributes).unwrap().hdr_requested, depth == 1);
            }
        }
    }

    #[test]
    fn delivery_reports_need_a_local_viewer_and_its_consent() {
        const OFFER: &str = "a=x-ss-video.deliveryReports:1\r\n";
        const ACCEPT: &str = "a=x-ml-video.deliveryReports:1\r\n";
        let mut local = negotiator(0);
        assert!(!announce(&local, ACCEPT).unwrap().delivery_reports);
        assert!(!describe(negotiator(0)).contains(OFFER));
        local.delivery_reports = true;
        assert!(!announce(&local, "").unwrap().delivery_reports);
        assert!(announce(&local, ACCEPT).unwrap().delivery_reports);
        let twice = format!("{ACCEPT}{ACCEPT}");
        assert!(!announce(&local, &twice).unwrap().delivery_reports);
        assert!(describe(local).contains(OFFER));
    }

    #[test]
    fn capture_timing_requires_client_opt_in() {
        let n = negotiator(0);
        assert!(!announce(&n, "").unwrap().capture_timing);
        assert!(
            !announce(&n, "a=x-ml-video.captureTiming:0\r\n")
                .unwrap()
                .capture_timing
        );
        assert!(
            announce(&n, "a=x-ml-video.captureTiming:1\r\n")
                .unwrap()
                .capture_timing
        );
    }

    #[test]
    fn waveform_haptics_requires_moonlight_pcm_opt_in() {
        let n = negotiator(0);
        assert!(!announce(&n, "").unwrap().haptics_pcm);
        assert!(
            !announce(&n, "a=x-ml-general.featureFlags:bad\r\n")
                .unwrap()
                .haptics_pcm
        );
        assert!(
            !announce(
                &n,
                "a=x-ml-general.featureFlags:4\r\na=x-ml-general.featureFlags:0\r\n"
            )
            .unwrap()
            .haptics_pcm
        );
        assert!(
            !announce(&n, "a=x-ml-general.featureFlags:8\r\n")
                .unwrap()
                .haptics_pcm
        );
        assert!(
            announce(&n, "a=x-ml-general.featureFlags:12\r\n")
                .unwrap()
                .haptics_pcm
        );
    }

    #[test]
    fn pyrowave_requires_the_specific_preflighted_profile() {
        let request = "a=x-nv-vqos[0].bitStreamFormat:3\r\n";
        assert!(announce(&negotiator(0), request).is_err());
        assert!(announce(&negotiator(PYROWAVE_420), request).is_ok());
        let request_444 = format!("{request}a=x-ss-video[0].chromaSamplingType:1\r\n");
        assert!(announce(&negotiator(PYROWAVE_420), &request_444).is_err());
        assert_eq!(
            announce(&negotiator(PYROWAVE_444), &request_444)
                .unwrap()
                .pyrowave
                .unwrap()
                .chroma,
            Chroma::Yuv444
        );
        assert!(
            announce(&negotiator(PYROWAVE_420), "")
                .unwrap()
                .pyrowave
                .is_none()
        );
    }

    #[test]
    fn pyrowave_keeps_configured_wire_rate_and_negotiated_color() {
        let request = concat!(
            "a=x-nv-vqos[0].bitStreamFormat:3\r\n",
            "a=x-ml-video.configuredBitrateKbps:1500000\r\n",
            "a=x-ss-video[0].pyrowaveLinkMbps:1000\r\n",
            "a=x-ss-video[0].pyrowavePaceMbps:900\r\n",
            "a=x-ss-video[0].pyrowaveAdaptiveFec:0\r\n",
            "a=x-nv-video[0].encoderCscMode:3\r\n",
        );
        let config = announce(&negotiator(PYROWAVE_420), request).unwrap();
        let pw = config.pyrowave.unwrap();
        assert_eq!(pw.wire_bitrate_bps, 999_212_000);
        assert_eq!(pw.peer_link_bps, 1_000_000_000);
        assert_eq!(pw.peer_pace_bps, 900_000_000);
        assert_eq!(pw.transport, PyroWire::Records);
        assert_eq!(pw.min_parity_shards, 2);
        assert_eq!(pw.color.space, ColorSpace::Bt709);
        assert_eq!(pw.color.range, ColorRange::Full);
        assert_eq!(config.bitrate_bps, pw.wire_bitrate_bps);
        let legacy = announce(
            &negotiator(PYROWAVE_420),
            "a=x-nv-vqos[0].bitStreamFormat:3\r\n",
        )
        .unwrap()
        .pyrowave
        .unwrap();
        assert_eq!(legacy.transport, PyroWire::LengthPrefixed);
        assert_eq!(legacy.wire_bitrate_bps, 99_212_000);
        assert_eq!(legacy.color.space, ColorSpace::Bt601);
    }

    #[test]
    fn pyrowave_wire_budget_uses_the_launch_audio_policy() {
        use super::super::tests::{reserve_desktop, sessions_fixture};

        let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
        let request = |kbps: u32| {
            format!(
                "a=x-nv-vqos[0].bitStreamFormat:3\r\na=x-ml-video.configuredBitrateKbps:{kbps}\r\n"
            )
        };
        for audio in [false, true] {
            let (sessions, _) = sessions_fixture();
            pairing
                .config
                .save(&serde_json::json!({"stream_audio": audio}), false, None)
                .unwrap();
            let Ok(reply) = reserve_desktop(&sessions, &pairing) else {
                panic!("the Desktop launch was refused");
            };
            reply.sent();
            pairing
                .config
                .save(&serde_json::json!({"stream_audio": !audio}), false, None)
                .unwrap();
            let mut slot = sessions.lock();
            let launch = slot.as_mut().unwrap();
            assert_eq!(launch.stream_settings.audio, audio);
            launch.negotiation.set_pyrowave_profiles(PYROWAVE_420);
            let (accepted, expected, refused, reserve) = if audio {
                (1_000, 212_000, 750, "stereo audio and control")
            } else {
                (750, 250_000, 500, "control")
            };
            assert_eq!(
                announce(&launch.negotiation, &request(accepted))
                    .unwrap()
                    .bitrate_bps,
                expected
            );
            let (send, records) = std::sync::mpsc::channel();
            let logger = Logger::with_diagnostics(move |event| {
                send.send(event.clone()).unwrap();
                Ok(())
            });
            let body = format!("{SDP}{}", request(refused));
            let Err(RtspRefusal::IncompatibleProfile(cause)) =
                launch.negotiation.announce(body.as_bytes(), &logger)
            else {
                panic!("the budget leaves no room for video");
            };
            let streaming_host_sdk::logging::Diagnostic::Warning(warning) =
                records.try_recv().unwrap()
            else {
                panic!("expected a profile refusal warning");
            };
            assert_eq!(warning.reason, cause);
            assert!(warning.reason.contains(reserve));
            assert!(warning.outcome.contains("refuses this profile"));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rtx_hdr_is_scoped_to_an_hdr_ten_bit_pyrowave_request() {
        let mut n = negotiator(PYROWAVE_10_444);
        n.rtx_hdr = Some(streaming_host_sdk::encoder::RtxHdrSettings {
            enabled: true,
            ..Default::default()
        });
        let request = concat!(
            "a=x-nv-vqos[0].bitStreamFormat:3\r\n",
            "a=x-nv-video[0].dynamicRangeMode:1\r\n",
            "a=x-ss-video[0].chromaSamplingType:1\r\n",
            "a=x-nv-video[0].encoderCscMode:3\r\n",
        );
        assert!(announce(&n, request).unwrap().rtx_hdr.is_none());
        n.set_hdr_requested(true);
        assert!(announce(&n, "").unwrap().rtx_hdr.is_none());
        assert_eq!(announce(&n, request).unwrap().rtx_hdr, n.rtx_hdr);
    }

    #[test]
    fn pyrowave_ten_bit_profiles_do_not_assume_hdr() {
        let request = concat!(
            "a=x-nv-vqos[0].bitStreamFormat:3\r\n",
            "a=x-nv-video[0].dynamicRangeMode:1\r\n",
            "a=x-ss-video[0].chromaSamplingType:1\r\n",
            "a=x-nv-video[0].encoderCscMode:3\r\n",
        );
        assert!(announce(&negotiator(PYROWAVE_420 | PYROWAVE_444), request).is_err());
        let mut n = negotiator(PYROWAVE_10_444);
        n.set_hdr_requested(true);
        let config = announce(&n, request).unwrap();
        let pw = config.pyrowave.unwrap();
        assert!(config.hdr_requested);
        assert_eq!(pw.bit_depth, BitDepth::Ten);
        assert_eq!(pw.chroma, Chroma::Yuv444);
        assert_eq!(pw.color.space, ColorSpace::Bt709);
        assert_eq!(pw.color.range, ColorRange::Full);
        assert_eq!(pw.color.hdr, None);
        assert!(!announce(&n, "").unwrap().hdr_requested);
        let mut eight_bit = negotiator(PYROWAVE_420);
        eight_bit.set_hdr_requested(true);
        assert!(
            !announce(&eight_bit, "a=x-nv-vqos[0].bitStreamFormat:3\r\n")
                .unwrap()
                .hdr_requested
        );
        n.set_hdr_requested(false);
        assert!(!announce(&n, request).unwrap().hdr_requested);
        assert!(announce(&n, "a=x-nv-video[0].dynamicRangeMode:1\r\n").is_err());
    }

    #[test]
    fn accepts_moonlight_generated_ten_bit_pyrowave_announce() {
        // Generated by Amaterasu's Moonlight common-c SDP oracle. This is a
        // real client request rather than a hand-assembled list of attributes.
        let fixture = include_str!("../../tests/fixtures/moonlight-pyrowave10.sdp");
        // The reference host advertised encrypted video too. This host's SDP
        // offers only control and audio encryption, so the client selects 5.
        let fixture = fixture.replace(
            "x-ss-general.encryptionEnabled:7",
            "x-ss-general.encryptionEnabled:5",
        );
        let mut n = Negotiator::new(Mode::parse("2560x1440x120").unwrap(), [0; 3], [0; 24]);
        n.set_pyrowave_profiles(PYROWAVE_420 | PYROWAVE_10_420);
        n.set_hdr_requested(true);
        let config = n
            .announce(fixture.as_bytes(), &Logger::stderr("negotiation-test"))
            .unwrap();
        let pw = config.pyrowave.unwrap();
        assert_eq!(pw.bit_depth, BitDepth::Ten);
        assert_eq!(pw.chroma, Chroma::Yuv420);
        assert_eq!(pw.transport, PyroWire::Records);
        assert_eq!(pw.wire_bitrate_bps, 694_212_000);
        assert_eq!(pw.color.space, ColorSpace::Bt601);
        assert!(config.hdr_requested);
    }

    #[test]
    fn pyrowave_wire_rate_uses_the_smaller_known_link_without_double_margin() {
        let mut n = negotiator(PYROWAVE_420);
        n.set_host_link_bps(2_500_000_000);
        let request = concat!(
            "a=x-nv-vqos[0].bitStreamFormat:3\r\n",
            "a=x-ml-video.configuredBitrateKbps:1500000\r\n",
            "a=x-ss-video[0].pyrowaveLinkMbps:2500\r\n",
        );
        let pw = announce(&n, request).unwrap().pyrowave.unwrap();
        assert_eq!(pw.wire_bitrate_bps, 1_499_212_000);
        assert_eq!(pw.host_link_bps, 2_500_000_000);
        n.set_host_link_bps(1_000_000_000);
        assert_eq!(
            announce(&n, request)
                .unwrap()
                .pyrowave
                .unwrap()
                .wire_bitrate_bps,
            999_212_000
        );
    }

    #[test]
    fn optional_rate_hints_fall_back_independently_of_logging() {
        let mut n = negotiator(PYROWAVE_420);
        n.set_host_link_bps(80_000_000);
        let base = format!("{SDP}a=x-nv-vqos[0].bitStreamFormat:3\r\n");
        let (send, records) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            if let streaming_host_sdk::logging::Diagnostic::Warning(warning) = event {
                send.send(warning.clone()).unwrap();
            }
            Err(std::io::ErrorKind::BrokenPipe.into())
        });
        for bad in ["0", "400001", "private-input", "99999999999999999"] {
            for (link, pace, expected_link, expected_pace) in
                [(bad, "70", 0, 70_000_000), ("60", bad, 60_000_000, 0)]
            {
                let body = format!(
                    "{base}a=x-ss-video[0].pyrowaveLinkMbps:{link}\r\na=x-ss-video[0].pyrowavePaceMbps:{pace}\r\n"
                );
                let wire = n
                    .announce(body.as_bytes(), &logger)
                    .unwrap()
                    .pyrowave
                    .unwrap();
                assert_eq!(
                    (wire.peer_link_bps, wire.peer_pace_bps),
                    (expected_link, expected_pace)
                );
                assert_eq!(
                    wire.wire_bitrate_bps,
                    if expected_link == 0 {
                        79_212_000
                    } else {
                        59_212_000
                    }
                );
                let warnings = records.try_iter().collect::<Vec<_>>();
                assert_eq!(
                    warnings
                        .iter()
                        .filter(|w| w.warning.contains("hint"))
                        .count(),
                    1
                );
                assert!(!format!("{warnings:?}").contains("private-input"));
            }
        }
        let good = format!("{base}a=x-ss-video[0].pyrowaveLinkMbps:2500\r\n");
        assert_eq!(
            n.announce(good.as_bytes(), &logger)
                .unwrap()
                .pyrowave
                .unwrap()
                .peer_link_bps,
            2_500_000_000
        );
        assert!(records.try_iter().all(|w| !w.warning.contains("hint")));
    }

    #[test]
    fn announce_checks_only_relevant_media_requirements_and_keeps_encryption_mandatory() {
        let mut n = negotiator(0);
        let multichannel = SDP.replace("numChannels:2", "numChannels:6");
        assert!(matches!(
            announce(&n, "a=x-nv-general.featureFlags:bad\r\n"),
            Err(RtspRefusal::Invalid(_))
        ));
        assert!(matches!(
            n.announce(multichannel.as_bytes(), &Logger::stderr("test")),
            Err(RtspRefusal::IncompatibleProfile(_))
        ));
        n.set_audio_enabled(false);
        let video_only = format!(
            "{multichannel}a=x-nv-general.featureFlags:bad\r\na=x-nv-aqos.packetDuration:3\r\na=rtpmap:96 H264/90000\r\na=rtpmap:97 opus/48000/2\r\n"
        );
        assert!(
            n.announce(video_only.as_bytes(), &Logger::stderr("test"))
                .is_ok()
        );
        assert!(matches!(
            announce(&n, "a=x-ss-general.encryptionEnabled:0\r\n"),
            Err(RtspRefusal::Invalid(_))
        ));
        let plaintext = video_only.replace("encryptionEnabled:1", "encryptionEnabled:0");
        assert!(matches!(
            n.announce(plaintext.as_bytes(), &Logger::stderr("test")),
            Err(RtspRefusal::EncryptionRequired(_))
        ));
    }

    #[test]
    fn pyrowave_rejects_unsupported_profiles_and_transport_then_recovers() {
        let n = negotiator(PYROWAVE_420 | PYROWAVE_444);
        let base = "a=x-nv-vqos[0].bitStreamFormat:3\r\n";
        for extra in [
            "a=x-nv-video[0].dynamicRangeMode:1\r\n",
            "a=x-ss-video[0].pyrowaveHybrid:1\r\n",
            "a=x-ss-video[0].pyrowaveCompression:1\r\n",
            "a=x-nv-video[0].encoderCscMode:6\r\n",
            "a=x-ml-video.configuredBitrateKbps:1\r\n",
        ] {
            assert!(announce(&n, &format!("{base}{extra}")).is_err(), "{extra}");
        }
        assert!(announce(&n, base).is_ok());
    }

    #[test]
    fn pyrowave_describe_and_http_share_the_preflighted_profiles() {
        let profiles = PYROWAVE_420 | PYROWAVE_10_444;
        let body = describe(negotiator(profiles));
        assert!(body.contains("a=x-ss-pyrowave.profiles:420-sdr8 444-hdr10\r\n"));
        assert!(body.contains("a=x-ss-pyrowave.dialects:native-wire-v1 record-framed\r\n"));
        assert!(body.contains("a=x-ss-pyrowave.capabilityFlags:827\r\n"));
        assert_eq!(
            crate::http::pyrowave_codec_bits(profiles),
            profiles | 0x4800_0000
        );
        assert_eq!(crate::http::pyrowave_codec_bits(PYROWAVE_444), PYROWAVE_444);
        assert_eq!(crate::http::pyrowave_codec_bits(0), 0);
        assert!(!describe(negotiator(0)).contains("x-ss-pyrowave."));
        assert!(!describe(negotiator(PYROWAVE_444)).contains("protocolVersion"));
    }

    #[test]
    fn pyrowave_native_and_record_clients_negotiate_their_own_envelopes() {
        let n = negotiator(PYROWAVE_420 | PYROWAVE_444);
        let request = |format, extra: &str| {
            announce(
                &n,
                &format!("a=x-nv-vqos[0].bitStreamFormat:{format}\r\n{extra}"),
            )
        };
        let native = "a=x-ss-pyrowave.version:1\r\na=x-ss-pyrowave.dialect:native-wire-v1\r\n";
        let records =
            "a=x-ss-video[0].pyrowaveFeatures:1\r\na=x-ss-pyrowave.dialect:record-framed\r\n";
        for format in [3, 16, 100] {
            for (attrs, wire) in [(native, PyroWire::Native), (records, PyroWire::Records)] {
                let cfg = request(format, attrs).unwrap();
                assert_eq!(cfg.pyrowave.unwrap().transport, wire);
                assert_eq!(cfg.video.codec, Codec::PyroWave);
            }
        }
        assert_eq!(
            request(3, "").unwrap().pyrowave.unwrap().transport,
            PyroWire::LengthPrefixed
        );
        assert_eq!(
            request(64, "").unwrap().pyrowave.unwrap().transport,
            PyroWire::Native
        );
        assert!(request(64, "a=x-ss-video[0].chromaSamplingType:1\r\n").is_err());
        for bad in [
            "a=x-ss-video[0].pyrowaveAdaptiveFec:2\r\n",
            "a=x-ss-video[0].pyrowaveAdaptiveFec:0\r\na=x-ss-video[0].pyrowaveAdaptiveFec:1\r\n",
            "a=x-ss-pyrowave.version:2\r\n",
            "a=x-ss-pyrowave.dialect:other\r\n",
            "a=x-ss-pyrowave.bitstream:deadbeef\r\n",
            "a=x-ss-pyrowave.fecBlocks:16\r\n",
            "a=x-ss-pyrowave.version:1\r\na=x-ss-video[0].pyrowaveAdaptiveFec:0\r\n",
            "a=x-ss-pyrowave.version:1\r\na=x-ss-pyrowave.version:1\r\n",
        ] {
            assert!(request(100, bad).is_err());
            assert!(request(100, records).is_ok());
        }
        assert!(request(PYRF_FORMAT, "").is_err());
        let pyrf = concat!(
            "a=x-nv-video[0].encoderCscMode:2\r\na=x-ml-pyrowave.protocolVersion:2\r\n",
            "a=x-ml-pyrowave.bitstreamVersion:2\r\na=x-ml-pyrowave.payloadVersion:3\r\n",
            "a=x-ml-pyrowave.capabilityFlags:795\r\na=x-ml-pyrowave.maxPacketSize:65536\r\n"
        );
        for bad in [
            pyrf.replace("Version:3", "Version:2"),
            pyrf.replace("795", "16"),
            pyrf.replace("65536", "1000"),
        ] {
            assert!(request(PYRF_FORMAT, &bad).is_err());
        }
        assert_eq!(
            request(PYRF_FORMAT, pyrf)
                .unwrap()
                .pyrowave
                .unwrap()
                .transport,
            PyroWire::Foundation
        );
        assert!(request(0, "").unwrap().pyrowave.is_none());
    }

    #[test]
    #[ignore = "requires the the client receiver test executable"]
    fn pyrowave_streaming_selects_v3_from_real_describe_and_serverinfo_bits() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        for (profile, flags, attrs) in [
            (PYROWAVE_420, 0, ""),
            (PYROWAVE_444, 2, "a=x-ss-video[0].chromaSamplingType:1\r\n"),
            (PYROWAVE_10_420, 5, "a=x-nv-video[0].dynamicRangeMode:1\r\n"),
            (
                PYROWAVE_10_444,
                7,
                "a=x-nv-video[0].dynamicRangeMode:1\r\na=x-ss-video[0].chromaSamplingType:1\r\n",
            ),
        ] {
            let profiles = PYROWAVE_420 | profile;
            let mut child =
                Command::new(std::env::var_os("VIBESHINE_TEST_PYROWAVE_ORACLE").unwrap())
                    .arg("--announce")
                    .arg(crate::http::pyrowave_codec_bits(profiles).to_string())
                    .arg(flags.to_string())
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(describe(negotiator(profiles)).as_bytes())
                .unwrap();
            let answer = child.wait_with_output().unwrap();
            assert!(answer.status.success());
            let lines = String::from_utf8(answer.stdout).unwrap();
            assert!(lines.contains("bitStreamFormat:100 "));
            let config = announce(&negotiator(profiles), &format!("{lines}{attrs}")).unwrap();
            assert_eq!(config.pyrowave.unwrap().transport, PyroWire::Records);
            let native = concat!(
                "a=x-nv-vqos[0].bitStreamFormat:100\r\n",
                "a=x-ss-pyrowave.bitstream:186f0393\r\n",
                "a=x-ss-pyrowave.version:1\r\n",
                "a=x-ss-pyrowave.dialect:native-wire-v1\r\n",
            );
            let config = announce(&negotiator(profiles), &format!("{native}{attrs}")).unwrap();
            assert_eq!(config.pyrowave.unwrap().transport, PyroWire::Native);
        }
    }

    #[test]
    fn describe_offers_pyrowave_only_for_verified_profiles() {
        for (profiles, offered) in [(0, false), (PYROWAVE_420, true), (PYROWAVE_444, true)] {
            let body = describe(negotiator(profiles));
            assert_eq!(body.contains("a=x-ss-pyrowave.bitstream:186f0393"), offered);
            assert!(body.contains("a=rtpmap:96 H264/90000"));
            assert!(body.contains("a=x-ss-video.captureTiming:1"));
        }
    }
}
