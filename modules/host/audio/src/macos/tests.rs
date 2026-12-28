use super::*;
use vibeshine_sdk::outcome::Disposition;

#[link(name = "vibeshine_audio_samples", kind = "static")]
unsafe extern "C" {
    fn vs_mac_audio_test_receiver(frames: u32) -> *mut c_void;
    fn vs_mac_audio_test_emit(session: *mut c_void, count: u32, rate: u32, planar: i32) -> i32;
}

fn dropped_diagnostics() -> Logger {
    Logger::with_diagnostics(|_| Err(io::Error::other("diagnostic storage unavailable")))
}

fn receiver(frames: u32) -> MacDesktopAudio {
    // SAFETY: Creates the same retained receiver as live capture without
    // starting a stream or accessing the desktop.
    let session = NonNull::new(unsafe { vs_mac_audio_test_receiver(frames) }).unwrap();
    MacDesktopAudio {
        session: Some(session),
        cancellation: Cancellation::default(),
        samples: frames as usize * CHANNELS,
        encoder: Encoder::new(None).unwrap(),
        expected: 0,
        logger: dropped_diagnostics(),
    }
}

fn emit(audio: &MacDesktopAudio, count: u32, rate: u32, planar: bool) {
    // SAFETY: The test emits synchronously into a live receiver.
    let ok = unsafe {
        vs_mac_audio_test_emit(
            audio.session.unwrap().as_ptr(),
            count,
            rate,
            i32::from(planar),
        )
    };
    assert_eq!(ok, 1);
}

#[test]
fn cancelled_layer_rejects_open_before_accessing_the_desktop() {
    let mut scope = vibeshine_sdk::lifecycle::ProviderScope::new(dropped_diagnostics());
    let provider = MacDesktopAudioProvider {
        duration_ms: 5,
        sink: None,
    };
    scope.stop_handle().cancel();
    let mut decision = Decision::default();
    let error = provider
        .open_with_context(&scope.context(), &mut decision)
        .err()
        .unwrap();
    assert_eq!(error.kind(), ErrorKind::Interrupted);
    decision.check_result(false).unwrap();
    scope.finish();
}

#[test]
fn cancellation_interrupts_a_long_idle_read_and_retires_once() {
    let mut scope = vibeshine_sdk::lifecycle::ProviderScope::new(dropped_diagnostics());
    let mut audio = receiver(240);
    audio.cancellation = scope.context().cancellation();
    scope.started();
    let stop = scope.stop_handle();
    let cancel = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(10));
        stop.cancel();
    });
    let mut decision = Decision::default();
    let result = audio.next_packet(Duration::from_secs(2), &mut decision);
    cancel.join().unwrap();
    assert_eq!(result.unwrap_err().kind(), ErrorKind::BrokenPipe);
    decision.check_result(false).unwrap();
    scope.finish_with(|| audio.cleanup());
    assert!(audio.session.is_none());
    audio.cleanup().unwrap();
}

#[test]
fn invalid_requests_never_fall_back_to_the_full_mix() {
    for (duration_ms, sink, kind) in [
        (5, Some("private-output".into()), ErrorKind::Unsupported),
        (20, None, ErrorKind::InvalidInput),
    ] {
        let provider = MacDesktopAudioProvider { duration_ms, sink };
        let mut decision = Decision::default();
        let cause = provider
            .open_inner(None, &dropped_diagnostics(), &mut decision)
            .err()
            .unwrap();
        assert_eq!(cause.kind(), kind);
        assert!(!cause.to_string().contains("private-output"));
        decision.check_result(false).unwrap();
    }
}

