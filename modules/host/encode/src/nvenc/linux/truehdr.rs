//! Keep NVIDIA's TrueHDR stream, scratch images and lease retirement inside
//! the CUDA context that owns this encoder.
use super::{Copy2d, DmaBufFrame, Error, GpuFailure, Kind, Result, convert, interop};
use libloading::Library;
use std::ffi::{c_int, c_void};
use std::ptr::null_mut;
use std::time::{Duration, Instant};
use vibeshine_encode_truehdr::linux::{GpuProcessor, OpenFailure, runtime_root};
use vibeshine_sdk::encoder::RtxHdrSettings;
use vibeshine_sdk::lifecycle::CleanupFailure;
use vibeshine_sdk::logging::{FailureAction, Logger};
use vibeshine_sdk::outcome::Decision;

type CopyArray = unsafe extern "C" fn(*const Copy2d, *mut c_void) -> c_int;

#[derive(Default)]
pub(super) struct TrueHdr {
    active: Option<((u32, u32), GpuProcessor)>,
    retry_at: Option<Instant>,
    fallback: Option<NeutralFallback>,
}

struct NeutralFallback {
    cause: Error,
    decision: Option<Decision>,
}

impl TrueHdr {
    pub(super) fn waiting_to_retry(&self) -> bool {
        self.retry_at.is_some_and(|retry| Instant::now() < retry)
    }

    pub(super) fn settings_changed(&mut self, enabled: bool) {
        self.retry_at = None;
        if !enabled {
            self.fallback = None;
        }
    }

    pub(super) fn apply(
        &mut self,
        library: &Library,
        input: interop::Array,
        frame: &DmaBufFrame,
        settings: RtxHdrSettings,
        logger: &Logger,
    ) -> std::result::Result<convert::PackedInput, GpuFailure> {
        if !input.rgba8 {
            return Err(GpuFailure::FeatureUnavailable(Error::new(
                Kind::Unsupported,
                "NVIDIA TrueHDR requires an RGBA8 capture texture",
            )));
        }
        let copy: CopyArray =
            symbol(library, b"cuMemcpy2DAsync_v2\0").map_err(GpuFailure::FeatureUnavailable)?;
        let size = (frame.width, frame.height);
        if self.active.as_ref().is_some_and(|(dims, _)| *dims != size) {
            match self.retire() {
                Ok(()) => (),
                Err(GpuFailure::Unsettled(error)) => return Err(GpuFailure::Unsettled(error)),
                Err(GpuFailure::Fallback(error) | GpuFailure::FeatureUnavailable(error)) => {
                    CleanupFailure::new(error.reason()).warn(
                        logger,
                        "Could not release an idle NVIDIA RTX HDR processor",
                        "The encoder can retry with the new input dimensions.",
                    );
                }
            }
        }
        if self.active.is_none() {
            // SAFETY: the owning NVENC CUDA context remains current and the
            // effect is retired on the same encoder thread.
            match unsafe {
                GpuProcessor::open_in_current_context(&runtime_root(), size, settings, logger)
            } {
                Ok(processor) => self.active = Some((size, processor)),
                Err(OpenFailure::Unsettled(reason)) => {
                    // The processor already tried both stream and context
                    // retirement while it still owned the setup resources.
                    return Err(GpuFailure::Unsettled(Error::new(Kind::Interrupted, reason)));
                }
                Err(OpenFailure::Retired(reason)) => {
                    return Err(GpuFailure::FeatureUnavailable(Error::new(
                        Kind::Unavailable,
                        reason,
                    )));
                }
            }
        }
        let (_, processor) = self.active.as_mut().expect("active RTX HDR effect");
        let row_bytes = frame.width as usize * 4;
        // SAFETY: the materialized RGBA8 array remains mapped until this call
        // returns a settled result. Both buffers use the current context.
        let result = unsafe {
            processor.process(settings, |input_image, stream| {
                let layout = Copy2d {
                    src_x_in_bytes: 0,
                    src_y: 0,
                    src_type: 3, // CU_MEMORYTYPE_ARRAY
                    src_host: null_mut(),
                    src_device: 0,
                    src_array: input.handle,
                    src_pitch: 0,
                    dst_x_in_bytes: 0,
                    dst_y: 0,
                    dst_type: 2, // CU_MEMORYTYPE_DEVICE
                    dst_host: null_mut(),
                    dst_device: input_image.pointer,
                    dst_array: null_mut(),
                    dst_pitch: input_image.pitch,
                    width_in_bytes: row_bytes,
                    height: frame.height as usize,
                };
                if copy(&layout, stream) == 0 {
                    Ok(())
                } else {
                    Err("CUDA could not copy the SDR texture into the NVIDIA RTX HDR input")
                }
            })
        };
        match result {
            Ok(output) => Ok(convert::PackedInput {
                pointer: output.pointer,
                pitch: output.pitch,
                width: frame.width,
                height: frame.height,
            }),
            Err(error) if error.retired => Err(GpuFailure::FeatureUnavailable(Error::new(
                Kind::Unavailable,
                error.cause,
            ))),
            Err(error) => Err(GpuFailure::Unsettled(Error::new(
                Kind::Interrupted,
                error.cause,
            ))),
        }
    }

