use super::*;
use std::{ffi::c_void, os::windows::ffi::OsStrExt, time::Instant};
use vibeshine_sdk::logging::Diagnostic;

#[test]
fn invalid_render_endpoint_explains_failure_even_if_diagnostics_fail() {
    let (observed, warnings) = mpsc::channel();
    let logger = Logger::with_diagnostics(move |diagnostic| {
        let _ = observed.send(diagnostic.clone());
        Err(io::Error::other("diagnostic sink unavailable"))
    });
    let provider = WindowsDesktopAudioProvider {
        duration_ms: 5,
        sink: Some("invalid\0render endpoint".to_owned()),
    };
    let mut decision = Decision::default();
    let result = provider.open_with_logger(&logger, &mut decision);
    let Err(error) = result else {
        panic!("an invalid endpoint opened");
    };
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    decision.check_result(false).unwrap();
    let warning = decision.explanation().unwrap();
    assert_eq!(warning.reason, "invalid WASAPI render endpoint ID");
    let Diagnostic::Warning(observed) = warnings.try_recv().unwrap() else {
        panic!("the provider must emit a warning before returning");
    };
    assert_eq!(&observed, warning);
}

#[link(name = "winmm")]
unsafe extern "system" {
    fn PlaySoundW(name: *const u16, module: usize, flags: u32) -> i32;
}

struct Playback;

impl Playback {
    fn start(path: &std::ffi::OsStr) -> Self {
        const SND_ASYNC: u32 = 0x0001;
        const SND_NODEFAULT: u32 = 0x0002;
        const SND_FILENAME: u32 = 0x0002_0000;
        let filename: Vec<_> = path.encode_wide().chain([0]).collect();
        // PlaySound opens the named file, and asynchronous playback needs no
        // caller-owned PCM buffer.
        assert_ne!(
            unsafe {
                PlaySoundW(
                    filename.as_ptr(),
                    0,
                    SND_FILENAME | SND_ASYNC | SND_NODEFAULT,
                )
            },
            0,
            "the stereo fixture could not play on the default render endpoint"
        );
        Self
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        unsafe { PlaySoundW(ptr::null(), 0, 0) };
    }
}

#[test]
#[ignore = "requires libopus-0.dll and VIBESHINE_TEST_WASAPI_WAVE on an isolated render endpoint"]
fn windows_loopback_decodes_left_and_right_tones_at_both_durations() {
    // Use a 48 kHz stereo WAV at least 3 seconds long, with a 440 Hz left
    // tone and an 880 Hz right tone.
    let wav = std::env::var_os("VIBESHINE_TEST_WASAPI_WAVE").expect("stereo test WAV filename");
    for duration_ms in [5, 10] {
        let provider = WindowsDesktopAudioProvider {
            duration_ms,
            sink: None,
        };
        let mut decision = Decision::default();
        let mut stream = provider.open(&mut decision).unwrap();
        decision.check_result(true).unwrap();
        let _playback = Playback::start(&wav);
        let decoded = decode_loopback(&mut *stream, duration_ms);
        stream.cleanup().unwrap();
        for (channel, expected, crossed) in [(0, 440.0, 880.0), (1, 880.0, 440.0)] {
            let expected = tone_magnitude(&decoded, channel, expected);
            let crossed = tone_magnitude(&decoded, channel, crossed);
            assert!(
                expected > 500.0 && expected > 2.0 * crossed,
                "{duration_ms} ms channel {channel}: tone {expected}, cross-feed {crossed}",
            );
        }
    }
}

fn decode_loopback(stream: &mut dyn AudioStream, duration_ms: u32) -> Vec<i16> {
    let samples = decode_window(stream, duration_ms, Duration::from_secs(5));
    assert_eq!(samples.len(), 48_000);
    samples
}

