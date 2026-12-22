use super::bindings::*;
use super::{Error, Kind, Result};
use vibeshine_sdk::encoder::{
    BitDepth, Chroma, Codec, ColorRange, ColorSpace, EncoderConfig, PixelFormat, TuningValue,
};

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Debug)]
pub(super) struct Api(u32, u32);

impl Api {
    pub(super) const V13: Self = Self(13, 0);
    const V12_2: Self = Self(12, 2);
    const V12_1: Self = Self(12, 1);
    const V12: Self = Self(12, 0);
    const V11: Self = Self(11, 0);

    pub(super) fn eligible(driver: u32, config: &EncoderConfig) -> impl Iterator<Item = Self> {
        let driver = Self(driver >> 4, driver & 0xf);
        let minimum = if config.color.hdr.is_some() {
            Self::V13
        } else if config.codec == Codec::H264 && config.bit_depth == BitDepth::Ten {
            Self::V12_2
        } else if config.codec == Codec::Av1 {
            Self::V12_1
        } else {
            Self::V11
        };
        [Self::V13, Self::V12_2, Self::V12_1, Self::V12, Self::V11]
            .into_iter()
            .filter(move |version| minimum <= *version && *version <= driver)
    }

    pub(super) fn supports_split(self) -> bool {
        self >= Self::V12_1
    }

    pub(super) fn version(self) -> u32 {
        self.0 | self.1 << 24
    }

    pub(super) fn stamp(self, revision: u32) -> u32 {
        self.version() | (revision << 16) | (0x7 << 28)
    }

    pub(super) fn extended(self, revision: u32) -> u32 {
        self.stamp(revision) | (1 << 31)
    }

    pub(super) fn initialize(self) -> u32 {
        self.extended(match self {
            Self::V11 | Self::V12 => 5,
            Self::V12_1 => 6,
            _ => 7,
        })
    }

    pub(super) fn config(self) -> u32 {
        self.extended(match self {
            Self::V11 => 7,
            Self::V12 | Self::V12_1 => 8,
            _ => 9,
        })
    }

    pub(super) fn preset(self) -> u32 {
        self.extended(if self < Self::V12_2 { 4 } else { 5 })
    }

    pub(super) fn register(self) -> u32 {
        self.stamp(match self {
            Self::V11 => 3,
            Self::V12 | Self::V12_1 => 4,
            _ => 5,
        })
    }

    pub(super) fn picture(self) -> u32 {
        self.extended(match self {
            Self::V11 => 4,
            Self::V12 | Self::V12_1 => 6,
            _ => 7,
        })
    }

    pub(super) fn bitstream(self) -> u32 {
        match self {
            Self::V11 => self.stamp(1),
            Self::V12 => self.stamp(2),
            Self::V12_1 => self.extended(1),
            _ => self.extended(2),
        }
    }

    #[cfg(any(target_os = "windows", test))]
    pub(super) fn event(self) -> u32 {
        self.stamp(if self < Self::V12_2 { 1 } else { 2 })
    }

    pub(super) fn reconfigure(self) -> u32 {
        self.extended(if self < Self::V12_2 { 1 } else { 2 })
    }
}

pub(super) fn codec_guid(codec: Codec) -> Result<GUID> {
    match codec {
        Codec::H264 => Ok(NV_ENC_CODEC_H264_GUID),
        Codec::Hevc => Ok(NV_ENC_CODEC_HEVC_GUID),
        Codec::Av1 => Ok(NV_ENC_CODEC_AV1_GUID),
        _ => Err(Error::new(
            Kind::Unsupported,
            "Native NVENC cannot encode this codec",
        )),
    }
}

pub(super) fn pixel_format(config: &EncoderConfig) -> (PixelFormat, _NV_ENC_BUFFER_FORMAT) {
    use PixelFormat::*;
    match (config.chroma, config.bit_depth) {
        (Chroma::Yuv444, BitDepth::Ten) => (
            I444P10,
            _NV_ENC_BUFFER_FORMAT_NV_ENC_BUFFER_FORMAT_YUV444_10BIT,
        ),
        (Chroma::Yuv444, _) => (I444, _NV_ENC_BUFFER_FORMAT_NV_ENC_BUFFER_FORMAT_YUV444),
        (_, BitDepth::Ten) => (
            P010,
            _NV_ENC_BUFFER_FORMAT_NV_ENC_BUFFER_FORMAT_YUV420_10BIT,
        ),
        _ => (Nv12, _NV_ENC_BUFFER_FORMAT_NV_ENC_BUFFER_FORMAT_NV12),
    }
}

