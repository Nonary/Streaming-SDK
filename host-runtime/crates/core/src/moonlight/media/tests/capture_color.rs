use super::*;
use streaming_host_display_engine::linux::Route;

#[test]
fn a_later_encoder_cannot_exhaust_an_unverified_capture_input() {
    let mut inventory = ["first input", "last input"].map(|name| FallbackCandidate {
        name: name.into(),
        status: FallbackStatus::Untested,
    });
    assert!(other_capture_input_pending(&inventory, 0));
    assert!(other_capture_input_pending(&inventory, 1));
    inventory[0].status = FallbackStatus::Incompatible("The observed frame size differs".into());
    assert!(!other_capture_input_pending(&inventory, 1));
}

#[test]
fn unknown_frames_neither_replace_verified_sdr_nor_exhaust_the_encoder() {
    let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
    let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(16).unwrap()));
    let host = NetworkHost::new(audit.clone(), Arc::new(StderrEmergencyLog));
    let cancelled = AtomicBool::new(false);
    let logger = Logger::stderr("capture color fixture");
    let ctx = Context {
        hooks: Default::default(),
        pairing: &pairing,
        host: &host,
        logger: &logger,
        cancelled: &cancelled,
        stopping: &cancelled,
    };
    let config = Config {
        hdr_requested: true,
        ..pyrowave_test_config()
    };
    let frame = |sequence, color| VirtualFrame {
        width: config.mode.width,
        height: config.mode.height,
        fourcc: u32::from_le_bytes(*b"XR24"),
        modifier: 0,
        sequence,
        timestamp_ns: sequence,
        color,
        gamma_lut: None,
        planes: vec![],
    };
    let mut request = host.manage_request(|_| panic!("unverified color authorized rejection"));
    let mut select = |frames: Vec<Result<Option<VirtualFrame>, LayerError>>, prefer_hdr| {
        let mut frames = frames.into_iter();
        first_frame(
            &ctx,
            &mut request,
            config,
            Instant::now() + Duration::from_secs(2),
            prefer_hdr,
            |_| frames.next().expect("unexpected acquisition"),
        )
    };
    let sdr = || Ok(Some(frame(1, FrameColor::Srgb)));
    let unknown = || Ok(Some(frame(2, FrameColor::Unknown)));
    let timeout = || Err(LayerError::TimedOut("capture"));
    let retained = select(vec![sdr(), unknown(), timeout()], true).unwrap();
    assert_eq!((retained.sequence, retained.color), (1, FrameColor::Srgb));
    assert_eq!(
        select(vec![unknown(), sdr()], false).unwrap().color,
        FrameColor::Srgb
    );
    let cause = select(vec![unknown(), timeout()], true).unwrap_err();
    assert!(cause.is::<UnqualifiedColor>());
    assert_eq!(
        audit.snapshot().unwrap().last().unwrap().decision,
        Decision::NeedsEvidence
    );
    let source = VirtualScreenSource {
        card: None,
        connector: 8,
    };
    let other = VirtualScreenSource {
        connector: 7,
        ..source
    };
    let mut retry = CaptureColorRetry::default();
    assert!(!retry.can_try_sdr(source, Route::Existing, true));
    assert!(!retry.can_try_sdr(source, Route::Owned, false));
    assert!(retry.can_try_sdr(source, Route::Owned, true));
    assert!(!retry.observed(source, Route::Existing, true, &cause));
    assert!(!retry.observed(source, Route::Owned, false, &cause));
    assert!(!retry.observed(
        source,
        Route::Owned,
        true,
        &LayerError::Busy("capture").into()
    ));
    assert_eq!(retry.policy(source, Some(true)), Some(true));
    assert!(retry.observed(source, Route::Owned, true, &cause));
    assert!(!retry.can_try_sdr(source, Route::Owned, true));
    assert_eq!(retry.policy(source, Some(true)), Some(false));
    assert_eq!(retry.policy(other, Some(true)), Some(true));
    assert_eq!(retry.policy(source, None), None);
    let retained = DisplayHold::fixture(config.mode, logger.clone());
    let resumed = CaptureColorRetry::new(Some(&retained));
    assert!(!resumed.can_try_sdr(source, Route::Owned, true));
    let f = frame(3, FrameColor::Unknown);
    let active = Config {
        hdr_requested: false,
        ..config
    };
    let stale = frame(4, FrameColor::Bt2020Pq([0; 32]));
    assert!(matching_initial_frame(&stale, config));
    assert!(!matching_initial_frame(&stale, active));
    assert!(!matching_frame(&f, active));
    assert!(matching_frame(
        &f,
        Config {
            pyrowave: None,
            ..active
        }
    ));
}

