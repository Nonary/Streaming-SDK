//! Moonlight policy for the SDK's physical macOS desktop session.
//! A pause keeps only the approved display snapshot. Reopen never changes
//! outputs and the capture owner is created only if selected by the manager.

use super::*;
use crate::capture::{CaptureOutput, CaptureRequest, MacCapture};
use desktop_session::CadencedCapture;
use streaming_host_sdk::encoder::ColorInfo;

pub(super) type SessionFrame = EncoderFrame;
pub(super) type CaptureRetention = desktop_session::DesktopSession;

#[derive(Clone)]
pub(in crate::moonlight) struct DisplayHold {
    pub(in crate::moonlight) mode: super::super::negotiation::Mode,
    pub(in crate::moonlight) share_owner: Option<String>,
    output: CaptureOutput,
    fps: u32,
    cadence: Duration,
}

impl DisplayHold {
    #[cfg(test)]
    pub(in crate::moonlight) fn fixture(mode: super::super::negotiation::Mode, _: Logger) -> Self {
        Self {
            mode,
            share_owner: None,
            output: CaptureOutput::default(),
            fps: mode.fps,
            cadence: Duration::from_secs(1) / mode.fps,
        }
    }

    pub(in crate::moonlight) fn for_other_role(&self) -> Self {
        self.clone()
    }

    pub(super) fn matches_monitor(&self, _: &crate::client::stream::Session) -> bool {
        false
    }

    pub(in crate::moonlight) fn owned_virtual(&self) -> bool {
        false
    }

    pub(super) fn open(
        &self,
        ctx: &Context<'_>,
        retained: &CaptureRetention,
    ) -> Result<CaptureLayer<SessionFrame>, LayerError> {
        let request = CaptureRequest::new(self.output, self.mode.width, self.mode.height, self.fps);
        let hooks = ctx.hooks.clone();
        let cadence = self.cadence;
        ctx.pairing.desktop_capture().start_mapped(
            ctx.logger.clone(),
            request,
            retained.input(),
            move |context, _, _, active| active.append(hooks.capture(context)),
            move |request, context| {
                let source = MacCapture::open_pinned(
                    &request.output,
                    request.width,
                    request.height,
                    request.fps,
                    context,
                )?;
                let owner = CadencedCapture::new(
                    source,
                    cadence,
                    super::super::video::capture_clock_ns,
                    EncoderFrame::retain_cv_pixel_buffer,
                );
                Ok((owner, None))
            },
            std::convert::identity,
        )
    }
}

pub(super) fn into_encoder_frame(frame: SessionFrame) -> EncoderFrame {
    frame
}

pub(super) fn from_encoder_frame(frame: EncoderFrame) -> Option<SessionFrame> {
    Some(frame)
}

pub(super) fn matching_frame(frame: &SessionFrame, config: Config) -> bool {
    frame.dimensions() == (config.mode.width, config.mode.height)
        && frame.kind() == MacCapture::input()
        && frame.color() == Some(ColorInfo::default())
        && frame.validate().is_ok()
}

fn selected_id(name: Option<&str>, retained: Option<u32>) -> Result<Option<u32>, Error> {
    let Some(name) = name else {
        return Ok(retained);
    };
    let id = super::super::display_request::display_id(name)
        .ok_or("The selected macOS output is not a valid display ID")?;
    if retained.is_some_and(|saved| saved != id) {
        return Err("The retained desktop belongs to another display".into());
    }
    Ok(Some(id))
}

fn select_output(
    name: Option<&str>,
    retained: Option<&DisplayHold>,
    shared: bool,
) -> Result<CaptureOutput, Error> {
    if shared && retained.is_none() {
        return Err("The shared source no longer identifies its display".into());
    }
    let id = selected_id(name, retained.map(|saved| saved.output.display_id))?;
    let output = CaptureOutput::select(id)?;
    if retained.is_some_and(|saved| saved.output != output) {
        return Err("The approved display identity or mode changed".into());
    }
    Ok(output)
}

