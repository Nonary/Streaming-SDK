use super::*;
use vibeshine_sdk::encoder::{Chroma, FrameRate};
use vibeshine_sdk::lifecycle::ProviderScope;

#[cfg_attr(target_os = "android", ignore = "requires FFmpeg with libx264")]
#[test]
fn software_provider_lifecycle() {
    use vibeshine::stream_layers::VideoLayer;
    use vibeshine_sdk::{
        lifecycle::{
            CleanupResult,
            contract::{self, Fixture},
        },
        stream::{ProviderResult, VideoProvider},
    };

    struct Encoder {
        session: Box<dyn EncoderSession>,
        fixture: Fixture,
    }
    impl VideoProvider<EncoderFrame> for Encoder {
        type Output = AccessUnit;
        fn encode(
            &mut self,
            frame: EncoderFrame,
            decision: &mut vibeshine_sdk::outcome::Decision,
        ) -> ProviderResult<Option<AccessUnit>> {
            self.fixture.operate()?;
            assert!(matches!(
                self.session.submit(frame)?,
                SubmitResult::Accepted
            ));
            for _ in 0..100 {
                if let Some(unit) = self.session.poll()? {
                    *decision = vibeshine_sdk::outcome::Decision::fulfilled();
                    return Ok(Some(unit));
                }
                if matches!(self.session.drain()?, DrainResult::Complete) {
                    break;
                }
            }
            let output = self.session.poll()?;
            *decision = vibeshine_sdk::outcome::Decision::fulfilled();
            Ok(output)
        }
        fn cleanup(&mut self) -> CleanupResult {
            self.session.cleanup()?;
            self.fixture.cleanup()
        }
    }
    contract::verify(Duration::from_secs(1), |fixture| {
        let video = VideoLayer::start_with_context(fixture.logger(), move |ctx| {
            fixture.prepare_with_cleanup_hook(&ctx)?;
            let config = EncoderConfig::new(
                Codec::H264,
                128,
                96,
                FrameRate {
                    numerator: 60,
                    denominator: 1,
                },
                400_000,
                FrameKind::Cpu(PixelFormat::Rgba8),
            );
            let session =
                FfmpegProvider::for_backends(&["software"]).open("software", &config, &ctx)?;
            fixture.start()?;
            Ok(Encoder { session, fixture })
        })
        .map_err(|error| error.to_string())?;
        let unit = video
            .encode(EncoderFrame::Cpu(CpuFrame {
                width: 128,
                height: 96,
                format: PixelFormat::Rgba8,
                sequence: 41,
                timestamp_ns: 1234,
                color: None,
                bytes: vec![0; 128 * 96 * 4],
                planes: vec![vibeshine_sdk::encoder::CpuPlane {
                    offset: 0,
                    stride: 128 * 4,
                }],
            }))
            .and_then(|pending| pending.wait())
            .map_err(|error| error.to_string())?
            .expect("software output");
        assert_eq!((unit.sequence, unit.timestamp_ns), (41, 1234));
        assert!(!unit.bytes.is_empty() && unit.keyframe);
        Ok(())
    });
}

#[test]
fn qualification_waits_for_drained_output_and_preserves_inconclusive_evidence() {
    let scope = ProviderScope::new(Logger::new(|_| Ok(())));
    let context = scope.context();
    let future = Instant::now() + Duration::from_secs(2);
    let mut states = [State::Busy, State::Busy, State::Ready(())].into_iter();
    assert!(drain_probe(&context, future, || Ok(states.next().unwrap())).unwrap());
    assert!(!drain_probe(&context, future, || Ok(State::End)).unwrap());
    let expired =
        drain_probe(&context, Instant::now(), || panic!("expired probe polled")).unwrap_err();
    assert_eq!(expired.kind(), EncoderErrorKind::Interrupted);
    let cancelled = drain_probe(&context, future, || {
        scope.stop_handle().cancel();
        Ok(State::End)
    })
    .unwrap_err();
    assert_eq!(cancelled.kind(), EncoderErrorKind::Interrupted);
}

#[cfg(feature = "software-av1")]
#[test]
fn software_av1_retirement_reaches_eof_after_probe_or_without_input() {
    if !ffi::has(c"libsvtav1") {
        return;
    }
    let scope = ProviderScope::new(Logger::stderr("svt-retirement-test"));
    let config = EncoderConfig::new(
        Codec::Av1,
        320,
        240,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        4_000_000,
        FrameKind::Cpu(PixelFormat::Bgra8),
    );
    let context = scope.context();

    for try_probe in [false, true] {
        let mut session = Session::open(Backend::Software, &config, &context).unwrap();
        if try_probe {
            session.probe(&context).unwrap();
        }
        let native = session.native().unwrap();
        native.retire_svt().unwrap();
        assert!(matches!(native.poll().unwrap(), State::End));
        session.cleanup().unwrap();
    }
}

#[test]
fn provider_deferred_work_is_due_below_lookahead() {
    assert!(output_due_state(1, 127, false, true));
    assert!(!output_due_state(1, 127, false, false));
    assert!(output_due_state(0, 127, true, false));
}

#[test]
#[ignore = "requires the selected Linux FFmpeg hardware encoder and a DRM render device"]
#[cfg(all(target_os = "linux", any(vibeshine_ffmpeg_cuda, vibeshine_ffmpeg_dma)))]
fn qualify_linux_ffmpeg_dmabuf_probe() {
    let candidate = std::env::var("VIBESHINE_FFMPEG_QUALIFY").expect("select a FFmpeg backend");
    let (codec, depth, color) = match std::env::var("VIBESHINE_FFMPEG_QUALIFY_CODEC")
        .as_deref()
        .unwrap_or("h264")
    {
        "h264" => (Codec::H264, BitDepth::Eight, ColorSpace::Bt709),
        "hevc" => (Codec::Hevc, BitDepth::Ten, ColorSpace::Bt2020Pq),
        "av1" => (Codec::Av1, BitDepth::Ten, ColorSpace::Bt2020Pq),
        _ => panic!("codec must be h264, hevc or av1"),
    };
    let mut config = EncoderConfig::new(
        codec,
        640,
        360,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        6_000_000,
        FrameKind::DmaBuf,
    );
    config.adapter = std::env::var("VIBESHINE_FFMPEG_ADAPTER").ok();
    config.bit_depth = depth;
    config.color.space = color;
    let mut scope = ProviderScope::new(Logger::stderr("ffmpeg-linux-dmabuf-probe"));
    FfmpegProvider::default()
        .probe(&candidate, &config, &scope.context())
        .unwrap();
    scope.finish();
}

