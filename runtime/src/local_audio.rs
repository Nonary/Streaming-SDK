//! Local Opus multistream output. A separate worker owns the audio device.
//! The native callback never blocks on IPC or a device, including during teardown.
use crate::{
    control::Result,
    plugins::native::{Audio, Factory, Instance, extra::LocalFeedback, hooks::Clock},
};
use std::{
    ffi::{c_int, c_void},
    io::{Read, Write},
    ptr::{self, NonNull},
    sync::{
        Arc, Mutex,
        mpsc::{self, SyncSender},
    },
    thread,
    time::Duration,
};
#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
use android::Sink;
#[cfg(target_os = "android")]
pub(crate) use android::sdl_output;
#[cfg(not(target_os = "android"))]
mod process;
#[cfg(not(target_os = "android"))]
use process::Sink;

// Private IPC envelope. Either optional callback can be absent.
#[derive(Default, Clone, Copy)]
pub(crate) struct WorkerReport {
    pub clock: Clock,
    pub feedback: LocalFeedback,
}
// No device or codec limits in the provider-facing format. The producing
// adapter validates its own mapping, format, and memory requirements.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Format {
    pub channels: u32,
    pub rate: u32,
    pub speaker_mask: u64,
}

unsafe extern "C" {
    fn ml_audio_channel_limit() -> u32;
}

// Compatibility shortcuts for established layouts. A count alone cannot
// distinguish the other arrangements that a provider may request.
pub fn preset(channels: u8) -> Result<u16> {
    match channels {
        1 => Ok(4),
        2 => Ok(3),
        6 => Ok(0x3f),
        8 => Ok(0x63f),
        _ => Err("specify the speaker positions with --channel-mask=MASK".into()),
    }
}
pub fn layout(value: &str) -> Result<u16> {
    let mask = match value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        Some(hex) => u16::from_str_radix(hex, 16)?,
        None => value.parse()?,
    };
    let limit = unsafe { ml_audio_channel_limit() };
    if mask == 0 || mask.count_ones() > limit {
        return Err(
            format!("GameStream supports a speaker mask with 1 to {limit} positions").into(),
        );
    }
    Ok(mask)
}

// Private, bounded handoff. The pinned transport currently sends small UDP
// packets. This allocation budget is independent of sample count or rate.
const PACKET_BUDGET: usize = 1024 * 1024;
const CONFIG: u16 = 0xffff; // original fixed-size worker records
const MUTE: u16 = 0xfffe;
const UNMUTE: u16 = 0xfffd;
const DRAIN: u16 = 0xfffc;
const FORMAT: u16 = 0xfffb;
const LARGE_PACKET: u16 = 0xfffa;
static PACKETS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static IN: Mutex<Option<Ingress>> = Mutex::new(None);
struct Ingress {
    tx: SyncSender<Msg>,
    format: Option<Arc<OpusConfig>>,
}
enum Msg {
    Packet(Arc<OpusConfig>, Vec<u8>),
    Mute(bool),
}

struct OpusConfig {
    format: Format,
    streams: u8,
    coupled: u8,
    samples: u32,
    map: Vec<u8>,
}

