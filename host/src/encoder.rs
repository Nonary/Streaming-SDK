//! Version-one encoder provider contract. The host owns selection, fallback,
//! stream admission and termination. Providers own their encoder resources.

use std::collections::BTreeMap;
use std::fmt;

use crate::lifecycle::{CleanupResult, ProviderContext};
use crate::logging::{FailureAction, Logger, Warning};
use crate::outcome::{Decision, Disposition};

mod error;
mod frame;

pub use error::{EncoderError, EncoderErrorKind, EncoderResult};
pub use frame::{
    Chromaticity, ColorInfo, ColorRange, ColorSpace, CpuFrame, CpuPlane, EncoderFrame, FrameKind,
    HdrMetadata, NativeFormat, NativeFrame, NativeResource, NativeResourceLease, NativeSync,
    PixelFormat,
};

#[cfg(all(feature = "worker", target_os = "linux"))]
pub mod worker;

/// Syntactic check for one provider or backend identifier. This does not
/// establish that the provider is registered or compatible with a request.
pub fn valid_backend_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

/// A selection can name one backend or a qualified provider/backend pair.
pub fn valid_preference(value: &str) -> bool {
    match value.split_once('/') {
        None => valid_backend_id(value),
        Some((provider, backend)) => valid_backend_id(provider) && valid_backend_id(backend),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub enum Codec {
    H264,
    Hevc,
    Av1,
    PyroWave,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub enum BitDepth {
    Eight,
    Ten,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub enum Chroma {
    Yuv420,
    Yuv444,
}

/// Frames per second as a fraction. For example, 59.94 FPS is 60000/1001.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "json", serde(deny_unknown_fields))]
pub struct FrameRate {
    pub numerator: u32,
    pub denominator: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub enum TuningValue {
    Bool(bool),
    Integer(i64),
    Text(String),
}

/// Effective RTX HDR values for this stream. The trusted session determines
/// whether the captured application is eligible before enabling conversion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "json", serde(deny_unknown_fields))]
pub struct RtxHdrSettings {
    pub enabled: bool,
    pub sdr_brightness: i16,
    pub contrast: i16,
    pub saturation: i16,
    pub middle_gray: i16,
    pub peak_brightness: i16,
}

impl Default for RtxHdrSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            sdr_brightness: 0,
            contrast: 0,
            saturation: 0,
            middle_gray: 50,
            peak_brightness: 1000,
        }
    }
}

impl RtxHdrSettings {
    /// HDR10 metadata for a frame synthesized from SDR with these settings.
    /// Native HDR input retains its own mastering and content light metadata.
    pub fn mastering_metadata(self) -> HdrMetadata {
        let peak = self.peak_brightness.clamp(400, 2000) as u16;
        HdrMetadata {
            primaries: [
                Chromaticity { x: 35400, y: 14600 },
                Chromaticity { x: 8500, y: 39850 },
                Chromaticity { x: 6550, y: 2300 },
            ],
            white_point: Chromaticity { x: 15635, y: 16450 },
            min_mastering_luminance: 1,
            max_mastering_luminance: u32::from(peak) * 10_000,
            max_content_light_level: peak,
            max_frame_average_light_level: peak / 4,
        }
    }

    pub fn from_tuning(tuning: &BTreeMap<String, TuningValue>) -> EncoderResult<Self> {
        let defaults = Self::default();
        let enabled = match tuning
            .get("rtx_hdr_active")
            .or_else(|| tuning.get("rtx_hdr"))
        {
            Some(TuningValue::Bool(value)) => *value,
            None => defaults.enabled,
            _ => return Err(invalid_rtx_hdr()),
        };
        let integer = |key: &str, fallback| match tuning.get(key) {
            Some(TuningValue::Integer(value)) => {
                i16::try_from(*value).map_err(|_| invalid_rtx_hdr())
            }
            None => Ok(fallback),
            _ => Err(invalid_rtx_hdr()),
        };
        let settings = Self {
            enabled,
            sdr_brightness: integer("rtx_hdr_sdr_brightness", defaults.sdr_brightness)?,
            contrast: integer("rtx_hdr_contrast", defaults.contrast)?,
            saturation: integer("rtx_hdr_saturation", defaults.saturation)?,
            middle_gray: integer("rtx_hdr_middle_gray", defaults.middle_gray)?,
            peak_brightness: integer("rtx_hdr_peak_brightness", defaults.peak_brightness)?,
        };
        settings.validate()?;
        Ok(settings)
    }

    pub fn validate(self) -> EncoderResult<()> {
        if !(0..=100).contains(&self.sdr_brightness)
            || !(-100..=100).contains(&self.contrast)
            || !(-100..=100).contains(&self.saturation)
            || !(10..=100).contains(&self.middle_gray)
            || !(400..=2000).contains(&self.peak_brightness)
        {
            return Err(invalid_rtx_hdr());
        }
        Ok(())
    }

    pub fn write_tuning(self, tuning: &mut BTreeMap<String, TuningValue>) -> EncoderResult<()> {
        self.validate()?;
        tuning.insert("rtx_hdr_active".into(), TuningValue::Bool(self.enabled));
        for (key, value) in [
            ("rtx_hdr_sdr_brightness", self.sdr_brightness),
            ("rtx_hdr_contrast", self.contrast),
            ("rtx_hdr_saturation", self.saturation),
            ("rtx_hdr_middle_gray", self.middle_gray),
            ("rtx_hdr_peak_brightness", self.peak_brightness),
        ] {
            tuning.insert(key.into(), TuningValue::Integer(i64::from(value)));
        }
        Ok(())
    }
}

fn invalid_rtx_hdr() -> EncoderError {
    EncoderError::new(
        EncoderErrorKind::InvalidInput,
        "The RTX HDR tuning has an invalid type or value",
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub enum PyroWaveFraming {
    Records,
    LengthPrefixed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "json", serde(deny_unknown_fields))]
pub struct PyroWaveConfig {
    /// Negotiated video wire rate after the session reserves audio and control bandwidth.
    pub wire_bitrate_bps: u64,
    pub packet_size: u32,
    pub frame_header_bytes: u32,
    pub min_parity_shards: u32,
    pub critical_fec_percentage: u8,
    pub framing: PyroWaveFraming,
    /// Zero means the corresponding peer limit was not measured.
    pub peer_link_bps: u64,
    pub peer_pace_bps: u64,
}

/// Negotiated output and the input route available to produce it. A provider
/// may reject a setting it cannot honor. Only the host can change this request.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "json", serde(deny_unknown_fields))]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub frame_rate: FrameRate,
    /// Codec payload rate in bits per second.
    pub bitrate_bps: u64,
    pub codec: Codec,
    pub bit_depth: BitDepth,
    pub chroma: Chroma,
    pub color: ColorInfo,
    /// Zero leaves the slice count to the codec.
    pub slices_per_frame: u16,
    /// Zero leaves the maximum to the codec.
    pub max_reference_frames: u16,
    pub intra_refresh: bool,
    pub low_latency: bool,
    /// Operator or trusted adapter supplied device identity for this route.
    pub adapter: Option<String>,
    pub input: FrameKind,
    pub pyrowave: Option<PyroWaveConfig>,
    /// Provider-specific options from trusted settings.
    pub tuning: BTreeMap<String, TuningValue>,
}

impl EncoderConfig {
    pub fn new(
        codec: Codec,
        width: u32,
        height: u32,
        frame_rate: FrameRate,
        bitrate_bps: u64,
        input: FrameKind,
    ) -> Self {
        Self {
            width,
            height,
            frame_rate,
            bitrate_bps,
            codec,
            bit_depth: BitDepth::Eight,
            chroma: Chroma::Yuv420,
            color: ColorInfo::default(),
            slices_per_frame: 1,
            max_reference_frames: 0,
            intra_refresh: false,
            low_latency: true,
            adapter: None,
            input,
            pyrowave: None,
            tuning: BTreeMap::new(),
        }
    }

    /// Validate shared invariants before probing. Device and codec limits are
    /// checked by the provider against the same request at probe and open.
    pub fn validate(&self) -> EncoderResult<()> {
        use EncoderErrorKind::InvalidInput;

        if self.width == 0 || self.height == 0 {
            return Err(EncoderError::new(
                InvalidInput,
                "Output dimensions must be positive",
            ));
        }
        if self.frame_rate.numerator == 0
            || self.frame_rate.denominator == 0
            || self.bitrate_bps == 0
        {
            return Err(EncoderError::new(
                InvalidInput,
                "Frame rate and payload bitrate must be positive",
            ));
        }
        if self.color.hdr.is_some() && self.color.space != ColorSpace::Bt2020Pq {
            return Err(EncoderError::new(
                InvalidInput,
                "HDR mastering metadata requires BT.2020 PQ output",
            ));
        }
        if (self.codec == Codec::PyroWave) != self.pyrowave.is_some() {
            return Err(EncoderError::new(
                InvalidInput,
                "PyroWave requires negotiated framing and wire bandwidth",
            ));
        }
        if let Some(wire) = self.pyrowave
            && (wire.wire_bitrate_bps < self.bitrate_bps
                || wire.packet_size == 0
                || wire.frame_header_bytes == 0)
        {
            return Err(EncoderError::new(
                InvalidInput,
                "The PyroWave packet or wire budget is invalid",
            ));
        }
        Ok(())
    }
}

/// Discovery describes potential routes. It does not establish that the
/// current device, driver and exact configuration are usable.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "json", serde(deny_unknown_fields))]
pub struct EncoderCandidate {
    pub id: String,
    pub name: String,
    pub hardware: bool,
    pub codecs: Vec<Codec>,
    pub inputs: Vec<FrameKind>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "json", serde(deny_unknown_fields))]
pub struct PyroWaveFrame {
    /// Bytes through the final critical record, or zero if unavailable.
    pub critical_bytes: usize,
    pub detail_fec_percentage: u8,
    pub frame_wire_budget: usize,
}

/// Complete coded output in submission order with its original source timing.
pub struct AccessUnit {
    pub bytes: Vec<u8>,
    pub sequence: u64,
    pub timestamp_ns: u64,
    pub keyframe: bool,
    pub after_reference_invalidation: bool,
    pub pyrowave: Option<PyroWaveFrame>,
}

impl fmt::Debug for AccessUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccessUnit")
            .field("byte_len", &self.bytes.len())
            .field("sequence", &self.sequence)
            .field("timestamp_ns", &self.timestamp_ns)
            .field("keyframe", &self.keyframe)
            .field(
                "after_reference_invalidation",
                &self.after_reference_invalidation,
            )
            .field("pyrowave", &self.pyrowave)
            .finish()
    }
}