#[test]
#[cfg(target_os = "linux")]
fn software_dmabuf_probe_does_not_qualify_cpu_pixels_as_capture_input() {
    let provider = FfmpegProvider::for_backends(&["software"]);
    let scope = ProviderScope::new(Logger::stderr("ffmpeg-software-dmabuf-probe"));
    let mut config = EncoderConfig::new(
        Codec::H264,
        128,
        96,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        2_000_000,
        FrameKind::Cpu(PixelFormat::Rgba8),
    );
    config.adapter = Some("/dev/dri/renderD4294967295".into());
    // The encoder itself can encode the CPU sample, but the selected render
    // device cannot provide a DMA-BUF lease for the requested capture route.
    provider
        .probe("software", &config, &scope.context())
        .unwrap();
    config.input = FrameKind::DmaBuf;
    let error = provider
        .probe("software", &config, &scope.context())
        .unwrap_err();
    assert_eq!(error.kind(), EncoderErrorKind::Interrupted);
}

#[test]
#[cfg(target_os = "linux")]
fn calibrated_dmabuf_does_not_skip_the_gamma_conversion() {
    use std::fs::File;
    use vibeshine_sdk::stream::dmabuf::{
        DmaBufFrame, DmaBufPlane, FrameColor, GammaLut, GammaLutSource,
    };

    let scope = ProviderScope::new(Logger::stderr("ffmpeg-gamma-readback-test"));
    let mut config = EncoderConfig::new(
        Codec::H264,
        128,
        96,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        2_000_000,
        FrameKind::DmaBuf,
    );
    config.adapter = Some("/dev/dri/renderD4294967295".into());
    let mut session = Session::open(Backend::Software, &config, &scope.context()).unwrap();
    let frame = DmaBufFrame {
        width: 128,
        height: 96,
        fourcc: u32::from_le_bytes(*b"XR24"),
        modifier: 0,
        sequence: 0,
        timestamp_ns: 0,
        color: FrameColor::Srgb,
        gamma_lut: GammaLut::new(
            GammaLutSource {
                drm_card: 0,
                crtc_id: 1,
                blob_id: 1,
            },
            vec![[0; 3], [u16::MAX; 3]],
        ),
        planes: vec![DmaBufPlane {
            dma_buf: File::open("/dev/null").unwrap().into(),
            acquire_fence: None,
            pitch: 128 * 4,
            offset: 0,
        }],
    };

    // Without an EGL render device the calibrated conversion must fail,
    // not take the raw CPU readback shortcut and silently omit the LUT.
    let mut decision = Decision::default();
    assert!(session.read_dma_buf(&frame, None, &mut decision).is_err());
    assert!(session.gpu_readback_fallback.is_none());

    // The Vulkan direct converter cannot apply a LUT either. A direct-only
    // qualification must decline the frame rather than lose calibration.
    session.backend = Backend::Vulkan;
    let error = session
        .submit_dma_buf(&frame, None, true, &mut decision, Session::read_dma_buf)
        .err()
        .unwrap();
    assert_eq!(error.kind(), EncoderErrorKind::Unsupported);
    assert_eq!(
        error.requirement(),
        Some("Preserve the supplied capture calibration")
    );
}

#[test]
#[ignore = "requires a native FreeBSD Vulkan Video encode device with PRIME import and GBM"]
#[cfg(all(target_os = "freebsd", vibeshine_ffmpeg_vulkan_dma))]
fn qualify_freebsd_vulkan_dmabuf() {
    qualify_freebsd_dmabuf("vulkan");
}

#[test]
#[ignore = "requires a native FreeBSD VA-API encode device with PRIME import, VPP, and GBM"]
#[cfg(all(target_os = "freebsd", vibeshine_ffmpeg_vaapi_dma))]
fn qualify_freebsd_vaapi_dmabuf() {
    qualify_freebsd_dmabuf("vaapi");
}

#[cfg(all(target_os = "freebsd", vibeshine_ffmpeg_dma))]
fn qualify_freebsd_dmabuf(candidate: &str) {
    let adapter = std::env::var("VIBESHINE_FFMPEG_ADAPTER").expect("select a render node");
    let provider = FfmpegProvider::default();
    for (codec, depth, space) in [
        (Codec::H264, BitDepth::Eight, ColorSpace::Bt709),
        (Codec::Hevc, BitDepth::Ten, ColorSpace::Bt2020Pq),
    ] {
        let mut config = EncoderConfig::new(
            codec,
            320,
            180,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            2_000_000,
            FrameKind::DmaBuf,
        );
        config.adapter = Some(adapter.clone());
        config.bit_depth = depth;
        config.color.space = space;
        let mut scope = ProviderScope::new(Logger::stderr("ffmpeg-freebsd-dmabuf-test"));
        // Probe the real owned GBM lease, GPU conversion, and independent decode
        // in its exact negotiated depth/color on the selected render device.
        provider
            .probe(candidate, &config, &scope.context())
            .unwrap();
        scope.finish();
    }
}

#[test]
#[cfg(all(target_os = "freebsd", vibeshine_ffmpeg_vulkan_dma))]
fn freebsd_vulkan_dmabuf_probe_rejects_missing_render_node() {
    freebsd_dmabuf_probe_rejects_missing_render_node("vulkan");
}

#[test]
#[cfg(all(target_os = "freebsd", vibeshine_ffmpeg_vaapi_dma))]
fn freebsd_vaapi_dmabuf_probe_rejects_missing_render_node() {
    freebsd_dmabuf_probe_rejects_missing_render_node("vaapi");
}