impl OpusConfig {
    fn write(&self, out: &mut impl Write) -> std::io::Result<()> {
        out.write_all(&FORMAT.to_le_bytes())?;
        out.write_all(&self.format.rate.to_le_bytes())?;
        out.write_all(&self.format.speaker_mask.to_le_bytes())?;
        out.write_all(&self.samples.to_le_bytes())?;
        out.write_all(&[self.map.len() as u8, self.streams, self.coupled])?;
        out.write_all(&self.map)
    }
    fn read(input: &mut impl Read, legacy: bool) -> std::io::Result<Self> {
        if legacy {
            let mut f = [0; 13];
            input.read_exact(&mut f)?;
            let channels = f[0];
            let map = f[5..]
                .get(..usize::from(channels))
                .ok_or_else(|| std::io::Error::other("invalid legacy mapping"))?;
            return Ok(Self {
                format: Format {
                    channels: channels.into(),
                    rate: 48000,
                    speaker_mask: 0,
                },
                streams: f[1],
                coupled: f[2],
                samples: u16::from_le_bytes([f[3], f[4]]).into(),
                map: map.to_vec(),
            });
        }
        let mut f = [0; 19];
        input.read_exact(&mut f)?;
        let mut map = vec![0; usize::from(f[16])];
        input.read_exact(&mut map)?;
        Ok(Self {
            format: Format {
                channels: f[16].into(),
                rate: u32::from_le_bytes(f[..4].try_into().unwrap()),
                speaker_mask: u64::from_le_bytes(f[4..12].try_into().unwrap()),
            },
            samples: u32::from_le_bytes(f[12..16].try_into().unwrap()),
            streams: f[17],
            coupled: f[18],
            map,
        })
    }
}

#[unsafe(no_mangle)]
extern "C" fn ml_local_format(
    ch: c_int,
    streams: c_int,
    coupled: c_int,
    samples: c_int,
    rate: c_int,
    mask: u32,
    map: *const u8,
    capacity: usize,
) {
    // Setup runs before delivery. Stamp the next packet with the new format
    // even if a full queue drops its predecessors. Never play stale metadata.
    let Ok(mut slot) = IN.lock() else { return };
    let Some(input) = slot.as_mut() else { return };
    input.format = None;
    if !(1..=255).contains(&ch)
        || ch as usize > capacity
        || map.is_null()
        || !(1..=255).contains(&streams)
        || !(0..=streams).contains(&coupled)
        || rate <= 0
        || samples <= 0
    {
        crate::incident::warn(
            "audio.format",
            "Invalid negotiated audio format",
            "Transport returned inconsistent Opus metadata",
            "Video continues without local audio",
        );
        return;
    }
    // SAFETY: common-c lends mapping and its actual array capacity for setup.
    let mapping = unsafe { std::slice::from_raw_parts(map, ch as usize) };
    input.format = Some(Arc::new(OpusConfig {
        format: Format {
            channels: ch as u32,
            rate: rate as u32,
            // A changed count without a matching layout means unknown positions.
            speaker_mask: if mask.count_ones() == ch as u32 {
                mask.into()
            } else {
                0
            },
        },
        streams: streams as u8,
        coupled: coupled as u8,
        samples: samples as u32,
        map: mapping.to_vec(),
    }));
}
#[unsafe(no_mangle)]
extern "C" fn ml_local_packet(p: *const u8, len: c_int) {
    PACKETS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let Ok(slot) = IN.try_lock() else { return };
    let Some(Ingress {
        tx,
        format: Some(format),
    }) = slot.as_ref()
    else {
        return;
    };
    let bytes = if len == 0 {
        Vec::new()
    } else if (1..=PACKET_BUDGET as c_int).contains(&len) && !p.is_null() {
        // SAFETY: common-c owns len readable bytes for the callback.
        unsafe { std::slice::from_raw_parts(p, len as usize) }.to_vec()
    } else {
        return;
    };
    let _ = tx.try_send(Msg::Packet(format.clone(), bytes));
}
pub struct Worker {
    _sink: Sink,
    done: Option<mpsc::Receiver<Option<u64>>>,
    muted: bool,
    missing_reported: bool,
}
crate::plugins::builtin!(Worker, "opus-sdl", "Opus audio output", "audio-output/1");

