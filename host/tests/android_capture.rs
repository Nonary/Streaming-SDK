use vibeshine_sdk::{
    encoder::{
        ColorInfo, ColorRange, ColorSpace, CpuPlane, EncoderError, EncoderErrorKind, EncoderFrame,
        PixelFormat,
    },
    lifecycle::ProviderScope,
    logging::{Diagnostic, FailureAction, Logger},
    outcome::{Completion, Decision},
    stream::{
        CaptureHooks, CaptureProvider,
        android::{FrameSender, Rgba8888, Submission, capture_session},
    },
};

const IMAGE: Rgba8888 = Rgba8888 {
    width: 2,
    height: 2,
    pixel_stride: 4,
    row_stride: 8,
    color: Some(ColorInfo {
        space: ColorSpace::Srgb,
        range: ColorRange::Full,
        hdr: None,
    }),
};

#[test]
fn copies_visible_pixels_before_the_image_is_closed() {
    let mut buffer = [0xa5; 29];
    let expected: Vec<u8> = (1..=16).collect();
    for (start, pixel) in [2, 8, 19, 25].into_iter().zip(expected.chunks(4)) {
        buffer[start..start + 4].copy_from_slice(pixel);
    }
    let image = Rgba8888 {
        pixel_stride: 6,
        row_stride: 17,
        ..IMAGE
    };
    // The slice begins at a cropped origin and ends on the last active byte.
    let frame = image.frame(&buffer[2..], u64::MAX, 123_456_789).unwrap();
    buffer.fill(0);
    frame.validate().unwrap();
    assert_eq!(frame.sequence(), u64::MAX);
    assert_eq!(frame.timestamp_ns(), 123_456_789);
    assert_eq!(frame.color(), image.color);
    let EncoderFrame::Cpu(output) = frame else {
        panic!("expected an owned CPU frame")
    };
    assert_eq!(output.bytes, expected);
    assert_eq!(
        output.planes,
        [CpuPlane {
            offset: 0,
            stride: 8
        }]
    );
    assert_eq!(output.format, PixelFormat::Rgba8);
}

#[test]
fn a_packed_owned_buffer_is_reused_and_truncated() {
    let bytes = vec![7u8; 24];
    let original = bytes.as_ptr();
    let frame = IMAGE.frame(bytes, 0, 0).unwrap();
    let EncoderFrame::Cpu(output) = frame else {
        panic!("expected a CPU frame")
    };
    assert_eq!(output.bytes.as_ptr(), original);
    assert_eq!(output.bytes, [7; 16]);
}

#[test]
fn covers_packed_and_padded_rows_without_requiring_final_padding() {
    for width in 1..=5 {
        for height in 1..=4 {
            for pixel_stride in [4, 5, 8] {
                for padding in [0, 1, 17] {
                    let row_stride = width * pixel_stride + padding;
                    let end = (height - 1) * row_stride + (width - 1) * pixel_stride + 4;
                    let mut bytes = vec![255; end];
                    let mut expected = Vec::new();
                    for y in 0..height {
                        for x in 0..width {
                            let offset = y * row_stride + x * pixel_stride;
                            let pixel = [x as u8, y as u8, 89, 172];
                            bytes[offset..offset + 4].copy_from_slice(&pixel);
                            expected.extend_from_slice(&pixel);
                        }
                    }
                    let image = Rgba8888 {
                        width: width as u32,
                        height: height as u32,
                        pixel_stride,
                        row_stride,
                        color: None,
                    };
                    let frame = image.frame(&bytes[..], 1, 1).unwrap();
                    frame.validate().unwrap();
                    assert!(frame.color().is_none());
                    let EncoderFrame::Cpu(output) = frame else {
                        panic!("expected CPU pixels")
                    };
                    assert_eq!(output.bytes, expected);
                    let error = image.frame(&bytes[..end - 1], 1, 1).unwrap_err();
                    assert_eq!(error.kind(), EncoderErrorKind::InvalidInput);
                }
            }
        }
    }
}

#[test]
fn rejects_impossible_dimensions_overflow_and_overlapping_rows() {
    for invalid in [
        Rgba8888 { width: 0, ..IMAGE },
        Rgba8888 { height: 0, ..IMAGE },
        Rgba8888 {
            pixel_stride: 0,
            ..IMAGE
        },
        Rgba8888 {
            pixel_stride: 3,
            ..IMAGE
        },
        Rgba8888 {
            row_stride: 0,
            ..IMAGE
        },
        Rgba8888 {
            row_stride: 7,
            ..IMAGE
        },
        Rgba8888 {
            pixel_stride: 6,
            row_stride: 9,
            ..IMAGE
        },
        Rgba8888 {
            pixel_stride: usize::MAX,
            ..IMAGE
        },
        Rgba8888 {
            row_stride: usize::MAX,
            ..IMAGE
        },
        Rgba8888 {
            height: u32::MAX,
            row_stride: usize::MAX,
            ..IMAGE
        },
        Rgba8888 {
            width: u32::MAX,
            pixel_stride: usize::MAX,
            ..IMAGE
        },
    ] {
        let error = invalid.frame(&[0u8; 32][..], 0, 0).unwrap_err();
        assert_eq!(error.kind(), EncoderErrorKind::InvalidInput, "{invalid:?}");
    }
}

fn scope() -> ProviderScope {
    ProviderScope::new(Logger::new(|_| Ok(())))
}

fn assert_revoked(sender: &FrameSender) {
    assert_eq!(
        sender.submit(IMAGE, vec![2; 16], 2, 2).unwrap_err().kind(),
        EncoderErrorKind::Unavailable
    );
}

