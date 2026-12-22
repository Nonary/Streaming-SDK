use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use vibeshine_sdk::encoder::*;
use vibeshine_sdk::logging::{Diagnostic, FailureAction, Logger};

#[test]
fn hdr_controls_preserve_effective_values_and_reject_invalid_updates() {
    let mut tuning =
        std::collections::BTreeMap::from([("rtx_hdr".into(), TuningValue::Bool(true))]);
    assert!(RtxHdrSettings::from_tuning(&tuning).unwrap().enabled);
    let settings = RtxHdrSettings {
        contrast: -20,
        peak_brightness: 1800,
        ..Default::default()
    };
    settings.write_tuning(&mut tuning).unwrap();
    assert_eq!(RtxHdrSettings::from_tuning(&tuning).unwrap(), settings);
    assert_eq!(tuning["rtx_hdr"], TuningValue::Bool(true));

    let bad = RtxHdrSettings {
        middle_gray: 9,
        ..settings
    };
    let before = tuning.clone();
    assert_eq!(
        bad.write_tuning(&mut tuning).unwrap_err().kind(),
        EncoderErrorKind::InvalidInput
    );
    assert_eq!(tuning, before);

    #[cfg(feature = "json")]
    {
        let control = EncoderControl::SetRtxHdr(settings);
        let wire = serde_json::to_value(control).unwrap();
        assert_eq!(
            serde_json::from_value::<EncoderControl>(wire).unwrap(),
            control
        );
    }
}

#[test]
fn rtx_hdr_mastering_and_content_light_match_canary_units() {
    let settings = RtxHdrSettings {
        peak_brightness: 1400,
        ..Default::default()
    };
    assert_eq!(
        settings.mastering_metadata(),
        HdrMetadata {
            primaries: [
                Chromaticity { x: 35400, y: 14600 },
                Chromaticity { x: 8500, y: 39850 },
                Chromaticity { x: 6550, y: 2300 },
            ],
            white_point: Chromaticity { x: 15635, y: 16450 },
            min_mastering_luminance: 1,
            max_mastering_luminance: 14_000_000,
            max_content_light_level: 1400,
            max_frame_average_light_level: 350,
        }
    );
}

#[test]
fn validates_negotiated_pyrowave_budgets_without_limiting_canary_fec() {
    let mut config = EncoderConfig::new(
        Codec::PyroWave,
        1920,
        1080,
        FrameRate {
            numerator: 60_000,
            denominator: 1001,
        },
        20_000_000,
        FrameKind::DmaBuf,
    );
    assert_eq!(
        config.validate().unwrap_err().kind(),
        EncoderErrorKind::InvalidInput
    );
    config.pyrowave = Some(PyroWaveConfig {
        wire_bitrate_bps: 40_000_000,
        packet_size: 1024,
        frame_header_bytes: 8,
        min_parity_shards: 2,
        critical_fec_percentage: 255,
        framing: PyroWaveFraming::Records,
        peer_link_bps: 0,
        peer_pace_bps: 0,
    });
    config.validate().unwrap();
    config.bitrate_bps = 50_000_000;
    assert_eq!(
        config.validate().unwrap_err().kind(),
        EncoderErrorKind::InvalidInput
    );
}