#[cfg(all(target_os = "freebsd", vibeshine_ffmpeg_dma))]
fn freebsd_dmabuf_probe_rejects_missing_render_node(candidate: &str) {
    let mut config = EncoderConfig::new(
        Codec::H264,
        320,
        180,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        2_000_000,
        FrameKind::DmaBuf,
    );
    let scope = ProviderScope::new(Logger::stderr("ffmpeg-freebsd-dmabuf-test"));
    let provider = FfmpegProvider::default();
    let unselected = provider
        .probe(candidate, &config, &scope.context())
        .unwrap_err();
    assert_eq!(unselected.kind(), EncoderErrorKind::Unsupported);
    assert!(unselected.reason().contains("explicit DRM render node"));

    config.adapter = Some("/dev/dri/card0".into());
    let non_render = provider
        .probe(candidate, &config, &scope.context())
        .unwrap_err();
    assert_eq!(non_render.kind(), EncoderErrorKind::InvalidInput);

    let missing = "/dev/dri/renderD4294967295";
    assert!(!std::path::Path::new(missing).exists());
    config.adapter = Some(missing.into());
    let failure = provider
        .probe(candidate, &config, &scope.context())
        .unwrap_err();
    assert_eq!(failure.kind(), EncoderErrorKind::Unavailable);
}

#[test]
#[cfg(target_os = "linux")]
fn capture_fence_failure_keeps_ffmpeg_frame_unread_and_probe_inconclusive() {
    use std::{fs::File, io::Write, os::fd::AsRawFd};
    use vibeshine_sdk::stream::dmabuf::{DmaBufFrame, DmaBufPlane, FrameColor};

    let scope = ProviderScope::new(Logger::stderr("ffmpeg-fence-test"));
    let config = EncoderConfig::new(
        Codec::H264,
        128,
        96,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        2_000_000,
        FrameKind::DmaBuf,
    );
    let mut session = Session::open(Backend::Software, &config, &scope.context()).unwrap();
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(&[1]).unwrap(); // readable, but not a Linux sync-file
    let fence_fd = reader.as_raw_fd();
    let frame = DmaBufFrame {
        width: 128,
        height: 96,
        fourcc: u32::from_le_bytes(*b"XR24"),
        modifier: 0,
        sequence: 42,
        timestamp_ns: 99,
        color: FrameColor::Srgb,
        gamma_lut: None,
        planes: vec![DmaBufPlane {
            dma_buf: File::open("/dev/null").unwrap().into(),
            acquire_fence: Some(reader.into()),
            pitch: 128 * 4,
            offset: 0,
        }],
    };
    let mut decision = Decision::default();
    let SubmitResult::Busy(EncoderFrame::DmaBuf(frame)) = session
        .submit_reported(EncoderFrame::DmaBuf(frame), &mut decision)
        .expect("an unusable frame is a local bounded retry")
    else {
        panic!("the encoder must return the unread frame");
    };
    assert_eq!((frame.sequence, frame.timestamp_ns), (42, 99));
    assert_eq!(
        frame.planes[0].acquire_fence.as_ref().unwrap().as_raw_fd(),
        fence_fd
    );
    assert_eq!(session.next_pts, 0);
    let explanation = decision.explanation().unwrap();
    assert_eq!(explanation.action, FailureAction::Degrade);
    assert_eq!(explanation.operation, "encoder.acquire_fence");
    assert!(explanation.outcome.contains("unread"));
    let mut frame = Some(frame);
    let error = session
        .probe_input_frames(&scope.context(), |_| {
            Ok(EncoderFrame::DmaBuf(frame.take().unwrap()))
        })
        .unwrap_err();
    assert_eq!(error.kind(), EncoderErrorKind::Interrupted);
}