impl Worker {
    pub fn start(speaker_mask: u16) -> Result<Self> {
        let ch = speaker_mask.count_ones();
        let mut slot = IN.lock().map_err(|_| "audio ingress unavailable")?;
        if slot.is_some() {
            return Err("local audio already active".into());
        }
        let (sink, mut input, mut out) = Sink::open(ch as u8)?;
        let (tx, rx) = mpsc::sync_channel(8);
        let (ready, ack) = mpsc::sync_channel(1);
        let (done, finished) = mpsc::sync_channel(1);
        let start = thread::Builder::new()
            .name("audio-pipe".into())
            .spawn(move || {
                let r = (|| -> std::io::Result<u64> {
                    let mut byte = [0];
                    out.read_exact(&mut byte)?;
                    if byte != [1] && byte != [2] {
                        return Err(std::io::Error::other("invalid sink handshake"));
                    }
                    let _ = ready.send(true);
                    let mut current = None;
                    for msg in rx {
                        match msg {
                            Msg::Packet(format, data) => {
                                if current
                                    .as_ref()
                                    .is_none_or(|prev| !Arc::ptr_eq(prev, &format))
                                {
                                    format.write(&mut input)?;
                                    current = Some(format);
                                }
                                if data.len() < usize::from(LARGE_PACKET) {
                                    input.write_all(&(data.len() as u16).to_le_bytes())?;
                                } else {
                                    input.write_all(&LARGE_PACKET.to_le_bytes())?;
                                    input.write_all(&(data.len() as u32).to_le_bytes())?;
                                }
                                input.write_all(&data)?;
                                if byte == [2] {
                                    read_report(&mut out)?;
                                }
                            }
                            Msg::Mute(on) => {
                                input.write_all(&if on { MUTE } else { UNMUTE }.to_le_bytes())?
                            }
                        }
                    }
                    input.write_all(&DRAIN.to_le_bytes())?;
                    let mut submitted = [0; 8];
                    out.read_exact(&mut submitted)?;
                    Ok(u64::from_le_bytes(submitted))
                })();
                if let Err(e) = &r {
                    crate::incident::warn(
                        "audio.pipe",
                        "Audio worker communication stopped",
                        e,
                        "Local output unavailable; video continues",
                    );
                    let _ = ready.try_send(false);
                }
                let _ = done.send(r.ok());
            });
        if start.is_err() || ack.recv_timeout(Duration::from_secs(2)) != Ok(true) {
            drop(tx);
            return Err("local output did not acknowledge startup".into());
        }
        PACKETS.store(0, std::sync::atomic::Ordering::Relaxed);
        *slot = Some(Ingress { tx, format: None });
        Ok(Self {
            _sink: sink,
            done: Some(finished),
            muted: false,
            missing_reported: false,
        })
    }
    pub fn check_startup(&mut self, elapsed: Duration) {
        if !self.missing_reported
            && elapsed >= Duration::from_secs(3)
            && PACKETS.load(std::sync::atomic::Ordering::Relaxed) == 0
        {
            self.missing_reported = true;
            crate::incident::warn(
                "audio.receive",
                "No local audio packets yet",
                "Transport has been live for three seconds without an audio callback; upstream cause is unknown",
                "Local output has nothing to play; receipt remains enabled",
            );
        }
    }
    pub fn mute(&mut self, on: bool) {
        if self.muted != on
            && let Ok(slot) = IN.try_lock()
            && let Some(input) = slot.as_ref()
            && input.tx.try_send(Msg::Mute(on)).is_ok()
        {
            self.muted = on;
        }
    }
    fn finish(&mut self) -> Option<u64> {
        let done = self.done.take()?;
        if let Ok(mut slot) = IN.lock() {
            slot.take();
        }
        done.recv_timeout(Duration::from_millis(250)).ok().flatten()
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.finish();
        // Dropping the owner terminates a sink that did not acknowledge drain.
    }
}
unsafe extern "C" {
    fn opus_multistream_decoder_create(
        rate: c_int,
        ch: c_int,
        streams: c_int,
        coupled: c_int,
        map: *const u8,
        err: *mut c_int,
    ) -> *mut c_void;
    fn opus_multistream_decode(
        d: *mut c_void,
        p: *const u8,
        len: c_int,
        pcm: *mut i16,
        frames: c_int,
        fec: c_int,
    ) -> c_int;
    fn opus_multistream_decoder_destroy(d: *mut c_void);
}
struct Decoder(NonNull<c_void>);
impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { opus_multistream_decoder_destroy(self.0.as_ptr()) }
    }
}
/// The audio worker owns the output device. Both IPC adapters use this
/// factory after admission and before acknowledging a successful startup.
pub(crate) trait Output {
    #[cfg(legacy_stereo)]
    fn name(&self) -> &str {
        "SDL"
    }
    #[cfg(legacy_stereo)]
    fn check(&mut self) -> Result<()> {
        Ok(())
    }
    fn reports(&self) -> bool {
        false
    }
    fn report(&mut self) -> Option<WorkerReport> {
        None
    }
    fn layout(&mut self, _speaker_mask: u64) {}
    fn clear(&mut self);
    fn submit(&mut self, pcm: &[i16]) -> Result<bool>;
}