fn number(config: &EncoderConfig, name: &str, default: u32, maximum: u32) -> Result<u32> {
    match config.tuning.get(name) {
        None => Ok(default),
        Some(TuningValue::Integer(value)) if (0..=i64::from(maximum)).contains(value) => {
            Ok(*value as u32)
        }
        _ => Err(Error::new(
            Kind::InvalidInput,
            "An NVENC tuning value is outside its supported range",
        )),
    }
}

fn enabled(config: &EncoderConfig, name: &str, default: bool) -> Result<bool> {
    match config.tuning.get(name) {
        None => Ok(default),
        Some(TuningValue::Bool(value)) => Ok(*value),
        _ => Err(Error::new(
            Kind::InvalidInput,
            "An NVENC tuning value must be a boolean",
        )),
    }
}

pub(super) fn preset_guid(config: &EncoderConfig) -> Result<GUID> {
    let index = number(config, "nvenc_preset", 1, 7)?.saturating_sub(1) as usize;
    Ok([
        NV_ENC_PRESET_P1_GUID,
        NV_ENC_PRESET_P2_GUID,
        NV_ENC_PRESET_P3_GUID,
        NV_ENC_PRESET_P4_GUID,
        NV_ENC_PRESET_P5_GUID,
        NV_ENC_PRESET_P6_GUID,
        NV_ENC_PRESET_P7_GUID,
    ][index])
}

pub(super) fn split_mode(config: &EncoderConfig) -> Result<Option<u32>> {
    match config.tuning.get("nvenc_split_encode") {
        None => Ok(None),
        Some(TuningValue::Text(mode)) => match mode.as_str() {
            "auto" | "driver_decides" => Ok(None),
            "enabled" => Ok(Some(1)),
            "disabled" => Ok(Some(15)),
            _ => Err(Error::new(
                Kind::InvalidInput,
                "Unknown NVENC split-frame mode",
            )),
        },
        _ => Err(Error::new(
            Kind::InvalidInput,
            "Unknown NVENC split-frame mode",
        )),
    }
}