#[derive(Debug)]
pub enum SubmitResult {
    /// The provider accepted this frame and must eventually return exactly one
    /// matching access unit from `poll` or `drain`, or report an error.
    Accepted,
    /// The provider has not read, queued, or otherwise accepted the frame.
    Busy(EncoderFrame),
}

#[derive(Debug)]
pub enum DrainResult {
    Output(AccessUnit),
    Pending,
    Complete,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub enum EncoderControl {
    RequestKeyframe,
    InvalidateReferences {
        first: u64,
        last: u64,
    },
    /// Bits per second. The payload rate for conventional codecs and the video
    /// wire budget for PyroWave, with its negotiated peer caps still applied.
    SetBitrate(u64),
    SetHdrMetadata(HdrMetadata),
    /// Change effective HDR processing without changing the negotiated output
    /// color space. Available to isolated encoder protocol version 1.1.
    SetRtxHdr(RtxHdrSettings),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub enum ControlResult {
    Applied,
    Unsupported,
    /// The provider cannot make this change in place. The host owns replacement.
    Reopen,
}

/// Check one control acknowledgement before trusting the claimed settings.
/// A contract violation leaves the session available for the next control.
pub fn check_control_reply(
    result: EncoderResult<ControlResult>,
    decision: &mut Decision,
    logger: &Logger,
) -> EncoderResult<ControlResult> {
    let checked = decision.check_result(result.is_ok()).and_then(|()| {
        if matches!(
            result,
            Ok(ControlResult::Unsupported | ControlResult::Reopen)
        ) && decision.disposition() == Disposition::Fulfilled
        {
            return Err("The control was not applied in place and had no explanation");
        }
        Ok(())
    });
    if let Err(reason) = checked {
        let effect = if result.is_ok() {
            "The host could not confirm the requested encoder control. A later control can still run."
        } else {
            "The host keeps the original encoder error."
        };
        let mut warning = Warning::new(
            "Plugin operation outcome violated its contract",
            reason,
            effect,
        )
        .for_operation("encoder.control", FailureAction::FailOperation);
        warning.audit_id = result
            .as_ref()
            .err()
            .and_then(EncoderError::audit_id)
            .or_else(|| decision.explanation().and_then(|prior| prior.audit_id));
        let mut local_error = EncoderError::new(EncoderErrorKind::Failed, reason);
        if let Some(audit_id) = warning.audit_id {
            local_error = local_error.with_audit_id(audit_id);
        }
        *decision = Decision::explained(logger, warning);
        return result.and(Err(local_error));
    }
    result
}

/// Optional progress information for one encoder instance. If obtaining the
/// hint fails, keep polling normally and use only the queue and drain bounds.
pub struct OutputReadiness {
    logger: crate::logging::Logger,
    disabled: bool,
}

impl OutputReadiness {
    pub fn new(logger: crate::logging::Logger) -> Self {
        Self {
            logger,
            disabled: false,
        }
    }

    pub fn query(&mut self, session: &mut dyn EncoderSession) -> bool {
        if self.disabled {
            return false;
        }
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| session.output_due()))
                .unwrap_or_else(|_| {
                    Err(EncoderError::new(
                        EncoderErrorKind::Interrupted,
                        "The encoder readiness query panicked",
                    ))
                });
        match result {
            Ok(due) => due,
            Err(error) => {
                self.disabled = true;
                error.warn_action(
                    &self.logger,
                    "encoder.output_due",
                    crate::logging::FailureAction::Degrade,
                    "Encoder output readiness is unavailable",
                    "Encoding and polling continue without readiness hints for this instance.",
                );
                false
            }
        }
    }
}