#[test]
#[cfg(target_os = "linux")]
fn staged_dma_buf_conversion_carries_the_fallback_on_each_affected_frame() {
    use std::fs::File;
    use vibeshine_sdk::logging::Diagnostic;
    use vibeshine_sdk::stream::dmabuf::{DmaBufFrame, DmaBufPlane, FrameColor};

    let (send, warnings) = std::sync::mpsc::channel();
    let logger = Logger::with_diagnostics(move |event| {
        if let Diagnostic::Warning(warning) = event {
            send.send(warning.clone()).unwrap();
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    });
    let scope = ProviderScope::new(logger.clone());
    let config = EncoderConfig::new(
        Codec::H264,
        128,
        96,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        2_000_000,
        FrameKind::DmaBuf,
    );
    // Keep a working codec while exercising the runtime path that cannot
    // use the preferred DMA-BUF converter. No GPU is required for readback.
    let mut session = Session::open(Backend::Software, &config, &scope.context()).unwrap();
    session.backend = Backend::Nvenc;
    let mut first_warning = None;
    for sequence in 1..=3 {
        if sequence == 3 {
            session.backend = Backend::Software;
        }
        let frame = DmaBufFrame {
            width: 128,
            height: 96,
            fourcc: u32::from_le_bytes(*b"XR24"),
            modifier: 0,
            sequence,
            timestamp_ns: sequence * 100,
            color: FrameColor::Srgb,
            gamma_lut: None,
            planes: vec![DmaBufPlane {
                dma_buf: File::open("/dev/null").unwrap().into(),
                acquire_fence: None,
                pitch: 128 * 4,
                offset: 0,
            }],
        };
        session.control(EncoderControl::RequestKeyframe).unwrap();
        let mut decision = Decision::default();
        let output = session
            .submit_dma_buf(
                &frame,
                Some(config.color),
                false,
                &mut decision,
                |_, frame, color, _| {
                    let mut pixels = input::probe_picture(
                        frame.width,
                        frame.height,
                        PixelFormat::Rgba8,
                        color.unwrap(),
                    )?;
                    pixels.sequence = frame.sequence;
                    pixels.timestamp_ns = frame.timestamp_ns;
                    Ok(pixels)
                },
            )
            .unwrap();
        assert!(matches!(output, State::Ready(())));
        assert!(matches!(
            session.accept(sequence, frame.timestamp_ns, PictureHdr::default()),
            SubmitResult::Accepted
        ));
        let output = session.poll().unwrap().unwrap();
        assert_eq!(output.sequence, sequence);
        assert!(session.native().unwrap().decodes(&output.bytes));
        if sequence == 3 {
            assert_eq!(decision, Decision::default());
        } else {
            let explanation = decision.explanation().unwrap();
            assert_eq!(explanation.action, FailureAction::UseFallback);
            assert!(explanation.outcome.contains("staged capture path"));
            let first = first_warning.get_or_insert_with(|| warnings.try_recv().unwrap());
            assert_eq!(explanation, first);
        }
    }
    assert!(warnings.try_recv().is_err());
}

#[cfg_attr(target_os = "android", ignore = "requires FFmpeg with libx264")]
#[test]
fn invalidation_fallback_reports_the_keyframe_it_requests() {
    let logger = Logger::new(|_| Err(std::io::ErrorKind::BrokenPipe.into()));
    let scope = ProviderScope::new(logger.clone());
    let config = EncoderConfig::new(
        Codec::H264,
        128,
        96,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        2_000_000,
        FrameKind::Cpu(PixelFormat::Rgba8),
    );
    let mut session = Session::open(Backend::Software, &config, &scope.context()).unwrap();
    let input = |sequence| {
        let mut frame = input::probe_picture(128, 96, PixelFormat::Rgba8, config.color).unwrap();
        frame.sequence = sequence;
        frame.timestamp_ns = sequence * 100;
        EncoderFrame::Cpu(frame)
    };
    session.submit(input(1)).unwrap();
    assert!(session.poll().unwrap().unwrap().keyframe);
    session.submit(input(2)).unwrap();
    assert!(!session.poll().unwrap().unwrap().keyframe);

    let mut decision = Decision::default();
    assert_eq!(
        session
            .control_reported(
                EncoderControl::InvalidateReferences { first: 2, last: 2 },
                &logger,
                &mut decision,
            )
            .unwrap(),
        ControlResult::Unsupported
    );
    let explanation = decision.explanation().unwrap();
    assert_eq!(explanation.action, FailureAction::UseFallback);
    assert!(explanation.outcome.contains("keyframe"));
    session.submit(input(3)).unwrap();
    let output = session.poll().unwrap().unwrap();
    assert!(output.keyframe);
    assert!(session.native().unwrap().decodes(&output.bytes));
}

#[test]
#[cfg(target_os = "linux")]
fn linux_dmabuf_rejects_a_readable_non_sync_file() {
    use std::{fs::File, io::Write};
    use vibeshine_sdk::stream::dmabuf::{DmaBufFrame, DmaBufPlane, FrameColor};

    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(&[1]).unwrap();
    let frame = DmaBufFrame {
        width: 2,
        height: 2,
        fourcc: u32::from_le_bytes(*b"XR24"),
        modifier: 0,
        sequence: 0,
        timestamp_ns: 0,
        color: FrameColor::Srgb,
        gamma_lut: None,
        planes: vec![DmaBufPlane {
            dma_buf: File::open("/dev/null").unwrap().into(),
            acquire_fence: Some(reader.into()),
            pitch: 8,
            offset: 0,
        }],
    };
    assert_eq!(
        input::wait_fences(&frame).unwrap_err().kind(),
        EncoderErrorKind::Failed
    );
}

#[test]
#[cfg(all(target_os = "freebsd", vibeshine_ffmpeg_dma))]
fn freebsd_dmabuf_requires_a_successful_native_acquire_sync_file() {
    use std::{fs::File, io::Write, os::unix::net::UnixStream};
    use vibeshine_sdk::stream::dmabuf::{DmaBufFrame, DmaBufPlane, FrameColor};

    let mut frame = DmaBufFrame {
        width: 2,
        height: 2,
        fourcc: u32::from_le_bytes(*b"XR24"),
        modifier: 0,
        sequence: 0,
        timestamp_ns: 0,
        color: FrameColor::Srgb,
        gamma_lut: None,
        planes: vec![DmaBufPlane {
            dma_buf: File::open("/dev/null").unwrap().into(),
            acquire_fence: None,
            pitch: 8,
            offset: 0,
        }],
    };
    assert_eq!(
        input::wait_fences(&frame).unwrap_err().kind(),
        EncoderErrorKind::InvalidInput
    );
    let (reader, mut writer) = UnixStream::pair().unwrap();
    writer.write_all(&[1]).unwrap();
    frame.planes[0].acquire_fence = Some(reader.into());
    assert_eq!(
        input::wait_fences(&frame).unwrap_err().kind(),
        EncoderErrorKind::InvalidInput
    );
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn ffmpeg_nvenc_platform_name_and_filter_preserve_legacy_lookup() {
    let legacy = FfmpegProvider::for_backends(&["nvenc_legacy"]);
    let canonical = FfmpegProvider::for_backends(&["nvenc"]);
    let software = FfmpegProvider::for_backends(&["software"]);

    assert!(matches!(legacy.backend("nvenc_legacy"), Ok(Backend::Nvenc)));
    assert!(software.backend("nvenc_legacy").is_err());
    assert!(software.backend("nvenc").is_err());
    if cfg!(target_os = "freebsd") {
        assert_eq!(Backend::Nvenc.id(), "nvenc");
        assert!(matches!(legacy.backend("nvenc"), Ok(Backend::Nvenc)));
        assert!(matches!(canonical.backend("nvenc"), Ok(Backend::Nvenc)));
        assert!(matches!(
            canonical.backend("nvenc_legacy"),
            Ok(Backend::Nvenc)
        ));
    } else {
        assert_eq!(Backend::Nvenc.id(), "nvenc_legacy");
        assert!(legacy.backend("nvenc").is_err());
        assert!(canonical.backend("nvenc_legacy").is_err());
    }
}

#[cfg_attr(
    target_os = "android",
    ignore = "requires FFmpeg with libx264 and libx265"
)]
#[test]
fn software_encoder_catalog_and_exact_round_trip() {
    let provider = FfmpegProvider::for_backends(&["software"]);
    let candidates = provider.enumerate().unwrap();
    let candidate = candidates
        .iter()
        .find(|candidate| candidate.id == "software")
        .expect("qualification requires FFmpeg with x264 or x265");
    let scope = ProviderScope::new(Logger::stderr("encoder-test"));
    let context = scope.context();
    for codec in [Codec::H264, Codec::Hevc] {
        assert!(candidate.codecs.contains(&codec));
        for (depth, chroma) in [
            (BitDepth::Eight, Chroma::Yuv420),
            (BitDepth::Ten, Chroma::Yuv444),
        ] {
            let mut config = EncoderConfig::new(
                codec,
                128,
                96,
                FrameRate {
                    numerator: 60000,
                    denominator: 1001,
                },
                2_000_000,
                FrameKind::Cpu(PixelFormat::Rgba8),
            );
            config.bit_depth = depth;
            config.chroma = chroma;
            provider.probe("software", &config, &context).unwrap();
            let mut session = Session::open(Backend::Software, &config, &context).unwrap();
            for (sequence, timestamp_ns) in [(71, 1000), (98, 17683)] {
                assert!(matches!(
                    session.control(EncoderControl::RequestKeyframe).unwrap(),
                    ControlResult::Applied
                ));
                let mut frame =
                    input::probe_picture(128, 96, PixelFormat::Rgba8, ffi::default_source())
                        .unwrap();
                frame.sequence = sequence;
                frame.timestamp_ns = timestamp_ns;
                assert!(matches!(
                    session.submit(EncoderFrame::Cpu(frame)).unwrap(),
                    SubmitResult::Accepted
                ));
                let access_unit = session
                    .poll()
                    .unwrap()
                    .expect("zerolatency codec should emit after submission");
                assert_eq!(
                    (access_unit.sequence, access_unit.timestamp_ns),
                    (sequence, timestamp_ns)
                );
                assert!(access_unit.keyframe);
                assert!(session.native().unwrap().decodes(&access_unit.bytes));
            }
            assert!(matches!(session.drain().unwrap(), DrainResult::Complete));
            session.cleanup().unwrap();
        }
    }
}

