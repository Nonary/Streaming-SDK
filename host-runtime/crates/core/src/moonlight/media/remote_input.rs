//! A control session uses the negotiated encoder to satisfy the client's
//! first-picture handshake. There is intentionally no desktop source.
use super::super::video::capture_clock_ns;
use super::*;
use streaming_host_sdk::encoder::PixelFormat;
use streaming_host_sdk::stream::BlackFrames;

pub(super) fn prepare(
    ctx: &Context<'_>,
    key: &[u8; 16],
    config: Config,
    attempt: &streaming_host_services::ExchangeAttempt,
    settings: &super::super::settings::StreamSettings,
    deadline: Instant,
) -> Result<Prepared, Error> {
    let mut request = attempt.target();
    let snapshot = ctx.pairing.config.snapshot()?;
    let mut control = Control::new(key, config.connect_data)?;
    control.capture_timing = config.capture_timing;
    let packetizer = VideoPacketizer::new(VideoConfig {
        packet_size: config.packet_size,
        capture_timing: config.capture_timing,
        fec_percentage: config.fec_percentage,
        min_parity_shards: config.min_fec,
        max_fec_blocks: 4,
    })?;
    request.advance_exchange_preparation("The Remote Input route did not open an input provider");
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
    request.advance_exchange_preparation(
        "The Remote Input route did not produce its initial blank picture",
    );
    let mode = config.mode;
    let format = PixelFormat::Rgba8;
    let encoder_config = encoder_configuration(
        config,
        mode.width,
        mode.height,
        FrameKind::Cpu(format),
        None,
    );
    // Production Remote Input always retains its blank handshake picture.
    #[cfg(all(test, target_os = "linux"))]
    let test_desktop = ctx
        .pairing
        .extensions
        .test_frame_plan
        .then(|| {
            ctx.hooks
                .prepare_color(&mut encoder_config.clone(), ctx.logger)
        })
        .flatten();
    let mut registry = ctx.pairing.encoder().playback_registry(&encoder_config);
    ctx.hooks.attach_encoder_policy(&mut registry);
    let hooks = ctx.hooks.clone();
    let encoder = EncoderModule::start_configured(
        &snapshot.value,
        &registry,
        encoder_config,
        &mut request,
        ctx.hooks.prefer_encoder(),
        move |context| {
            #[cfg(all(test, target_os = "linux"))]
            if test_desktop.is_some() {
                return hooks.picture_encoder(context, test_desktop);
            }
            hooks.encoder(context)
        },
    )?;
    encoder
        .bind_admission(request)
        .inspect_err(|_| attempt.retire())?;
    let mut source = BlackFrames::new(mode.width, mode.height, capture_clock_ns);
    let result = blank_picture(&encoder, &mut source, ctx.logger, || {
        Instant::now() >= deadline || ctx.stopped()
    });
    attempt.retire();
    let units = result?;
    #[cfg(all(test, target_os = "linux"))]
    if let Some(record) = &ctx.pairing.extensions.test_first_encoder {
        let _ = record.set(encoder.selected()?);
    }
    #[cfg(all(test, target_os = "linux"))]
    let continuous = ctx.pairing.extensions.test_synthetic_desktop;
    #[cfg(not(all(test, target_os = "linux")))]
    let continuous = false;
    let synthetic = if continuous
        || ctx
            .hooks
            .client
            .as_ref()
            .is_some_and(|s| s.remote.is_some())
    {
        Some(
            CaptureLayer::start_with_context(
                ctx.logger.clone(),
                move |_| Ok(source),
                encoder.video(),
            )
            .inspect_err(|_| {
                ctx.warn(
                    "The synthetic capture worker could not start",
                    "The host retries Remote Input without opening a desktop capture",
                )
            })?,
        )
    } else {
        None
    };
    Ok(Prepared {
        synthetic,
        capture: None,
        desktop: None,
        input,
        player_one: None,
        initial_units: units,
        video_traces: trace::Frames::new(config.encoding_fps()),
        hdr_states: VecDeque::new(),
        encoder: Output::Coded(encoder),
        packetizer,
        effective_hdr: false,
        #[cfg(windows)]
        synthesis: None,
        video_wire_bitrate: None,
        control,
        audio_key: None,
        settings: settings.clone(),
    })
}

fn blank_picture(
    encoder: &EncoderVideo,
    source: &mut BlackFrames,
    logger: &Logger,
    stopped: impl Fn() -> bool,
) -> Result<Vec<AccessUnit>, Error> {
    let mut units = crate::encoder::check_keyframe(encoder, |_| {
        if stopped() {
            return Err(LayerError::TimedOut("Remote Input preparation"));
        }
        streaming_host_services::stream_layers::capture_frame(logger, source)
            .map_err(|err| LayerError::Provider("capture", err))
    })?;
    units.retain(|unit| unit.keyframe && !unit.bytes.is_empty());
    units.truncate(1);
    Ok(units)
}

#[cfg(all(test, target_os = "linux"))]
#[test]
#[ignore = "requires FFmpeg CLI and a software H.264 encoder"]
fn apollo_black_frame_decodes_without_desktop_capture() {
    for render in ["320x240x60", "640x480x60"] {
        // The same encoder also handles a desktop rendered at 200%.
        qualify_picture(super::super::Mode::parse(render).unwrap());
    }
}