/// One encoder instance. Operations and release run on the owning layer
/// thread. Never use `Busy` for a frame already read or accepted. Retain input
/// leases through asynchronous reads and release them promptly after completion.
/// The first coded output after open must let the receiver initialize its
/// decoder, including any codec headers required alongside the first keyframe.
/// Log user-visible failures and degradations with the scoped SDK logger.
pub trait EncoderSession {
    fn submit(&mut self, frame: EncoderFrame) -> EncoderResult<SubmitResult> {
        self.submit_reported(frame, &mut Default::default())
    }

    /// Settle the frame after accepting it or returning the original input
    /// under backpressure. Carry any changed user-requested feature here.
    fn submit_reported(
        &mut self,
        frame: EncoderFrame,
        decision: &mut crate::outcome::Decision,
    ) -> EncoderResult<SubmitResult>;

    /// Whether the next output from previously accepted work is due without
    /// accepting another frame. The host asks after `poll` returns `None`.
    /// The default is conservative for providers compiled against older
    /// contracts. Providers with lookahead or other intentional holdback
    /// should return `false` until their output becomes due; immediate-output
    /// providers should return `true` once work is due. The host uses this hint
    /// to distinguish an output stall from an idle pipeline. A full host queue
    /// and an active drain remain time-bounded.
    fn output_due(&mut self) -> EncoderResult<bool> {
        Ok(false)
    }