#[cfg_attr(target_os = "android", ignore = "requires FFmpeg with libx264")]
#[test]
fn software_backpressure_keeps_prepared_frames_and_returns_unconsumed_input() {
    let scope = ProviderScope::new(Logger::stderr("encoder-backpressure-test"));
    let config = EncoderConfig::new(
        Codec::H264,
        128,
        96,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        2_000_000,
        FrameKind::Cpu(PixelFormat::Rgba8),
    );
    let picture = |index: usize| {
        let mut frame = input::probe_picture(
            config.width,
            config.height,
            PixelFormat::Rgba8,
            ffi::default_source(),
        )
        .unwrap();
        frame.sequence = 41 + index as u64 * 7;
        frame.timestamp_ns = 200_000 + index as u64 * 16_666_667;
        for (pixel_index, pixel) in frame.bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = pixel_index % config.width as usize;
            let y = pixel_index / config.width as usize;
            let luma = if (x / 16 + y / 16 + index).is_multiple_of(2) {
                0xff
            } else {
                0
            };
            *pixel = [luma, luma, luma, 0xff];
        }
        frame
    };

    for retry_with_poll in [false, true] {
        let mut session = Session::open(Backend::Software, &config, &scope.context()).unwrap();
        let mut accepted = Vec::new();
        for index in 0..MAX_IN_FLIGHT {
            let frame = picture(index);
            accepted.push((frame.sequence, frame.timestamp_ns));
            assert!(matches!(
                session.submit(EncoderFrame::Cpu(frame)).unwrap(),
                SubmitResult::Accepted
            ));
            if session.native().unwrap().has_deferred() {
                break;
            }
        }
        assert!(
            session.native().unwrap().has_deferred(),
            "expected real libavcodec backpressure"
        );
        assert!(
            accepted.len() < MAX_IN_FLIGHT,
            "the SDK cap prevented exercising native backpressure"
        );
        if retry_with_poll {
            // Arrange a lookahead threshold equal to the accepted count. The
            // production readiness path should be due only because the
            // native codec owns a deferred frame, then clear once it has
            // submitted that frame and no output remains above lookahead.
            session.output_lookahead = accepted.len();
            assert_eq!(session.pending.len(), session.output_lookahead);
            assert!(session.output_due().unwrap());
        }

        let blocked = picture(accepted.len());
        let identity = (blocked.sequence, blocked.timestamp_ns);
        let bytes = blocked.bytes.clone();
        let original_buffer = blocked.bytes.as_ptr();
        let original_planes = blocked.planes.as_ptr();
        let SubmitResult::Busy(EncoderFrame::Cpu(returned)) =
            session.submit(EncoderFrame::Cpu(blocked)).unwrap()
        else {
            panic!("a full deferred slot must return the next frame to its caller");
        };
        assert_eq!((returned.sequence, returned.timestamp_ns), identity);
        assert_eq!(
            (returned.width, returned.height),
            (config.width, config.height)
        );
        assert_eq!(returned.format, PixelFormat::Rgba8);
        assert_eq!(returned.color, Some(ffi::default_source()));
        assert_eq!(returned.planes.as_ptr(), original_planes);
        assert_eq!(returned.bytes.as_ptr(), original_buffer);
        assert_eq!(returned.bytes, bytes);
        assert!(session.native().unwrap().has_deferred());

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut output = Vec::new();
        if retry_with_poll {
            while session.native().unwrap().has_deferred() {
                assert!(
                    Instant::now() < deadline,
                    "polling did not submit the deferred input"
                );
                if let Some(unit) = session.poll().unwrap() {
                    output.push(unit);
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            assert!(!session.output_due().unwrap());
            assert!(matches!(
                session.submit(EncoderFrame::Cpu(returned)).unwrap(),
                SubmitResult::Accepted
            ));
            accepted.push(identity);
        }
        loop {
            assert!(Instant::now() < deadline, "draining did not complete");
            match session.drain().unwrap() {
                DrainResult::Output(unit) => output.push(unit),
                DrainResult::Pending => std::thread::sleep(Duration::from_millis(1)),
                DrainResult::Complete => break,
            }
        }
        let delivered = output
            .iter()
            .map(|unit| (unit.sequence, unit.timestamp_ns))
            .collect::<Vec<_>>();
        assert_eq!(delivered, accepted);
        assert!(output.iter().all(|unit| !unit.bytes.is_empty()));
        assert!(session.native().unwrap().decodes(&output[0].bytes));
        assert!(session.poll().unwrap().is_none());
        assert!(matches!(session.drain().unwrap(), DrainResult::Complete));
        session.cleanup().unwrap();
    }
}

#[cfg_attr(target_os = "android", ignore = "requires FFmpeg with libx264")]
#[test]
fn software_refuses_incompatible_transfer() {
    let context = ProviderScope::new(Logger::stderr("encoder-test"));
    let config = EncoderConfig::new(
        Codec::H264,
        128,
        96,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        2_000_000,
        FrameKind::Cpu(PixelFormat::Rgba8),
    );
    let mut session = Session::open(Backend::Software, &config, &context.context()).unwrap();
    let hdr = ColorInfo {
        space: ColorSpace::Bt2020Pq,
        ..ffi::default_source()
    };
    let frame = input::probe_picture(128, 96, PixelFormat::Rgba8, hdr).unwrap();
    let error = session.submit(EncoderFrame::Cpu(frame)).unwrap_err();
    assert_eq!(error.kind(), EncoderErrorKind::Unsupported);
    assert!(error.requirement().is_some());
}

#[cfg_attr(target_os = "android", ignore = "requires FFmpeg with libx264")]
#[test]
fn independent_h264_probe_rejects_a_truncated_slice() {
    let scope = ProviderScope::new(Logger::stderr("ffmpeg-truncated-keyframe-test"));
    let config = EncoderConfig::new(
        Codec::H264,
        128,
        96,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        2_000_000,
        FrameKind::Cpu(PixelFormat::Rgba8),
    );
    let mut session = Session::open(Backend::Software, &config, &scope.context()).unwrap();
    let frame = input::probe_picture(128, 96, PixelFormat::Rgba8, ffi::default_source()).unwrap();
    assert!(matches!(
        session.submit(EncoderFrame::Cpu(frame)).unwrap(),
        SubmitResult::Accepted
    ));
    let unit = session
        .poll()
        .unwrap()
        .expect("the software encoder emitted a keyframe");
    assert!(unit.keyframe && session.native().unwrap().decodes(&unit.bytes));

    let slice = crate::annex_b::annex_b_units(&unit.bytes)
        .find(|range| range.len() >= 16 && unit.bytes[range.start] & 0x1f == 5)
        .expect("the keyframe contains an IDR slice with payload");
    let incomplete = &unit.bytes[..slice.start + slice.len() / 2];
    assert!(!session.native().unwrap().decodes(incomplete));
}

#[test]
fn mediacodec_discovery_requires_local_encoder_bindings_on_android() {
    let provider = FfmpegProvider::for_backends(&["mediacodec"]);
    let candidates = provider.enumerate().unwrap();
    if !cfg!(target_os = "android") {
        assert!(candidates.is_empty());
        assert!(provider.backend("mediacodec").is_err());
        return;
    }
    let codecs = [
        (Codec::H264, c"h264_mediacodec"),
        (Codec::Hevc, c"hevc_mediacodec"),
        (Codec::Av1, c"av1_mediacodec"),
    ]
    .into_iter()
    .filter_map(|(codec, name)| ffi::has(name).then_some(codec))
    .collect::<Vec<_>>();
    if codecs.is_empty() {
        assert!(candidates.is_empty());
    } else {
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id, "mediacodec");
        assert_eq!(candidates[0].codecs, codecs);
    }
}

