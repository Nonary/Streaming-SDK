//! Rate control policy for the profile on the VA display libavcodec will use.

use super::super::backend::{invalid, unsupported};
use std::ffi::{c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use vibeshine_sdk::encoder::{
    Codec, EncoderConfig, EncoderError, EncoderErrorKind, EncoderResult, TuningValue,
};
use vibeshine_sdk::logging::{FailureAction, Logger, Warning};

const CQP: u32 = 1;
const CBR: u32 = 2;
const VBR: u32 = 4;
const STRICT_REQUIREMENT: &str = "Preserve the configured one-frame VA-API bitrate buffer";

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Entrypoint {
    rate_control: u32,
    max_slices: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Capabilities {
    low_power: Entrypoint,
    normal: Entrypoint,
    verified: c_int,
    intel: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Plan {
    rate_control: u32,
    low_power: c_int,
    slices: c_int,
    buffer_size: c_int,
    qp: c_int,
}

#[repr(C)]
pub(super) struct Policy {
    select: unsafe extern "C" fn(*mut c_void, *const Capabilities, *mut Plan) -> c_int,
    opaque: *mut c_void,
}

pub(super) struct Configuration {
    strict: bool,
    av1: bool,
    frame_buffer_size: Option<i32>,
    slices: i32,
    qp: i32,
    result: Option<EncoderResult<Plan>>,
    relaxed_buffer: bool,
    normal_only: bool,
    normal_retry_available: bool,
}

impl Configuration {
    pub(super) fn from_request(config: &EncoderConfig, slices: i32) -> EncoderResult<Self> {
        let strict = match config.tuning.get("vaapi_strict_rc_buffer") {
            Some(TuningValue::Bool(value)) => *value,
            Some(_) => {
                return Err(invalid(
                    "The VA-API strict RC buffer setting requires a boolean",
                ));
            }
            None => false,
        };
        let av1 = config.codec == Codec::Av1;
        let max_qp = if av1 { 255 } else { 51 };
        let qp = match config.tuning.get("qp") {
            Some(TuningValue::Integer(value)) if (0..=max_qp).contains(value) => *value as i32,
            Some(_) => {
                return Err(EncoderError::new(
                    EncoderErrorKind::InvalidInput,
                    format!("VA-API constant QP must be an integer between 0 and {max_qp}"),
                ));
            }
            None => 28,
        };
        let frame_buffer_size = (i128::from(config.bitrate_bps)
            * i128::from(config.frame_rate.denominator))
        .checked_div(i128::from(config.frame_rate.numerator))
        .and_then(|size| i32::try_from(size.max(1)).ok());
        let configuration = Self {
            strict,
            av1,
            frame_buffer_size,
            slices,
            qp,
            result: None,
            relaxed_buffer: false,
            normal_only: false,
            normal_retry_available: false,
        };
        if strict && !cfg!(vibeshine_ffmpeg_vaapi_rc) {
            configuration.select(&Capabilities::default())?;
        }
        Ok(configuration)
    }

    pub(super) fn policy(&mut self) -> Policy {
        Policy {
            select: select_plan,
            opaque: ptr::from_mut(self).cast(),
        }
    }

    fn select(&self, caps: &Capabilities) -> EncoderResult<Plan> {
        if caps.verified == 0 {
            let error =
                unsupported("The selected VA-API device's rate control could not be verified");
            if self.strict {
                return Err(error.with_requirement(STRICT_REQUIREMENT));
            }
            if self.normal_only {
                return Err(error);
            }
            return Ok(Plan::default());
        }
        let prefer_frame_buffer = self.strict || self.av1 || caps.intel != 0;
        let frame_buffer = self.frame_buffer_size.filter(|_| prefer_frame_buffer);
        if self.strict && frame_buffer.is_none() {
            return Err(
                unsupported("The one-frame VA-API buffer exceeds codec limits")
                    .with_requirement(STRICT_REQUIREMENT),
            );
        }
        let entrypoints = [(1, caps.low_power), (0, caps.normal)];
        for (low_power, entry) in entrypoints.into_iter().skip(usize::from(self.normal_only)) {
            let modes = entry.rate_control;
            let rate_control = if modes & VBR != 0 && frame_buffer.is_some() {
                VBR
            } else if modes & CBR != 0 {
                CBR
            } else if modes & VBR != 0 {
                VBR
            } else if modes & CQP != 0 && !self.strict {
                CQP
            } else {
                continue;
            };
            return Ok(Plan {
                rate_control,
                low_power,
                slices: self
                    .slices
                    .min(i32::try_from(entry.max_slices).unwrap_or(i32::MAX)),
                buffer_size: if rate_control == CQP {
                    0
                } else {
                    frame_buffer.unwrap_or(0)
                },
                qp: if rate_control == CQP { self.qp } else { 0 },
            });
        }
        if self.strict {
            Err(unsupported(
                "No usable entrypoint for the selected VA-API codec profile reported VBR or CBR",
            )
            .with_requirement(STRICT_REQUIREMENT))
        } else {
            Err(unsupported(
                "The selected VA-API codec profile has no usable encoding entrypoint with supported rate control",
            ))
        }
    }

    pub(super) fn retry_normal(&mut self) -> bool {
        if !self.normal_retry_available {
            return false;
        }
        self.normal_only = true;
        self.normal_retry_available = false;
        self.result = None;
        true
    }

    pub(super) fn open_error(&mut self, native_error: EncoderError) -> EncoderError {
        if let Some(Err(error)) = self.result.take() {
            error
        } else if self.strict {
            native_error.with_requirement(STRICT_REQUIREMENT)
        } else {
            native_error
        }
    }

    pub(super) fn log_open(&self, logger: &Logger) {
        let warn = |warning: &str, reason: &str, outcome: &str| {
            let _ = logger.record_warning(
                Warning::new(warning, reason, outcome)
                    .for_operation("encoder.open", FailureAction::UseFallback),
            );
        };
        let Some(Ok(plan)) = self
            .result
            .as_ref()
            .filter(|result| result.as_ref().is_ok_and(|plan| plan.rate_control != 0))
        else {
            warn(
                "VA-API settings could not be verified",
                "The build or VA-API driver could not report the profile's capabilities",
                "FFmpeg selected compatible rate control and slice settings for the negotiated format.",
            );
            return;
        };
        if plan.slices < self.slices {
            warn(
                "VA-API reduced the requested slice count",
                "The selected profile and entrypoint did not verify support for the requested slice count",
                &format!("The encoder uses {} slices per frame.", plan.slices),
            );
        }
        if plan.rate_control == CQP {
            // Zero tells FFmpeg to use the codec's default constant QP, as with
            // the private qp option used by Canary.
            let outcome = if plan.qp == 0 {
                "The encoder uses the codec's default constant QP without a bitrate limit.".into()
            } else {
                format!(
                    "The encoder uses constant QP {} without a bitrate limit.",
                    plan.qp
                )
            };
            warn(
                "VA-API bitrate control is unavailable",
                "The selected profile and entrypoint did not report VBR or CBR support",
                &outcome,
            );
        } else if self.relaxed_buffer {
            warn(
                "The preferred one-frame VA-API buffer is too large",
                "The requested bitrate and frame rate exceed the codec's buffer size limit",
                "The encoder uses the default one-second bitrate buffer.",
            );
        }
    }
}

unsafe extern "C" fn select_plan(
    opaque: *mut c_void,
    caps: *const Capabilities,
    plan: *mut Plan,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        // This callback is synchronous. The Rust caller owns Configuration
        // through open, and both capability and plan allocations live in C.
        let (configuration, caps, plan) =
            unsafe { (&mut *opaque.cast::<Configuration>(), &*caps, &mut *plan) };
        let result = configuration.select(caps);
        configuration.relaxed_buffer =
            (configuration.av1 || caps.intel != 0) && configuration.frame_buffer_size.is_none();
        if let Ok(selected) = result.as_ref() {
            *plan = *selected;
            configuration.normal_retry_available = selected.low_power != 0
                && configuration
                    .select(&Capabilities {
                        low_power: Entrypoint::default(),
                        ..*caps
                    })
                    .is_ok();
        }
        let failed = result.is_err();
        configuration.result = Some(result);
        c_int::from(failed)
    }))
    .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Configuration {
        Configuration {
            strict: false,
            av1: false,
            frame_buffer_size: Some(500_500),
            slices: 8,
            qp: 31,
            result: None,
            relaxed_buffer: false,
            normal_only: false,
            normal_retry_available: false,
        }
    }

    #[test]
    fn normal_only_driver_keeps_the_default_cbr_and_clamps_slices() {
        let caps = Capabilities {
            verified: 1,
            normal: Entrypoint {
                rate_control: VBR | CBR,
                max_slices: 2,
            },
            ..Capabilities::default()
        };
        assert_eq!(
            request().select(&caps).unwrap(),
            Plan {
                rate_control: CBR,
                slices: 2,
                ..Plan::default()
            }
        );
    }

    #[test]
    fn intel_and_av1_prefer_vbr_with_one_frame_of_buffer() {
        let mut caps = Capabilities {
            verified: 1,
            intel: 1,
            low_power: Entrypoint {
                rate_control: VBR | CBR,
                max_slices: 32,
            },
            ..Capabilities::default()
        };
        let expected = Plan {
            rate_control: VBR,
            low_power: 1,
            slices: 8,
            buffer_size: 500_500,
            qp: 0,
        };
        let mut request = request();
        assert_eq!(request.select(&caps).unwrap(), expected);
        caps.intel = 0;
        request.av1 = true;
        assert_eq!(request.select(&caps).unwrap(), expected);
    }

    #[test]
    fn strict_buffer_chooses_verified_cbr_before_declining_cqp_only() {
        let mut caps = Capabilities {
            verified: 1,
            low_power: Entrypoint {
                rate_control: CQP,
                max_slices: 32,
            },
            normal: Entrypoint {
                rate_control: CBR,
                max_slices: 4,
            },
            ..Capabilities::default()
        };
        let mut request = request();
        assert_eq!(
            request.select(&caps).unwrap(),
            Plan {
                rate_control: CQP,
                low_power: 1,
                slices: 8,
                qp: 31,
                buffer_size: 0
            }
        );
        request.strict = true;
        assert_eq!(
            request.select(&caps).unwrap(),
            Plan {
                rate_control: CBR,
                low_power: 0,
                slices: 4,
                buffer_size: 500_500,
                qp: 0
            }
        );
        caps.normal.rate_control = CQP;
        assert_eq!(
            request.select(&caps).unwrap_err().requirement(),
            Some(STRICT_REQUIREMENT)
        );
        assert_eq!(
            request
                .select(&Capabilities::default())
                .unwrap_err()
                .requirement(),
            Some(STRICT_REQUIREMENT)
        );
        caps.normal.rate_control = VBR;
        request.frame_buffer_size = None;
        assert_eq!(
            request.select(&caps).unwrap_err().requirement(),
            Some(STRICT_REQUIREMENT)
        );
    }

    #[test]
    fn encoder_reports_slice_and_bitrate_degradation_on_success() {
        use std::sync::{Arc, Mutex};
        use vibeshine_sdk::logging::Diagnostic;

        let warnings = Arc::new(Mutex::new(Vec::new()));
        let logger = Logger::with_diagnostics({
            let warnings = warnings.clone();
            move |diagnostic| {
                if let Diagnostic::Warning(warning) = diagnostic {
                    warnings.lock().unwrap().push(warning.clone());
                }
                Ok(())
            }
        });
        let mut request = request();
        request.result = Some(request.select(&Capabilities {
            verified: 1,
            normal: Entrypoint {
                rate_control: CQP,
                max_slices: 2,
            },
            ..Capabilities::default()
        }));
        request.log_open(&logger);
        let warnings = warnings.lock().unwrap();
        assert_eq!(warnings.len(), 2);
        assert!(
            warnings
                .iter()
                .all(|warning| warning.action == FailureAction::UseFallback)
        );
        assert!(warnings[0].outcome.contains("2 slices per frame"));
        assert!(
            warnings[1]
                .outcome
                .contains("constant QP 31 without a bitrate limit")
        );
    }

    #[test]
    fn low_power_retry_requires_a_verified_normal_entrypoint() {
        let mut request = request();
        request.strict = true;
        let mut caps = Capabilities {
            verified: 1,
            low_power: Entrypoint {
                rate_control: VBR,
                max_slices: 4,
            },
            normal: Entrypoint {
                rate_control: CQP,
                max_slices: 4,
            },
            ..Capabilities::default()
        };
        let use_caps = |request: &mut Configuration, caps: &Capabilities| {
            let policy = request.policy();
            let mut plan = Plan::default();
            let code = unsafe { (policy.select)(policy.opaque, caps, &mut plan) };
            (code, plan)
        };
        assert_eq!(use_caps(&mut request, &caps).1.low_power, 1);
        assert!(!request.retry_normal());

        caps.normal.rate_control = CBR;
        assert_eq!(use_caps(&mut request, &caps).1.low_power, 1);
        assert!(request.retry_normal());
        let (code, plan) = use_caps(&mut request, &caps);
        assert_eq!(
            (code, plan.low_power, plan.rate_control, plan.buffer_size),
            (0, 0, CBR, 500_500)
        );
        assert!(!request.retry_normal());
        assert_ne!(use_caps(&mut request, &Capabilities::default()).0, 0);
    }
}