/// Run with an unused, disconnected connector. Change only the isolated host's
/// configuration. Never disable the physical outputs or save desktop pixels.
#[test]
#[ignore = "requires a spare managed Virtual Screen, KScreen and installed PyroWave GPU runtime"]
fn live_pyrowave_hdr_launch_qualifies_real_output() {
    use crate::moonlight::{
        Envelope, PLAY_PREPARATION, RtspOpener, RtspSealer, SharedEnvelope, prepare_play,
        settings::StreamSettings,
    };
    use serde_json::json;
    use std::{
        io::{Read, Write},
        net::TcpStream,
    };
    use streaming_host_sdk::{
        network::Purpose,
        rtsp::{RtspResponse, RtspServer},
    };
    use streaming_host_services::{PluginNetworkGrants, RtspExchangeReply};
    let connector: u32 = std::env::var("STREAMING_TEST_CONNECTOR")
        .unwrap()
        .parse()
        .unwrap();
    let (_db, pairing) = crate::tests::moonlight_pairing_fixture();
    let settings = pairing.plugin_settings();
    let catalog = serde_json::to_value(settings.catalog().unwrap()).unwrap();
    for (id, values) in [
        (
            "streaming.virtual-screen",
            [("connector".into(), json!(connector))].into(),
        ),
        (
            streaming_host_display_engine::MODULE_ID,
            [
                ("manage".into(), json!(true)),
                ("exclusive".into(), json!(false)),
            ]
            .into(),
        ),
    ] {
        let revision = catalog
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == id)
            .unwrap()["revision"]
            .as_u64()
            .unwrap();
        settings.save(id, revision, values).unwrap();
    }
    let adapter = std::env::var("STREAMING_TEST_PYROWAVE_ADAPTER").unwrap();
    let downscale = std::env::var("VIBESHINE_TEST_DOWNSCALE").as_deref() == Ok("1");
    let mut options = json!({"pyrowave":true,"adapter_name":adapter,"dd_hdr_option":"auto"});
    if downscale {
        options["dd_mode_remapping"] = json!({"mixed":[{"requested_resolution":"2560x1440","requested_fps":"","final_resolution":"3840x2160"}]});
    }
    pairing.config.save(&options, false, None).unwrap();
    let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(64).unwrap()));
    let host = NetworkHost::new(audit, Arc::new(StderrEmergencyLog));
    let stop = AtomicBool::new(false);
    let logger = Logger::stderr("PyroWave PLAY fixture");
    let ctx = Context {
        hooks: Default::default(),
        pairing: &pairing,
        host: &host,
        logger: &logger,
        cancelled: &stop,
        stopping: &stop,
    };
    let bind = SocketAddr::from(([127, 0, 0, 1], 0));
    let mut grants = PluginNetworkGrants::default();
    grants.allow_rtsp(bind, [bind.ip()]);
    let server = host
        .plugin_network("PLAY fixture", grants)
        .serve_governed_rtsp(bind, &Purpose::new("Qualify capture").unwrap())
        .unwrap();
    let key = [0x43; 16];
    let mut wire = TcpStream::connect(server.local_addr()).unwrap();
    wire.write_all(
        &RtspSealer::new(&key, Direction::ClientToHost)
            .unwrap()
            .seal(b"PLAY / RTSP/1.0\r\nCSeq: 1\r\n\r\n")
            .unwrap(),
    )
    .unwrap();
    let snapshot = pairing.config.snapshot().unwrap();
    let settings = StreamSettings::read(Some(&snapshot.value), &logger, false);
    let mut config = Config {
        hdr_requested: true,
        ..pyrowave_test_config()
    };
    let rtx = std::env::var("VIBESHINE_TEST_RTX_HDR").as_deref() == Ok("1");
    if rtx {
        config.rtx_hdr = Some(streaming_host_sdk::encoder::RtxHdrSettings {
            enabled: true,
            ..Default::default()
        });
    }
    config.mode.fps = 116;
    if std::env::var("STREAMING_TEST_SIZE").as_deref() == Ok("3840x2160") {
        config.mode.width = 3840;
        config.mode.height = 2160;
    }
    if downscale {
        config.mode.width = 2560;
        config.mode.height = 1440;
        config.mode.fps = 157;
        config.hdr_requested = rtx;
    }
    let require_hdr = std::env::var("VIBESHINE_TEST_REQUIRE_HDR").as_deref() == Ok("1");
    let mut color_retry = CaptureColorRetry::default();
    assert!(
        server
            .serve_exchange(
                |_| Ok(Box::new(SharedEnvelope(Arc::new(Mutex::new(
                    Envelope::new(&key).unwrap()
                ))))),
                |_, _, request| {
                    let deadline = Instant::now() + PLAY_PREPARATION;
                    let mut prepared = prepare_play(&ctx, &request, deadline, |attempt| {
                        prepare(
                            &ctx,
                            (&key, 1),
                            config,
                            attempt,
                            (&settings, None),
                            &mut color_retry,
                            deadline,
                        )
                    })
                    .expect("no qualified capture within PLAY budget");
                    assert!(
                        prepared
                            .initial_units
                            .iter()
                            .any(|u| !u.bytes.is_empty() && u.pyrowave.is_some())
                    );
                    eprintln!(
                        "qualified first PyroWave picture: HDR={}, same-output SDR retry={}",
                        prepared.effective_hdr,
                        color_retry.sdr_source.is_some()
                    );
                    if downscale {
                        let mode = prepared.desktop.as_ref().unwrap().display.render;
                        assert_eq!(
                            (mode.width, mode.height, mode.refresh_millihz),
                            (3840, 2160, 157000)
                        );
                        let data = std::process::Command::new("kscreen-doctor")
                            .arg("-j")
                            .output()
                            .unwrap();
                        let json: serde_json::Value = serde_json::from_slice(&data.stdout).unwrap();
                        let out = json["outputs"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .find(|o| o["name"] == format!("Virtual-{connector}"))
                            .unwrap();
                        let mode = out["modes"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .find(|m| m["id"] == out["currentModeId"])
                            .unwrap();
                        eprintln!("compositor {mode}");
                        assert_eq!(mode["size"]["width"], 3840);
                        assert_eq!(mode["size"]["height"], 2160);
                        assert!((mode["refreshRate"].as_f64().unwrap() - 157.).abs() < 0.05);
                        eprintln!("Qualified 3840x2160 at 157 Hz for 2560x1440 PyroWave");
                    }
                    if let Some(settings) = config.rtx_hdr {
                        let expected = HdrState::enabled(settings.mastering_metadata());
                        assert!(!prepared.effective_hdr, "expected SDR capture");
                        assert_eq!(
                            prepared.launch_color(),
                            Some(crate::frame_limiter::proton::LaunchColor::Sdr10)
                        );
                        assert_eq!(prepared.control.hdr_desired, Some(expected));
                        assert!(!prepared.hdr_states.is_empty());
                        assert!(prepared.hdr_states.iter().all(|(_, _, s)| *s == expected));
                        eprintln!("qualified SDR capture, ten-bit launch and HDR output metadata");
                        if std::env::var("VIBESHINE_TEST_RTX_DRIFT").as_deref() == Ok("1") {
                            exercise_rtx_transitions(&ctx, &mut prepared, config);
                        }
                    } else if require_hdr {
                        assert!(prepared.effective_hdr, "the coded picture fell back to SDR");
                        assert!(color_retry.sdr_source.is_none(), "unexpected SDR retry");
                    }
                    Ok(RtspExchangeReply::Success(RtspResponse::ok()))
                }
            )
            .unwrap()
    );
    let mut response = Vec::new();
    wire.read_to_end(&mut response).unwrap();
    let reply = RtspOpener::new(&key, Direction::HostToClient)
        .unwrap()
        .open(&response)
        .unwrap();
    assert!(reply.plaintext.starts_with(b"RTSP/1.0 200 OK\r\n"));
}

/// Opt in only for a spare, session-owned virtual connector. Reproduce an
/// external manager setting PQ after the desktop has already been encoded.
fn exercise_rtx_transitions(ctx: &Context<'_>, prepared: &mut Prepared, mut config: Config) {
    use streaming_host_sdk::encoder::ControlResult;
    let desktop = prepared.desktop.as_ref().unwrap();
    let session = desktop.display.session.as_ref().unwrap().lock().unwrap();
    assert!(session.owns_sdr());
    let name = format!("Virtual-{}", desktop.display.source.connector);
    let capture = prepared.capture.as_ref().unwrap();
    let next = |pq: bool| {
        let limit = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(Instant::now() < limit, "timed out waiting for PQ={pq}");
            if let Some(frame) = capture
                .request_frame()
                .unwrap()
                .wait_timeout(limit.saturating_duration_since(Instant::now()))
                .unwrap()
                && if pq {
                    matches!(frame.color, FrameColor::Bt2020Pq(_))
                } else {
                    frame.color == FrameColor::Srgb
                }
            {
                return frame;
            }
        }
    };
    assert!(
        std::process::Command::new("/usr/bin/kscreen-doctor")
            .args([
                format!("output.{name}.wcg.enable"),
                format!("output.{name}.hdr.enable")
            ])
            .status()
            .unwrap()
            .success()
    );
    config.hdr_requested = false;
    let drift = next(true);
    assert!(!matching_frame(&drift, config));
    drop(drift);
    let start = Instant::now();
    session.request_sdr_repair();
    drop(session);
    let verified = next(false);
    assert!(matching_frame(&verified, config));
    drop(verified);
    eprintln!("verified SDR after external PQ in {:?}", start.elapsed());
    let mut settings = config.rtx_hdr.unwrap();
    for enabled in [true, false, true] {
        settings.enabled = enabled;
        assert_eq!(
            prepared
                .encoder
                .coded()
                .unwrap()
                .control(EncoderControl::SetRtxHdr(settings))
                .unwrap(),
            ControlResult::Applied
        );
        let units = qualify_capture_encoder(
            ctx,
            capture,
            prepared.encoder.coded().unwrap(),
            next(false),
            config,
            Instant::now() + Duration::from_secs(4),
            (&mut prepared.hdr_states, &mut prepared.video_traces),
        )
        .unwrap();
        assert!(
            units
                .iter()
                .any(|unit| !unit.bytes.is_empty() && unit.pyrowave.is_some())
        );
        assert_eq!(
            prepared.hdr_states.back().map(|s| s.2),
            prepared.control.hdr_desired
        );
        eprintln!("qualified PyroWave picture with TrueHDR={enabled}");
    }
}

#[test]
fn pyrowave_resolution_override_matches_wire_mode() {
    let wire = streaming_host_display_engine::Mode {
        width: 2560,
        height: 1440,
        refresh_millihz: 157000,
    };
    let rules = serde_json::json!([
        {"requested_resolution":"2560x1440","requested_fps":"120","final_resolution":"3200x1800"},
        {"requested_resolution":"2560x1440","requested_fps":"","final_resolution":"3840x2160"}
    ]);
    assert_eq!(pyrowave_render_size(&rules, wire), Some((3840, 2160)));
    assert_eq!(
        pyrowave_render_size(
            &rules,
            streaming_host_display_engine::Mode {
                width: 1920,
                ..wire
            }
        ),
        None
    );
    use streaming_host_encode_pyrowave::PyroWaveProvider as Provider;
    assert!(Provider::supports_dmabuf_size((3840, 2160), (2560, 1440)));
    assert!(!Provider::supports_dmabuf_size((3840, 2160), (2560, 1600)));
    assert!(!Provider::supports_dmabuf_size((1920, 1080), (2560, 1440)));
}
