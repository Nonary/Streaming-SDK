//! Optional Moonlight audio endpoint, provider recovery and packet delivery.
use super::super::{
    audio::{AudioConfig, AudioError, AudioPacketizer},
    settings::StreamSettings,
};
use super::{Context, ROUTE_RETRY};
use std::{
    io,
    net::{SocketAddr, UdpSocket},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};
use streaming_host_sdk::logging::Logger;
use streaming_host_services::stream_layers::{AudioLayer, AudioStartupCancel, LayerError, Pending};

#[derive(Default)]
pub(super) struct AudioEndpoint {
    peer: Option<SocketAddr>,
    retry_at: Option<Instant>,
}

impl AudioEndpoint {
    pub(super) fn poll(
        &mut self,
        now: Instant,
        logger: &Logger,
        receive: impl FnOnce(&mut Option<SocketAddr>) -> io::Result<()>,
    ) -> Option<SocketAddr> {
        if self.retry_at.is_some_and(|deadline| now < deadline) {
            return self.peer;
        }
        match receive(&mut self.peer) {
            Ok(()) => self.retry_at = None,
            Err(error) => {
                if self.retry_at.is_none() {
                    let _ = logger.log_warning(
                        "Could not receive the Moonlight audio probe",
                        &format!("The audio socket reported {}", error.kind()),
                        "The host retries audio discovery while video and controls continue",
                    );
                }
                self.retry_at = Some(now + ROUTE_RETRY);
            }
        }
        self.peer
    }
}

// Preserve the intended cadence under ordinary timer overshoot, while limiting
// catch-up to one packet interval after a stalled media loop.
fn next_audio_deadline(previous: Instant, now: Instant, interval: Duration) -> Instant {
    (previous + interval).max(now.checked_sub(interval).unwrap_or(now))
}

struct OpenedAudio(Option<AudioLayer>);
impl Drop for OpenedAudio {
    fn drop(&mut self) {
        if let Some(source) = self.0.take() {
            source.retire_async();
        }
    }
}

struct OpeningAudio {
    receiver: Receiver<Result<OpenedAudio, LayerError>>,
    cancel: Option<AudioStartupCancel>,
}
impl Drop for OpeningAudio {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
    }
}

pub(super) struct AudioTransport {
    source: Option<AudioLayer>,
    opening: Option<OpeningAudio>,
    opening_since: Option<Instant>,
    pending: Option<Pending<Option<streaming_host_sdk::audio::AudioPacket>>>,
    pending_since: Option<Instant>,
    packetizer: AudioPacketizer,
    cipher: Option<aws_lc_rs::cipher::PaddedBlockEncryptingKey>,
    key_id: u32,
    next_send: Instant,
    interval: Duration,
    failed: bool,
    send_failed: bool,
    source_sequence: Option<u64>,
    skip_source: u64,
    retry_at: Instant,
    last_packet: Option<Instant>,
    logger: Logger,
    duration_ms: u32,
    sink: Option<String>,
}

impl AudioTransport {
    pub(super) fn start(
        logger: &Logger,
        duration_ms: u32,
        key: Option<(zeroize::Zeroizing<[u8; 16]>, u32)>,
        settings: &StreamSettings,
    ) -> Option<Self> {
        let result = (|| -> Result<Self, Box<dyn std::error::Error>> {
            let (cipher, key_id) = if let Some((key, id)) = key {
                use aws_lc_rs::cipher::{AES_128, PaddedBlockEncryptingKey, UnboundCipherKey};
                let unbound = UnboundCipherKey::new(&AES_128, &*key)
                    .map_err(|_| io::Error::other("audio cipher key"))?;
                (
                    Some(
                        PaddedBlockEncryptingKey::cbc_pkcs7(unbound)
                            .map_err(|_| io::Error::other("audio cipher"))?,
                    ),
                    id,
                )
            } else {
                (None, 0)
            };
            let payload = (duration_ms * 12) as usize;
            let wire = if cipher.is_some() {
                (payload / 16 + 1) * 16
            } else {
                payload
            };
            let packetizer = AudioPacketizer::new(AudioConfig {
                sample_rate: 48000,
                channels: 2,
                frames_per_packet: duration_ms * 48,
                wire_payload_bytes: wire,
                ssrc: 0,
            })?;
            Ok(Self {
                source: None,
                opening: None,
                opening_since: None,
                pending: None,
                pending_since: None,
                packetizer,
                cipher,
                key_id,
                next_send: Instant::now(),
                interval: Duration::from_millis(u64::from(duration_ms)),
                failed: false,
                send_failed: false,
                source_sequence: None,
                skip_source: 0,
                retry_at: Instant::now(),
                last_packet: None,
                logger: logger.clone(),
                duration_ms,
                sink: settings.sink.clone(),
            })
        })();
        match result {
            Ok(audio) => {
                if !settings.local_audio {
                    let _ = logger.log_warning(
                        "Local audio routing unavailable",
                        "The desktop audio provider captures an output but does not change playback routing",
                        "Host playback stays unchanged; route the application to a non-playing sink to avoid local sound",
                    );
                }
                Some(audio)
            }
            Err(_) => {
                let _ = logger.log_warning(
                    "Desktop audio unavailable",
                    "The negotiated audio packetizer or cipher could not be initialized",
                    "The stream continues without desktop audio",
                );
                None
            }
        }
    }
    fn retire_source(&mut self) {
        if let Some(source) = self.source.take() {
            source.retire_async();
        }
    }

