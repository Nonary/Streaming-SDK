use vibeshine_sdk::encoder::{BitDepth, Codec, ColorRange, ColorSpace, EncoderConfig, TuningValue};
use vibeshine_sdk::logging::Logger;

use crate::amf_gate::{self, Permit, Runtime};

use super::{
    abi::{self, Component, Object, Status, Surface, Variant},
    pipeline::{DEFAULT_QUEUE, MAX_QUEUE},
    policy::{av1_tiles, desired_references, refresh_blocks},
};

pub(super) enum PropertyCall<'a> {
    Startup(&'a Permit),
    Running(&'a Runtime),
}

impl PropertyCall<'_> {
    fn set<T>(&self, object: &Object<T>, name: &str, value: Variant) -> Status {
        match self {
            Self::Startup(permit) => {
                amf_gate::start_call(permit, || object.set(name, value)).unwrap_or(abi::FAIL)
            }
            Self::Running(runtime) => runtime.observe(|| object.set(name, value)),
        }
    }

    fn scalar_status<T>(&self, object: &Object<T>, name: &str) -> (Status, Option<i64>) {
        match self {
            Self::Startup(permit) => amf_gate::start_call(permit, || object.scalar_status(name))
                .unwrap_or((abi::FAIL, None)),
            Self::Running(runtime) => runtime.observe(|| object.scalar_status(name)),
        }
    }

    fn scalar<T>(&self, object: &Object<T>, name: &str) -> Option<i64> {
        self.scalar_status(object, name).1
    }
}

struct Caps<'a> {
    object: Option<Object<()>>,
    permit: &'a Permit,
}

