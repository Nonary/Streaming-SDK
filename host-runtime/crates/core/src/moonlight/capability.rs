//! Asynchronous, adapter-scoped qualification for optional PyroWave offers.
//! The provider's GPU probe checks coded output without leasing the display.
//! The first captured frame is qualified separately during stream preparation.

pub(super) mod standard;

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use streaming_host_sdk::{
    encoder::{
        BitDepth, Chroma, Codec, ColorSpace, EncoderConfig, EncoderProvider, FrameKind, FrameRate,
        PyroWaveConfig, PyroWaveFraming,
    },
    lifecycle::ProviderScope,
    logging::Logger,
};

const SDR_420: u32 = 0x0080_0000;
const SDR_444: u32 = 0x0100_0000;
const TEN_BIT_420: u32 = 0x0200_0000;
const TEN_BIT_444: u32 = 0x0400_0000;
const ALL_PROFILES: u32 = SDR_420 | SDR_444 | TEN_BIT_420 | TEN_BIT_444;
const RETRY_INTERVAL: Duration = Duration::from_secs(30);
const REFRESH_INTERVAL: Duration = Duration::from_secs(300);
const WARNING_AFTER: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Eq, PartialEq)]
struct ProbeKey {
    library: PathBuf,
    adapter: Option<String>,
    #[cfg(target_os = "linux")]
    source: streaming_host_display_engine::capture::VirtualScreenSource,
    #[cfg(windows)]
    source: String,
    critical_fec: u8,
}

#[derive(Default)]
struct State {
    key: Option<ProbeKey>,
    profiles: u32,
    in_flight: bool,
    started: Option<Instant>,
    finished_qualification: Option<Instant>,
    completed: Option<Instant>,
    warned_slow: bool,
    reported_failure: bool,
    unavailable: Option<&'static str>,
}

enum Check {
    Ready(u32),
    Start(u32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Progress {
    Partial(u32),
    Complete(u32),
}

#[derive(Debug, Eq, PartialEq)]
enum SlowPhase {
    Qualification,
    Retirement,
}

impl SlowPhase {
    fn diagnostic(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Qualification => (
                "PyroWave capability check is still running",
                "The encoder worker has not finished qualifying the profiles",
                "Only verified profiles for the current settings can be offered; other codecs remain available",
            ),
            Self::Retirement => (
                "PyroWave capability probe cleanup is still running",
                "The encoder probe returned its result but the worker has not retired",
                "Cleanup does not change the qualification result; the worker retains its resources until retirement",
            ),
        }
    }
}

impl State {
    fn check(&mut self, key: &ProbeKey, allow_probe: bool, now: Instant) -> Check {
        let matches = self.key.as_ref() == Some(key);
        if self.in_flight {
            return Check::Ready(if matches { self.profiles } else { 0 });
        }
        let ttl = if self.profiles == 0 {
            RETRY_INTERVAL
        } else {
            REFRESH_INTERVAL
        };
        if matches
            && self
                .completed
                .is_some_and(|at| now.saturating_duration_since(at) < ttl)
        {
            return Check::Ready(self.profiles);
        }
        if !allow_probe {
            return Check::Ready(if matches { self.profiles } else { 0 });
        }
        self.key = Some(key.clone());
        if !matches {
            self.profiles = 0;
            self.reported_failure = false;
        }
        self.in_flight = true;
        self.started = Some(now);
        self.finished_qualification = None;
        self.warned_slow = false;
        Check::Start(self.profiles)
    }

    /// Return true when the configured probe first loses the required base profile.
    fn publish(&mut self, key: &ProbeKey, progress: Progress, prior: u32, now: Instant) -> bool {
        if self.key.as_ref() != Some(key) {
            return false;
        }
        let profiles = match progress {
            // Keep the last complete qualification stable through a refresh.
            Progress::Partial(fresh) => fresh | prior,
            Progress::Complete(fresh) => fresh,
        };
        // Moonlight requires the base bit even when selecting 4:4:4.
        self.profiles = if profiles & SDR_420 != 0 {
            profiles & ALL_PROFILES
        } else {
            0
        };
        if matches!(progress, Progress::Complete(_)) {
            self.finished_qualification = Some(now);
            self.warned_slow = false;
            let failed = self.profiles == 0;
            let already_reported = std::mem::replace(&mut self.reported_failure, failed);
            return failed && !already_reported;
        }
        false
    }