    pub(super) fn tick(&mut self, ctx: &Context<'_>, socket: &UdpSocket, remote: SocketAddr) {
        // Only the opener needs an owned factory. Avoid reference counting
        // on every tick once the audio source is running.
        let hooks = if self.source.is_none() && self.opening.is_none() {
            ctx.hooks.clone()
        } else {
            Default::default()
        };
        self.tick_with(
            socket,
            remote,
            |reason, outcome| ctx.warn(reason, outcome),
            move |logger, duration, sink, cancel| {
                open_desktop_audio(logger, duration, sink, cancel, hooks)
            },
        );
    }

    fn tick_with(
        &mut self,
        socket: &UdpSocket,
        remote: SocketAddr,
        warn: impl Fn(&str, &str),
        open: impl FnOnce(
            &Logger,
            u32,
            Option<String>,
            AudioStartupCancel,
        ) -> Result<AudioLayer, LayerError>
        + Send
        + 'static,
    ) {
        let now = Instant::now();
        if self.source.is_none() {
            if now < self.retry_at {
                return;
            }
            if self.opening.is_none() {
                let (send, receive) = mpsc::channel();
                let cancel = AudioStartupCancel::default();
                let open_cancel = cancel.clone();
                let logger = self.logger.clone();
                let duration = self.duration_ms;
                let sink = self.sink.clone();
                match thread::Builder::new()
                    .name("vibe-audio-open".into())
                    .spawn(move || {
                        let result = open(&logger, duration, sink, open_cancel)
                            .map(|source| OpenedAudio(Some(source)));
                        let _ = send.send(result);
                    }) {
                    Ok(_) => {
                        self.opening = Some(OpeningAudio {
                            receiver: receive,
                            cancel: Some(cancel),
                        });
                        self.opening_since = Some(now);
                    }
                    Err(_) => {
                        self.retry_at = now + Duration::from_secs(2);
                        if !self.failed {
                            warn(
                                "The desktop audio provider could not start",
                                "The stream continues without audio while the host retries",
                            );
                            self.failed = true;
                        }
                        return;
                    }
                }
            }
            let result = match self.opening.as_ref().unwrap().receiver.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => {
                    if !self.failed
                        && self.opening_since.is_some_and(|since| {
                            now.saturating_duration_since(since) >= Duration::from_millis(250)
                        })
                    {
                        warn(
                            "The desktop audio provider did not start",
                            "The stream continues without audio while the provider finishes starting",
                        );
                        self.failed = true;
                    }
                    return;
                }
                Err(TryRecvError::Disconnected) => Err(LayerError::Interrupted),
            };
            if let Some(mut opening) = self.opening.take() {
                opening.cancel.take();
            }
            self.opening_since = None;
            match result {
                Ok(mut source) => {
                    self.source = source.0.take();
                    self.source_sequence = None;
                    self.next_send = now;
                }
                Err(_) => {
                    self.retry_at = now + Duration::from_secs(2);
                    if !self.failed {
                        warn(
                            "The desktop audio provider could not start",
                            "The stream continues without audio while the host retries",
                        );
                        self.failed = true;
                    }
                    return;
                }
            }
        }
        if self.pending.is_none() {
            match self
                .source
                .as_ref()
                .expect("opened audio source")
                .request_packet(Duration::ZERO)
            {
                Ok(pending) => {
                    self.pending = Some(pending);
                    self.pending_since = Some(now);
                }
                Err(_) => {
                    self.retire_source();
                    self.retry_at = now + Duration::from_secs(2);
                    if !self.failed {
                        warn(
                            "The desktop audio worker stopped",
                            "The stream continues without audio while the host retries",
                        );
                        self.failed = true;
                    }
                    return;
                }
            }
        }
        // Keep one source read outstanding so waiting for an RTP deadline
        // does not also delay the request to drain the capture queue.
        if now < self.next_send {
            return;
        }
        let Some(result) = self.pending.as_ref().and_then(Pending::try_wait) else {
            if self.pending_since.is_some_and(|since| {
                now.saturating_duration_since(since) >= Duration::from_millis(250)
            }) {
                self.pending = None;
                self.pending_since = None;
                self.retire_source();
                self.retry_at = now + Duration::from_secs(2);
                if !self.failed {
                    warn(
                        "The desktop audio worker did not respond",
                        "The stream continues without audio while the host retries",
                    );
                    self.failed = true;
                }
            }
            return;
        };
        self.pending = None;
        self.pending_since = None;
        let packet = match result {
            Ok(Some(packet)) => packet,
            Ok(None) => return,
            Err(_) => {
                self.retire_source();
                self.retry_at = now + Duration::from_secs(2);
                if !self.failed {
                    warn(
                        "The desktop monitor audio source stopped",
                        "The stream continues without audio while the host retries",
                    );
                    self.failed = true;
                }
                return;
            }
        };
        if self.source_sequence.is_none() {
            let elapsed_missing = self.last_packet.map_or(0, |last| {
                let elapsed =
                    now.saturating_duration_since(last).as_millis() / self.interval.as_millis();
                elapsed.saturating_sub(1).min(u128::from(u64::MAX)) as u64
            });
            // A replacement's initial sequence gap describes packets captured
            // during the same wall-clock outage, so count only the larger gap.
            let missing = elapsed_missing.max(packet.sequence);
            let covered = missing.min(self.skip_source);
            self.skip_source -= covered;
            let missing = missing - covered;
            if missing > 0 {
                self.skip_source += self.packetizer.skip_missing(missing) - missing;
            }
            self.source_sequence = Some(packet.sequence);
        }
        let expected = self.source_sequence.unwrap_or(0);
        if packet.sequence < expected {
            self.retire_source();
            self.retry_at = now + Duration::from_secs(2);
            warn(
                "The audio capture clock moved backwards",
                "The host retries audio while the stream continues",
            );
            return;
        }
        let gap = packet.sequence - expected;
        let covered = gap.min(self.skip_source);
        self.skip_source -= covered;
        let missing = gap - covered;
        if missing > 0 {
            self.skip_source += self.packetizer.skip_missing(missing) - missing;
        }
        self.source_sequence = Some(packet.sequence.saturating_add(1));
        self.last_packet = Some(now);
        self.next_send = next_audio_deadline(self.next_send, now, self.interval);
        if self.skip_source > 0 {
            self.skip_source -= 1;
            return;
        }
        let opus = packet.data;
        let frames = (self.interval.as_millis() as u32) * 48;
        let packets = if let Some(cipher) = &self.cipher {
            self.packetizer
                .packetize_sealed(&opus, frames, |sequence, bytes| {
                    use aws_lc_rs::cipher::EncryptionContext;
                    let mut iv = [0; 16];
                    iv[..4].copy_from_slice(
                        &self.key_id.wrapping_add(u32::from(sequence)).to_be_bytes(),
                    );
                    let mut payload = bytes.to_vec();
                    cipher
                        .less_safe_encrypt(&mut payload, EncryptionContext::Iv128(iv.into()))
                        .map_err(|_| AudioError::EncryptionFailed)?;
                    Ok(payload)
                })
        } else {
            self.packetizer.packetize(&opus, frames)
        };
        match packets {
            Ok(packets) => {
                self.failed = false;
                let mut send_error = None;
                for packet in packets {
                    if let Err(error) = socket.send_to(&packet, remote) {
                        send_error = Some(error.kind());
                    }
                }
                if let Some(kind) = send_error
                    && !self.send_failed
                {
                    warn(
                        &format!("The audio socket could not send a datagram ({kind})"),
                        "The client may recover missing audio using FEC. Video and controls continue",
                    );
                }
                self.send_failed = send_error.is_some();
            }
            Err(_) => {
                self.retire_source();
                self.retry_at = Instant::now() + Duration::from_secs(2);
                if !self.failed {
                    warn(
                        "The encoded audio could not be packetized",
                        "The host retries audio while video and controls continue",
                    );
                }
                self.failed = true;
            }
        }
    }
}