fn decode_window(stream: &mut dyn AudioStream, duration_ms: u32, timeout: Duration) -> Vec<i16> {
    let mut decision = Decision::default();
    let mut samples = Vec::with_capacity(48_000);
    let mut previous_sequence = None;
    // Decode independently using the fixture DLL alongside the test binary.
    unsafe {
        let library = super::super::opus::load_library().unwrap();
        let create = library
            .get::<unsafe extern "C" fn(i32, i32, *mut i32) -> *mut c_void>(
                b"opus_decoder_create\0",
            )
            .unwrap();
        let decode = library
            .get::<unsafe extern "C" fn(*mut c_void, *const u8, i32, *mut i16, i32, i32) -> i32>(
                b"opus_decode\0",
            )
            .unwrap();
        let destroy = library
            .get::<unsafe extern "C" fn(*mut c_void)>(b"opus_decoder_destroy\0")
            .unwrap();
        let mut error = 0;
        let decoder = create(48_000, 2, &mut error);
        assert_eq!(error, 0);
        let deadline = Instant::now() + timeout;
        while samples.len() < 48_000 && Instant::now() < deadline {
            let packet = stream
                .next_packet(Duration::from_millis(50), &mut decision)
                .unwrap();
            decision.check_result(true).unwrap();
            let Some(packet) = packet else { continue };
            assert_eq!(packet.data.len(), duration_ms as usize * 12);
            assert_eq!(packet.data[0] & 4, 4, "Opus TOC must identify stereo");
            assert!(previous_sequence.is_none_or(|previous| packet.sequence > previous));
            previous_sequence = Some(packet.sequence);
            let mut output = [0; MAX_SAMPLES];
            let frames = decode(
                decoder,
                packet.data.as_ptr(),
                packet.data.len() as i32,
                output.as_mut_ptr(),
                480,
                0,
            );
            assert_eq!(frames, (duration_ms * 48) as i32);
            let output = &output[..frames as usize * CHANNELS];
            // The endpoint can send silent buffers while playback is starting.
            if !samples.is_empty() || output.iter().any(|value| value.unsigned_abs() > 256) {
                samples.extend_from_slice(output);
            }
        }
        destroy(decoder);
    }
    samples
}

fn tone_magnitude(samples: &[i16], channel: usize, frequency: f32) -> f32 {
    let angular_step = std::f32::consts::TAU * frequency / SAMPLE_RATE as f32;
    let mut sine = 0.0;
    let mut cosine = 0.0;
    for (i, frame) in samples.chunks_exact(CHANNELS).enumerate() {
        let (phase_sine, phase_cosine) = (i as f32 * angular_step).sin_cos();
        sine += f32::from(frame[channel]) * phase_sine;
        cosine += f32::from(frame[channel]) * phase_cosine;
    }
    sine.hypot(cosine) / (samples.len() / CHANNELS) as f32
}

// Start a copy on each otherwise quiet desktop with the same future UTC
// start time. The wave file is local to the test and may differ by seat.
// Report only levels, never retain a recording. Reopen after every leg.
#[test]
#[ignore = "requires two reserved Windows desktops, libopus and a short local notification WAV"]
fn paired_session_loopback() {
    use std::time::{SystemTime, UNIX_EPOCH};
    let wav = std::env::var_os("VIBESHINE_TEST_WASAPI_WAVE").expect("notification WAV");
    let start = std::env::var("VIBESHINE_TEST_START_MS")
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let remote = WindowsDesktopAudioProvider::inspect_desktop_endpoint().unwrap();
    let mut failed = false;
    for (i, play) in [!remote, remote, true, false].into_iter().enumerate() {
        let t = UNIX_EPOCH + Duration::from_millis(start + 4000 * i as u64);
        let wait = t.duration_since(SystemTime::now()).unwrap();
        assert!(wait < Duration::from_secs(60));
        thread::sleep(wait);
        let mut stream = WindowsDesktopAudioProvider {
            duration_ms: 10,
            sink: None,
        }
        .open_for_desktop(
            &Logger::stderr("session-test"),
            &mut Decision::default(),
            true,
        )
        .unwrap();
        let _sound = play.then(|| Playback::start(&wav));
        let samples = decode_window(&mut *stream, 10, Duration::from_millis(1800));
        stream.cleanup().unwrap();
        let peak = samples.iter().map(|x| x.unsigned_abs()).max().unwrap_or(0);
        eprintln!(
            "leg={i} remote={remote} play={play} decoded={} peak={peak}",
            samples.len()
        );
        failed |= if play {
            peak <= 256 || samples.len() != 48_000
        } else {
            peak > 256
        };
    }
    assert!(!failed, "missing audio or sound on a quiet seat");
}