pub(super) fn apply(
    settings: &EncoderConfig,
    api: Api,
    config: &mut NV_ENC_CONFIG,
    cap: impl Fn(_NV_ENC_CAPS) -> Result<i32>,
) -> Result<()> {
    if settings.chroma == Chroma::Yuv444
        && cap(_NV_ENC_CAPS_NV_ENC_CAPS_SUPPORT_YUV444_ENCODE)? == 0
    {
        return Err(Error::new(
            Kind::Unsupported,
            "The selected NVENC device cannot encode YUV 4:4:4",
        ));
    }
    if settings.bit_depth == BitDepth::Ten
        && cap(_NV_ENC_CAPS_NV_ENC_CAPS_SUPPORT_10BIT_ENCODE)? == 0
    {
        return Err(Error::new(
            Kind::Unsupported,
            "The selected NVENC device cannot encode 10-bit video",
        ));
    }
    if settings.intra_refresh && cap(_NV_ENC_CAPS_NV_ENC_CAPS_SUPPORT_INTRA_REFRESH)? == 0 {
        return Err(Error::new(
            Kind::Unsupported,
            "The selected NVENC device cannot provide requested intra-refresh",
        ));
    }
    let multiple_refs = cap(_NV_ENC_CAPS_NV_ENC_CAPS_SUPPORT_MULTIPLE_REF_FRAMES)? != 0;
    if settings.max_reference_frames > 1 && !multiple_refs {
        return Err(Error::new(
            Kind::Unsupported,
            "The selected NVENC device cannot honor the reference-frame count",
        ));
    }
    config.version = api.config();
    config.gopLength = NVENC_INFINITE_GOPLENGTH;
    config.frameIntervalP = 1;
    config.rcParams.rateControlMode = _NV_ENC_PARAMS_RC_MODE_NV_ENC_PARAMS_RC_CBR;
    config.rcParams.set_zeroReorderDelay(1);
    config.rcParams.set_enableLookahead(0);
    config.rcParams.lookaheadDepth = 0;
    config.rcParams.lowDelayKeyFrameScale = 1;
    config.rcParams.multiPass = match settings.tuning.get("nvenc_twopass") {
        None => _NV_ENC_MULTI_PASS_NV_ENC_TWO_PASS_QUARTER_RESOLUTION,
        Some(TuningValue::Text(mode)) => match mode.as_str() {
            "disabled" => _NV_ENC_MULTI_PASS_NV_ENC_MULTI_PASS_DISABLED,
            "quarter_res" => _NV_ENC_MULTI_PASS_NV_ENC_TWO_PASS_QUARTER_RESOLUTION,
            "full_res" => _NV_ENC_MULTI_PASS_NV_ENC_TWO_PASS_FULL_RESOLUTION,
            _ => {
                return Err(Error::new(
                    Kind::InvalidInput,
                    "Unknown NVENC two-pass mode",
                ));
            }
        },
        Some(TuningValue::Integer(mode)) if (0..=2).contains(mode) => *mode as u32,
        _ => {
            return Err(Error::new(
                Kind::InvalidInput,
                "Unknown NVENC two-pass mode",
            ));
        }
    };
    config
        .rcParams
        .set_enableAQ(enabled(settings, "nvenc_spatial_aq", false)? as u32);
    config.rcParams.set_enableTemporalAQ(0);
    config.rcParams.averageBitRate = u32::try_from(settings.bitrate_bps).map_err(|_| {
        Error::new(
            Kind::Unsupported,
            "Requested bitrate exceeds the NVENC API range",
        )
    })?;
    config.rcParams.maxBitRate = config.rcParams.averageBitRate;
    if cap(_NV_ENC_CAPS_NV_ENC_CAPS_SUPPORT_CUSTOM_VBV_BUF_SIZE)? != 0 {
        let bits_per_frame = settings
            .bitrate_bps
            .saturating_mul(u64::from(settings.frame_rate.denominator))
            / u64::from(settings.frame_rate.numerator.max(1));
        let increase = number(settings, "nvenc_vbv_increase", 0, 400)?;
        config.rcParams.vbvBufferSize = ((bits_per_frame * (100 + u64::from(increase))) / 100)
            .clamp(1, u64::from(u32::MAX)) as u32;
    }
    let chroma = if settings.chroma == Chroma::Yuv444 {
        3
    } else {
        1
    };
    let ten_bit = settings.bit_depth == BitDepth::Ten;
    let depth = if ten_bit { 10 } else { 8 };
    let full_range = (settings.color.range == ColorRange::Full) as u32;
    let (primaries, transfer, matrix) = match settings.color.space {
        ColorSpace::Srgb => (1, 13, 1),
        ColorSpace::Bt601 => (6, 6, 6),
        ColorSpace::Bt709 => (1, 1, 1),
        ColorSpace::Bt2020 => (9, 14, 9),
        ColorSpace::Bt2020Pq => (9, 16, 9),
    };
    let color = NV_ENC_CONFIG_H264_VUI_PARAMETERS {
        videoSignalTypePresentFlag: 1,
        videoFormat: 5,
        videoFullRangeFlag: full_range,
        colourDescriptionPresentFlag: 1,
        colourPrimaries: primaries,
        transferCharacteristics: transfer,
        colourMatrix: matrix,
        chromaSampleLocationFlag: (chroma == 1) as u32,
        bitstreamRestrictionFlag: 1,
        ..Default::default()
    };
    let max_refs = |default: u32| {
        let requested = u32::from(settings.max_reference_frames);
        if requested != 0 {
            requested
        } else if multiple_refs {
            default
        } else {
            1
        }
    };
    // In PQ sessions the picture can provide mastering and content light data
    // after startup, including when RTX HDR is enabled live.
    let hdr_metadata = u32::from(settings.color.space == ColorSpace::Bt2020Pq);
    let single_slice_refresh =
        settings.intra_refresh && cap(_NV_ENC_CAPS_NV_ENC_CAPS_SINGLE_SLICE_INTRA_REFRESH)? != 0;
    match settings.codec {
        Codec::H264 => {
            config.profileGUID = if chroma == 3 {
                NV_ENC_H264_PROFILE_HIGH_444_GUID
            } else {
                NV_ENC_H264_PROFILE_HIGH_GUID
            };
            // SAFETY: the codec GUID selects this member of the C union.
            let format = unsafe { &mut config.encodeCodecConfig.h264Config };
            format.idrPeriod = NVENC_INFINITE_GOPLENGTH;
            format.sliceMode = 3;
            format.sliceModeData = settings.slices_per_frame.max(1).into();
            format.chromaFormatIDC = chroma;
            format.set_repeatSPSPPS(1);
            format.set_enableFillerDataInsertion(0);
            format.maxNumRefFrames = max_refs(5);
            format.numRefL0 = 1;
            format.entropyCodingMode = if enabled(settings, "nvenc_h264_cavlc", false)?
                || cap(_NV_ENC_CAPS_NV_ENC_CAPS_SUPPORT_CABAC)? == 0
            {
                2
            } else {
                1
            };
            format.h264VUIParameters = color;
            if api >= Api::V12_2 {
                format.inputBitDepth = depth;
                format.outputBitDepth = depth;
            }
            if settings.intra_refresh {
                format.set_enableIntraRefresh(1);
                format.set_outputRecoveryPointSEI(1);
                format.set_singleSliceIntraRefresh(single_slice_refresh as u32);
                format.intraRefreshPeriod = 300;
                format.intraRefreshCnt = 299;
            }
        }
        Codec::Hevc => {
            config.profileGUID = if chroma == 3 {
                NV_ENC_HEVC_PROFILE_FREXT_GUID
            } else if ten_bit {
                NV_ENC_HEVC_PROFILE_MAIN10_GUID
            } else {
                NV_ENC_HEVC_PROFILE_MAIN_GUID
            };
            // SAFETY: the codec GUID selects this member of the C union.
            let format = unsafe { &mut config.encodeCodecConfig.hevcConfig };
            format.idrPeriod = NVENC_INFINITE_GOPLENGTH;
            format.sliceMode = 3;
            format.sliceModeData = settings.slices_per_frame.max(1).into();
            format.set_chromaFormatIDC(chroma);
            format.set_repeatSPSPPS(1);
            format.set_enableFillerDataInsertion(0);
            format.maxNumRefFramesInDPB = max_refs(5);
            format.numRefL0 = 1;
            format.hevcVUIParameters = color;
            if api >= Api::V12_2 {
                format.inputBitDepth = depth;
                format.outputBitDepth = depth;
            } else if ten_bit {
                format.set_reserved3(2);
            }
            if settings.intra_refresh {
                format.set_enableIntraRefresh(1);
                format.set_outputRecoveryPointSEI(1);
                format.set_singleSliceIntraRefresh(single_slice_refresh as u32);
                format.intraRefreshPeriod = 300;
                format.intraRefreshCnt = 299;
            }
            if api >= Api::V13 {
                format.set_outputMasteringDisplay(hdr_metadata);
                format.set_outputMaxCll(hdr_metadata);
            }
        }
        Codec::Av1 => {
            config.profileGUID = NV_ENC_AV1_PROFILE_MAIN_GUID;
            // SAFETY: the codec GUID selects this member of the C union.
            let format = unsafe { &mut config.encodeCodecConfig.av1Config };
            format.level = 24; // NV_ENC_LEVEL_AV1_AUTOSELECT in the pinned SDK.
            format.idrPeriod = NVENC_INFINITE_GOPLENGTH;
            format.set_chromaFormatIDC(chroma);
            format.set_repeatSeqHdr(1);
            format.set_enableBitstreamPadding(0);
            format.maxNumRefFramesInDPB = max_refs(8);
            format.numFwdRefs = 1;
            format.colorPrimaries = primaries;
            format.transferCharacteristics = transfer;
            format.matrixCoefficients = matrix;
            format.colorRange = full_range;
            format.chromaSamplePosition = (chroma == 1) as u32;
            if api >= Api::V12_2 {
                format.inputBitDepth = depth;
                format.outputBitDepth = depth;
            } else if ten_bit {
                format.set_enableTemporalSVC(1);
                format.set_reserved4(1);
            }
            if settings.intra_refresh {
                format.set_enableIntraRefresh(1);
                format.intraRefreshPeriod = 300;
                format.intraRefreshCnt = 299;
            }
            if settings.slices_per_frame > 1 {
                let exponent = u32::from(settings.slices_per_frame)
                    .next_power_of_two()
                    .trailing_zeros();
                format.numTileRows = 1 << exponent.div_ceil(2);
                format.numTileColumns = 1 << (exponent / 2);
            }
            if api >= Api::V13 {
                format.set_outputMasteringDisplay(hdr_metadata);
                format.set_outputMaxCll(hdr_metadata);
            }
        }
        _ => {
            return Err(Error::new(
                Kind::Unsupported,
                "Native NVENC cannot configure this codec",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reviewed_driver_struct_versions_match_canary() {
        assert_eq!(Api::V13.picture(), 0xf007_000d);
        assert_eq!(Api::V12_2.initialize(), 0xf207_000c);
        assert_eq!(Api::V12_1.bitstream(), 0xf101_000c);
        assert_eq!(Api::V12.bitstream(), 0x7002_000c);
        assert_eq!(Api::V11.register(), 0x7003_000b);
        assert_eq!(Api::V13.event(), 0x7002_000d);
        assert_eq!(Api::V12_2.event(), 0x7202_000c);
        assert_eq!(Api::V12_1.event(), 0x7101_000c);
        assert_eq!(Api::V11.event(), 0x7001_000b);
    }
}