    /// Return the next access unit in coding order, or `None` when no output
    /// is ready. Each unit preserves its accepted frame's presentation timing.
    /// Every accepted frame must eventually produce exactly one access unit;
    /// report an error if the session cannot produce it. The Vibeshine host
    /// currently allows at most 256 outstanding accepted frames and requires
    /// output progress within two seconds once `output_due` is true. A full host
    /// queue and an active drain also use a two-second timeout. Elapsed time
    /// leaves route viability unverified and permits a fresh instance to be tried.
    fn poll(&mut self) -> EncoderResult<Option<AccessUnit>>;

    fn control(&mut self, _control: EncoderControl) -> EncoderResult<ControlResult> {
        Ok(ControlResult::Unsupported)
    }

    /// Report what the control actually did, including a fallback that leaves
    /// the session usable. The default adapts existing `control` implementations.
    fn control_reported(
        &mut self,
        control: EncoderControl,
        logger: &Logger,
        decision: &mut Decision,
    ) -> EncoderResult<ControlResult> {
        let result = self.control(control);
        let explanation = match &result {
            Ok(ControlResult::Applied) => return Ok(decision.fulfill(ControlResult::Applied)),
            Ok(result) => Warning::new(
                "Could not apply encoder control in place",
                "The selected backend did not apply the control to this session",
                match result {
                    ControlResult::Reopen => {
                        "The host can apply the control by replacing this encoder session."
                    }
                    _ => "This backend cannot apply the requested encoder control.",
                },
            )
            .for_operation("encoder.control", FailureAction::Degrade),
            Err(error) => error.warning(
                "encoder.control",
                FailureAction::FailOperation,
                "Could not apply encoder control",
                "The requested encoder change did not take effect.",
            ),
        };
        *decision = Decision::explained(logger, explanation);
        result
    }

    /// Close submission intake and return remaining output incrementally.
    /// `Complete` means every accepted frame's output has been returned. The
    /// host may retire the provider without a complete drain.
    fn drain(&mut self) -> EncoderResult<DrainResult>;

    /// Cleanup is warning-only. Release the resources owned by this instance.
    fn cleanup(&mut self) -> CleanupResult {
        Ok(())
    }
}

/// Provider selected by trusted host configuration. `probe` must check the
/// exact requested configuration against the selected device with real coded
/// output. Register probe resources for release on their owning context before
/// returning. The host bounds probe cleanup independently of qualification,
/// and a cleanup failure leaves the probe result intact.
pub trait EncoderProvider: Send + Sync {
    /// Declare a shared resource before either probe or open touches it. Routes
    /// that use independent sessions or a native acquisition fence keep the default.
    fn resource_reuse(
        &self,
        _candidate: &str,
        _config: &EncoderConfig,
    ) -> crate::lifecycle::ResourceReuse {
        crate::lifecycle::ResourceReuse::Independent
    }

    fn enumerate(&self) -> EncoderResult<Vec<EncoderCandidate>>;

    fn probe(
        &self,
        candidate: &str,
        config: &EncoderConfig,
        context: &ProviderContext,
    ) -> EncoderResult<()>;

    fn open(
        &self,
        candidate: &str,
        config: &EncoderConfig,
        context: &ProviderContext,
    ) -> EncoderResult<Box<dyn EncoderSession>>;
}

/// Per-frame hooks in outermost-first order on the encoder worker.
pub type EncoderHooks = crate::stream::VideoHooks<EncoderFrame, Vec<AccessUnit>>;