#[cfg(target_os = "android")]
#[test]
fn mediacodec_reports_an_unavailable_binder_without_entering_the_ndk() {
    if std::path::Path::new("/dev/binder").exists() {
        return;
    }
    let mut scope = ProviderScope::new(Logger::new(|_| Err(std::io::Error::other("no sink"))));
    let provider = FfmpegProvider::for_backends(&["mediacodec"]);
    let config = EncoderConfig::new(
        Codec::H264,
        1920,
        1080,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        8_000_000,
        FrameKind::Cpu(PixelFormat::Rgba8),
    );
    for result in [
        provider.probe("mediacodec", &config, &scope.context()),
        provider
            .open("mediacodec", &config, &scope.context())
            .map(|_| ()),
    ] {
        let error = result.unwrap_err();
        assert_eq!(error.kind(), EncoderErrorKind::Unavailable);
        assert!(error.reason().contains("Binder"));
    }
    scope.finish();
}

#[cfg(target_os = "android")]
#[test]
#[ignore = "requires a device with an H.264 MediaCodec encoder and an FFmpeg H.264 decoder"]
fn mediacodec_h264_probe_and_recovery_controls() {
    use vibeshine_sdk::encoder::check_control_reply;
    let mut scope = ProviderScope::new(Logger::stderr("mediacodec-test"));
    let provider = FfmpegProvider::for_backends(&["mediacodec"]);
    let config = EncoderConfig::new(
        Codec::H264,
        1280,
        720,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        6_000_000,
        FrameKind::Cpu(PixelFormat::Rgba8),
    );
    // The provider submits its own generated pictures and independently
    // decodes the first keyframe with the negotiated dimensions and color.
    provider
        .probe("mediacodec", &config, &scope.context())
        .unwrap();
    scope.finish();

    let mut scope = ProviderScope::new(Logger::new(|_| Err(std::io::Error::other("no sink"))));
    let context = scope.context();
    let mut encoder = provider.open("mediacodec", &config, &context).unwrap();
    for control in [
        EncoderControl::RequestKeyframe,
        EncoderControl::InvalidateReferences { first: 0, last: 2 },
    ] {
        let mut decision = Decision::default();
        let reply = encoder.control_reported(control, context.logger(), &mut decision);
        assert_eq!(
            check_control_reply(reply, &mut decision, context.logger()).unwrap(),
            ControlResult::Reopen
        );
        assert!(decision.explanation().is_some());
    }
    encoder.cleanup().unwrap();
    scope.finish();
}

#[test]
fn videotoolbox_uses_the_registered_hardware_pixel_format() {
    let config = EncoderConfig::new(
        Codec::H264,
        128,
        96,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        2_000_000,
        FrameKind::Cpu(PixelFormat::Nv12),
    );
    let setup = Backend::VideoToolbox.setup(&config, false).unwrap();
    assert_eq!(setup.device_type, Some(c"videotoolbox"));
    assert_eq!(setup.hardware_format, Some(c"videotoolbox_vld"));
}