impl Drop for Caps<'_> {
    fn drop(&mut self) {
        if amf_gate::release(self.permit, &mut self.object).is_err() {
            std::mem::forget(self.object.take());
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct CodecProperties {
    pub component: &'static str,
    prefix: &'static str,
    pub output_type: &'static str,
    pub hdr: &'static str,
    pub force_ltr: &'static str,
    pub mark_ltr: &'static str,
}

#[derive(Clone)]
pub(super) struct Tuning {
    pub usage: Option<i64>,
    pub rate_control: Option<i64>,
    hrd: bool,
    pub ltr_slots: usize,
    pub queue_depth: usize,
    pub preanalysis: bool,
    pub lookahead: usize,
    pub av1_8x2: bool,
    av1_tiles: Option<i64>,
    references: Option<i64>,
    smart_access: Option<bool>,
    high_motion: Option<bool>,
    properties: Vec<(String, Variant)>,
}

impl Tuning {
    pub fn optional_preanalysis(&self) -> bool {
        self.preanalysis
            && self
                .rate_control
                .is_none_or(|rate| !(4..=6).contains(&rate))
    }

    pub fn disable_optional_h264_preanalysis(&mut self) {
        self.preanalysis = false;
        self.lookahead = 0;
        self.properties
            .retain(|(name, _)| name != "EnablePreAnalysis" && !name.starts_with("PA"));
        self.properties
            .push(("EnablePreAnalysis".into(), Variant::flag(false)));
    }

    pub fn read(
        config: &EncoderConfig,
        logger: &Logger,
        concurrent: bool,
    ) -> Result<Self, &'static str> {
        let codec = config.codec;
        let names = CodecProperties::for_codec(codec);
        let option = |name| config.tuning.get(name);
        let numeric = |name, choices: &[(&str, i64)]| match option(name) {
            None => Ok(None),
            Some(TuningValue::Integer(number)) => Ok(Some(*number)),
            Some(TuningValue::Text(text)) if text == "auto" => Ok(None),
            Some(TuningValue::Text(text)) => choices
                .iter()
                .find(|(key, _)| *key == text)
                .map(|(_, value)| Some(*value))
                .ok_or("An AMD tuning option has an unsupported value"),
            _ => Err("An AMD tuning option has the wrong value type"),
        };
        let flag = |name| match option(name) {
            None => Ok(None),
            Some(TuningValue::Bool(value)) => Ok(Some(*value)),
            Some(TuningValue::Text(text)) if text == "auto" => Ok(None),
            Some(TuningValue::Text(text)) if text == "default" => Ok(None),
            Some(TuningValue::Text(text)) if matches!(text.as_str(), "on" | "enabled") => {
                Ok(Some(true))
            }
            Some(TuningValue::Text(text)) if matches!(text.as_str(), "off" | "disabled") => {
                Ok(Some(false))
            }
            _ => Err("An AMD toggle has an unsupported value"),
        };
        let av1 = codec == Codec::Av1;
        let mut low_latency = if av1 {
            None
        } else {
            flag("amd_lowlatency_mode")?
        };
        let mut high_motion = flag("amd_high_motion_quality_boost")?;
        if concurrent && (low_latency == Some(true) || high_motion == Some(true)) {
            low_latency = low_latency.filter(|enabled| !enabled);
            high_motion = high_motion.filter(|enabled| !enabled);
            super::warn(
                logger,
                "AMF suppressed concurrent encoder overrides",
                "An AMD encoder already owns the runtime and concurrent aggressive latency or high-motion analysis can stall VCN",
                "The new encoder uses its streaming usage preset and driver defaults for these overrides.",
            );
        }
        let mut smart_access = flag("amd_smart_access_video")?;
        if smart_access == Some(true) && low_latency == Some(true) {
            smart_access = Some(false);
            super::warn(
                logger,
                "AMF disabled Smart Access Video for this encoder",
                "The runtime can stall when Smart Access Video and encoder low-latency mode are both enabled",
                "Encoding continues with the requested low-latency mode.",
            );
        }
        let usage = numeric(
            "amd_usage",
            &[
                ("transcoding", 0),
                ("ultralowlatency", if av1 { 2 } else { 1 }),
                ("lowlatency", if av1 { 1 } else { 2 }),
                ("webcam", 3),
                ("high_quality", 4),
                ("lowlatency_high_quality", 5),
            ],
        )?
        .or_else(|| config.low_latency.then_some(if av1 { 2 } else { 1 }));
        let mut rate_control = numeric(
            "amd_rc",
            &[
                ("cqp", 0),
                ("cbr", if codec == Codec::H264 { 1 } else { 3 }),
                ("vbr_peak", 2),
                ("vbr_latency", if codec == Codec::H264 { 3 } else { 1 }),
                ("qvbr", 4),
                ("hqvbr", 5),
                ("hqcbr", 6),
            ],
        )?;
        let quality_presets: &[(&str, i64)] = match codec {
            Codec::H264 => &[("balanced", 0), ("speed", 1), ("quality", 2)],
            Codec::Hevc => &[("quality", 0), ("balanced", 5), ("speed", 10)],
            Codec::Av1 => &[("quality", 30), ("balanced", 70), ("speed", 100)],
            Codec::PyroWave => unreachable!(),
        };
        let mut properties = Vec::new();
        let mut add = |name: String, value: Option<Variant>| {
            if let Some(value) = value {
                properties.push((name, value));
            }
        };
        add(
            names.name("QualityPreset"),
            numeric("amd_quality", quality_presets)?.map(Variant::integer),
        );
        let queue_depth = numeric("amd_input_queue_size", &[])?.unwrap_or(0);
        if !(0..=MAX_QUEUE as i64).contains(&queue_depth) {
            return Err("The AMF input queue size must be between zero and 32");
        }
        add(
            names.name("InputQueueSize"),
            (queue_depth > 0).then(|| Variant::integer(queue_depth)),
        );
        let rate_requires_preanalysis = rate_control.is_some_and(|rate| (4..=6).contains(&rate));
        let mut preanalysis =
            flag("amd_preanalysis")?.unwrap_or(false) || rate_requires_preanalysis;
        if preanalysis && config.bit_depth == BitDepth::Ten {
            preanalysis = false;
            if rate_requires_preanalysis {
                rate_control = Some(2);
                super::warn(
                    logger,
                    "AMF could not enable the requested rate control",
                    "The selected P010 route cannot run the required NV12-only PreAnalysis stage",
                    "Encoding continues with peak-constrained VBR and the requested 10-bit output.",
                );
            } else {
                super::warn(
                    logger,
                    "AMF disabled PreAnalysis",
                    "The selected P010 route cannot run the NV12-only PreAnalysis stage",
                    "Encoding continues with the requested 10-bit output.",
                );
            }
        }
        add(
            names.name("EnablePreAnalysis"),
            preanalysis.then(|| Variant::flag(true)),
        );
        let mut lookahead = 0;
        if preanalysis {
            // The streaming usage preset defaults to one future frame. The
            // driver still has to accept and report every configured PA value.
            let depth = numeric("amd_pa_lookahead_depth", &[])?.unwrap_or(1).max(1);
            if depth >= MAX_QUEUE as i64 {
                return Err("AMF PreAnalysis lookahead must leave room for one encoder input");
            }
            lookahead = depth as usize;
            add(
                "PALookAheadBufferDepth".into(),
                Some(Variant::integer(depth)),
            );
            for (key, property, max) in [
                ("amd_pa_paq_mode", "PAPerceptualAQMode", 1),
                ("amd_pa_taq_mode", "PATemporalAQMode", 2),
                ("amd_pa_caq_strength", "PACAQStrength", 2),
                (
                    "amd_pa_scene_change_sensitivity",
                    "PASceneChangeDetectionSensitivity",
                    2,
                ),
                (
                    "amd_pa_high_motion_quality_boost",
                    "PAHighMotionQualityBoostMode",
                    1,
                ),
                (
                    "amd_pa_initial_qp_after_scene_change",
                    "PAInitialQPAfterSceneChange",
                    51,
                ),
                ("amd_pa_activity_type", "PAActivityType", 1),
            ] {
                let value = numeric(key, &[])?;
                if value.is_some_and(|value| !(0..=max).contains(&value)) {
                    return Err("An AMF PreAnalysis tuning override is out of range");
                }
                add(property.into(), value.map(Variant::integer));
            }
        } else if config.tuning.keys().any(|key| key.starts_with("amd_pa_")) {
            super::warn(
                logger,
                "AMF did not apply PreAnalysis tuning overrides",
                "PreAnalysis is disabled for the selected encoder format and rate-control mode",
                "Encoding continues without the PreAnalysis overrides.",
            );
        }
        let qvbr = numeric("amd_qvbr_quality_level", &[])?;
        if rate_control == Some(4) {
            add(
                names.name("QvbrQualityLevel"),
                qvbr.filter(|&value| (1..=51).contains(&value))
                    .map(Variant::integer),
            );
            if qvbr.is_some_and(|level| !(0..=51).contains(&level)) {
                super::warn(
                    logger,
                    "AMF did not apply the requested QVBR quality level",
                    "The configured level is outside the supported range of 1 through 51",
                    "The driver keeps its default QVBR quality level.",
                );
            }
        }
        let vbaq = flag("amd_vbaq")?;
        if vbaq == Some(true) && rate_control == Some(0) {
            super::warn(
                logger,
                "AMF disabled variance-based adaptive quantization",
                "Constant-QP rate control requires fixed quantization",
                "Encoding continues at the requested fixed quantization.",
            );
        }
        if av1 {
            add(
                "Av1EncodingLatencyMode".into(),
                numeric(
                    "amd_av1_latency_mode",
                    &[("powersaving", 1), ("realtime", 2), ("lowest_latency", 3)],
                )?
                .map(Variant::integer),
            );
            add(
                "Av1ScreenContentTools".into(),
                flag("amd_av1_screen_content")?.map(Variant::flag),
            );
            add(
                "Av1PaletteMode".into(),
                flag("amd_av1_palette_mode")?.map(Variant::flag),
            );
            add(
                "Av1ForceIntegerMv".into(),
                flag("amd_av1_force_integer_mv")?.map(Variant::flag),
            );
            let aq = if rate_control == Some(0) {
                Some(0)
            } else if let Some(enabled) = vbaq {
                Some(i64::from(enabled))
            } else if preanalysis {
                numeric("amd_pa_paq_mode", &[])?
            } else {
                None
            };
            add("Av1AQMode".into(), aq.map(Variant::integer));
        } else {
            add("LowLatencyInternal".into(), low_latency.map(Variant::flag));
            add(
                names.name("EnableVBAQ"),
                if rate_control == Some(0) {
                    Some(Variant::flag(false))
                } else {
                    vbaq.map(Variant::flag)
                },
            );
        }
        if codec == Codec::H264 {
            add(
                "CABACEnable".into(),
                numeric("amd_coder", &[("cavlc", 2), ("cabac", 1)])?.map(Variant::integer),
            );
        }
        let mut ltr_slots = numeric("amd_ltr_frames", &[])?.unwrap_or(0);
        if !(0..=4).contains(&ltr_slots) {
            return Err("AMF supports zero through four configured long-term reference slots");
        }
        if config.intra_refresh && ltr_slots > 0 {
            ltr_slots = 0;
            super::warn(
                logger,
                "AMF disabled long-term reference frames",
                "The negotiated intra-refresh mode uses an incompatible reference structure",
                "Encoding continues with the requested intra refresh.",
            );
        }
        let av1_tiles = if av1 {
            let requested = numeric("amd_av1_tiles", &[])?.unwrap_or(0);
            if !matches!(requested, 0 | 1 | 2 | 4) {
                super::warn(
                    logger,
                    "AMF ignored the configured AV1 tile count",
                    "An explicit host tile override must be one, two, or four",
                    "The encoder uses the negotiated client tile request or the driver default.",
                );
            }
            av1_tiles(requested, config.slices_per_frame)
        } else {
            None
        };
        Ok(Self {
            usage,
            rate_control,
            hrd: flag("amd_enforce_hrd")?.unwrap_or(false),
            ltr_slots: ltr_slots as usize,
            queue_depth: if queue_depth == 0 {
                DEFAULT_QUEUE
            } else {
                queue_depth as usize
            },
            preanalysis,
            lookahead,
            av1_8x2: av1
                && config.width.is_multiple_of(8)
                && !(config.width.is_multiple_of(64) && config.height.is_multiple_of(16)),
            av1_tiles,
            references: desired_references(config)?,
            smart_access,
            high_motion,
            properties,
        })
    }
}

impl CodecProperties {
    pub fn for_codec(codec: Codec) -> Self {
        match codec {
            Codec::H264 => Self {
                component: "AMFVideoEncoderVCE_AVC",
                prefix: "",
                output_type: "OutputDataType",
                hdr: "InHDRMetadata",
                force_ltr: "ForceLTRReferenceBitfield",
                mark_ltr: "MarkCurrentWithLTRIndex",
            },
            Codec::Hevc => Self {
                component: "AMFVideoEncoderHW_HEVC",
                prefix: "Hevc",
                output_type: "HevcOutputDataType",
                hdr: "HevcInHDRMetadata",
                force_ltr: "HevcForceLTRReferenceBitfield",
                mark_ltr: "HevcMarkCurrentWithLTRIndex",
            },
            Codec::Av1 => Self {
                component: "AMFVideoEncoderHW_AV1",
                prefix: "Av1",
                output_type: "Av1OutputFrameType",
                hdr: "Av1InHDRMetadata",
                force_ltr: "Av1ForceLTRReferenceBitfield",
                mark_ltr: "Av1MarkCurrentWithLTRIndex",
            },
            Codec::PyroWave => unreachable!(),
        }
    }

    fn name(self, suffix: &str) -> String {
        format!("{}{suffix}", self.prefix)
    }

    pub fn configure(
        self,
        component: &Object<Component>,
        config: &EncoderConfig,
        tuning: &mut Tuning,
        usage: Option<i64>,
        logger: &Logger,
        permit: &Permit,
    ) -> bool {
        let call = PropertyCall::Startup(permit);
        let set = |name: &str, value| call.set(component, name, value) == abi::OK;
        let integer = |suffix: &str, value| set(&self.name(suffix), Variant::integer(value));
        let av1 = config.codec == Codec::Av1;
        let ten = config.bit_depth == BitDepth::Ten;
        let full = config.color.range == ColorRange::Full;
        let (primaries, transfer, profile) = match config.color.space {
            ColorSpace::Bt601 => (6, 6, if full { 3 } else { 0 }),
            ColorSpace::Bt709 => (1, 1, if full { 7 } else { 1 }),
            ColorSpace::Srgb => (1, 13, if full { 7 } else { 1 }),
            ColorSpace::Bt2020 => (9, 14, if full { 8 } else { 2 }),
            ColorSpace::Bt2020Pq => (9, 16, if full { 8 } else { 2 }),
        };
        if usage.is_some_and(|usage| !integer("Usage", usage)) {
            return false;
        }
        if let Some(rate) = tuning.rate_control {
            let property = self.name("RateControlMethod");
            let set = call.set(component, &property, Variant::integer(rate));
            let (get, applied) = call.scalar_status(component, &property);
            let unavailable = matches!(
                set,
                abi::ACCESS_DENIED | abi::NOT_IMPLEMENTED | abi::NOT_SUPPORTED | abi::NOT_FOUND
            ) || (set == abi::INVALID_ARG && get == abi::INVALID_ARG);
            if unavailable && !(4..=6).contains(&rate) {
                super::warn(
                    logger,
                    "AMF could not apply the configured rate-control mode",
                    "The runtime does not expose the requested rate-control override",
                    "The encoder uses the streaming usage preset's rate control.",
                );
                tuning.rate_control = None;
            } else if set != abi::OK || applied != Some(rate) {
                super::warn(
                    logger,
                    "AMF could not verify the requested rate-control mode",
                    "The driver rejected or returned a different rate-control mode",
                    "This AMF attempt cannot meet the current encoder configuration.",
                );
                return false;
            }
        }
        if !self.bitrate(component, config, tuning, config.bitrate_bps, &call)
            || !set(
                &self.name("FrameRate"),
                Variant::rate(config.frame_rate.numerator, config.frame_rate.denominator),
            )
            || !integer("ColorBitDepth", if ten { 10 } else { 8 })
        {
            return false;
        }
        let color_stem = if av1 { "OutputColor" } else { "OutColor" };
        if !integer(&format!("{color_stem}Profile"), profile)
            || !integer(&format!("{color_stem}TransferChar"), transfer)
            || !integer(&format!("{color_stem}Primaries"), primaries)
            || !set(
                &self.name(if config.codec == Codec::H264 {
                    "FullRangeColor"
                } else {
                    "NominalRange"
                }),
                Variant::flag(full),
            )
        {
            return false;
        }
        let _ = integer("QueryTimeout", 1);
        if !apply_optional_bool(
            component,
            &call,
            &self.name("RateControlSkipFrameEnable"),
            false,
            "rate-control frame skipping",
            logger,
        ) {
            return false;
        }
        let profile_set = match config.codec {
            Codec::H264 => {
                integer("Profile", 100) && integer("IDRPeriod", 0) && integer("BPicturesPattern", 0)
            }
            Codec::Hevc => integer("Profile", if ten { 2 } else { 1 }) && integer("GOPSize", 0),
            Codec::Av1 => {
                // Mode 4 is the exact 8×2 alignment mode in newer AMF runtimes.
                // The general mode can pad to 64×16, so validate coded size on
                // the first output whichever mode the driver accepts.
                if tuning.av1_8x2
                    && !(integer("AlignmentMode", 4)
                        && call.scalar(component, "Av1AlignmentMode") == Some(4))
                {
                    tuning.av1_8x2 = false;
                    super::warn(
                        logger,
                        "AMF could not select exact 8×2 AV1 alignment",
                        "The driver did not confirm its AV1 8×2 alignment mode",
                        "The encoder will test coded dimensions with the general alignment mode.",
                    );
                }
                (tuning.av1_8x2 || integer("AlignmentMode", 3)) && integer("GOPSize", 0)
            }
            Codec::PyroWave => unreachable!(),
        };
        if !profile_set || (tuning.hrd && !set(&self.name("EnforceHRD"), Variant::flag(true))) {
            return false;
        }
        if config.intra_refresh {
            match config.codec {
                Codec::H264 if !integer("IntraRefreshMBsNumberPerSlot", refresh_blocks(config)) => {
                    return false;
                }
                Codec::Hevc
                    if !integer("GOPSize", 120)
                        || !integer("IntraRefreshCTBsNumberPerSlot", refresh_blocks(config)) =>
                {
                    return false;
                }
                Codec::Av1
                    if !integer("IntraRefreshMode", 2)
                        || !integer("IntraRefreshNumOfStripes", 300) =>
                {
                    return false;
                }
                _ => (),
            }
        }
        if tuning
            .references
            .is_some_and(|refs| !integer("MaxNumRefFrames", refs))
        {
            return false;
        }
        if tuning
            .av1_tiles
            .is_some_and(|tiles| !integer("NumTilesPerFrame", tiles))
        {
            return false;
        }
        if !av1 && config.slices_per_frame > 1 {
            let _ = integer("SlicesPerFrame", i64::from(config.slices_per_frame));
        }
        if !tuning.properties.iter().all(|(name, value)| {
            if set(name, *value) {
                return true;
            }
            super::warn(
                logger,
                "AMF rejected a configured encoder property",
                name,
                "This AMF attempt cannot apply the requested encoder tuning.",
            );
            false
        }) {
            return false;
        }

        let motion_property = self.name(if av1 {
            "HighMotionQualityBoost"
        } else {
            "HighMotionQualityBoostEnable"
        });
        if tuning.high_motion.is_some_and(|value| {
            !apply_optional_bool(
                component,
                &call,
                &motion_property,
                value,
                "high-motion quality boost",
                logger,
            )
        }) {
            return false;
        }
        let mut raw_caps = std::ptr::null_mut();
        // GetCaps provides a referenced AMF property-storage object.
        let status = amf_gate::start_call(permit, || unsafe {
            (component.table().get_caps)(component.raw(), &mut raw_caps)
        });
        let caps = Caps {
            object: unsafe { Object::from_raw(raw_caps) },
            permit,
        };
        let caps = caps.object.as_ref().filter(|_| status == Ok(abi::OK));
        if tuning.ltr_slots != 0 {
            let requested = tuning.ltr_slots as i64;
            let limit = caps
                .as_ref()
                .filter(|_| av1)
                .and_then(|caps| call.scalar(*caps, "Av1CapMaxNumLTRFrames"))
                .filter(|limit| *limit >= 0)
                .unwrap_or(requested);
            let available = requested.min(limit);
            let maximum = self.ltr_maximum();
            let configured = available > 0 && integer(maximum, available) && integer("LTRMode", 0);
            tuning.ltr_slots = if configured {
                call.scalar(component, &self.name(maximum))
                    .filter(|slots| *slots > 0)
                    .map_or(0, |slots| slots.min(available) as usize)
            } else {
                0
            };
            if tuning.ltr_slots == 0 {
                let _ = integer(maximum, 0);
                super::warn(
                    logger,
                    "AMF disabled long-term reference recovery",
                    "The encoder refused or did not verify any usable long-term reference slots",
                    "Reference recovery continues through keyframes.",
                );
            } else if tuning.ltr_slots < requested as usize {
                super::warn(
                    logger,
                    "AMF reduced the configured long-term reference slots",
                    "The selected driver reported fewer slots than requested",
                    "Encoding continues with the reported reference limit.",
                );
            }
        }
        if let Some(enabled) = tuning.smart_access {
            let cap = self.name("EncoderSupportSmartAccessVideo");
            let supported = caps.and_then(|caps| call.scalar(caps, &cap)) == Some(1);
            if enabled && !supported {
                super::warn(
                    logger,
                    "AMF could not enable Smart Access Video",
                    "The exact codec and adapter did not report Smart Access Video support",
                    "This AMF attempt cannot apply the requested Smart Access Video setting.",
                );
                return false;
            }
            if supported {
                let setting = self.name("EnableEncoderSmartAccessVideo");
                if !set(&setting, Variant::flag(enabled))
                    || call.scalar(component, &setting) != Some(i64::from(enabled))
                {
                    return false;
                }
            }
        }
        if let Some(caps) = caps {
            if tuning.preanalysis && call.scalar(caps, &self.name("PreAnalysis")) == Some(0) {
                super::warn(
                    logger,
                    "AMF cannot enable the configured PreAnalysis pipeline",
                    "The selected codec and device report that the PreAnalysis component is unavailable",
                    "The host can assess another compatible encoder.",
                );
                return false;
            }
            let instances = match config.codec {
                Codec::Hevc => call.scalar(caps, "HevcNumOfHwInstances"),
                Codec::Av1 => call.scalar(caps, "Av1CapNumOfHwInstances"),
                _ => None,
            };
            if instances.is_some_and(|count| count > 1) {
                let hint = self.name("MultiHwInstanceEncode");
                if call.scalar(component, &hint) != Some(1)
                    && (!set(&hint, Variant::flag(true))
                        || call.scalar(component, &hint) != Some(1))
                {
                    super::warn(
                        logger,
                        "AMF could not set the multi-engine encode hint",
                        "The selected runtime did not accept the split-frame hint",
                        "The encoder uses driver-selected scheduling.",
                    );
                }
            }
        }
        true
    }

    pub fn confirm(
        self,
        component: &Object<Component>,
        config: &EncoderConfig,
        tuning: &mut Tuning,
        logger: &Logger,
        permit: &Permit,
    ) -> bool {
        let call = PropertyCall::Startup(permit);
        let matches =
            |suffix, expected| call.scalar(component, &self.name(suffix)) == Some(expected);
        if call
            .scalar(component, &self.name("RateControlSkipFrameEnable"))
            .is_some_and(|value| value != 0)
        {
            return false;
        }
        if tuning
            .references
            .is_some_and(|refs| !matches("MaxNumRefFrames", refs))
        {
            return false;
        }
        if let Some(tiles) = tuning.av1_tiles {
            let Some(applied) = call
                .scalar(component, "Av1NumTilesPerFrame")
                .filter(|count| *count > 0)
            else {
                return false;
            };
            if tiles != applied {
                super::warn(
                    logger,
                    "AMF changed the AV1 tile count",
                    "The driver selected a different valid tile layout at initialization",
                    "Encoding continues with the driver-reported tile layout.",
                );
            }
        } else if config.codec != Codec::Av1
            && config.slices_per_frame > 1
            && !matches("SlicesPerFrame", i64::from(config.slices_per_frame))
        {
            super::warn(
                logger,
                "AMF could not confirm the requested slice count",
                "The driver rejected, adjusted, or could not report its slice layout",
                "Encoding continues with the driver's slice layout.",
            );
        }
        if tuning.ltr_slots > 0 {
            let maximum = self.name(self.ltr_maximum());
            let applied = call.scalar(component, &maximum).filter(|slots| *slots > 0);
            if applied != Some(tuning.ltr_slots as i64) {
                if let Some(slots) = applied {
                    tuning.ltr_slots = tuning.ltr_slots.min(slots as usize);
                    super::warn(
                        logger,
                        "AMF changed its long-term reference allocation after startup",
                        "The initialized driver returned a different valid slot limit",
                        "Reference recovery uses the limit accepted by both the request and the driver.",
                    );
                } else {
                    tuning.ltr_slots = 0;
                    let _ = call.set(component, &maximum, Variant::integer(0));
                    super::warn(
                        logger,
                        "AMF disabled long-term reference recovery",
                        "The initialized encoder no longer reports usable long-term reference slots",
                        "Reference recovery continues through keyframes.",
                    );
                }
            }
        }
        if config.intra_refresh {
            let matched = match config.codec {
                Codec::H264 => matches("IntraRefreshMBsNumberPerSlot", refresh_blocks(config)),
                Codec::Hevc => {
                    matches("GOPSize", 120)
                        && matches("IntraRefreshCTBsNumberPerSlot", refresh_blocks(config))
                }
                Codec::Av1 => {
                    matches("IntraRefreshMode", 2) && matches("IntraRefreshNumOfStripes", 300)
                }
                _ => false,
            };
            if !matched {
                return false;
            }
        }
        tuning.properties.iter().all(|(name, value)| {
            if call.scalar(component, name) == value.scalar() {
                return true;
            }
            super::warn(
                logger,
                "AMF could not verify a configured encoder property after initialization",
                name,
                "This AMF attempt cannot certify the requested encoder tuning.",
            );
            false
        })
    }

    pub fn queue_depth(self, component: &Object<Component>) -> Option<usize> {
        component
            .scalar(&self.name("InputQueueSize"))
            .filter(|&depth| (1..=MAX_QUEUE as i64).contains(&depth))
            .map(|depth| depth as usize)
    }

    pub fn query_timeout_supported(self, component: &Object<Component>) -> bool {
        component
            .scalar(&self.name("QueryTimeout"))
            .is_some_and(|timeout| timeout > 0)
    }

    pub fn confirm_rate_control(
        self,
        component: &Object<Component>,
        rate: Option<i64>,
        permit: &Permit,
    ) -> bool {
        rate.is_none_or(|rate| {
            PropertyCall::Startup(permit).scalar(component, &self.name("RateControlMethod"))
                == Some(rate)
        })
    }

    fn ltr_maximum(self) -> &'static str {
        if self.prefix == "Av1" {
            "MaxNumLTRFrames"
        } else {
            "MaxOfLTRFrames"
        }
    }

    pub fn bitrate(
        self,
        component: &Object<Component>,
        config: &EncoderConfig,
        tuning: &Tuning,
        bitrate: u64,
        call: &PropertyCall<'_>,
    ) -> bool {
        let set = |suffix, value| {
            call.set(component, &self.name(suffix), Variant::integer(value)) == abi::OK
        };
        let bitrate = bitrate as i64;
        let frame_bits = (i128::from(bitrate) * i128::from(config.frame_rate.denominator)
            / i128::from(config.frame_rate.numerator))
        .clamp(1, i128::from(i64::MAX / 4)) as i64;
        set("TargetBitrate", bitrate)
            && (tuning.rate_control.is_none()
                || (set("PeakBitrate", bitrate) && set("VBVBufferSize", frame_bits)))
            && (!tuning.hrd
                || set(
                    if config.codec == Codec::Av1 {
                        "MaxCompressedFrameSize"
                    } else {
                        "MaxAUSize"
                    },
                    frame_bits * 4,
                ))
    }

    pub fn force_keyframe(self, surface: &Object<Surface>) -> bool {
        let set = |name, value| surface.set(name, value) == abi::OK;
        match self.prefix {
            "" => {
                set("ForcePictureType", Variant::integer(2))
                    && set("InsertSPS", Variant::flag(true))
                    && set("InsertPPS", Variant::flag(true))
            }
            "Hevc" => {
                set("HevcForcePictureType", Variant::integer(2))
                    && set("HevcInsertHeader", Variant::flag(true))
            }
            "Av1" => {
                set("Av1ForceFrameType", Variant::integer(1))
                    && set("Av1ForceInsertSequenceHeader", Variant::flag(true))
            }
            _ => unreachable!(),
        }
    }
}

fn apply_optional_bool(
    component: &Object<Component>,
    call: &PropertyCall<'_>,
    property: &str,
    value: bool,
    label: &str,
    logger: &Logger,
) -> bool {
    let set = call.set(component, property, Variant::flag(value));
    let (get, applied) = call.scalar_status(component, property);
    if set == abi::OK && applied == Some(i64::from(value)) {
        return true;
    }
    let unavailable = matches!(
        set,
        abi::ACCESS_DENIED | abi::NOT_IMPLEMENTED | abi::NOT_SUPPORTED | abi::NOT_FOUND
    ) || (set == abi::INVALID_ARG && get == abi::INVALID_ARG);
    let warning = format!("AMF could not set {label}");
    if unavailable {
        // A positively observed enabled skip control conflicts with the SDK's
        // accepted-frame contract even when the setter itself is unavailable.
        if label != "rate-control frame skipping" || applied != Some(1) {
            super::warn(
                logger,
                &warning,
                "The override is unavailable in the selected driver runtime",
                "The encoder keeps the driver's default for this option.",
            );
            return true;
        }
    }
    super::warn(
        logger,
        &warning,
        "The driver rejected the value or reported a different value",
        "This AMF attempt cannot apply the requested feature.",
    );
    false
}
