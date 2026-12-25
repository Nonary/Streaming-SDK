//! Both native presenters populate M7TimingSnapshot from presentation_timing.h.
use tsuki_sdk::timing_feed::FixedRefresh;
use tsuki_sdk::timing_feed::{
    CONTRACT, CaptureEndpoint, CaptureLatency, GraphFrame, Quantiles, StreamStats, TimingSnapshot,
    VrrPolicy,
};
#[derive(Default)]
#[repr(C)]
struct NativeCapture {
    median_us: u64,
    p95_us: u64,
    uncertainty_us: u64,
    eligible: u64,
    displayed: u64,
    endpoint: u32,
    _dxgi_queue_us_plus_one: u32,
}
impl NativeCapture {
    fn value(self) -> Option<CaptureLatency> {
        let endpoint = match self.endpoint {
            1 => CaptureEndpoint::SubmitEstimate,
            2 => CaptureEndpoint::DisplayEvent,
            3 | 5 => CaptureEndpoint::DxgiRefreshEstimate,
            4 => CaptureEndpoint::DxgiPresentWindow,
            _ => return None, // HUD-only transit models are not clock-mapped capture samples
        };
        Some(CaptureLatency {
            endpoint,
            median_us: self.median_us,
            p95_us: self.p95_us,
            uncertainty_us: self.uncertainty_us,
            eligible: self.eligible,
            displayed: self.displayed,
        })
    }
}
#[derive(Default)]
#[repr(C)]
struct NativeFixed {
    mode: u32,
    period_us: u32,
    accepted: u32,
    late: u32,
    decoded: Quantiles,
    submitted: Quantiles,
    error: Quantiles,
}

#[derive(Default)]
#[repr(C)]
pub(super) struct NativeSnapshot {
    pub observed_us: u64,
    last_flip_us: u64,
    pub path: u32,
    fps: u32,
    hz: u32,
    busy: u32,
    epoch: u32,
    handoff: u32,
    submit: Quantiles,
    prep: Quantiles,
    flip: Quantiles,
    error: Quantiles,
    policy: VrrPolicy,
    stream: StreamStats,
    capture: NativeCapture,
    fixed: NativeFixed,
}

impl NativeSnapshot {
    pub fn into_snapshot(self, presenter: &str, graph_frames: Vec<GraphFrame>) -> TimingSnapshot {
        let s = self;
        let metric = |m: Quantiles| (m.samples > 0).then_some(m);
        let f = s.fixed;
        let fixed_refresh = crate::diagnostics::fixed_mode(f.mode).map(|mode| FixedRefresh {
            mode: mode.into(),
            endpoint: if f.mode == 1 {
                CaptureEndpoint::DxgiRefreshEstimate
            } else {
                CaptureEndpoint::DisplayEvent
            },
            period_us: (f.period_us != 0).then_some(f.period_us),
            accepted: f.accepted,
            matched: f.decoded.samples,
            decode_to_display: metric(f.decoded),
            submit_to_display: metric(f.submitted),
            flip_minus_refresh: metric(f.error),
            late_refreshes: (f.error.samples != 0).then_some(f.late),
        });
        TimingSnapshot {
            contract: CONTRACT.into(),
            observed_us: s.observed_us,
            epoch: s.epoch,
            presenter: presenter.into(),
            fixed_one_pending_active: (s.handoff != 0).then_some(s.handoff == 2),
            fixed_refresh,
            stream_fps: s.fps,
            output_mode_hz: s.hz,
            buffer_busy_skips: s.busy,
            flip_age_us: (s.last_flip_us != 0)
                .then(|| s.observed_us.saturating_sub(s.last_flip_us)),
            capture_latency: s.capture.value(),
            graph_frames,
            vrr_policy: (s.policy.active != 0).then_some(s.policy),
            stream_stats: (s.stream.duration_us != 0).then_some(s.stream),
            cpu_submit_interval: metric(s.submit),
            cpu_prepare: metric(s.prep),
            independent_flip_interval: metric(s.flip),
            flip_minus_target: metric(s.error),
        }
    }
}