#[cfg_attr(target_os = "android", ignore = "requires FFmpeg with libx264")]
#[test]
fn the_rtx_hdr_warning_is_limited_to_input_that_needs_conversion() {
    use vibeshine_sdk::encoder::TuningValue;
    use vibeshine_sdk::logging::{Diagnostic, FailureAction};

    let (send, warnings) = std::sync::mpsc::channel();
    let logger = Logger::with_diagnostics(move |event| {
        if let Diagnostic::Warning(warning) = event {
            send.send(warning.clone()).unwrap();
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    });
    let scope = ProviderScope::new(logger);
    let mut config = EncoderConfig::new(
        Codec::Hevc,
        128,
        96,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        2_000_000,
        FrameKind::Cpu(PixelFormat::P010),
    );
    config.color.space = ColorSpace::Bt2020Pq;
    config.bit_depth = BitDepth::Ten;
    config
        .tuning
        .insert("rtx_hdr_active".into(), TuningValue::Bool(true));
    let mut encoder = Session::open(Backend::Software, &config, &scope.context()).unwrap();

    let converted = input::probe_picture(128, 96, PixelFormat::P010, config.color).unwrap();
    assert!(matches!(
        encoder.submit(EncoderFrame::Cpu(converted)).unwrap(),
        SubmitResult::Accepted
    ));
    let output = encoder.poll().unwrap().unwrap();
    assert!(encoder.native().unwrap().decodes(&output.bytes));
    assert!(warnings.try_recv().is_err());

    for _ in 0..2 {
        let sdr = input::probe_picture(128, 96, PixelFormat::P010, ffi::default_source()).unwrap();
        let mut decision = Decision::default();
        let error = encoder
            .submit_reported(EncoderFrame::Cpu(sdr), &mut decision)
            .unwrap_err();
        assert_eq!(error.requirement(), Some(RTX_HDR_SOURCE_REQUIREMENT));
        decision.check_result(false).unwrap();
        let explanation = decision.explanation().unwrap();
        assert_eq!(explanation.operation, "encoder.submit");
        assert!(explanation.reason.contains(RTX_HDR_SOURCE_REQUIREMENT));
        assert!(explanation.outcome.contains("HDR capture source"));
    }
    let warning = warnings.try_recv().unwrap();
    assert_eq!(warning.action, FailureAction::FailOperation);
    assert!(warning.outcome.contains("HDR capture source"));
    assert!(warnings.try_recv().is_err());

    let converted = input::probe_picture(128, 96, PixelFormat::P010, config.color).unwrap();
    let mut decision = Decision::default();
    assert!(matches!(
        encoder
            .submit_reported(EncoderFrame::Cpu(converted), &mut decision)
            .unwrap(),
        SubmitResult::Accepted
    ));
    assert_eq!(decision, Decision::fulfilled());
    assert!(encoder.poll().unwrap().is_some());
}

#[test]
fn legacy_nvenc_preserves_profile_and_entropy_mode() {
    use vibeshine_sdk::encoder::TuningValue;

    let mut config = EncoderConfig::new(
        Codec::H264,
        128,
        96,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        2_000_000,
        FrameKind::Cpu(PixelFormat::Nv12),
    );
    let setup = Backend::Nvenc.setup(&config, false).unwrap();
    assert_eq!(setup.options["profile"], ("high".into(), true));
    assert_eq!(setup.options["coder"], ("cabac".into(), true));
    config
        .tuning
        .insert("nvenc_h264_cavlc".into(), TuningValue::Bool(true));
    let setup = Backend::Nvenc.setup(&config, false).unwrap();
    assert_eq!(setup.options["coder"], ("cavlc".into(), true));
    config.codec = Codec::Hevc;
    let setup = Backend::Nvenc.setup(&config, false).unwrap();
    assert_eq!(setup.options["profile"], ("main".into(), true));
    config.bit_depth = BitDepth::Ten;
    let setup = Backend::Nvenc.setup(&config, false).unwrap();
    assert_eq!(setup.options["profile"], ("main10".into(), true));
}

#[test]
fn ffmpeg_amf_preanalysis_dependencies_and_rate_fallback_are_explicit() {
    use vibeshine_sdk::encoder::TuningValue;
    use vibeshine_sdk::logging::Diagnostic;

    let (send, warnings) = std::sync::mpsc::channel();
    let logger = Logger::with_diagnostics(move |event| {
        if let Diagnostic::Warning(warning) = event {
            send.send(warning.clone()).unwrap();
        }
        Ok(())
    });
    let mut config = EncoderConfig::new(
        Codec::Hevc,
        3840,
        2160,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        20_000_000,
        FrameKind::Cpu(PixelFormat::Rgba8),
    );
    config
        .tuning
        .insert("amd_rc".into(), TuningValue::Text("qvbr".into()));

    let effective = Backend::Amd.effective_config(&config, &logger).unwrap();
    let settings = Backend::Amd.setup(&effective, false).unwrap();
    assert_eq!(settings.options["rc"].0, "qvbr");
    assert_eq!(settings.options["preanalysis"].0, "1");
    assert_eq!(settings.options["pa_lookahead_buffer_depth"].0, "1");
    assert_eq!(settings.options["level"].0, "5.1");
    assert!(warnings.try_recv().is_err());

    config.bit_depth = BitDepth::Ten;
    config.frame_rate.numerator = 120;
    let effective = Backend::Amd.effective_config(&config, &logger).unwrap();
    let settings = Backend::Amd.setup(&effective, false).unwrap();
    assert_eq!(settings.options["rc"].0, "vbr_peak");
    assert_eq!(settings.options["preanalysis"].0, "0");
    assert_eq!(settings.options["level"].0, "5.2");
    assert!(warnings.try_recv().unwrap().outcome.contains("10-bit"));

    config.codec = Codec::Av1;
    config
        .tuning
        .insert("amd_rc".into(), TuningValue::Text("cqp".into()));
    config
        .tuning
        .insert("amd_vbaq".into(), TuningValue::Text("enabled".into()));
    let effective = Backend::Amd.effective_config(&config, &logger).unwrap();
    let settings = Backend::Amd.setup(&effective, false).unwrap();
    assert_eq!(settings.options["rc"].0, "cqp");
    assert_eq!(settings.options["aq_mode"].0, "0");
    assert_eq!(settings.options["latency"].0, "lowest_latency");
    assert!(warnings.try_recv().unwrap().reason.contains("constant-QP"));
    assert!(warnings.try_recv().is_err());
}

#[cfg_attr(
    target_os = "android",
    ignore = "requires FFmpeg with libx264 and libx265"
)]
#[test]
fn restores_missing_avc_and_hevc_color_signaling_before_packet_output() {
    let scope = ProviderScope::new(Logger::stderr("encoder-header-test"));
    let context = scope.context();
    for (codec, depth, chroma, space) in [
        (
            Codec::H264,
            BitDepth::Eight,
            Chroma::Yuv420,
            ColorSpace::Bt709,
        ),
        (
            Codec::H264,
            BitDepth::Ten,
            Chroma::Yuv444,
            ColorSpace::Bt2020,
        ),
        (
            Codec::Hevc,
            BitDepth::Eight,
            Chroma::Yuv420,
            ColorSpace::Bt709,
        ),
        (
            Codec::Hevc,
            BitDepth::Ten,
            Chroma::Yuv444,
            ColorSpace::Bt2020Pq,
        ),
    ] {
        let mut config = EncoderConfig::new(
            codec,
            128,
            96,
            FrameRate {
                numerator: 60000,
                denominator: 1001,
            },
            2_000_000,
            FrameKind::Cpu(PixelFormat::Rgba8),
        );
        config.bit_depth = depth;
        config.chroma = chroma;
        config.color = ColorInfo {
            space,
            range: if depth == BitDepth::Ten {
                vibeshine_sdk::encoder::ColorRange::Full
            } else {
                vibeshine_sdk::encoder::ColorRange::Limited
            },
            hdr: None,
        };
        let mut source = Session::open(Backend::Software, &config, &context).unwrap();
        let mut packet = |sequence, timestamp_ns| {
            source.control(EncoderControl::RequestKeyframe).unwrap();
            let mut frame =
                input::probe_picture(128, 96, PixelFormat::Rgba8, config.color).unwrap();
            frame.sequence = sequence;
            frame.timestamp_ns = timestamp_ns;
            assert!(matches!(
                source.submit(EncoderFrame::Cpu(frame)).unwrap(),
                SubmitResult::Accepted
            ));
            let output = source.poll().unwrap().unwrap();
            assert!(output.keyframe);
            assert_eq!(
                (output.sequence, output.timestamp_ns),
                (sequence, timestamp_ns)
            );
            output.bytes
        };
        let packets = [packet(71, 3200), packet(72, 9600)];
        let mut repair = headers::Correction::for_session(&config).unwrap().unwrap();
        let mut already_valid = headers::Correction::for_session(&config).unwrap().unwrap();
        for good in packets {
            let mut already_correct = good.clone();
            already_valid.correct(&mut already_correct).unwrap();
            assert_eq!(
                already_correct, good,
                "valid parameter sets stay byte-identical"
            );

            let mut missing = good;
            headers::without_vui(codec, &mut missing).unwrap();
            assert!(
                !source.native().unwrap().decodes(&missing),
                "the independent decoder must detect missing negotiated color information"
            );
            repair.correct(&mut missing).unwrap();
            assert!(
                source.native().unwrap().decodes(&missing),
                "repaired {codec:?} {depth:?} {space:?} decodes with negotiated color information"
            );
            let mut again = missing.clone();
            repair.correct(&mut again).unwrap();
            assert_eq!(again, missing, "repair must be idempotent");
        }

        config.tuning.insert(
            "force_video_header_replace".into(),
            vibeshine_sdk::encoder::TuningValue::Bool(true),
        );
        FfmpegProvider::default()
            .probe("software", &config, &context)
            .unwrap();
    }
}