#[cfg(all(test, target_os = "linux"))]
fn qualify_picture(render: super::super::Mode) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let (_db, pairing) = crate::tests::moonlight_pairing_fixture();
    pairing
        .config
        .save(
            &serde_json::json!({"encoder":"software","sw_preset":"ultrafast","pyrowave":false}),
            false,
            None,
        )
        .unwrap();
    let (sessions, _) = crate::moonlight::tests::sessions_fixture();
    let mut target = sessions
        .host
        .manage_request(|_| panic!("rejected working software encoder"));
    let mode = super::super::Mode::parse("320x240x60").unwrap();
    let config = EncoderConfig::new(
        Codec::H264,
        mode.width,
        mode.height,
        FrameRate {
            numerator: 59940,
            denominator: 1000,
        },
        2_000_000,
        FrameKind::Cpu(PixelFormat::Rgba8),
    );
    let registry = pairing.encoder().playback_registry(&config);
    let encoder = EncoderModule::start_configured(
        &pairing.config.snapshot().unwrap().value,
        &registry,
        config,
        &mut target,
        None,
        |_| Default::default(),
    )
    .unwrap();
    encoder
        .activate(
            sessions
                .host
                .manage_session(|_| panic!("terminated working software encoder")),
        )
        .unwrap();
    let units = blank_picture(
        &encoder,
        &mut BlackFrames::new(render.width, render.height, capture_clock_ns),
        &sessions.logger,
        || false,
    )
    .unwrap();
    assert_eq!(units.len(), 1);
    assert!(units[0].keyframe);
    let mut decoder = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "h264",
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    decoder
        .stdin
        .take()
        .unwrap()
        .write_all(&units[0].bytes)
        .unwrap();
    let result = decoder.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(result.stdout.len(), 320 * 240 * 3);
    assert!(result.stdout.iter().all(|&channel| channel <= 3));
}

#[cfg(test)]
mod tests {
    use super::*;
    use streaming_host_sdk::{
        lifecycle::contract::{self, Fixture},
        logging::Diagnostic,
        outcome::Decision,
        stream::{CaptureProvider, ProviderResult, VideoProvider},
    };

    struct Source {
        black: BlackFrames,
        fixture: Option<Fixture>,
        skip: bool,
    }

    impl CaptureProvider for Source {
        type Frame = EncoderFrame;

        fn capture(&mut self, decision: &mut Decision) -> ProviderResult<Option<Self::Frame>> {
            if std::mem::take(&mut self.skip) {
                // Deliberately omit the disposition for a single call.
                return Ok(None);
            }
            if let Some(fixture) = &self.fixture {
                fixture.operate()?;
            }
            self.black.capture(decision)
        }

        fn cleanup(&mut self) -> streaming_host_sdk::lifecycle::CleanupResult {
            self.fixture.as_ref().map_or(Ok(()), Fixture::cleanup)
        }
    }

    struct Inspect;
    impl VideoProvider<EncoderFrame> for Inspect {
        type Output = u64;
        fn encode(
            &mut self,
            frame: EncoderFrame,
            decision: &mut Decision,
        ) -> ProviderResult<Option<u64>> {
            let EncoderFrame::Cpu(frame) = frame else {
                panic!("expected CPU pixels")
            };
            assert_eq!(frame.bytes, [0, 0, 0, 255].repeat(320 * 240));
            decision.fulfill(Ok(Some(frame.timestamp_ns)))
        }
    }

    #[test]
    fn synthetic_capture_lifecycle_and_host_clock() {
        let video = VideoLayer::start(|| Ok(Inspect)).unwrap();
        contract::verify(Duration::from_millis(500), |fixture| {
            let start = capture_clock_ns();
            let capture = CaptureLayer::start_with_context(
                fixture.logger(),
                move |context| {
                    fixture.prepare_with_cleanup_hook(&context)?;
                    fixture.start()?;
                    Ok(Source {
                        black: BlackFrames::new(320, 240, capture_clock_ns),
                        fixture: Some(fixture),
                        skip: false,
                    })
                },
                &video,
            )
            .map_err(|err| err.to_string())?;
            let timestamp = capture
                .request_frame()
                .and_then(|pending| pending.wait())
                .map_err(|err| err.to_string())?
                .unwrap();
            assert!(start > 0 && (start..=capture_clock_ns()).contains(&timestamp));
            Ok(())
        });
    }

    #[test]
    fn missing_first_picture_outcome_is_reported_before_a_healthy_retry() {
        let (tx, rx) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            tx.send(event.clone()).unwrap();
            Err(io::Error::other("offline"))
        });
        let mut source = Source {
            black: BlackFrames::new(320, 240, capture_clock_ns),
            fixture: None,
            skip: true,
        };
        assert!(
            streaming_host_services::stream_layers::capture_frame(&logger, &mut source).is_err()
        );
        assert!(
            matches!(rx.try_recv().unwrap(), Diagnostic::Warning(w) if w.operation == "capture.frame")
        );
        let picture =
            streaming_host_services::stream_layers::capture_frame(&logger, &mut source).unwrap();
        assert!(matches!(picture, Some(EncoderFrame::Cpu(frame)) if frame.sequence == 1));
        assert!(rx.try_recv().is_err());
    }
}