struct PackageOutput {
    device: Instance<Audio>,
    format: Format,
}

impl Output for PackageOutput {
    #[cfg(legacy_stereo)]
    fn name(&self) -> &str {
        "package output"
    }
    fn reports(&self) -> bool {
        self.device.reports()
    }
    fn report(&mut self) -> Option<WorkerReport> {
        self.reports().then(|| WorkerReport {
            clock: self.device.clock().unwrap_or_default(),
            feedback: self.device.local_feedback().unwrap_or_default(),
        })
    }
    fn layout(&mut self, speaker_mask: u64) {
        self.format.speaker_mask = speaker_mask;
    }
    fn clear(&mut self) {
        self.device.reset();
    }
    fn submit(&mut self, pcm: &[i16]) -> Result<bool> {
        self.device.audio(pcm, self.format)
    }
}

pub(crate) fn output(
    format: Format,
    linked: impl FnOnce() -> Result<Box<dyn Output>>,
) -> Result<Box<dyn Output>> {
    match Factory::<Audio>::select(&mut crate::plugins::preferences())? {
        Some(factory) => Ok(Box::new(PackageOutput {
            device: factory.audio(format)?,
            format,
        })),
        None => linked(),
    }
}

#[cfg(not(target_os = "android"))]
struct SdlOutput {
    queue: sdl2::audio::AudioQueue<i16>,
    running: bool,
}

#[cfg(not(target_os = "android"))]
impl Output for SdlOutput {
    fn clear(&mut self) {
        self.queue.clear();
    }
    fn submit(&mut self, pcm: &[i16]) -> Result<bool> {
        let spec = self.queue.spec();
        let bytes_per_sec = spec.freq as u64 * u64::from(spec.channels) * size_of::<i16>() as u64;
        let queued = u64::from(self.queue.size());
        if queued != 0 && queued + size_of_val(pcm) as u64 > bytes_per_sec * 60 / 1000 {
            return Ok(false);
        }
        self.queue.queue_audio(pcm)?;
        if !self.running && u64::from(self.queue.size()) >= bytes_per_sec * 20 / 1000 {
            self.queue.resume();
            self.running = true;
        }
        Ok(true)
    }
}

#[cfg(not(target_os = "android"))]
pub(crate) fn sdl_output(format: Format) -> Result<Box<dyn Output>> {
    let ch = u8::try_from(format.channels)?;
    let rate = i32::try_from(format.rate)?;
    let sdl = sdl2::init()?;
    let audio = sdl.audio()?;
    let q = audio.open_queue::<i16, _>(
        None,
        &sdl2::audio::AudioSpecDesired {
            freq: Some(rate),
            channels: Some(ch),
            samples: Some(512),
        },
    )?;
    if q.spec().freq != rate || q.spec().channels != ch {
        return Err("SDL did not open requested audio format".into());
    }
    eprintln!(
        "[audio] SDL output opened: driver={} channels={ch} rate={rate}",
        audio.current_audio_driver()
    );
    Ok(Box::new(SdlOutput {
        queue: q,
        running: false,
    }))
}