    pub(super) fn fallback(&mut self, error: Error) {
        self.retry_at = Some(Instant::now() + Duration::from_secs(1));
        if self
            .fallback
            .as_ref()
            .is_none_or(|current| current.cause != error)
        {
            self.fallback = Some(NeutralFallback {
                cause: error,
                decision: None,
            });
        }
    }

    pub(super) fn neutral_selected(&mut self, logger: &Logger) -> Option<Decision> {
        let fallback = self.fallback.as_mut()?;
        Some(fallback.decision.get_or_insert_with(|| {
            Decision::explained(
                logger,
                fallback.cause.warning(
                    "encoder.nvenc.rtx_hdr",
                    FailureAction::Degrade,
                    "NVIDIA RTX HDR is unavailable",
                    "The encoder uses neutral SDR-to-PQ conversion and retains the negotiated HDR format.",
                ),
            )
        }).clone())
    }

    pub(super) fn clear_warning(&mut self) {
        self.retry_at = None;
        self.fallback = None;
    }

    pub(super) fn retire(&mut self) -> std::result::Result<(), GpuFailure> {
        let Some((_, effect)) = &self.active else {
            return Ok(());
        };
        // SAFETY: encoder operations and retirement are serial in this context.
        if !unsafe { effect.is_idle() } {
            return Err(GpuFailure::Unsettled(Error::new(
                Kind::Interrupted,
                "The NVIDIA RTX HDR effect may still reference its GPU images",
            )));
        }
        let (_, effect) = self.active.take().expect("effect checked idle");
        unsafe { effect.retire() }
            .map_err(|reason| GpuFailure::Fallback(Error::new(Kind::Failed, reason)))
    }
}

fn symbol<T: Copy>(library: &Library, name: &[u8]) -> Result<T> {
    // SAFETY: call sites supply NVIDIA's ABI for this installed driver.
    unsafe { library.get::<T>(name) }
        .map(|symbol| *symbol)
        .map_err(|_| {
            Error::new(
                Kind::Unavailable,
                "The NVIDIA device lacks the required RTX HDR CUDA operations",
            )
        })
}

#[cfg(feature = "native-nvenc")]
pub(crate) fn permits_neutral(
    config: &vibeshine_sdk::encoder::EncoderConfig,
    settings: RtxHdrSettings,
) -> bool {
    settings.enabled
        || config.tuning.get("rtx_hdr") == Some(&vibeshine_sdk::encoder::TuningValue::Bool(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use vibeshine_sdk::logging::Diagnostic;

    #[test]
    fn neutral_outcome_keeps_failed_effect_cause_and_resets_after_recovery() {
        let (warnings, observed) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |diagnostic| {
            if let Diagnostic::Warning(warning) = diagnostic {
                warnings.send(warning.clone()).unwrap();
            }
            Err(std::io::ErrorKind::BrokenPipe.into())
        });
        let mut effect = TrueHdr::default();
        assert!(effect.neutral_selected(&logger).is_none());
        effect.fallback(
            Error::new(
                Kind::Unavailable,
                "The NVIDIA RTX HDR runtime is unavailable",
            )
            .with_audit_id(712),
        );
        assert!(effect.waiting_to_retry());
        assert!(observed.try_recv().is_err());

        let decision = effect.neutral_selected(&logger).unwrap();
        decision.check_result(true).unwrap();
        let warning = decision.explanation().unwrap();
        assert_eq!(warning.action, FailureAction::Degrade);
        assert_eq!(warning.audit_id, Some(712));
        assert!(warning.outcome.contains("neutral SDR-to-PQ"));
        assert_eq!(observed.try_recv().unwrap(), *warning);
        assert_eq!(effect.neutral_selected(&logger), Some(decision));
        assert!(observed.try_recv().is_err());

        effect.clear_warning();
        assert!(effect.neutral_selected(&logger).is_none());
        assert!(!effect.waiting_to_retry());
        effect.fallback(Error::new(Kind::Unavailable, "The effect could not load"));
        effect.settings_changed(false);
        assert!(effect.neutral_selected(&logger).is_none());
        assert!(observed.try_recv().is_err());
    }
}