impl Drop for AudioTransport {
    fn drop(&mut self) {
        self.retire_source();
    }
}

impl crate::moonlight::extensions::Bindings {
    /// Bind the signed instruction to this stream. The capture thread runs
    /// the host's transform and checks only its live lease once per packet.
    pub(in crate::moonlight) fn audio_processing(
        &self,
        logger: &Logger,
    ) -> Option<streaming_host_audio::AudioProcessing> {
        use streaming_host_sdk::session::processing::AudioPlan;
        let effect = self
            .audio_plan()
            .filter(|lease| lease.live().any(|p| p != AudioPlan::IDENTITY))
            .map(|lease| {
                streaming_host_audio::AudioProcessing::from_live_plans(
                    move || lease.live().reduce(AudioPlan::intersect),
                    logger.clone(),
                )
            });
        #[cfg(any(target_os = "linux", windows))]
        let effect = {
            let identity = || {
                streaming_host_audio::AudioProcessing::new(
                    AudioPlan::IDENTITY,
                    || true,
                    logger.clone(),
                )
            };
            let mut effect = effect;
            if let Some(filter) = self.pcm_filter() {
                effect = Some(effect.unwrap_or_else(identity).filter(filter));
            }
            if let Some(offer) = self.pcm_observer() {
                effect = Some(effect.unwrap_or_else(identity).observe(offer));
            }
            effect
        };
        effect
    }
}