#[test]
fn checks_chroma_extent_and_rejects_plane_arithmetic_overflow() {
    let mut frame = CpuFrame {
        width: 3,
        height: 3,
        format: PixelFormat::Nv12,
        color: None,
        sequence: 2,
        timestamp_ns: 10,
        bytes: vec![0; 24],
        planes: vec![
            CpuPlane {
                offset: 0,
                stride: 4,
            },
            CpuPlane {
                offset: 12,
                stride: 8,
            },
        ],
    };
    // The last chroma row needs 4 bytes, even though the source is 3 pixels wide.
    frame.validate().unwrap();
    frame.bytes.pop();
    assert_eq!(
        frame.validate().unwrap_err().kind(),
        EncoderErrorKind::InvalidInput
    );
    frame.planes[1].offset = usize::MAX;
    assert_eq!(
        frame.validate().unwrap_err().kind(),
        EncoderErrorKind::InvalidInput
    );
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn dma_buf_frame_preserves_timing_and_drm_color_metadata() {
    use vibeshine_sdk::stream::dmabuf::{DmaBufFrame, DmaBufPlane, FrameColor};

    let mut drm_hdr = [0; 32];
    drm_hdr[4] = 2;
    drm_hdr[22..24].copy_from_slice(&1000u16.to_ne_bytes());
    drm_hdr[26..28].copy_from_slice(&800u16.to_ne_bytes());
    let mut frame = EncoderFrame::DmaBuf(DmaBufFrame {
        width: 64,
        height: 32,
        fourcc: u32::from_le_bytes(*b"XR30"),
        modifier: 0,
        sequence: 14,
        timestamp_ns: 57,
        color: FrameColor::Bt2020Pq(drm_hdr),
        gamma_lut: None,
        planes: vec![DmaBufPlane {
            // SDK validation checks layout. The encoder validates device import
            // and the acquire fence.
            dma_buf: std::fs::File::open("/dev/null").unwrap().into(),
            acquire_fence: None,
            pitch: 256,
            offset: 0,
        }],
    });
    frame.validate().unwrap();
    assert_eq!(frame.kind(), FrameKind::DmaBuf);
    assert_eq!(frame.dimensions(), (64, 32));
    assert_eq!((frame.sequence(), frame.timestamp_ns()), (14, 57));
    let color = frame.color().unwrap();
    assert_eq!(
        (color.space, color.range),
        (ColorSpace::Bt2020Pq, ColorRange::Full)
    );
    let hdr = color.hdr.unwrap();
    assert_eq!(hdr.max_mastering_luminance, 10_000_000);
    assert_eq!(hdr.max_content_light_level, 800);

    let EncoderFrame::DmaBuf(src) = &mut frame else {
        unreachable!()
    };
    src.planes[0].pitch = 0;
    assert_eq!(
        frame.validate().unwrap_err().kind(),
        EncoderErrorKind::InvalidInput
    );
}

#[test]
fn a_native_frame_keeps_its_lease_when_returned_busy() {
    struct Lease(Arc<AtomicBool>);

    impl Drop for Lease {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    let released = Arc::new(AtomicBool::new(false));
    let frame = EncoderFrame::Native(NativeFrame {
        width: 2,
        height: 2,
        format: NativeFormat::D3d11Texture(PixelFormat::Bgra8),
        color: None,
        sequence: 2,
        timestamp_ns: 17,
        subresource_index: 0,
        resource: NativeResource::new(
            NonZeroUsize::MIN,
            NativeSync::WindowsKeyedMutex {
                acquire_key: 3,
                release_key: 4,
            },
            Lease(released.clone()),
        ),
    });
    frame.validate().unwrap();
    let SubmitResult::Busy(frame) = SubmitResult::Busy(frame) else {
        unreachable!()
    };
    assert_eq!(frame.timestamp_ns(), 17);
    assert!(!released.load(Ordering::Relaxed));
    drop(frame);
    assert!(released.load(Ordering::Relaxed));
}

#[test]
fn ordinary_handle_cannot_claim_to_be_a_core_video_pointer() {
    let frame = EncoderFrame::Native(NativeFrame {
        width: 2,
        height: 2,
        format: NativeFormat::CvPixelBuffer(PixelFormat::Nv12),
        color: None,
        sequence: 0,
        timestamp_ns: 0,
        subresource_index: 0,
        resource: NativeResource::new(NonZeroUsize::MIN, NativeSync::Ready, ()),
    });
    assert_eq!(
        frame.validate().unwrap_err().kind(),
        EncoderErrorKind::InvalidInput
    );
}

#[test]
fn retained_native_lease_pins_the_original_owner_after_the_frame_drops() {
    struct Owner(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for Owner {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let drops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let frame = NativeFrame {
        width: 2,
        height: 2,
        format: NativeFormat::D3d11Texture(PixelFormat::Bgra8),
        color: None,
        sequence: 7,
        timestamp_ns: 31,
        subresource_index: 0,
        resource: NativeResource::new(
            NonZeroUsize::MIN,
            NativeSync::WindowsKeyedMutex {
                acquire_key: 3,
                release_key: 4,
            },
            Owner(drops.clone()),
        ),
    };
    let pin = frame.resource.retain();
    let final_pin = pin.clone();
    drop(frame);
    drop(pin);
    assert_eq!(drops.load(Ordering::Relaxed), 0);
    std::thread::spawn(move || drop(final_pin)).join().unwrap();
    assert_eq!(drops.load(Ordering::Relaxed), 1);
}

#[test]
fn warning_preserves_the_local_outcome_requirement_and_audit_id() {
    let records = Arc::new(Mutex::new(Vec::new()));
    let logger = Logger::with_diagnostics({
        let records = records.clone();
        move |diagnostic| {
            if let Diagnostic::Warning(warning) = diagnostic {
                records.lock().unwrap().push(warning.clone());
            }
            Err(std::io::Error::other("diagnostic sink offline"))
        }
    });
    let error = EncoderError::new(
        EncoderErrorKind::Unsupported,
        "This backend handles 8-bit input",
    )
    .with_requirement("10-bit HDR is required")
    .with_audit_id(42);
    error.warn(
        &logger,
        "encoder.open",
        "Could not open the encoder",
        "The host can try another 10-bit route.",
    );
    let records = records.lock().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].operation, "encoder.open");
    assert_eq!(records[0].action, FailureAction::FailOperation);
    assert_eq!(records[0].audit_id, Some(42));
    assert!(records[0].reason.contains("10-bit HDR is required"));
    assert_eq!(records[0].outcome, "The host can try another 10-bit route.");
    assert_eq!(error.kind(), EncoderErrorKind::Unsupported);
}

#[cfg(target_os = "linux")]
#[test]
fn converts_linux_pq_luminance_units_and_ignores_padding() {
    let mut bytes = [0; 32];
    bytes[4] = 2;
    bytes[6..8].copy_from_slice(&34000u16.to_ne_bytes());
    bytes[22..24].copy_from_slice(&1000u16.to_ne_bytes());
    bytes[24..26].copy_from_slice(&50u16.to_ne_bytes());
    bytes[30..32].fill(255);
    let hdr = HdrMetadata::from_drm_pq(&bytes).unwrap();
    assert_eq!(hdr.primaries[0].x, 34000);
    assert_eq!(hdr.max_mastering_luminance, 10_000_000);
    assert_eq!(hdr.min_mastering_luminance, 50);
    bytes[4] = 0;
    assert_eq!(HdrMetadata::from_drm_pq(&bytes), None);
}

#[cfg(feature = "json")]
#[test]
fn revalidates_error_details_from_an_isolated_provider() {
    let error: EncoderError = serde_json::from_value(serde_json::json!({
        "kind": "Failed",
        "reason": "driver returned\nmetadata",
        "requirement": "x".repeat(257),
        "audit_id": 42
    }))
    .unwrap();
    let error = error.validated();
    assert!(error.reason().contains("no log-safe reason"));
    assert_eq!(error.requirement(), None);
    assert_eq!(error.audit_id(), Some(42));
}