fn assert_closed(provider: &mut impl CaptureProvider<Frame = EncoderFrame>) -> Decision {
    let call = Completion::run(|d| provider.capture(d));
    call.decision.check_result(false).unwrap();
    let error = call.result.unwrap_err();
    assert_eq!(
        error.downcast_ref::<EncoderError>().unwrap().kind(),
        EncoderErrorKind::Unavailable
    );
    let warning = call.decision.explanation().unwrap();
    assert_eq!(warning.operation, "android.capture");
    assert_eq!(warning.action, FailureAction::FailOperation);
    call.decision
}

#[test]
fn a_slow_host_receives_only_the_latest_valid_image_once_through_its_hooks() {
    let scope = scope();
    let (sender, provider) = capture_session(&scope.context());
    let mut hooks = CaptureHooks::<EncoderFrame>::default();
    hooks.after(|result| {
        if let Ok(Some(frame)) = result {
            assert_eq!(frame.sequence(), 9);
        }
    });
    let mut capture = hooks.wrap(provider);
    scope.started();
    let idle = Completion::run(|d| capture.capture(d));
    assert!(idle.result.unwrap().is_none());
    assert_eq!(idle.decision, Decision::fulfilled());

    let sender = std::thread::spawn(move || {
        assert_eq!(
            sender.submit(IMAGE, vec![1; 16], 8, 23).unwrap(),
            Submission::Queued
        );
        assert_eq!(
            sender.submit(IMAGE, vec![2; 16], 9, 43).unwrap(),
            Submission::Replaced
        );
        assert_eq!(
            sender
                .submit(IMAGE, vec![3; 15], 10, 47)
                .unwrap_err()
                .kind(),
            EncoderErrorKind::InvalidInput
        );
        sender
    })
    .join()
    .unwrap();
    let delivered = Completion::run(|d| capture.capture(d));
    assert_eq!(delivered.decision, Decision::fulfilled());
    let frame = delivered.result.unwrap().unwrap();
    assert_eq!((frame.sequence(), frame.timestamp_ns()), (9, 43));
    let EncoderFrame::Cpu(cpu) = frame else {
        panic!("expected CPU pixels")
    };
    assert_eq!(cpu.bytes, [2; 16]);
    let idle = Completion::run(|d| capture.capture(d));
    assert!(idle.result.unwrap().is_none());
    assert_eq!(idle.decision, Decision::fulfilled());
    assert_eq!(
        sender.submit(IMAGE, vec![4; 16], 11, 67).unwrap(),
        Submission::Queued
    );
    capture.cleanup().unwrap();
    capture.cleanup().unwrap();
    assert_closed(&mut capture);
    assert_revoked(&sender);
}

#[test]
fn revocation_discards_pending_pixels_even_when_the_warning_is_dropped() {
    use std::sync::{Arc, Mutex};
    let warnings = Arc::new(Mutex::new(Vec::new()));
    let scope = ProviderScope::new(Logger::with_diagnostics({
        let warnings = warnings.clone();
        move |event| {
            if let Diagnostic::Warning(w) = event {
                warnings.lock().unwrap().push(w.clone());
            }
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }));
    let (sender, mut capture) = capture_session(&scope.context());
    sender.submit(IMAGE, vec![7; 16], 1, 12).unwrap();
    sender.close();
    sender.close();
    let decision = assert_closed(&mut capture);
    assert_eq!(
        warnings.lock().unwrap().as_slice(),
        [decision.explanation().unwrap().clone()]
    );
    // A fresh authorization gets a separate pair. Late callbacks from the
    // old listener cannot inject data into the next projection.
    let (next, mut provider) = capture_session(&scope.context());
    next.submit(IMAGE, vec![8; 16], 3, 16).unwrap();
    assert_revoked(&sender);
    let call = Completion::run(|d| provider.capture(d));
    assert_eq!(call.result.unwrap().unwrap().sequence(), 3);
    assert_eq!(call.decision, Decision::fulfilled());
    assert_closed(&mut capture);
}

#[test]
fn both_endpoints_and_provider_retirement_revoke_the_session() {
    let mut scope = scope();
    let (sender, mut capture) = capture_session(&scope.context());
    sender.submit(IMAGE, vec![1; 16], 1, 1).unwrap();
    drop(sender);
    assert_closed(&mut capture);
    let (sender, capture) = capture_session(&scope.context());
    sender.submit(IMAGE, vec![1; 16], 1, 1).unwrap();
    drop(capture);
    assert_revoked(&sender);
    let (sender, mut capture) = capture_session(&scope.context());
    sender.submit(IMAGE, vec![1; 16], 1, 1).unwrap();
    scope.stop_handle().cancel();
    assert_closed(&mut capture);
    scope.finish();
    assert_revoked(&sender);
    let (late, mut provider) = capture_session(&scope.context());
    assert_revoked(&late);
    assert_closed(&mut provider);
}

#[test]
fn stopping_during_import_cannot_publish_a_late_image() {
    use std::borrow::Cow;
    struct StopDuringImport<'a>(&'a FrameSender);
    impl From<StopDuringImport<'_>> for Cow<'static, [u8]> {
        fn from(stop: StopDuringImport<'_>) -> Self {
            stop.0.close();
            Cow::Borrowed(&[42; 16])
        }
    }
    let scope = scope();
    let (sender, mut capture) = capture_session(&scope.context());
    let error = sender
        .submit(IMAGE, StopDuringImport(&sender), 3, 5)
        .unwrap_err();
    assert_eq!(error.kind(), EncoderErrorKind::Unavailable);
    assert_closed(&mut capture);
}