// common-c uses a process-relative epoch on Linux. Send audio timestamps
// on a system-wide monotonic clock, then convert in the viewer process.
pub(crate) fn shared_clock() -> u64 {
    #[cfg(windows)]
    {
        unsafe { crate::session::wire::ml_frame_clock() }
    }
    #[cfg(unix)]
    {
        let mut ts = std::mem::MaybeUninit::uninit();
        // SAFETY: clock_gettime initializes ts on success.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, ts.as_mut_ptr()) } != 0 {
            return 0;
        }
        let ts = unsafe { ts.assume_init() };
        ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1000
    }
}

fn viewer_timestamp(stamp: u64) -> u64 {
    #[cfg(windows)]
    {
        stamp
    }
    #[cfg(unix)]
    {
        let before = unsafe { crate::session::wire::ml_frame_clock() };
        let now = shared_clock();
        let after = unsafe { crate::session::wire::ml_frame_clock() };
        if stamp == 0 || stamp > now || after.saturating_sub(before) > 100 {
            return 0;
        }
        before.midpoint(after).saturating_sub(now - stamp)
    }
}

// Explicit byte order and no native struct padding on the subprocess pipe.
pub(crate) fn write_report(out: &mut impl Write, r: WorkerReport) -> std::io::Result<()> {
    let mut bytes = [0; 38];
    bytes[..8].copy_from_slice(&r.clock.position.to_le_bytes());
    bytes[8..16].copy_from_slice(&r.clock.time_us.to_le_bytes());
    bytes[16..20].copy_from_slice(&r.clock.rate.to_le_bytes());
    bytes[20..24].copy_from_slice(&r.clock.discontinuity.to_le_bytes());
    bytes[24..26].copy_from_slice(&r.feedback.low.to_le_bytes());
    bytes[26..28].copy_from_slice(&r.feedback.high.to_le_bytes());
    bytes[28..30].copy_from_slice(&r.feedback.duration_ms.to_le_bytes());
    if r.feedback.duration_ms != 0 {
        bytes[30..].copy_from_slice(&shared_clock().to_le_bytes());
    }
    out.write_all(&bytes)
}

pub(crate) fn read_report(input: &mut impl Read) -> std::io::Result<()> {
    let mut bytes = [0; 38];
    input.read_exact(&mut bytes)?;
    let mut r = WorkerReport::default();
    r.clock.position = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    r.clock.time_us = viewer_timestamp(u64::from_le_bytes(bytes[8..16].try_into().unwrap()));
    r.clock.rate = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
    r.clock.discontinuity = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
    r.feedback.low = u16::from_le_bytes(bytes[24..26].try_into().unwrap());
    r.feedback.high = u16::from_le_bytes(bytes[26..28].try_into().unwrap());
    let duration = u16::from_le_bytes(bytes[28..30].try_into().unwrap());
    if (1..=250).contains(&duration) {
        // Expire motor commands even when the worker pipe was stalled.
        let sent = u64::from_le_bytes(bytes[30..].try_into().unwrap());
        if let Some(age) = shared_clock().checked_sub(sent) {
            r.feedback.duration_ms = u64::from(duration).saturating_sub(age / 1000) as u16;
        }
    }
    crate::session::wire::audio(r.clock);
    crate::session::wire::offer_feedback(r.feedback);
    Ok(())
}