#[test]
fn splits_real_core_media_buffers_into_stereo_opus_intervals() {
    for frames in [240, 480] {
        let mut audio = receiver(frames);
        let mut decision = Decision::default();
        emit(&audio, 71, 48_000, true);
        assert!(
            audio
                .next_packet(Duration::ZERO, &mut decision)
                .unwrap()
                .is_none()
        );
        assert_eq!(decision, Decision::fulfilled());

        // A packet may span callbacks. Confirm channel order and clipping
        // directly before also exercising the wire encoder.
        emit(&audio, frames * 2 - 71, 48_000, false);
        let mut pcm = [0; MAX_SAMPLES];
        assert_eq!(audio.take(Duration::ZERO, &mut pcm).unwrap(), Some(0));
        for (index, pair) in pcm[..audio.samples]
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .enumerate()
        {
            assert_eq!(
                pair,
                if index < 71 {
                    [16383, i16::MIN]
                } else {
                    [1234, -2345]
                }
            );
        }
        audio.expected = 1;
        let packet = audio
            .next_packet(Duration::ZERO, &mut decision)
            .unwrap()
            .unwrap();
        assert_eq!(packet.sequence, 1);
        assert_eq!(packet.data.len(), frames as usize / 4);
        assert_eq!(decision, Decision::fulfilled());
        audio.cleanup().unwrap();
        audio.cleanup().unwrap();
        assert_eq!(
            audio
                .next_packet(Duration::ZERO, &mut decision)
                .unwrap_err()
                .kind(),
            ErrorKind::BrokenPipe
        );
        decision.check_result(false).unwrap();
    }
}

#[test]
fn overflow_preserves_capture_clock_and_recovers_despite_dropped_diagnostics() {
    let audio = receiver(240);
    emit(&audio, 240 * 11, 48_000, true);
    let mut hooks = vibeshine_sdk::audio::AudioHooks::default();
    hooks.after(|result| {
        if let Ok(Some(packet)) = result {
            assert_eq!(packet.data.len(), 60);
        }
    });
    let mut audio = hooks.wrap(audio);
    for sequence in 3..11 {
        let mut decision = Decision::default();
        let packet = audio
            .next_packet(Duration::ZERO, &mut decision)
            .unwrap()
            .unwrap();
        assert_eq!(packet.sequence, sequence);
        assert_eq!(packet.data.len(), 60);
        decision.check_result(true).unwrap();
        let expected = if sequence == 3 {
            Disposition::Changed(FailureAction::Degrade)
        } else {
            Disposition::Fulfilled
        };
        assert_eq!(decision.disposition(), expected);
    }
    let mut decision = Decision::default();
    assert!(
        audio
            .next_packet(Duration::ZERO, &mut decision)
            .unwrap()
            .is_none()
    );
    assert_eq!(decision, Decision::fulfilled());
}

#[test]
fn incompatible_rate_stops_delivery_without_replaying_queued_audio() {
    let mut audio = receiver(480);
    emit(&audio, 480, 48_000, true);
    emit(&audio, 480, 44_100, true);
    let mut decision = Decision::default();
    assert_eq!(
        audio
            .next_packet(Duration::ZERO, &mut decision)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );
    decision.check_result(false).unwrap();
}

#[test]
#[ignore = "requires existing Screen Recording access and active desktop playback"]
fn live_desktop_delivers_stereo_program_audio() {
    let provider = MacDesktopAudioProvider {
        duration_ms: 5,
        sink: None,
    };
    let mut decision = Decision::default();
    let mut audio = provider
        .start(None, &Logger::stderr("desktop-audio"))
        .unwrap();
    let mut pcm = [0; MAX_SAMPLES];
    let started = Instant::now();
    let mut heard = false;
    while started.elapsed() < Duration::from_secs(5) {
        if audio
            .take(Duration::from_millis(100), &mut pcm)
            .unwrap()
            .is_some()
            && pcm[..audio.samples].iter().any(|s| s.unsigned_abs() > 32)
        {
            heard = true;
            break;
        }
    }
    assert!(heard, "No non-silent system playback observed");
    let packet = audio
        .next_packet(Duration::from_millis(250), &mut decision)
        .unwrap()
        .unwrap();
    assert_eq!(packet.data.len(), 60);
    decision.check_result(true).unwrap();
    audio.cleanup().unwrap();
}