pub(in crate::moonlight) fn prepare(
    ctx: &Context<'_>,
    (key, key_id): (&[u8; 16], u32),
    mut config: Config,
    attempt: &streaming_host_services::ExchangeAttempt,
    (settings, _): (&super::super::settings::StreamSettings, Option<PlayerOne>),
    resume_display: Option<&DisplayHold>,
    deadline: Instant,
) -> Result<Prepared, Error> {
    let client = ctx.hooks.client.as_ref();
    if client.is_some_and(|s| s.input_only) {
        return remote_input::prepare(ctx, key, config, attempt, settings, deadline);
    }
    let mut request = attempt.target();
    let snapshot = ctx.pairing.config.snapshot().inspect_err(|_| {
        ctx.warn(
            "The committed encoder settings could not be read",
            "The host retries preparation without opening the desktop",
        );
    })?;
    request.advance_exchange_preparation("The selected macOS display could not be verified");
    let output = select_output(
        settings.macos_output.as_deref(),
        resume_display,
        client.is_some_and(|s| s.source.is_some()),
    )
    .inspect_err(|_| {
        if !ctx.stopped() {
            ctx.assess_source(
                &mut request,
                ReasonCode::CaptureNoViableBackend,
                CAPTURE_ROUTE,
                one_route(CAPTURE_ROUTE, FallbackStatus::Untested),
                "The host could not verify the selected macOS display and will not substitute another",
            );
        }
    })?;
    let display = DisplayHold {
        mode: config.mode,
        share_owner: resume_display.and_then(|d| d.share_owner.clone()),
        output,
        fps: config.encoding_fps(),
        cadence: Duration::from_secs(1000)
            / config.encoding_millihz.unwrap_or(config.mode.fps * 1000),
    };
    ctx.check_monitor(&display, &mut request)?;

    // ScreenCaptureKit scales into video-range 709. The VideoToolbox path
    // imports that surface directly, without an implicit matrix conversion.
    if config.hdr_requested || config.video.color != ColorInfo::default() {
        ctx.warn(
            "The selected macOS desktop supplies limited-range BT.709 SDR pixels",
            "The host preserves that color information in the encoded video",
        );
        config.video.color = ColorInfo::default();
        config.hdr_requested = false;
    }
    let packetizer = VideoPacketizer::new(VideoConfig {
        packet_size: config.packet_size,
        capture_timing: config.capture_timing,
        fec_percentage: config.fec_percentage,
        min_parity_shards: config.min_fec,
        max_fec_blocks: 4,
    })?;
    let mut control = Control::new(key, config.connect_data)?;
    control.capture_timing = config.capture_timing;

    request.advance_exchange_preparation("The macOS input provider did not finish preparing");
    if let Some(client) = client {
        *client
            .pointers
            .output
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(output);
    }
    let input = open_input(ctx.logger, ctx.hooks.clone(), config.haptics_pcm, None).inspect_err(
        |error| {
            if !ctx.stopped() {
                let (cause, evidence) = route_failure(INPUT_ROUTE, error);
                ctx.assess_source(
                    &mut request,
                    ReasonCode::InputNoViableBackend,
                    INPUT_ROUTE,
                    evidence,
                    &cause,
                );
            }
        },
    )?;

    request.advance_exchange_preparation("The selected desktop did not produce a compatible image");
    let (retained, capture, first) = (|| {
        let retained = CaptureRetention::start(ctx.logger.clone())?;
        let capture = display.open(ctx, &retained)?;
        let mut warned = false;
        let first = CaptureRetention::first_frame(
            &capture,
            deadline.min(Instant::now() + Duration::from_secs(2)),
            || ctx.stopped(),
            |frame| {
                let compatible = matching_frame(frame, config);
                if !compatible && !warned {
                    warn_capture_mismatch(ctx);
                    warned = true;
                }
                compatible
            },
        )?;
        Ok::<_, LayerError>((retained, capture, first))
    })()
    .inspect_err(|error| {
        if !ctx.stopped() {
            let (cause, evidence) = route_failure(CAPTURE_ROUTE, error);
            ctx.assess_source(
                &mut request,
                ReasonCode::CaptureNoViableBackend,
                CAPTURE_ROUTE,
                evidence,
                &cause,
            );
        }
    })?;

    request.advance_exchange_preparation("The macOS encoder did not deliver a coded picture");
    let mut registry = EncoderRegistry::default();
    register_builtin(&mut registry);
    ctx.hooks.attach_encoder_policy(&mut registry);
    let mut encode_config = encoder_configuration(
        config,
        config.mode.width,
        config.mode.height,
        first.kind(),
        None,
    );
    ctx.hooks.configure_encoder(&mut encode_config);
    let hooks = ctx.hooks.clone();
    let encoder = EncoderModule::start_configured(
        &snapshot.value,
        &registry,
        encode_config,
        &mut request,
        ctx.hooks.prefer_encoder(),
        move |context| hooks.encoder(context),
    )?;
    encoder.bind_admission(attempt.target())?;
    let mut hdr_states = VecDeque::new();
    let mut video_traces = trace::Frames::new(config.encoding_fps());
    let initial_units = qualify_capture_encoder(
        ctx,
        &capture,
        &encoder,
        first,
        config,
        deadline,
        (&mut hdr_states, &mut video_traces),
    )?;
    attempt.retire();
    let _ = ctx.logger.info(format!(
        "macOS desktop capture qualified {:?} at {}x{} SDR",
        config.video.codec, config.mode.width, config.mode.height
    ));
    Ok(Prepared {
        synthetic: None,
        capture: Some(capture),
        desktop: Some(Desktop { retained, display }),
        input,
        player_one: None,
        initial_units,
        video_traces,
        hdr_states,
        encoder: Output::Coded(encoder),
        packetizer,
        effective_hdr: false,
        video_wire_bitrate: None,
        control,
        audio_key: config
            .audio_encrypted
            .then(|| (zeroize::Zeroizing::new(*key), key_id)),
        settings: settings.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires signed MacUSBIP and an independent gamepad observer requesting rumble"]
    fn macos_usbip_gamepad_session() {
        use crate::client::access::{CONTROLLER, Grants, VIEW};
        use crate::moonlight::tests::{reserve_desktop, sessions_fixture};
        use streaming_host_sdk::stream::{GamepadEffect, InputEvent};
        let (_db, pairing) = crate::tests::moonlight_pairing_fixture();
        let (sessions, _) = sessions_fixture();
        reserve_desktop(&sessions, &pairing)
            .unwrap_or_else(|_| panic!("launch refused"))
            .sent();
        let session = sessions.lock().as_ref().unwrap().extension.clone().unwrap();
        session
            .connected
            .store(true, std::sync::atomic::Ordering::Release);
        session.update(Grants(VIEW | CONTROLLER));
        assert!(session.controller_allowed());
        let mut hooks = crate::moonlight::extensions::Bindings::default();
        hooks.client = Some(session.clone());
        let logger = Logger::stderr("USB/IP gamepad test");
        let layer = open_input(&logger, hooks, false, None).unwrap();
        let mut rumble = false;
        for tick in 0..400 {
            let held = tick / 50 % 2 == 1;
            layer
                .submit(InputEvent::GamepadState {
                    pad: 0,
                    active_mask: 1,
                    buttons: if held { 0x1000 } else { 0 },
                    left_trigger: if held { 255 } else { 0 },
                    right_trigger: 0,
                    left_x: if held { 16384 } else { 0 },
                    left_y: if held { 16384 } else { 0 },
                    right_x: 0,
                    right_y: 0,
                })
                .unwrap()
                .wait()
                .unwrap();
            for event in layer.poll_feedback().unwrap().wait().unwrap() {
                assert_eq!(event.pad, 0);
                if let GamepadEffect::Rumble { low, high } = event.effect {
                    rumble |= low != 0 && high != 0;
                }
            }
            if rumble && !held && tick % 50 == 35 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = session.take_input_reset();
        session.update(Grants(VIEW));
        assert!(session.take_input_reset());
        drop(layer);
        assert!(rumble, "no nonzero motor report from the observer");
    }

    #[test]
    fn explicit_display_and_resume_never_fall_back_to_main() {
        assert_eq!(selected_id(None, None).unwrap(), None);
        assert_eq!(selected_id(None, Some(99)).unwrap(), Some(99));
        assert_eq!(selected_id(Some("99"), Some(99)).unwrap(), Some(99));
        assert_eq!(selected_id(Some("72"), None).unwrap(), Some(72));
        assert!(selected_id(Some("72"), Some(99)).is_err());
        assert!(select_output(None, None, true).is_err());
        for invalid in ["0", "", "+5", "-2", " 42 ", "main", "4294967296"] {
            assert!(selected_id(Some(invalid), None).is_err());
        }
    }

    /// A one-image IOSurface fixture. It runs the Core Media delegate and
    /// never enumerates, grants access to or reads a physical desktop.
    fn static_desktop(session: &CaptureRetention) -> CaptureLayer<EncoderFrame> {
        CaptureLayer::start_with_context(
            Logger::stderr("static-desktop"),
            |context| {
                let source = MacCapture::test_pattern(640, 360, &context)?;
                Ok(CadencedCapture::new(
                    source,
                    Duration::from_secs(1) / 60,
                    crate::moonlight::video::capture_clock_ns,
                    EncoderFrame::retain_cv_pixel_buffer,
                ))
            },
            session.input(),
        )
        .unwrap()
    }

    #[test]
    fn idle_native_image_is_retained_across_reads_but_never_across_reopen() {
        let session = CaptureRetention::start(Logger::stderr("retained-desktop")).unwrap();
        let capture = static_desktop(&session);
        let deadline = Instant::now() + Duration::from_secs(2);
        let get = |capture: &CaptureLayer<EncoderFrame>| {
            CaptureRetention::first_frame(capture, deadline, || false, |_| true).unwrap()
        };
        let handle = |frame: &EncoderFrame| match frame {
            EncoderFrame::Native(native) => native.resource.handle(),
            _ => panic!("expected a native pixel buffer"),
        };
        let first = get(&capture);
        let repeated = get(&capture);
        assert_eq!(handle(&first), handle(&repeated));
        assert!(repeated.sequence() > first.sequence());
        assert!(repeated.timestamp_ns() > first.timestamp_ns());
        drop(capture);
        drop(first);
        let reopened = get(&static_desktop(&session));
        assert_ne!(handle(&reopened), handle(&repeated));
        assert!(reopened.sequence() > repeated.sequence());
        assert!(reopened.timestamp_ns() > repeated.timestamp_ns());
        repeated.validate().unwrap();
    }

    #[test]
    #[ignore = "requires a native H.264 VideoToolbox encoder, no desktop access"]
    fn static_desktop_qualifies_before_play_without_draining_the_stream() {
        use std::num::NonZeroUsize;
        use streaming_host_services::{MemoryAuditRecorder, StderrEmergencyLog};

        let database = crate::tests::Database::new();
        let pairing = database.capture_pairing();
        let host = NetworkHost::new(
            Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(64).unwrap())),
            Arc::new(StderrEmergencyLog),
        );
        let logger = Logger::stderr("static-qualification");
        let cancelled = AtomicBool::new(false);
        let ctx = Context {
            hooks: Default::default(),
            pairing: &pairing,
            host: &host,
            logger: &logger,
            cancelled: &cancelled,
            stopping: &cancelled,
        };
        let config = Config {
            video: Default::default(),
            mode: crate::moonlight::negotiation::Mode::parse("640x360x60").unwrap(),
            bitrate_bps: 4_000_000,
            encoding_millihz: None,
            packet_size: 1392,
            min_fec: 1,
            fec_percentage: 10,
            ping_token: [0; 16],
            connect_data: 0,
            audio_duration_ms: 5,
            capture_timing: true,
            delivery_reports: false,
            hdr_requested: false,
            rtx_hdr: None,
            audio_encrypted: false,
            haptics_pcm: false,
            pyrowave: None,
        };
        let session = CaptureRetention::start(logger.clone()).unwrap();
        let capture = static_desktop(&session);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut registry = EncoderRegistry::default();
        register_builtin(&mut registry);
        let mut request = host.manage_request(|_| panic!("static desktop rejected"));
        let encoder = pairing
            .encoder()
            .start(
                &registry,
                encoder_configuration(config, 640, 360, MacCapture::input(), None),
                &mut request,
            )
            .unwrap();
        encoder.bind_admission(request).unwrap();
        let first = CaptureRetention::first_frame(
            &capture,
            deadline,
            || false,
            |frame| matching_frame(frame, config),
        )
        .unwrap();
        let mut traces = trace::Frames::new(config.encoding_fps());
        let units = qualify_capture_encoder(
            &ctx,
            &capture,
            &encoder,
            first,
            config,
            deadline,
            (&mut VecDeque::new(), &mut traces),
        )
        .unwrap();
        assert_eq!(encoder.selected().unwrap(), "streaming.encode/videotoolbox");
        assert!(units[0].keyframe);
        for kind in [7, 8, 5] {
            assert!(
                units[0]
                    .bytes
                    .windows(4)
                    .any(|w| w[..3] == [0, 0, 1] && w[3] & 31 == kind)
            );
        }
        encoder
            .activate(host.manage_session(|_| panic!("static desktop stopped")))
            .unwrap();
        // Submit after the target switch to prove admission did not drain the encoder.
        let next = CaptureRetention::first_frame(
            &capture,
            deadline,
            || false,
            |frame| matching_frame(frame, config),
        )
        .unwrap();
        let stamp = frame_stamp(&next);
        let mut delayed = desktop_session::submit(&encoder, next, deadline)
            .unwrap()
            .wait_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
            .unwrap_or_default();
        drop(capture);
        desktop_session::drain(&encoder, deadline, |unit| delayed.push(unit)).unwrap();
        assert!(
            delayed
                .iter()
                .any(|unit| (unit.sequence, unit.timestamp_ns) == stamp && !unit.bytes.is_empty())
        );
    }
}