#[test]
#[ignore = "requires the explicitly selected hardware and driver"]
fn qualify_hardware_route() {
    let candidate = std::env::var("VIBESHINE_FFMPEG_QUALIFY")
        .expect("set VIBESHINE_FFMPEG_QUALIFY to the FFmpeg backend ID");
    let codec = match std::env::var("VIBESHINE_FFMPEG_QUALIFY_CODEC")
        .as_deref()
        .unwrap_or("h264")
    {
        "h264" => Codec::H264,
        "hevc" => Codec::Hevc,
        "av1" => Codec::Av1,
        _ => panic!("codec must be h264, hevc or av1"),
    };
    let size = std::env::var("VIBESHINE_FFMPEG_QUALIFY_SIZE").unwrap_or_else(|_| "1280x720".into());
    let (width, height) = size.split_once('x').expect("size must be WIDTHxHEIGHT");
    let width = width.parse().expect("parse capture width");
    let height = height.parse().expect("parse capture height");
    assert!(width > 0 && height > 0 && width % 2 == 0 && height % 2 == 0);
    let provider = FfmpegProvider::default();
    let scope = ProviderScope::new(Logger::stderr("encoder-hardware-test"));
    let mut config = EncoderConfig::new(
        codec,
        width,
        height,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        12_000_000,
        FrameKind::Cpu(PixelFormat::Rgba8),
    );
    config.adapter = std::env::var("VIBESHINE_FFMPEG_ADAPTER").ok();
    provider
        .probe(&candidate, &config, &scope.context())
        .unwrap();
    eprintln!("Qualified {candidate} {codec:?} at {width}x{height} 60 fps with independent decode");
}

#[cfg(target_os = "windows")]
#[test]
#[ignore = "requires a Quick Sync Windows adapter with the requested codec and chroma modes"]
fn qualify_quicksync_d3d11_gpu_rgb() {
    use vibeshine_sdk::encoder::NativeFormat;

    let adapter = std::env::var("VIBESHINE_FFMPEG_ADAPTER").expect("select a DXGI adapter");
    let scope = ProviderScope::new(Logger::stderr("ffmpeg-quicksync-test"));
    let context = scope.context();
    for (depth, chroma, input, color) in [
        (
            BitDepth::Eight,
            Chroma::Yuv420,
            PixelFormat::Bgra8,
            ColorSpace::Bt709,
        ),
        (
            BitDepth::Eight,
            Chroma::Yuv444,
            PixelFormat::Bgra8,
            ColorSpace::Bt709,
        ),
        (
            BitDepth::Ten,
            Chroma::Yuv420,
            PixelFormat::Rgba16Float,
            ColorSpace::Bt2020Pq,
        ),
        (
            BitDepth::Ten,
            Chroma::Yuv444,
            PixelFormat::Rgba16Float,
            ColorSpace::Bt2020Pq,
        ),
    ] {
        let mut config = EncoderConfig::new(
            Codec::Hevc,
            640,
            360,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            6_000_000,
            FrameKind::Native(NativeFormat::D3d11Texture(input)),
        );
        config.adapter = Some(adapter.clone());
        config.chroma = chroma;
        config.bit_depth = depth;
        config.color.space = color;
        let mut session = Session::open(Backend::QuickSync, &config, &context).unwrap();
        assert!(
            session.windows_rgb.is_some(),
            "Quick Sync must accept the direct GPU RGB route"
        );
        session.probe(&context).unwrap();
    }
}
