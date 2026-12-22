//! Per-adapter fence shared by native AMF and FFmpeg's Windows AMF driver.
mod state;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use vibeshine_sdk::{
    encoder::{EncoderError, EncoderErrorKind, EncoderResult},
    lifecycle::{Cancellation, ProviderContext},
    logging::{FailureAction, Logger},
};

use crate::d3d11::{self, DeviceAdapter};

static GATE: state::Gate = state::Gate::new();
const AMD: u32 = 0x1002;
const STARTUP_WAIT: Duration = Duration::from_secs(1);
const VENDOR_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
pub(crate) enum Route {
    Native,
    #[cfg(vibeshine_ffmpeg)]
    Ffmpeg,
}

impl Route {
    fn startup(self) -> state::Operation {
        match self {
            Self::Native => state::Operation::NativeStartup,
            #[cfg(vibeshine_ffmpeg)]
            Self::Ffmpeg => state::Operation::FfmpegStartup,
        }
    }

    fn retirement(self) -> state::Operation {
        match self {
            Self::Native => state::Operation::NativeRetirement,
            #[cfg(vibeshine_ffmpeg)]
            Self::Ffmpeg => state::Operation::FfmpegRetirement,
        }
    }
}

pub(crate) struct Startup {
    pub(crate) selected: DeviceAdapter,
    pub(crate) runtime: Runtime,
    pub(crate) permit: Permit,
}

pub(crate) fn startup(
    requested: Option<&str>,
    route: Route,
    context: &ProviderContext,
) -> EncoderResult<Startup> {
    let cancellation = context.cancellation();
    let candidates = d3d11::adapters(requested, AMD).map_err(adapter_error)?;
    let end = Instant::now() + STARTUP_WAIT;
    let mut refusal: Option<(state::Refusal, String)> = None;
    for selected in candidates {
        let selected = selected.map_err(adapter_error)?;
        if cancellation.is_cancelled() {
            return Err(EncoderError::new(
                EncoderErrorKind::Interrupted,
                "AMD encoder startup was cancelled before entering the driver",
            ));
        }
        let id = u64::from_le_bytes(selected.luid());
        match GATE.begin(
            id,
            route.startup(),
            end.saturating_duration_since(Instant::now()),
        ) {
            Ok(permit) => {
                if let Some((reason, identity)) = refusal {
                    refused(reason, &identity).warn_action(
                        context.logger(),
                        "encoder.open",
                        FailureAction::UseFallback,
                        "AMD encoder could not use its first selected adapter",
                        "The encoder will attempt the next eligible AMD adapter.",
                    );
                }
                let identity = selected.identity();
                return Ok(Startup {
                    selected,
                    runtime: Runtime {
                        id,
                        identity: identity.clone(),
                        route,
                        cancellation: cancellation.clone(),
                        retiring: Arc::new(AtomicBool::new(false)),
                        logger: context.logger().clone(),
                    },
                    permit: Permit {
                        entry: permit,
                        identity,
                        startup_cancel: Some(cancellation),
                    },
                });
            }
            Err(reason) => {
                if !matches!(refusal, Some((state::Refusal::Contended, _))) {
                    refusal = Some((reason, selected.identity()));
                }
                if requested.is_some() {
                    break;
                }
            }
        }
    }
    Err(refusal.map_or_else(
        || {
            EncoderError::new(
                EncoderErrorKind::Unavailable,
                "DXGI found no matching AMD hardware adapter",
            )
        },
        |(reason, identity)| refused(reason, &identity),
    ))
}

pub(crate) struct Permit {
    entry: state::Entry,
    identity: String,
    startup_cancel: Option<Cancellation>,
}

pub(crate) fn call<T>(permit: &Permit, operation: impl FnOnce() -> T) -> EncoderResult<T> {
    let _watchdog = permit
        .entry
        .vendor_lifecycle(Instant::now() + VENDOR_TIMEOUT)
        .map_err(|reason| refused(reason, &permit.identity))?;
    Ok(operation())
}