fn open_desktop_audio(
    logger: &Logger,
    duration_ms: u32,
    sink: Option<String>,
    cancel: AudioStartupCancel,
    hooks: crate::moonlight::extensions::Bindings,
) -> Result<AudioLayer, LayerError> {
    AudioLayer::start_on_background_thread(
        logger.clone(),
        move |context| {
            streaming_host_priority::raise_current_thread();
            #[cfg(target_os = "linux")]
            let provider = streaming_host_audio::LinuxDesktopAudioProvider { duration_ms, sink };
            #[cfg(windows)]
            let provider = streaming_host_audio::WindowsDesktopAudioProvider { duration_ms, sink };
            #[cfg(target_os = "macos")]
            let provider = streaming_host_audio::MacDesktopAudioProvider { duration_ms, sink };
            let mut decision = streaming_host_sdk::outcome::Decision::default();
            let processing = hooks.audio_processing(context.logger());
            #[cfg(target_os = "linux")]
            let result = provider.open_with_processing(&mut decision, processing);
            #[cfg(windows)]
            let result = provider.open_with_processing(
                context.logger(),
                &mut decision,
                hooks.session_audio,
                processing,
            );
            #[cfg(target_os = "macos")]
            let result = provider.open_with_context(&context, &mut decision);
            if let Err(cause) = decision.check_result(result.is_ok()) {
                streaming_host_sdk::outcome::report_violation(
                    context.logger(),
                    "audio.open",
                    cause,
                    "The host preserves the observed provider result",
                );
            }
            result
                .map(|stream| hooks.audio(&context).wrap(stream))
                .map_err(Into::into)
        },
        cancel,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use streaming_host_sdk::logging::Warning;

    fn test_transport(duration: u32) -> AudioTransport {
        let logger = Logger::stderr("audio test");
        AudioTransport {
            source: None,
            opening: None,
            opening_since: None,
            pending: None,
            pending_since: None,
            packetizer: AudioPacketizer::new(AudioConfig {
                sample_rate: 48000,
                channels: 2,
                frames_per_packet: duration * 48,
                wire_payload_bytes: 4,
                ssrc: 0,
            })
            .unwrap(),
            cipher: None,
            key_id: 0,
            next_send: Instant::now(),
            interval: Duration::from_millis(u64::from(duration)),
            failed: false,
            send_failed: false,
            source_sequence: None,
            skip_source: 0,
            retry_at: Instant::now(),
            last_packet: None,
            logger: logger.clone(),
            duration_ms: duration,
            sink: None,
        }
    }

    #[test]
    fn host_playback_warning_belongs_to_a_started_audio_transport() {
        use streaming_host_sdk::logging::Diagnostic;

        let (sent, records) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            sent.send(event.clone()).unwrap();
            Err(io::Error::other("diagnostic storage unavailable"))
        });
        let mut settings = crate::config::Settings::default();
        settings
            .options
            .insert("virtual_sink".into(), "private-sink".into());
        let mut stream = StreamSettings::read(Some(&settings), &logger, false);
        assert!(stream.audio);
        assert!(records.try_recv().is_err()); // Reservation alone does not start audio.

        let transport = AudioTransport::start(&logger, 5, None, &stream).unwrap();
        assert_eq!(transport.sink.as_deref(), Some("private-sink"));
        let Diagnostic::Warning(warning) = records.try_recv().unwrap() else {
            panic!("expected local playback warning");
        };
        assert_eq!(warning.warning, "Local audio routing unavailable");
        assert!(warning.outcome.contains("Host playback stays unchanged"));
        assert!(!warning.reason.contains("private-sink"));

        stream.local_audio = true;
        assert!(AudioTransport::start(&logger, 5, None, &stream).is_some());
        assert!(records.try_recv().is_err());
    }

    #[test]
    fn audio_probe_recovers_without_losing_its_authorized_endpoint() {
        let logger = Logger::stderr("audio-probe-test");
        let now = Instant::now();
        let peer = SocketAddr::from(([127, 0, 0, 1], 10000));
        let mut endpoint = AudioEndpoint::default();
        let fail = |_: &mut Option<SocketAddr>| Err(io::ErrorKind::ConnectionRefused.into());
        assert_eq!(endpoint.poll(now, &logger, fail), None);
        assert_eq!(endpoint.poll(now, &logger, |_| panic!("early retry")), None);
        let retry = now + ROUTE_RETRY;
        assert_eq!(
            endpoint.poll(retry, &logger, |seen| {
                *seen = Some(peer);
                Ok(())
            }),
            Some(peer)
        );
        assert_eq!(endpoint.poll(retry, &logger, fail), Some(peer));
    }

    #[test]
    fn audio_transport_reopens_after_provider_failure_and_preserves_sequence() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use streaming_host_sdk::{
            audio::{AudioPacket, AudioStream},
            outcome::Decision,
        };
        struct Fixture {
            calls: u8,
            fail_after_first: bool,
        }
        impl AudioStream for Fixture {
            fn next_packet(
                &mut self,
                _: Duration,
                decision: &mut Decision,
            ) -> io::Result<Option<AudioPacket>> {
                if self.calls > 0 && self.fail_after_first {
                    *decision = Decision::explained(
                        &Logger::stderr("audio test"),
                        Warning::new("capture stopped", "fixture failure", "retry capture"),
                    );
                    return Err(io::Error::other("fixture failure"));
                }
                let sequence = self.calls as u64;
                self.calls += 1;
                *decision = Decision::fulfilled();
                Ok(Some(AudioPacket {
                    sequence,
                    data: vec![0x8c, 1, 2, 3],
                }))
            }
        }
        let mut transport = test_transport(5);
        let receive = UdpSocket::bind("127.0.0.1:0").unwrap();
        receive.set_nonblocking(true).unwrap();
        let send = UdpSocket::bind("127.0.0.1:0").unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut sequences = Vec::new();
        while sequences.len() < 2 && Instant::now() < deadline {
            transport.next_send = Instant::now();
            if transport.failed {
                transport.retry_at = Instant::now();
                transport.last_packet = Some(Instant::now());
            }
            let attempt_opens = opens.clone();
            transport.tick_with(
                &send,
                receive.local_addr().unwrap(),
                |_, _| {},
                move |logger, _, _, _| {
                    let first = attempt_opens.fetch_add(1, Ordering::SeqCst) == 0;
                    AudioLayer::start_with_context(logger.clone(), move |_| {
                        Ok(Fixture {
                            calls: 0,
                            fail_after_first: first,
                        })
                    })
                },
            );
            let mut bytes = [0; 128];
            if let Ok((size, _)) = receive.recv_from(&mut bytes)
                && size >= 12
                && bytes[1] == 97
            {
                sequences.push(u16::from_be_bytes([bytes[2], bytes[3]]));
            }
            thread::yield_now();
        }
        assert!(
            opens.load(Ordering::SeqCst) >= 2,
            "failed provider was not reopened"
        );
        assert_eq!(sequences, [0, 1]);
    }

    #[derive(Default)]
    struct AudioGroups {
        data: Vec<(u16, u32)>,
        parity: Vec<(u8, u16)>,
    }

    // Bound production by completed groups, not by how fast the loopback
    // receiver sees each datagram. On macOS even the last two FEC packets
    // can arrive on separate ticks, after the next group has already begun.
    fn collect_audio_groups(
        transport: &mut AudioTransport,
        receive: &UdpSocket,
        count: usize,
        mut tick: impl FnMut(&mut AudioTransport),
    ) -> AudioGroups {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut queued = 0;
        while queued < count && Instant::now() < deadline {
            let before = transport.packetizer.next_sequence();
            let finishing = transport.packetizer.required_datagrams() == 3;
            tick(transport);
            if finishing && transport.packetizer.next_sequence() == before.wrapping_add(1) {
                queued += 1;
            }
            thread::yield_now();
        }
        assert_eq!(queued, count);
        let mut groups = AudioGroups::default();
        let mut packet = [0; 128];
        for _ in 0..count * 6 {
            receive
                .set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))
                .unwrap();
            let (size, _) = receive.recv_from(&mut packet).unwrap();
            if size >= 12 && packet[1] == 97 {
                groups.data.push((
                    u16::from_be_bytes([packet[2], packet[3]]),
                    u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]),
                ));
            } else if size >= 24 && packet[1] == 127 {
                groups
                    .parity
                    .push((packet[12], u16::from_be_bytes([packet[14], packet[15]])));
            } else {
                panic!("unexpected audio datagram");
            }
        }
        groups
    }

    #[test]
    fn empty_reopens_do_not_advance_clock_until_audio_arrives() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use streaming_host_sdk::{
            audio::{AudioPacket, AudioStream},
            outcome::Decision,
        };
        struct Fixture {
            empty: bool,
            sequence: u64,
            toc: u8,
        }
        impl AudioStream for Fixture {
            fn next_packet(
                &mut self,
                _: Duration,
                decision: &mut Decision,
            ) -> io::Result<Option<AudioPacket>> {
                if self.empty {
                    *decision = Decision::explained(
                        &Logger::stderr("fixture"),
                        Warning::new("stopped", "fixture", "retry"),
                    );
                    return Err(io::Error::other("fixture"));
                }
                let sequence = self.sequence;
                self.sequence += 1;
                *decision = Decision::fulfilled();
                Ok(Some(AudioPacket {
                    sequence,
                    data: vec![self.toc, 1, 2, 3],
                }))
            }
        }
        for duration in [5, 10] {
            let mut transport = test_transport(duration);
            let prior = Instant::now() - Duration::from_millis(100);
            transport.last_packet = Some(prior);
            let mut first_capture = None;
            let opens = Arc::new(AtomicUsize::new(0));
            let receive = UdpSocket::bind("127.0.0.1:0").unwrap();
            let send = UdpSocket::bind("127.0.0.1:0").unwrap();
            let AudioGroups { data, parity } =
                collect_audio_groups(&mut transport, &receive, 1, |transport| {
                    transport.next_send = Instant::now();
                    transport.retry_at = Instant::now();
                    let attempts = opens.clone();
                    transport.tick_with(
                        &send,
                        receive.local_addr().unwrap(),
                        |_, _| {},
                        move |logger, _, _, _| {
                            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                            AudioLayer::start_with_context(logger.clone(), move |_| {
                                Ok(Fixture {
                                    empty: attempt < 2,
                                    sequence: 7,
                                    toc: if duration == 5 { 0x8c } else { 0x94 },
                                })
                            })
                        },
                    );
                    if transport.source_sequence.is_none() {
                        assert_eq!(transport.last_packet, Some(prior));
                        assert_eq!(transport.packetizer.next_sequence(), 0);
                    } else if first_capture.is_none() {
                        first_capture = transport.last_packet;
                    }
                });
            assert_eq!(opens.load(Ordering::SeqCst), 3);
            assert_eq!(data.len(), 4);
            let first = data[0].0;
            assert_eq!(first % 4, 0);
            assert_eq!(parity, [(0, first), (1, first)]);
            // Worker startup can take multiple packet intervals. Account
            // for the actual outage once, rounded to the next FEC group.
            let elapsed = first_capture.unwrap().duration_since(prior).as_millis();
            let missing = elapsed / u128::from(duration) - 1;
            assert_eq!(
                u128::from(first),
                missing.div_ceil(4) * 4,
                "duplicate outage: {data:?}"
            );
            for (i, (sequence, timestamp)) in data.iter().enumerate() {
                assert_eq!(*sequence, first + i as u16);
                assert_eq!(*timestamp, u32::from(*sequence) * duration);
            }
        }
    }

    #[test]
    fn fec_credit_survives_repeated_source_replacement() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use streaming_host_sdk::{
            audio::{AudioPacket, AudioStream},
            outcome::Decision,
        };

        struct Fixture {
            attempt: usize,
            call: u64,
            initial: u64,
            toc: u8,
        }
        impl AudioStream for Fixture {
            fn next_packet(
                &mut self,
                _: Duration,
                decision: &mut Decision,
            ) -> io::Result<Option<AudioPacket>> {
                let sequence = match (self.attempt, self.call) {
                    (0, 0..=3) => self.call,
                    (0, 4) => 5,
                    (1, 0) => 0,
                    (0 | 1, _) => {
                        *decision = Decision::explained(
                            &Logger::stderr("fixture"),
                            Warning::new("stopped", "fixture failure", "retry capture"),
                        );
                        return Err(io::Error::other("fixture failure"));
                    }
                    _ => self.initial + self.call,
                };
                self.call += 1;
                *decision = Decision::fulfilled();
                Ok(Some(AudioPacket {
                    sequence,
                    data: vec![self.toc, 1, 2, 3],
                }))
            }
        }

        for duration in [5, 10] {
            for (initial, expected) in [(1, 8), (3, 12)] {
                let mut transport = test_transport(duration);
                let receive = UdpSocket::bind("127.0.0.1:0").unwrap();
                let send = UdpSocket::bind("127.0.0.1:0").unwrap();
                let opens = Arc::new(AtomicUsize::new(0));
                let AudioGroups { data, parity } =
                    collect_audio_groups(&mut transport, &receive, 2, |transport| {
                        transport.next_send = Instant::now();
                        transport.retry_at = Instant::now();
                        if transport.source_sequence.is_none() && transport.last_packet.is_some() {
                            transport.last_packet = Some(Instant::now());
                        }
                        let attempts = opens.clone();
                        transport.tick_with(
                            &send,
                            receive.local_addr().unwrap(),
                            |_, _| {},
                            move |logger, _, _, _| {
                                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                                AudioLayer::start_with_context(logger.clone(), move |_| {
                                    Ok(Fixture {
                                        attempt,
                                        call: 0,
                                        initial,
                                        toc: if duration == 5 { 0x8c } else { 0x94 },
                                    })
                                })
                            },
                        );
                    });
                assert_eq!(opens.load(Ordering::SeqCst), 3);
                let expected_sequences = [
                    0,
                    1,
                    2,
                    3,
                    expected,
                    expected + 1,
                    expected + 2,
                    expected + 3,
                ];
                let expected_data: Vec<_> = expected_sequences
                    .into_iter()
                    .map(|s| (s, u32::from(s) * duration))
                    .collect();
                assert_eq!(
                    data, expected_data,
                    "duration {duration}, replacement gap {initial}"
                );
                assert_eq!(parity, [(0, 0), (1, 0), (0, expected), (1, expected)]);
            }
        }
    }

    #[test]
    fn blocked_audio_startup_and_cleanup_do_not_block_media_or_teardown() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        };
        use streaming_host_sdk::{
            audio::{AudioPacket, AudioStream},
            lifecycle::CleanupResult,
            outcome::Decision,
        };
        struct Fixture(mpsc::Receiver<()>, mpsc::Sender<()>);
        impl AudioStream for Fixture {
            fn next_packet(
                &mut self,
                _: Duration,
                decision: &mut Decision,
            ) -> io::Result<Option<AudioPacket>> {
                *decision = Decision::fulfilled();
                Ok(None)
            }
            fn cleanup(&mut self) -> CleanupResult {
                let _ = self.1.send(());
                let _ = self.0.recv();
                Ok(())
            }
        }
        let send = UdpSocket::bind("127.0.0.1:0").unwrap();
        let remote = send.local_addr().unwrap();
        let (init_release, init_wait) = mpsc::channel::<()>();
        let (cleanup_release, cleanup_wait) = mpsc::channel::<()>();
        let (cleanup_started, cleanup_observed) = mpsc::channel::<()>();
        let mut cleanup_started = Some(cleanup_started);
        let mut init_wait = Some(init_wait);
        let mut cleanup_wait = Some(cleanup_wait);
        let opens = Arc::new(AtomicUsize::new(0));
        let mut transport = test_transport(5);
        for _ in 0..10 {
            let init = init_wait.take();
            let cleanup = cleanup_wait.take();
            let started = cleanup_started.take();
            let attempts = opens.clone();
            let start = Instant::now();
            transport.tick_with(
                &send,
                remote,
                |_, _| {},
                move |logger, _, _, cancel| {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    let init = init.unwrap();
                    let cleanup = cleanup.unwrap();
                    let started = started.unwrap();
                    AudioLayer::start_on_background_thread(
                        logger.clone(),
                        move |_| {
                            let _ = init.recv();
                            Ok(Fixture(cleanup, started))
                        },
                        cancel,
                    )
                },
            );
            assert!(start.elapsed() < Duration::from_millis(100));
            thread::yield_now();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while opens.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            thread::yield_now();
        }
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        init_release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while transport.source.is_none() && Instant::now() < deadline {
            transport.tick_with(
                &send,
                remote,
                |_, _| {},
                |_, _, _, _| panic!("duplicate open"),
            );
            thread::yield_now();
        }
        assert!(transport.source.is_some());
        let start = Instant::now();
        transport.retire_source();
        assert!(start.elapsed() < Duration::from_millis(100));
        cleanup_observed
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        transport.retry_at = Instant::now() + Duration::from_secs(1);
        let start = Instant::now();
        transport.tick_with(&send, remote, |_, _| {}, |_, _, _, _| panic!("early retry"));
        assert!(start.elapsed() < Duration::from_millis(100));
        let start = Instant::now();
        drop(transport);
        assert!(start.elapsed() < Duration::from_millis(100));
        cleanup_release.send(()).unwrap();
    }

    #[test]
    fn closing_transport_cancels_in_progress_provider_initialization() {
        use std::sync::mpsc;
        use streaming_host_sdk::{
            audio::{AudioPacket, AudioStream},
            outcome::Decision,
        };
        struct NeverCaptured;
        impl AudioStream for NeverCaptured {
            fn next_packet(
                &mut self,
                _: Duration,
                _: &mut Decision,
            ) -> io::Result<Option<AudioPacket>> {
                panic!("cancelled provider must not capture")
            }
        }
        let (entered_tx, entered_rx) = mpsc::channel();
        let (cancelled_tx, cancelled_rx) = mpsc::channel();
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let remote = socket.local_addr().unwrap();
        let mut transport = test_transport(5);
        transport.tick_with(
            &socket,
            remote,
            |_, _| {},
            move |logger, _, _, cancel| {
                AudioLayer::start_on_background_thread(
                    logger.clone(),
                    move |context| {
                        entered_tx.send(()).unwrap();
                        while !context.cancellation().is_cancelled() {
                            thread::yield_now();
                        }
                        cancelled_tx.send(()).unwrap();
                        Ok(NeverCaptured)
                    },
                    cancel,
                )
            },
        );
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let start = Instant::now();
        drop(transport);
        assert!(start.elapsed() < Duration::from_millis(100));
        cancelled_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }

    #[test]
    fn audio_pacing_recovers_timer_overshoot_without_unbounded_catchup() {
        let base = Instant::now();
        let interval = Duration::from_millis(5);
        let delayed = base + Duration::from_millis(6);
        assert_eq!(
            next_audio_deadline(base, delayed, interval),
            base + interval
        );
        assert_eq!(
            next_audio_deadline(base + interval, delayed + interval, interval),
            base + interval * 2
        );
        let stalled = base + Duration::from_millis(100);
        assert_eq!(
            next_audio_deadline(base, stalled, interval),
            stalled - interval
        );
    }
}
