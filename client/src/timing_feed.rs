//! Read-only `presentation-timing/1` JSON Lines contract. Durations are in
//! microseconds. Missing metrics mean no qualifying observations, never zero.
use serde::{Deserialize, Serialize};

pub const CONTRACT: &str = "presentation-timing/1";

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[repr(C)]
pub struct Quantiles {
    pub samples: u32,
    pub median_us: i32,
    pub p95_us: i32,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[repr(C)]
pub struct VrrPolicy {
    pub applied_us: u64,
    pub requested_us: u64,
    pub cap_us: u64,
    pub extra_us: u64,
    pub target_us: u64,
    pub samples: u64,
    pub coverage_frames: u64,
    pub coverage_misses: u64,
    pub coverage_window_us: u64,
    pub goal_ppm: u64,
    pub evaluated_us: u64,
    pub quality_ppm: u64,
    pub tolerance_us: u64,
    pub present_intervals: u64,
    pub present_hitches: u64,
    pub worst_added_us: u64,
    pub active: u32,
    pub evidence_valid: u32,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[repr(C)]
pub struct StreamStats {
    pub duration_us: u64,
    pub received: u64,
    pub missing: u64,
    pub decoded: u64,
    pub rendered: u64,
    pub pacing_skips: u64,
    pub decode_samples: u64,
    pub decode_us: u64,
    pub decode_queue_us: u64,
    pub after_output_us: u64,
    pub render_us: u64,
    pub live: u32,
    pub rtt_ms: u32,
    pub variance_ms: u32,
    pub smooth_valid: u32,
    pub smooth_percent: f64,
    pub host_frames: u64,
    pub host_min: u64,
    pub host_max: u64,
    pub host_sum: u64,
    #[serde(default)] pub received_bytes: u64,
    #[serde(default)] pub reassembly_us: u64,
    #[serde(default)] pub reassembly_samples: u64,
    #[serde(default)] pub received_mbps: f64,
    #[serde(default)] pub host_pacing_percent: f64,
    #[serde(default)] pub host_pacing_valid: u32,
    #[serde(skip)] pub gpu_draw_us: u32, // Vulkan HUD only; not part of presentation-timing/1.
    #[serde(default)] pub output_to_submit_us: u64,
    #[serde(default)] pub submit_samples: u64,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[repr(C)]
pub struct GraphFrame {
    pub frame: u64,
    pub submitted_us: u64,
    pub target_interval_us: u64,
    pub submit_interval_us: u64,
    pub display_interval_us: u64,
    pub buffer_us: u64,
    pub target_us: u64,
    pub extra_us: u64,
    pub network_offset_us: i64,
    pub decode_offset_us: i64,
    pub producer_offset_us: i64,
    pub valid: u32,
    pub display_kind: u32,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CaptureEndpoint {
    SubmitEstimate,
    DisplayEvent,
    DxgiRefreshEstimate,
    DxgiPresentWindow,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CaptureLatency {
    pub endpoint: CaptureEndpoint,
    pub median_us: u64,
    pub p95_us: u64,
    pub uncertainty_us: u64,
    pub eligible: u64,
    pub displayed: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FixedRefresh {
    pub mode: String,
    pub endpoint: CaptureEndpoint,
    pub period_us: Option<u32>,
    pub accepted: u32,
    pub matched: u32,
    pub decode_to_display: Option<Quantiles>,
    pub submit_to_display: Option<Quantiles>,
    /// Gated frames with a planned refresh and matched independent flip only.
    pub flip_minus_refresh: Option<Quantiles>,
    pub late_refreshes: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TimingSnapshot {
    pub contract: String,
    /// Monotonic clock local to this process; not UTC or an optical measurement.
    pub observed_us: u64,
    /// Do not compare counters or join intervals across epochs or sessions.
    pub epoch: u32,
    pub presenter: String,
    /// None: ordinary playback; false: synchronized qualification; true: display-ID gate active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed_one_pending_active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed_refresh: Option<FixedRefresh>,
    pub stream_fps: u32,
    pub output_mode_hz: u32,
    pub buffer_busy_skips: u32,
    pub flip_age_us: Option<u64>,
    pub cpu_submit_interval: Option<Quantiles>,
    pub cpu_prepare: Option<Quantiles>,
    pub independent_flip_interval: Option<Quantiles>,
    /// Signed display event minus its own scheduled target; positive is late.
    pub flip_minus_target: Option<Quantiles>,
    pub vrr_policy: Option<VrrPolicy>,
    pub stream_stats: Option<StreamStats>,
    pub capture_latency: Option<CaptureLatency>,
    #[serde(default)]
    pub graph_frames: Vec<GraphFrame>,
}

/// Declarative in-surface HUD: no script, GPU resource, or present callback.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LayoutFile {
    contract: String,
    scale_percent: u8,
    rows: Vec<Row>,
}
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
enum Row {
    IndependentFlipInterval = 1,
    FlipMinusTarget,
    CpuSubmitInterval,
    CpuPrepare,
    BufferBusySkips,
    StreamStats,
    VrrPolicy,
    FrametimeGraph,
    CaptureLatency,
    CompactVrr,
    #[serde(alias = "glass_estimate")]
    CaptureLatencyEstimate,
}

#[derive(Clone, Copy, Debug)]
pub struct StatsLayout([u8; 6]);
impl Default for StatsLayout {
    fn default() -> Self {
        Self([100, 6, 10, 11, 0, 0])
    }
}
impl StatsLayout {
    pub fn parse(json: &[u8]) -> Result<Self, String> {
        if json.len() > 4096 {
            return Err("stats layout exceeds 4 KiB".into());
        }
        let f: LayoutFile = serde_json::from_slice(json).map_err(|e| e.to_string())?;
        if f.contract != "stats-layout/1"
            || !(75..=175).contains(&f.scale_percent)
            || !(1..=5).contains(&f.rows.len())
        {
            return Err("expected stats-layout/1, 75..175 percent scale and 1..5 rows".into());
        }
        let mut packed = [0; 6];
        packed[0] = f.scale_percent;
        for (i, row) in f.rows.iter().enumerate() {
            if f.rows[..i].contains(row) {
                return Err("duplicate stats row".into());
            }
            packed[i + 1] = *row as u8;
        }
        Ok(Self(packed))
    }
    #[doc(hidden)]
    pub fn renderer_bytes(&self) -> &[u8; 6] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capture_latency_is_additive_and_labels_its_endpoint() {
        let mut json = serde_json::json!({ "contract": CONTRACT, "observed_us": 42,
            "epoch": 1, "presenter": "dxgi-standard", "stream_fps": 60, "output_mode_hz": 120,
            "buffer_busy_skips": 0 });
        assert!(serde_json::from_value::<TimingSnapshot>(json.clone()).unwrap().capture_latency.is_none());
        for (name, endpoint) in [("submit_estimate", CaptureEndpoint::SubmitEstimate),
                                 ("display_event", CaptureEndpoint::DisplayEvent),
                                 ("dxgi_refresh_estimate", CaptureEndpoint::DxgiRefreshEstimate),
                                 ("dxgi_present_window", CaptureEndpoint::DxgiPresentWindow)] {
            json["capture_latency"] = serde_json::json!({ "endpoint": name, "median_us": 2000,
                "p95_us": 3000, "uncertainty_us": 97, "eligible": 40, "displayed": 20 });
            let s: TimingSnapshot = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(s.capture_latency.as_ref().unwrap().endpoint, endpoint);
            assert_eq!(serde_json::to_value(s).unwrap()["capture_latency"], json["capture_latency"]);
        }
    }
    #[test]
    fn layout_preserves_order_and_rejects_unsupported_requests() {
        let example = br#"{"contract":"stats-layout/1","scale_percent":130,"rows":["flip_minus_target","cpu_prepare"]}"#;
        assert_eq!(
            StatsLayout::parse(example).unwrap().renderer_bytes(),
            &[130, 2, 4, 0, 0, 0]
        );
        assert_eq!(
            StatsLayout::default().renderer_bytes(),
            &[100, 6, 10, 11, 0, 0]
        );
        for row in ["capture_latency_estimate", "glass_estimate"] {
            let layout = serde_json::json!({"contract":"stats-layout/1", "scale_percent":100, "rows":[row]});
            assert_eq!(StatsLayout::parse(layout.to_string().as_bytes()).unwrap().renderer_bytes(), &[100, 11, 0, 0, 0, 0]);
        }
        let classic = br#"{"contract":"stats-layout/1","scale_percent":100,"rows":["frametime_graph","stream_stats","capture_latency","vrr_policy"]}"#;
        assert_eq!(
            StatsLayout::parse(classic).unwrap().renderer_bytes(),
            &[100, 8, 6, 9, 7, 0]
        );
        let text = std::str::from_utf8(example).unwrap();
        for invalid in [
            text.replace("layout/1", "layout/2"),
            text.replace("130", "10"),
            text.replace("cpu_prepare", "flip_minus_target"),
            text.replace("cpu_prepare", "panel_hz"),
        ] {
            assert!(StatsLayout::parse(invalid.as_bytes()).is_err());
        }
        assert!(StatsLayout::parse(&[b' '; 4097]).is_err());
    }
}