    fn qualifying(&self) -> bool {
        self.in_flight && self.finished_qualification.is_none()
    }

    fn slow_phase(&mut self, now: Instant) -> Option<SlowPhase> {
        let since = self.finished_qualification.or(self.started)?;
        if !self.in_flight
            || self.warned_slow
            || now.saturating_duration_since(since) < WARNING_AFTER
        {
            return None;
        }
        self.warned_slow = true;
        Some(if self.finished_qualification.is_some() {
            SlowPhase::Retirement
        } else {
            SlowPhase::Qualification
        })
    }

    fn finish(&mut self, key: &ProbeKey, now: Instant) {
        if self.key.as_ref() == Some(key) {
            self.completed = Some(now);
            self.in_flight = false;
        }
    }
}

#[derive(Default)]
pub(super) struct Capabilities {
    state: Arc<Mutex<State>>,
}

impl Capabilities {
    /// Sessions::start already initiated the probe. Wait only for its
    /// published result, never for native resource retirement.
    pub(super) fn warm_desktop(&self, logger: &Logger) {
        let until = Instant::now() + Duration::from_secs(4);
        while self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .qualifying()
        {
            if Instant::now() >= until {
                let _ = logger.log_warning(
                    "Desktop PyroWave discovery is still running",
                    "The worker reached its initial codec qualification deadline",
                    "Only profiles verified so far are available for this connection",
                );
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Return only verified profiles for the current committed settings.
    /// A single background probe can be outstanding, even across settings changes.
    pub fn profiles(
        &self,
        pairing: &crate::Pairing,
        allow_probe: bool,
        sessions: &super::Sessions,
    ) -> u32 {
        let logger = &sessions.logger;
        let key = pairing
            .config
            .snapshot()
            .map_err(|_| "The committed encoder settings are unavailable")
            .and_then(|settings| {
                let settings = settings.value;
                if settings
                    .option("pyrowave")
                    .and_then(serde_json::Value::as_bool)
                    != Some(true)
                {
                    return Err("PyroWave is disabled in the committed settings");
                }
                let library =
                    streaming_host_encode::pyrowave::PyroWaveProvider::installed_library()?;
                #[cfg(windows)]
                let output = crate::capture::CaptureOutput::select(
                    settings
                        .option("output_name")
                        .and_then(serde_json::Value::as_str),
                    logger,
                )
                .map_err(|_| "The configured Windows capture source is unavailable")?;
                #[cfg(windows)]
                let adapter = output
                    .native_adapter()
                    .map_err(|_| "The Windows output's DXGI adapter could not be verified")?;
                Ok(ProbeKey {
                    library,
                    #[cfg(windows)]
                    adapter: Some(adapter),
                    #[cfg(target_os = "linux")]
                    adapter: settings
                        .option("adapter_name")
                        .and_then(serde_json::Value::as_str)
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned),
                    #[cfg(windows)]
                    source: output.name,
                    #[cfg(target_os = "linux")]
                    source: pairing
                        .virtual_screen()
                        .session_source()
                        .map_err(|_| "The configured capture source is unavailable")?,
                    critical_fec: settings
                        .option("pyrowave_critical_fec_percentage")
                        .and_then(serde_json::Value::as_f64)
                        .map_or(20, |v| v.round() as u8),
                })
            });
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = match key {
            Ok(key) => {
                state.unavailable = None;
                key
            }
            Err(reason) => {
                if state.unavailable != Some(reason) {
                    state.unavailable = Some(reason);
                    let _ = logger.log_warning(
                        "PyroWave capability is unavailable",
                        reason,
                        "PyroWave is omitted from discovery; other codecs remain available",
                    );
                }
                return 0;
            }
        };
        let now = Instant::now();
        let prior_profiles = match state.check(&key, allow_probe, now) {
            Check::Ready(profiles) => {
                let phase = state.slow_phase(now);
                drop(state);
                if let Some((warning, reason, outcome)) = phase.map(SlowPhase::diagnostic) {
                    let _ = logger.log_warning(warning, reason, outcome);
                }
                return profiles;
            }
            Check::Start(profiles) => profiles,
        };
        let shared = self.state.clone();
        let worker_logger = logger.clone();
        let worker = sessions.probes.spawn("pyrowave-offer-probe", move |stopping| {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    probe(&key, &worker_logger, stopping, |progress| {
                        let newly_unavailable = shared
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .publish(&key, progress, prior_profiles, Instant::now());
                        if newly_unavailable {
                            let _ = worker_logger.log_warning(
                                "PyroWave capability is unavailable",
                                "The configured encoder did not pass the required 8-bit 4:2:0 GPU probe",
                                "PyroWave is omitted from discovery; other codecs remain available",
                            );
                        }
                    })
                }));
                if result.is_err() {
                    let _ = worker_logger.log_warning(
                        "PyroWave capability check stopped unexpectedly",
                        "The encoder probe worker panicked",
                        "Only verified profiles for the current settings can be offered; the host can retry qualification",
                    );
                }
                let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());
                state.finish(&key, Instant::now());
            });
        if !matches!(worker, Ok(true)) {
            state.in_flight = false;
            state.completed = Some(Instant::now());
        }
        if worker.is_err() {
            let _ = logger.log_warning(
                "PyroWave capability check could not start",
                "The host could not create its probe worker",
                "Only already verified profiles for the current settings can be offered until the probe can run",
            );
        }
        prior_profiles
    }
}

