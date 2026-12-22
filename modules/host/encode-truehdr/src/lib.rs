//! Built-in encoder adapters for NVIDIA TrueHDR and Windows Auto HDR.
//! Capture and output policy remain with the host and codec providers.

use vibeshine_sdk::encoder::RtxHdrSettings;

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "windows")]
pub use self::windows::{Outcome, TrueHdr, WindowsHdr};

/// Choose once per D3D11 session. Enabling an effect is a separate host decision.
pub fn use_auto_hdr(nvidia: bool, request_auto: bool) -> bool {
    request_auto || !nvidia
}

#[test]
fn windows_hdr_selection() {
    assert!(!use_auto_hdr(true, false));
    assert!(use_auto_hdr(true, true));
    assert!(use_auto_hdr(false, false));
    assert!(use_auto_hdr(false, true));
}

/// Overlay controls translated to the pinned Windows TrueHDR shim ABI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parameters {
    pub contrast: i32,
    pub saturation: i32,
    pub middle_gray: i32,
    pub peak_brightness: i32,
}

/// Native parameters and the color conversion required after the model.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowsTuning {
    pub parameters: Parameters,
    pub luminance_scale: f32,
    pub sdr_white_nits: f32,
}

impl From<RtxHdrSettings> for WindowsTuning {
    fn from(settings: RtxHdrSettings) -> Self {
        let peak = settings.peak_brightness.clamp(400, 2000);
        let luminance_scale = (f32::from(peak) / 1000.0).max(1.0);
        Self {
            parameters: Parameters {
                contrast: 100 + i32::from(settings.contrast.clamp(-100, 100)),
                saturation: 100 + i32::from(settings.saturation.clamp(-100, 100)),
                // Canary compensates the model's approximately 1000-nit cap
                // with linear-light expansion in its scRGB-to-PQ conversion.
                middle_gray: (f32::from(settings.middle_gray) / luminance_scale)
                    .round()
                    .clamp(10.0, 100.0) as i32,
                peak_brightness: i32::from(peak.min(1000)),
            },
            luminance_scale,
            sdr_white_nits: f32::from(100 + settings.sdr_brightness.clamp(0, 100)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compensates_the_canary_model_output_ceiling_in_linear_light() {
        let settings = RtxHdrSettings {
            contrast: -40,
            saturation: 15,
            middle_gray: 51,
            peak_brightness: 2000,
            sdr_brightness: 25,
            ..Default::default()
        };
        assert_eq!(
            WindowsTuning::from(settings),
            WindowsTuning {
                parameters: Parameters {
                    contrast: 60,
                    saturation: 115,
                    middle_gray: 26,
                    peak_brightness: 1000,
                },
                luminance_scale: 2.0,
                sdr_white_nits: 125.0,
            }
        );
    }
}