impl OpusConfig {
    fn decoder(&self) -> Result<(Decoder, Vec<i16>)> {
        let Format {
            channels,
            rate,
            speaker_mask,
        } = self.format;
        let coded = u32::from(self.streams) + u32::from(self.coupled);
        if self.streams == 0
            || self.coupled > self.streams
            || coded > 255
            || channels == 0
            || self.map.len() != channels as usize
            || (speaker_mask != 0 && speaker_mask.count_ones() != channels)
            || self.map.iter().any(|&v| v != 255 && u32::from(v) >= coded)
        {
            return Err("invalid Opus channel mapping".into());
        }
        let mut err = 0;
        // SAFETY: one mapping byte per output channel. libopus validates
        // codec sample rates before we size a PCM buffer for the format.
        let decoder = Decoder(
            NonNull::new(unsafe {
                opus_multistream_decoder_create(
                    rate.try_into()?,
                    channels.try_into()?,
                    self.streams.into(),
                    self.coupled.into(),
                    self.map.as_ptr(),
                    &mut err,
                )
            })
            .ok_or("Opus decoder does not support this format")?,
        );
        // The decoder can return up to 120 ms. Only packet loss concealment
        // needs the negotiated duration, expressed in 2.5 ms increments.
        let max_frames = (u64::from(rate) * 120 / 1000) as u32;
        if self.samples == 0
            || self.samples > max_frames
            || !self.samples.is_multiple_of(rate / 400)
        {
            return Err("invalid Opus concealment duration".into());
        }
        let count = (max_frames as usize)
            .checked_mul(channels as usize)
            .ok_or("PCM size overflow")?;
        Ok((decoder, vec![0; count]))
    }
}

pub fn sink(ch: u8) -> Result<()> {
    serve(ch, std::io::stdin().lock(), std::io::stdout().lock())
}

fn serve(ch: u8, mut input: impl Read, mut stdout: impl Write) -> Result<()> {
    if ch == 0 {
        return Err("missing initial channel count".into());
    }
    // This is the GameStream startup probe. Decoder setup below supplies
    // the actual accepted format before any packet reaches a provider.
    let mut format = Format {
        channels: ch.into(),
        rate: 48_000,
        speaker_mask: 0,
    };
    let mut device = output(format, || sdl_output(format))?;
    let reports = device.reports();
    let mut reply = None;
    stdout.write_all(&[if reports { 2 } else { 1 }])?;
    stdout.flush()?;
    let mut decoder = None;
    let mut conceal = 0;
    let mut muted = false;
    let mut packet = Vec::new();
    let mut pcm = Vec::new();
    let mut submitted = 0u64;
    let mut received = 0u64;
    let mut peak = 0u16;
    let mut bad_decode = false;
    loop {
        if let Some(report) = reply.take() {
            write_report(&mut stdout, report)?;
            stdout.flush()?;
        }
        let mut tag = [0; 2];
        input.read_exact(&mut tag)?;
        match u16::from_le_bytes(tag) {
            DRAIN => {
                stdout.write_all(&submitted.to_le_bytes())?;
                stdout.flush()?;
                return Ok(());
            }
            MUTE => {
                eprintln!("[audio] output muted");
                muted = true;
                device.clear()
            }
            UNMUTE => {
                eprintln!("[audio] output unmuted");
                muted = false;
            }
            code @ (CONFIG | FORMAT) => {
                let config = OpusConfig::read(&mut input, code == CONFIG)?;
                let (next, buffer) = config.decoder()?;
                let actual = config.format;
                eprintln!(
                    "[audio] Opus configuration: channels={} rate={} streams={} coupled={}",
                    actual.channels, actual.rate, config.streams, config.coupled
                );
                if (actual.channels, actual.rate) != (format.channels, format.rate) {
                    drop(device);
                    device = output(actual, || sdl_output(actual))?;
                    if reports != device.reports() {
                        return Err("audio worker provider capabilities changed".into());
                    }
                } else if decoder.is_some() {
                    device.clear();
                }
                format = actual;
                device.layout(format.speaker_mask);
                pcm = buffer;
                conceal = config.samples as c_int;
                decoder = Some(next);
            }
            tag => {
                let n = if tag == LARGE_PACKET {
                    let mut length = [0; 4];
                    input.read_exact(&mut length)?;
                    u32::from_le_bytes(length) as usize
                } else {
                    tag as usize
                };
                if n > PACKET_BUDGET {
                    return Err("audio packet exceeds worker memory budget".into());
                }
                packet.resize(n, 0);
                input.read_exact(&mut packet)?;
                reply = reports.then(WorkerReport::default);
                received += 1;
                if received == 1 || received % 500 == 0 {
                    eprintln!(
                        "[audio] received={received} submitted={submitted} peak={peak} configured={} muted={muted}",
                        decoder.is_some()
                    );
                    peak = 0;
                }
                let Some(d) = &decoder else { continue };
                let channels = format.channels as usize;
                let (data, capacity) = if packet.is_empty() {
                    (ptr::null(), conceal)
                } else {
                    (packet.as_ptr(), (pcm.len() / channels) as c_int)
                };
                // SAFETY: capacity is in frames per output channel. Both
                // buffers and the decoder remain live throughout the call.
                let got = unsafe {
                    opus_multistream_decode(
                        d.0.as_ptr(),
                        data,
                        n as c_int,
                        pcm.as_mut_ptr(),
                        capacity,
                        0,
                    )
                };
                if !(1..=capacity).contains(&got) {
                    if !bad_decode {
                        crate::incident::warn(
                            "audio.decode",
                            "Opus packet not queued",
                            format!("Decoder returned {got} frames"),
                            "Skipping this packet. Later packets will still be decoded",
                        );
                    }
                    bad_decode = true;
                    continue;
                }
                bad_decode = false;
                let decoded = &pcm[..got as usize * channels];
                peak = peak.max(decoded.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0));
                if !muted && device.submit(decoded)? {
                    submitted += 1;
                    if reports {
                        reply = Some(device.report().unwrap_or_default());
                    }
                }
            }
        }
    }
}