/// Each ten-bit wire profile is used by Moonlight for both SDR and HDR, so
/// qualify both color paths before advertising that bit.
fn probe_requests() -> [(u32, Chroma, BitDepth, &'static [ColorSpace]); 4] {
    const SDR: &[ColorSpace] = &[ColorSpace::Bt709];
    const TEN_BIT: &[ColorSpace] = &[ColorSpace::Bt709, ColorSpace::Bt2020Pq];
    [
        (SDR_420, Chroma::Yuv420, BitDepth::Eight, SDR),
        (SDR_444, Chroma::Yuv444, BitDepth::Eight, SDR),
        (TEN_BIT_420, Chroma::Yuv420, BitDepth::Ten, TEN_BIT),
        (TEN_BIT_444, Chroma::Yuv444, BitDepth::Ten, TEN_BIT),
    ]
}

// Match the actual Windows capture texture. An SDR BGRA probe alone
// cannot establish that shared scRGB input can be converted to PQ.
#[cfg(any(windows, test))]
fn windows_probe_input(color: ColorSpace) -> FrameKind {
    use streaming_host_sdk::encoder::{NativeFormat, PixelFormat};
    FrameKind::Native(NativeFormat::D3d11Texture(
        if color == ColorSpace::Bt2020Pq {
            PixelFormat::Rgba16Float
        } else {
            PixelFormat::Bgra8
        },
    ))
}

fn probe_config(
    key: &ProbeKey,
    chroma: Chroma,
    depth: BitDepth,
    color: ColorSpace,
) -> EncoderConfig {
    let mut config = EncoderConfig::new(
        Codec::PyroWave,
        320,
        240,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        40_000_000,
        #[cfg(target_os = "linux")]
        FrameKind::DmaBuf,
        #[cfg(windows)]
        windows_probe_input(color),
    );
    config.adapter = key.adapter.clone();
    config.chroma = chroma;
    config.bit_depth = depth;
    config.color.space = color;
    config.pyrowave = Some(PyroWaveConfig {
        wire_bitrate_bps: 50_000_000,
        packet_size: 1392,
        frame_header_bytes: 8,
        min_parity_shards: 2,
        critical_fec_percentage: key.critical_fec,
        framing: PyroWaveFraming::Records,
        peer_link_bps: 0,
        peer_pace_bps: 0,
    });
    config
}

fn probe_profiles(
    key: &ProbeKey,
    mut publish: impl FnMut(Progress),
    mut run: impl FnMut(&EncoderConfig, &mut dyn FnMut(bool)),
) {
    let mut profiles = 0;
    let mut requests = probe_requests().into_iter().peekable();
    while let Some((bit, chroma, depth, colors)) = requests.next() {
        let last_profile = requests.peek().is_none();
        for (index, &color) in colors.iter().enumerate() {
            let config = probe_config(key, chroma, depth, color);
            let mut passed = false;
            run(&config, &mut |result| {
                passed = result;
                let last_color = index + 1 == colors.len();
                if passed && last_color {
                    profiles |= bit;
                }
                let complete =
                    (!passed && bit == SDR_420) || (last_profile && (!passed || last_color));
                publish(if complete {
                    Progress::Complete(profiles)
                } else {
                    Progress::Partial(profiles)
                });
            });
            if !passed {
                // No other profile is offerable without the mandatory base
                // bit. Don't open devices for a result we can't use.
                if bit == SDR_420 {
                    return;
                }
                break;
            }
        }
    }
}

fn probe(key: &ProbeKey, logger: &Logger, stopping: &AtomicBool, publish: impl FnMut(Progress)) {
    let provider = streaming_host_encode::pyrowave::PyroWaveProvider::new(key.library.clone());
    probe_profiles(key, publish, |config, report| {
        if stopping.load(Ordering::Acquire) {
            return;
        }
        let mut scope = ProviderScope::new(logger.clone());
        let ctx = scope.context();
        let passed = ctx
            .reserve(provider.resource_reuse("pyrowave", config))
            .is_ok()
            && provider.probe("pyrowave", config, &ctx).is_ok();
        // Publish a verified result before native retirement, even if the
        // worker later stalls while releasing its device.
        report(passed);
        scope.finish();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> ProbeKey {
        ProbeKey {
            library: "/trusted/pyrowave.so".into(),
            adapter: Some("/dev/dri/renderD128".into()),
            #[cfg(windows)]
            source: "test-monitor".into(),
            #[cfg(target_os = "linux")]
            source: streaming_host_display_engine::capture::VirtualScreenSource {
                card: Some(2),
                connector: 1,
            },
            critical_fec: 20,
        }
    }

    fn ready(state: &mut State, key: &ProbeKey, allow: bool, now: Instant) -> u32 {
        match state.check(key, allow, now) {
            Check::Ready(profiles) => profiles,
            Check::Start(_) => panic!("unexpected probe"),
        }
    }

    #[test]
    fn desktop_waits_for_ten_bit_qualification_but_not_retirement() {
        let now = Instant::now();
        let key = key();
        let mut state = State::default();
        assert!(!state.qualifying());
        assert!(matches!(state.check(&key, true, now), Check::Start(0)));
        state.publish(&key, Progress::Partial(SDR_420), 0, now);
        assert!(state.qualifying());
        let verified = SDR_420 | TEN_BIT_420;
        state.publish(&key, Progress::Complete(verified), 0, now);
        assert!(!state.qualifying());
        assert!(state.in_flight);
        assert_eq!(ready(&mut state, &key, false, now), verified);
    }

    #[test]
    fn verified_profiles_are_cached_and_requalified_without_advertising_other_modes() {
        let now = Instant::now();
        let mut state = State::default();
        let key = key();
        assert!(matches!(state.check(&key, true, now), Check::Start(0)));
        assert_eq!(ready(&mut state, &key, true, now), 0);
        state.publish(&key, Progress::Complete(ALL_PROFILES | 0x0800_0000), 0, now);
        state.finish(&key, now);
        assert_eq!(ready(&mut state, &key, true, now), ALL_PROFILES);
        assert!(matches!(
            state.check(&key, true, now + REFRESH_INTERVAL),
            Check::Start(mask) if mask == ALL_PROFILES
        ));
        assert_eq!(
            ready(&mut state, &key, true, now + REFRESH_INTERVAL),
            ALL_PROFILES
        );
        // A partial refresh does not withdraw the previously qualified 4:4:4
        // profile before the second probe has produced its own result.
        state.publish(
            &key,
            Progress::Partial(SDR_420),
            ALL_PROFILES,
            now + REFRESH_INTERVAL,
        );
        assert_eq!(
            ready(&mut state, &key, true, now + REFRESH_INTERVAL),
            ALL_PROFILES
        );
        // Completion replaces the old mask before the last probe retires.
        state.publish(
            &key,
            Progress::Complete(SDR_420 | TEN_BIT_420),
            ALL_PROFILES,
            now + REFRESH_INTERVAL,
        );
        assert_eq!(
            ready(&mut state, &key, true, now + REFRESH_INTERVAL),
            SDR_420 | TEN_BIT_420
        );
        state.finish(&key, now + REFRESH_INTERVAL);
        assert_eq!(
            ready(&mut state, &key, true, now + REFRESH_INTERVAL),
            SDR_420 | TEN_BIT_420
        );
    }

    #[test]
    fn failed_and_stale_probes_do_not_offer_and_retry_without_parallel_workers() {
        let now = Instant::now();
        let mut state = State::default();
        let key = key();
        let mut changed = key.clone();
        changed.adapter = Some("/dev/dri/renderD129".into());
        assert!(matches!(state.check(&key, true, now), Check::Start(0)));
        assert_eq!(ready(&mut state, &changed, true, now), 0);
        state.publish(&key, Progress::Complete(0), 0, now);
        state.finish(&key, now);
        assert_eq!(ready(&mut state, &key, true, now), 0);
        assert!(matches!(state.check(&changed, true, now), Check::Start(0)));
        state.publish(&changed, Progress::Complete(SDR_420), 0, now);
        state.finish(&changed, now);
        assert_eq!(ready(&mut state, &key, false, now), 0);
        assert_eq!(ready(&mut state, &changed, false, now), SDR_420);
        assert!(matches!(
            state.check(&key, true, now + RETRY_INTERVAL),
            Check::Start(0)
        ));
    }

    #[test]
    fn successful_probe_is_visible_while_cleanup_is_still_pending() {
        let now = Instant::now();
        let mut state = State::default();
        let key = key();
        assert!(matches!(state.check(&key, true, now), Check::Start(0)));
        state.publish(&key, Progress::Partial(SDR_420), 0, now);
        // Simulate cleanup that never finishes: the original result is visible,
        // while no second worker can acquire this probe's resources.
        assert_eq!(ready(&mut state, &key, true, now), SDR_420);
        assert!(state.in_flight);
        let mut replacement = key.clone();
        replacement.adapter = Some("/dev/dri/renderD129".into());
        assert_eq!(ready(&mut state, &replacement, true, now), 0);
    }

    #[test]
    fn windows_probe_uses_desktop_capture_formats() {
        use streaming_host_sdk::encoder::{NativeFormat::D3d11Texture, PixelFormat};
        assert_eq!(
            windows_probe_input(ColorSpace::Bt709),
            FrameKind::Native(D3d11Texture(PixelFormat::Bgra8))
        );
        assert_eq!(
            windows_probe_input(ColorSpace::Bt2020Pq),
            FrameKind::Native(D3d11Texture(PixelFormat::Rgba16Float))
        );
    }

    #[test]
    fn ten_bit_profiles_probe_sdr_and_pq_for_each_chroma() {
        let key = key();
        let requests = probe_requests();
        assert_eq!(requests.len(), 4);
        for (bit, chroma, depth, colors) in requests {
            let expected_colors: &[ColorSpace] = if depth == BitDepth::Ten {
                &[ColorSpace::Bt709, ColorSpace::Bt2020Pq]
            } else {
                &[ColorSpace::Bt709]
            };
            assert_eq!(colors, expected_colors);
            assert_eq!(
                bit,
                match (depth, chroma) {
                    (BitDepth::Eight, Chroma::Yuv420) => SDR_420,
                    (BitDepth::Eight, Chroma::Yuv444) => SDR_444,
                    (BitDepth::Ten, Chroma::Yuv420) => TEN_BIT_420,
                    (BitDepth::Ten, Chroma::Yuv444) => TEN_BIT_444,
                }
            );
            for &color in colors {
                let config = probe_config(&key, chroma, depth, color);
                assert_eq!(config.codec, Codec::PyroWave);
                #[cfg(target_os = "linux")]
                assert_eq!(config.input, FrameKind::DmaBuf);
                #[cfg(windows)]
                assert_eq!(config.input, windows_probe_input(color));
                assert_eq!(config.adapter, key.adapter);
                assert_eq!(
                    (config.chroma, config.bit_depth, config.color.space),
                    (chroma, depth, color)
                );
                assert!(config.validate().is_ok());
            }
        }
    }

    #[test]
    fn ten_bit_is_offered_only_after_both_color_probes_succeed() {
        let key = key();
        let mut reports = Vec::new();
        probe_profiles(
            &key,
            |profiles| reports.push(profiles),
            |config, report| {
                // The 4:2:0 PQ probe fails, while 4:4:4 succeeds. A later
                // successful profile must not revive the failed 4:2:0 one.
                report(
                    !(config.bit_depth == BitDepth::Ten
                        && config.chroma == Chroma::Yuv420
                        && config.color.space == ColorSpace::Bt2020Pq),
                );
            },
        );
        let Some(Progress::Complete(result)) = reports.pop() else {
            panic!("the sweep must publish a final result");
        };
        assert_eq!(result, SDR_420 | SDR_444 | TEN_BIT_444);
        assert!(reports.iter().all(|progress| {
            matches!(progress, Progress::Partial(mask) if mask & TEN_BIT_420 == 0)
        }));

        let mut recovered = None;
        probe_profiles(
            &key,
            |progress| recovered = Some(progress),
            |_, report| report(true),
        );
        assert_eq!(recovered, Some(Progress::Complete(ALL_PROFILES)));
    }

    #[test]
    fn failed_base_profile_skips_other_opens_and_withdraws_a_stale_offer_before_cleanup() {
        let start = Instant::now();
        let mut state = State::default();
        let key = key();
        assert!(matches!(state.check(&key, true, start), Check::Start(0)));
        state.publish(&key, Progress::Complete(ALL_PROFILES), 0, start);
        state.finish(&key, start);
        let refresh = start + REFRESH_INTERVAL;
        assert!(matches!(
            state.check(&key, true, refresh),
            Check::Start(ALL_PROFILES)
        ));
        assert_eq!(
            state.slow_phase(refresh + WARNING_AFTER),
            Some(SlowPhase::Qualification)
        );
        assert_eq!(state.slow_phase(refresh + WARNING_AFTER), None);

        let now = refresh + WARNING_AFTER;
        let state = std::cell::RefCell::new(state);
        let mut opens = 0;
        probe_profiles(
            &key,
            |progress| {
                assert_eq!(progress, Progress::Complete(0));
                assert!(
                    state
                        .borrow_mut()
                        .publish(&key, progress, ALL_PROFILES, now)
                );
            },
            |config, report| {
                opens += 1;
                assert_eq!(
                    (config.bit_depth, config.chroma),
                    (BitDepth::Eight, Chroma::Yuv420)
                );
                report(false);
                // The callback runs before the provider's cleanup returns.
                let mut state = state.borrow_mut();
                assert_eq!(ready(&mut state, &key, true, now), 0);
                assert_eq!(state.slow_phase(now), None);
                assert_eq!(
                    state.slow_phase(now + WARNING_AFTER),
                    Some(SlowPhase::Retirement)
                );
                assert_eq!(state.slow_phase(now + WARNING_AFTER), None);
            },
        );
        assert_eq!(opens, 1);
    }

    #[test]
    fn unchanged_unavailability_is_reported_once_until_recovery() {
        let start = Instant::now();
        let mut state = State::default();
        let key = key();
        assert!(matches!(state.check(&key, true, start), Check::Start(0)));
        assert!(state.publish(&key, Progress::Complete(0), 0, start));
        state.finish(&key, start);
        let retry = start + RETRY_INTERVAL;
        assert!(matches!(state.check(&key, true, retry), Check::Start(0)));
        assert!(!state.publish(&key, Progress::Complete(0), 0, retry));
        state.finish(&key, retry);
        let recovery = retry + RETRY_INTERVAL;
        assert!(matches!(state.check(&key, true, recovery), Check::Start(0)));
        assert!(!state.publish(&key, Progress::Complete(SDR_420), 0, recovery));
        state.finish(&key, recovery);
        let later = recovery + REFRESH_INTERVAL;
        assert!(matches!(
            state.check(&key, true, later),
            Check::Start(SDR_420)
        ));
        assert!(state.publish(&key, Progress::Complete(0), SDR_420, later));
    }
}