pub(crate) fn ensure_eligible(permit: &Permit) -> EncoderResult<()> {
    if permit.entry.quarantined() {
        Err(refused(state::Refusal::Quarantined, &permit.identity))
    } else {
        Ok(())
    }
}

pub(crate) fn check_startup(permit: &Permit) -> EncoderResult<()> {
    ensure_eligible(permit)?;
    if permit
        .startup_cancel
        .as_ref()
        .is_some_and(Cancellation::is_cancelled)
    {
        return Err(EncoderError::new(
            EncoderErrorKind::Interrupted,
            "AMD encoder startup was cancelled",
        ));
    }
    Ok(())
}

pub(crate) fn start_call<T>(permit: &Permit, operation: impl FnOnce() -> T) -> EncoderResult<T> {
    check_startup(permit)?;
    call(permit, operation)
}

pub(crate) fn release<T>(permit: &Permit, resource: &mut Option<T>) -> EncoderResult<()> {
    if resource.is_some() {
        call(permit, || drop(resource.take()))?;
    }
    ensure_eligible(permit)
}

#[derive(Clone)]
pub(crate) struct Runtime {
    id: state::DeviceId,
    identity: String,
    route: Route,
    cancellation: Cancellation,
    retiring: Arc<AtomicBool>,
    logger: Logger,
}

impl Runtime {
    /// Established sessions can run concurrent vendor calls. Only a detached
    /// owner (or explicit cleanup) fences new lifecycle work during a call.
    pub(crate) fn observe<T>(&self, operation: impl FnOnce() -> T) -> T {
        let _entered = GATE.vendor_call(self.id, self.cancellation.clone(), self.retiring.clone());
        operation()
    }

    pub(crate) fn mark_retiring(&self) {
        self.retiring.store(true, Ordering::Release);
    }

    pub(crate) fn retirement_quarantined(&self) -> bool {
        (self.cancellation.is_cancelled() || self.retiring.load(Ordering::Acquire))
            && GATE.quarantined(self.id)
    }

    pub(crate) fn retirement(&self) -> EncoderResult<Permit> {
        GATE.begin(self.id, self.route.retirement(), VENDOR_TIMEOUT)
            .map(|entry| Permit {
                entry,
                identity: self.identity.clone(),
                startup_cancel: None,
            })
            .map_err(|reason| refused(reason, &self.identity))
    }

    pub(crate) fn warn_retained(&self, error: &EncoderError) {
        error.warn_action(
            &self.logger,
            "encoder.cleanup",
            FailureAction::Degrade,
            "The retiring AMD encoder is keeping its driver resources",
            "The host proceeds with stream cleanup and can assess other compatible routes.",
        );
    }

    #[cfg(vibeshine_ffmpeg)]
    pub(crate) fn warn_stall(&self, error: &EncoderError) {
        error.warn_action(
            &self.logger,
            "encoder.cleanup",
            FailureAction::Degrade,
            "The AMD encoder finished freeing its driver resources after the watchdog expired",
            "The host proceeds with stream cleanup and can assess other compatible routes.",
        );
    }
}

fn refused(reason: state::Refusal, identity: &str) -> EncoderError {
    match reason {
        state::Refusal::Contended => EncoderError::new(
            EncoderErrorKind::Interrupted,
            format!("A peer AMD operation still owns the lifecycle fence for adapter {identity}"),
        ),
        state::Refusal::Quarantined => EncoderError::new(
            EncoderErrorKind::Unavailable,
            format!(
                "AMD adapter {identity} exceeded its driver watchdog. Restart Vibeshine to retry it"
            ),
        ),
    }
}

fn adapter_error(error: windows::core::Error) -> EncoderError {
    EncoderError::new(
        EncoderErrorKind::Unavailable,
        format!(
            "DXGI could not verify an AMD hardware adapter (HRESULT {:#010x})",
            error.code().0
        ),
    )
}