// Backward-compatible stereo callbacks for transports using the original ABI.
// On Windows and Android the normal route already selects the portable worker.
#[cfg(not(legacy_stereo))]
#[unsafe(no_mangle)]
extern "C" fn ml_audio_format(samples: c_int) {
    stereo_format(samples);
}

#[cfg(not(legacy_stereo))]
#[unsafe(no_mangle)]
extern "C" fn ml_audio_packet(data: *const u8, len: c_int) {
    ml_local_packet(data, len);
}

fn stereo_format(samples: c_int) {
    let map = [0, 1];
    ml_local_format(2, 1, 1, samples, 48_000, 3, map.as_ptr(), map.len());
}

pub fn fixture(signal: &std::sync::atomic::AtomicBool) -> Result<()> {
    let mut worker = Worker::start(preset(2)?)?;
    stereo_format(240);
    crate::audio_fixture::generate(signal, |packet| {
        ml_local_packet(packet.as_ptr(), packet.len() as c_int);
    })?;
    let count = worker
        .finish()
        .ok_or("portable audio sink did not acknowledge drain")?;
    println!("[audio] portable stereo worker submitted {count} of 800 packets");
    if !(700..=800).contains(&count) {
        return Err("unexpected portable stereo submission count".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_preserves_variable_mapping_rate_and_layout() {
        let config = OpusConfig {
            format: Format {
                channels: 12,
                rate: 24_000,
                speaker_mask: 0x8000_0000_0000_07ff,
            },
            streams: 7,
            coupled: 5,
            samples: 240,
            map: (0..12).rev().collect(),
        };
        let mut bytes = Vec::new();
        config.write(&mut bytes).unwrap();
        assert_eq!(&bytes[..2], &FORMAT.to_le_bytes());
        let decoded = OpusConfig::read(&mut &bytes[2..], false).unwrap();
        assert_eq!(decoded.format, config.format);
        assert_eq!(decoded.streams, config.streams);
        assert_eq!(decoded.coupled, config.coupled);
        assert_eq!(decoded.samples, config.samples);
        assert_eq!(decoded.map, config.map);
        bytes.pop();
        assert!(OpusConfig::read(&mut &bytes[2..], false).is_err());
    }
}
