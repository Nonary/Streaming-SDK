use super::ffi::Settings;
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use vibeshine_sdk::encoder::{
    BitDepth, Chroma, Codec, EncoderConfig, EncoderError, EncoderErrorKind, EncoderResult,
    FrameKind, PixelFormat, TuningValue,
};
use vibeshine_sdk::logging::Logger;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Backend {
    Nvenc,
    QuickSync,
    Amd,
    MediaFoundation,
    Vulkan,
    Vaapi,
    VideoToolbox,
    MediaCodec,
    Software,
}

impl Backend {
    pub(super) fn output_lookahead(self, config: &EncoderConfig) -> usize {
        if self == Self::Amd
            && matches!(
                config.tuning.get("amd_preanalysis"),
                Some(TuningValue::Bool(true))
            )
        {
            return 1;
        }
        let software_low_latency = match config.tuning.get("sw_tune") {
            None => true,
            Some(TuningValue::Text(tune)) => tune == "zerolatency",
            _ => false,
        };
        if matches!(
            self,
            Self::VideoToolbox | Self::MediaFoundation | Self::MediaCodec | Self::Vulkan
        ) || (self == Self::Software && (config.codec == Codec::Av1 || !software_low_latency))
        {
            // These routes have no enforced holdback depth. This includes the
            // VideoToolbox retry without low-delay mode. Use the provider queue bound.
            return super::MAX_IN_FLIGHT - 1;
        }
        0
    }

    pub(super) fn effective_config(
        self,
        config: &EncoderConfig,
        logger: &Logger,
    ) -> EncoderResult<EncoderConfig> {
        let mut config = config.clone();
        #[cfg(all(target_os = "linux", vibeshine_ffmpeg_vaapi_dma))]
        if self == Self::Vaapi
            && config.input == FrameKind::DmaBuf
            && config.adapter.is_none()
            && std::env::var_os("VIBESHINE_RENDER_NODE").is_none()
        {
            config.adapter = Some(super::vaapi_device::default_render_node()?);
        }
        if self == Self::Amd {
            let rc = amf_rate_control(&config)?;
            let needs_preanalysis = (4..=6).contains(&rc);
            let requested_preanalysis = matches!(
                config.tuning.get("amd_preanalysis"),
                Some(TuningValue::Bool(true))
            );
            let preanalysis =
                config.bit_depth == BitDepth::Eight && (requested_preanalysis || needs_preanalysis);
            if config.bit_depth == BitDepth::Ten && needs_preanalysis {
                let _ = logger.log_warning(
                    "AMD rate control needs an 8-bit preprocessing input",
                    "The requested rate control requires NV12 PreAnalysis, which cannot read this P010 stream",
                    "Encoding continues in 10-bit with peak-constrained variable bitrate.",
                );
                config
                    .tuning
                    .insert("amd_rc".into(), TuningValue::Text("vbr_peak".into()));
            } else if requested_preanalysis && !preanalysis {
                let _ = logger.log_warning(
                    "AMD PreAnalysis is unavailable",
                    "The PreAnalysis component requires NV12 input and the stream uses P010",
                    "Encoding continues in 10-bit with PreAnalysis disabled.",
                );
            }
            config
                .tuning
                .insert("amd_preanalysis".into(), TuningValue::Bool(preanalysis));
            if rc == 0 {
                if matches!(config.tuning.get("amd_vbaq"), Some(TuningValue::Text(mode)) if mode == "enabled")
                {
                    let _ = logger.log_warning(
                        "AMD adaptive quantization is unavailable",
                        "AMD constant-QP mode cannot use adaptive quantization",
                        "Encoding continues in constant-QP mode with adaptive quantization disabled.",
                    );
                }
                #[cfg_attr(
                    dylint_lib = "vibeshine_invariants",
                    expect(
                        vibeshine_feature_without_warning,
                        reason = "The preceding branch logs when VBAQ was enabled; writing the already-disabled value is not a feature transition."
                    )
                )]
                config
                    .tuning
                    .insert("amd_vbaq".into(), TuningValue::Text("disabled".into()));
            }
        }
        Ok(config)
    }

    pub(super) fn platform() -> impl Iterator<Item = Self> {
        [
            Self::Nvenc,
            Self::QuickSync,
            Self::Amd,
            Self::MediaFoundation,
            Self::Vulkan,
            Self::Vaapi,
            Self::VideoToolbox,
            Self::MediaCodec,
            Self::Software,
        ]
        .into_iter()
        .filter(|backend| match backend {
            Self::Nvenc | Self::Vulkan | Self::Vaapi => {
                cfg!(any(target_os = "linux", target_os = "freebsd"))
            }
            Self::QuickSync | Self::Amd | Self::MediaFoundation => cfg!(target_os = "windows"),
            Self::VideoToolbox => cfg!(target_os = "macos"),
            Self::MediaCodec => cfg!(target_os = "android"),
            Self::Software => true,
        })
    }

    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Nvenc if cfg!(target_os = "freebsd") => "nvenc",
            Self::Nvenc => "nvenc_legacy",
            Self::QuickSync => "quicksync",
            Self::Amd => "amdvce_ffmpeg",
            Self::MediaFoundation => "mediafoundation",
            Self::Vulkan => "vulkan",
            Self::Vaapi => "vaapi",
            Self::VideoToolbox => "videotoolbox",
            Self::MediaCodec => "mediacodec",
            Self::Software => "software",
        }
    }

    pub(super) fn ids(self) -> impl Iterator<Item = &'static str> {
        let legacy = (cfg!(target_os = "freebsd") && self == Self::Nvenc).then_some("nvenc_legacy");
        std::iter::once(self.id()).chain(legacy)
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Nvenc => "FFmpeg NVENC",
            Self::QuickSync => "Intel Quick Sync Video",
            Self::Amd => "FFmpeg AMD AMF",
            Self::MediaFoundation => "Media Foundation",
            Self::Vulkan => "Vulkan Video",
            Self::Vaapi => "VA-API",
            Self::VideoToolbox => "VideoToolbox",
            Self::MediaCodec => "Android MediaCodec",
            Self::Software => "FFmpeg software",
        }
    }

    pub(super) fn codec(self, codec: Codec) -> Option<&'static CStr> {
        use Codec::{Av1, H264, Hevc};
        Some(match (self, codec) {
            (Self::Nvenc, H264) => c"h264_nvenc",
            (Self::Nvenc, Hevc) => c"hevc_nvenc",
            (Self::Nvenc, Av1) => c"av1_nvenc",
            (Self::QuickSync, H264) => c"h264_qsv",
            (Self::QuickSync, Hevc) => c"hevc_qsv",
            (Self::QuickSync, Av1) => c"av1_qsv",
            (Self::Amd, H264) => c"h264_amf",
            (Self::Amd, Hevc) => c"hevc_amf",
            (Self::Amd, Av1) => c"av1_amf",
            (Self::MediaFoundation, H264) => c"h264_mf",
            (Self::MediaFoundation, Hevc) => c"hevc_mf",
            (Self::MediaFoundation, Av1) => c"av1_mf",
            (Self::Vulkan, H264) => c"h264_vulkan",
            (Self::Vulkan, Hevc) => c"hevc_vulkan",
            (Self::Vulkan, Av1) => c"av1_vulkan",
            (Self::Vaapi, H264) => c"h264_vaapi",
            (Self::Vaapi, Hevc) => c"hevc_vaapi",
            (Self::Vaapi, Av1) => c"av1_vaapi",
            (Self::VideoToolbox, H264) => c"h264_videotoolbox",
            (Self::VideoToolbox, Hevc) => c"hevc_videotoolbox",
            (Self::VideoToolbox, Av1) => c"av1_videotoolbox",
            (Self::MediaCodec, H264) => c"h264_mediacodec",
            (Self::MediaCodec, Hevc) => c"hevc_mediacodec",
            (Self::MediaCodec, Av1) => c"av1_mediacodec",
            (Self::Software, H264) => c"libx264",
            (Self::Software, Hevc) => c"libx265",
            (Self::Software, Av1) if cfg!(feature = "software-av1") => c"libsvtav1",
            _ => return None,
        })
    }

    pub(super) fn inputs(self) -> Vec<FrameKind> {
        use PixelFormat::*;
        let inputs = [
            Rgba8, Bgra8, Rgb10a2, Bgr10a2, Nv12, P010, I420, I444, I420P10, I444P10,
        ]
        .into_iter()
        .map(FrameKind::Cpu);
        // This route supplies byte buffers through FFmpeg. It has no Android
        // Surface lease and must not advertise native display handles.
        if self == Self::MediaCodec {
            return inputs.collect();
        }
        #[cfg(target_os = "linux")]
        let inputs = inputs.chain([FrameKind::DmaBuf]);
        #[cfg(target_os = "freebsd")]
        let inputs = inputs.chain(
            ((self == Self::Vaapi && cfg!(vibeshine_ffmpeg_vaapi_dma))
                || (self == Self::Vulkan && cfg!(vibeshine_ffmpeg_vulkan_dma)))
            .then_some(FrameKind::DmaBuf),
        );
        #[cfg(target_os = "windows")]
        let inputs = {
            use vibeshine_sdk::encoder::NativeFormat;
            let rgb_float = matches!(self, Self::Amd | Self::MediaFoundation | Self::QuickSync)
                .then_some(Rgba16Float);
            inputs.chain(
                [Rgba8, Bgra8, Rgb10a2, Nv12, P010]
                    .into_iter()
                    .chain(rgb_float)
                    .map(|format| FrameKind::Native(NativeFormat::D3d11Texture(format))),
            )
        };
        #[cfg(target_os = "macos")]
        let inputs = {
            use vibeshine_sdk::encoder::NativeFormat;
            let native = (self == Self::VideoToolbox).then_some([Nv12, P010]);
            inputs.chain(
                native
                    .into_iter()
                    .flatten()
                    .map(|format| FrameKind::Native(NativeFormat::CvPixelBuffer(format))),
            )
        };
        inputs.collect()
    }

    pub(super) fn can_request_keyframe(self, config: &EncoderConfig) -> bool {
        !matches!(self, Self::MediaFoundation | Self::MediaCodec)
            && !(self == Self::Software && config.codec == Codec::Av1)
    }

    // Canary retries once with explicitly documented compatibility options.
    pub(super) fn can_retry(self, config: &EncoderConfig) -> bool {
        (self == Self::VideoToolbox && config.codec == Codec::H264)
            || (self == Self::QuickSync
                && match config.codec {
                    Codec::H264 => true,
                    Codec::Hevc => matches!(
                        config.tuning.get("qsv_slow_hevc"),
                        Some(TuningValue::Bool(true))
                    ),
                    _ => false,
                })
            || (self == Self::Amd && config.codec == Codec::H264)
    }

    pub(super) fn setup(self, config: &EncoderConfig, retry: bool) -> EncoderResult<Settings> {
        if !self.inputs().contains(&config.input) {
            return Err(unsupported(
                "The backend cannot import the negotiated frame kind",
            ));
        }
        #[cfg(all(target_os = "freebsd", vibeshine_ffmpeg_dma))]
        if config.input == FrameKind::DmaBuf {
            freebsd_render_node(config)?;
            let pq = config.color.space == vibeshine_sdk::encoder::ColorSpace::Bt2020Pq;
            if config.chroma != Chroma::Yuv420 || pq != (config.bit_depth == BitDepth::Ten) {
                return Err(unsupported(
                    "FreeBSD DMA-BUF input requires NV12 SDR or BT.2020 PQ P010 output",
                ));
            }
        }
        if config.intra_refresh
            && !(self == Self::Software && config.codec == Codec::H264 || self == Self::Nvenc)
        {
            return Err(unsupported(
                "The backend cannot apply the requested intra refresh",
            ));
        }
        if self == Self::MediaCodec {
            if config.slices_per_frame > 1 || config.max_reference_frames != 0 {
                return Err(unsupported(
                    "MediaCodec cannot enforce custom slice or reference counts",
                ));
            }
            // FFmpeg passes the payload rate to AMediaFormat as an int32.
            if config.bitrate_bps > i32::MAX as u64 {
                return Err(invalid("The bitrate exceeds the MediaCodec range"));
            }
        }
        let format = match (self, config.bit_depth, config.chroma) {
            (Self::Software, BitDepth::Eight, Chroma::Yuv420) => c"yuv420p",
            (Self::Software, BitDepth::Ten, Chroma::Yuv420) => c"yuv420p10le",
            (Self::Software, BitDepth::Eight, Chroma::Yuv444) => c"yuv444p",
            (Self::Software, BitDepth::Ten, Chroma::Yuv444) => c"yuv444p10le",
            (Self::QuickSync, BitDepth::Eight, Chroma::Yuv444) => c"vuyx",
            (Self::QuickSync, BitDepth::Ten, Chroma::Yuv444) => c"xv30le",
            (_, BitDepth::Eight, Chroma::Yuv420) => c"nv12",
            (_, BitDepth::Ten, Chroma::Yuv420)
                if !matches!(self, Self::MediaFoundation | Self::MediaCodec) =>
            {
                c"p010le"
            }
            _ => {
                return Err(unsupported(
                    "The backend cannot produce the negotiated depth and chroma format",
                ));
            }
        };
        let (device_type, hw_format) = match self {
            Self::Nvenc => (Some(c"cuda"), Some(c"cuda")),
            Self::Vulkan => (Some(c"vulkan"), Some(c"vulkan")),
            Self::Vaapi => (Some(c"vaapi"), Some(c"vaapi")),
            Self::VideoToolbox => (Some(c"videotoolbox"), Some(c"videotoolbox_vld")),
            Self::QuickSync => (Some(c"qsv"), Some(c"qsv")),
            Self::Amd | Self::MediaFoundation => (Some(c"d3d11va"), Some(c"d3d11")),
            _ => (None, None),
        };
        let device = device_name(self, config)?;
        let codec = self
            .codec(config.codec)
            .ok_or_else(|| unsupported("The backend does not offer the negotiated codec"))?;
        let mut opts = self.options(config, retry)?;
        if config.intra_refresh && self == Self::Nvenc {
            opts.insert("intra-refresh", ("1".into(), true));
        }
        let slices = if self == Self::Software {
            let threads = match config.tuning.get("min_threads") {
                Some(TuningValue::Integer(threads)) if (1..=64).contains(threads) => {
                    *threads as i32
                }
                Some(_) => {
                    return Err(invalid(
                        "The software minimum thread count must be between 1 and 64",
                    ));
                }
                None => 2,
            };
            i32::from(config.slices_per_frame).max(threads)
        } else {
            i32::from(config.slices_per_frame).max(1)
        };
        let gop = match self {
            // FFmpeg's MediaCodec adapter converts GOP length into seconds
            // using whole frames per second. Keep periodic recovery at 1 s.
            Self::MediaCodec => config
                .frame_rate
                .numerator
                .checked_div(config.frame_rate.denominator)
                .and_then(|fps| i32::try_from(fps).ok())
                .filter(|fps| *fps > 0)
                .ok_or_else(|| invalid("MediaCodec requires at least one frame per second"))?,
            Self::MediaFoundation => 120,
            Self::Vulkan | Self::Vaapi => i32::from(i16::MAX),
            _ => i32::MAX,
        };
        let low_delay = config.low_latency && !(self == Self::VideoToolbox && retry);
        let bitrate = i64::try_from(config.bitrate_bps)
            .map_err(|_| invalid("The requested encoder bitrate exceeds FFmpeg limits"))?;
        if self == Self::QuickSync && bitrate < 2 {
            return Err(unsupported(
                "Quick Sync requires a peak bitrate above its positive average bitrate",
            ));
        }
        let fps = f64::from(config.frame_rate.numerator) / f64::from(config.frame_rate.denominator);
        let buffer = if matches!(self, Self::Vaapi | Self::QuickSync) {
            0
        } else if self == Self::Nvenc && cfg!(target_os = "freebsd") {
            freebsd_nvenc_buffer(config)?
        } else {
            let scale = if self == Self::Software && (slices > 1 || config.codec == Codec::Hevc) {
                1.5
            } else {
                1.0
            };
            ((bitrate as f64 * scale / fps).clamp(1.0, f64::from(i32::MAX))) as i32
        };
        Ok(Settings {
            codec,
            format,
            hardware_format: hw_format,
            device_type,
            device,
            #[cfg(target_os = "windows")]
            d3d11_device: std::ptr::null_mut(),
            options: opts,
            slices,
            gop,
            low_delay,
            bitrate,
            buffer,
        })
    }

    fn options(self, config: &EncoderConfig, retry: bool) -> EncoderResult<Options> {
        let mut options = Options::new();
        fn defaults(options: &mut Options, values: &[(&'static str, &str)]) {
            options.extend(
                values
                    .iter()
                    .map(|&(key, value)| (key, (value.to_owned(), false))),
            );
        }
        let mappings: &[(&str, &'static str)] = match self {
            Self::Software if config.codec == Codec::H264 => {
                defaults(
                    &mut options,
                    &[
                        ("preset", "superfast"),
                        ("tune", "zerolatency"),
                        ("forced-idr", "1"),
                    ],
                );
                if config.intra_refresh {
                    options.insert("intra-refresh", ("1".into(), true));
                }
                &[("sw_preset", "preset"), ("sw_tune", "tune")]
            }
            Self::Software if config.codec == Codec::Hevc => {
                defaults(
                    &mut options,
                    &[
                        ("preset", "superfast"),
                        ("tune", "zerolatency"),
                        ("forced-idr", "1"),
                        ("x265-params", "info=0:keyint=-1:pools=none:frame-threads=1"),
                    ],
                );
                &[("sw_preset", "preset"), ("sw_tune", "tune")]
            }
            Self::Software => {
                defaults(
                    &mut options,
                    &[
                        ("preset", "11"),
                        (
                            "svtav1-params",
                            "keyint=-1:pred-struct=1:force-key-frames=1:mbr=0",
                        ),
                    ],
                );
                if let Some(TuningValue::Text(preset)) = config.tuning.get("sw_preset") {
                    let svt = match preset.as_str() {
                        "veryslow" => "1",
                        "slower" => "2",
                        "slow" => "4",
                        "medium" => "5",
                        "fast" => "7",
                        "faster" => "9",
                        "veryfast" => "10",
                        "ultrafast" => "12",
                        _ => "11",
                    };
                    options.insert("preset", (svt.into(), true));
                }
                &[("svtav1_preset", "preset")]
            }
            Self::Nvenc => {
                defaults(
                    &mut options,
                    &[
                        ("delay", "0"),
                        ("forced-idr", "1"),
                        ("zerolatency", "1"),
                        ("surfaces", "1"),
                        ("cbr_padding", "0"),
                        ("preset", "p1"),
                        ("tune", "ull"),
                        ("rc", "cbr"),
                    ],
                );
                nvenc_options(&mut options, config)?;
                &[("nvenc_spatial_aq", "spatial-aq")]
            }
            Self::Vaapi => {
                defaults(
                    &mut options,
                    &[("async_depth", "1"), ("idr_interval", "2147483647")],
                );
                if config.codec != Codec::Av1 {
                    defaults(&mut options, &[("sei", "0")]);
                }
                &[]
            }
            Self::Vulkan => {
                defaults(
                    &mut options,
                    &[
                        ("idr_interval", "2147483647"),
                        ("tune", "ll"),
                        ("rc_mode", "cbr"),
                        ("units", "0"),
                        ("usage", "stream"),
                        ("content", "rendered"),
                    ],
                );
                &[("vk_tune", "tune"), ("vk_rc_mode", "rc_mode")]
            }
            Self::QuickSync => {
                defaults(
                    &mut options,
                    &[
                        ("preset", "medium"),
                        ("forced_idr", "1"),
                        ("async_depth", "1"),
                        ("low_delay_brc", "1"),
                    ],
                );
                let retry_without_low_power = retry && self.can_retry(config);
                options.insert(
                    "low_power",
                    (
                        if retry_without_low_power { "0" } else { "1" }.into(),
                        retry_without_low_power && config.codec == Codec::Hevc,
                    ),
                );
                if config.codec != Codec::Av1 {
                    defaults(
                        &mut options,
                        &[("recovery_point_sei", "0"), ("pic_timing_sei", "0")],
                    );
                }
                if config.codec == Codec::H264 {
                    defaults(
                        &mut options,
                        &[("vcm", "1"), ("max_dec_frame_buffering", "1")],
                    );
                }
                match config.tuning.get("qsv_coder") {
                    Some(TuningValue::Text(coder)) if config.codec == Codec::H264 => {
                        match coder.as_str() {
                            "auto" => (),
                            "cavlc" => {
                                options.insert("cavlc", ("1".into(), true));
                            }
                            "cabac" => {
                                options.insert("cavlc", ("0".into(), true));
                            }
                            _ => return Err(invalid("Unknown Quick Sync H.264 entropy coder")),
                        }
                    }
                    _ => (),
                }
                &[("qsv_preset", "preset")]
            }
            Self::Amd => {
                defaults(
                    &mut options,
                    &[
                        ("filler_data", "0"),
                        ("forced_idr", "1"),
                        ("async_depth", "1"),
                        ("quality", "speed"),
                        ("rc", "vbr_latency"),
                        ("enforce_hrd", "0"),
                        ("preanalysis", "0"),
                        (
                            "usage",
                            if retry {
                                "lowlatency"
                            } else {
                                "ultralowlatency"
                            },
                        ),
                    ],
                );
                options.insert(
                    if config.codec == Codec::H264 {
                        "frame_skipping"
                    } else {
                        "skip_frame"
                    },
                    ("0".into(), false),
                );
                options.insert(
                    "latency",
                    (
                        if config.codec == Codec::Av1 {
                            "lowest_latency"
                        } else {
                            "1"
                        }
                        .into(),
                        false,
                    ),
                );
                if config.codec == Codec::Hevc {
                    defaults(
                        &mut options,
                        &[("gops_per_idr", "1"), ("header_insertion_mode", "idr")],
                    );
                    let pixels = u64::from(config.width) * u64::from(config.height);
                    let pixels_per_second = pixels * u64::from(config.frame_rate.numerator);
                    let rate_denominator = u64::from(config.frame_rate.denominator);
                    let level = if pixels <= 8_912_896
                        && pixels_per_second <= 534_773_760 * rate_denominator
                    {
                        "5.1"
                    } else if pixels <= 8_912_896
                        && pixels_per_second <= 1_069_547_520 * rate_denominator
                    {
                        "5.2"
                    } else {
                        "auto"
                    };
                    options.insert("level", (level.into(), false));
                }
                if !retry && let Some(TuningValue::Text(usage)) = config.tuning.get("amd_usage") {
                    options.insert("usage", (usage.clone(), true));
                }
                if let Some(TuningValue::Text(mode)) = config.tuning.get("amd_vbaq") {
                    let value = match mode.as_str() {
                        "auto" => "-1",
                        "enabled" => "1",
                        "disabled" => "0",
                        _ => return Err(invalid("Unknown AMD VBAQ mode")),
                    };
                    options.insert(
                        if config.codec == Codec::Av1 {
                            "aq_mode"
                        } else {
                            "vbaq"
                        },
                        (value.into(), true),
                    );
                }
                if matches!(
                    config.tuning.get("amd_preanalysis"),
                    Some(TuningValue::Bool(true))
                ) {
                    options.insert("pa_lookahead_buffer_depth", ("1".into(), true));
                }
                if let Some(TuningValue::Integer(level @ 1..=51)) =
                    config.tuning.get("amd_qvbr_quality_level")
                {
                    options.insert("qvbr_quality_level", (level.to_string(), true));
                }
                &[
                    ("amd_enforce_hrd", "enforce_hrd"),
                    ("amd_preanalysis", "preanalysis"),
                    ("amd_quality", "quality"),
                    ("amd_rc", "rc"),
                ]
            }
            Self::MediaCodec => {
                // Native hosts need no Java VM. Do not silently accept a
                // provider which ignores the requested rate control.
                options.insert("ndk_codec", ("1".into(), true));
                options.insert("bitrate_mode", ("cbr".into(), true));
                &[]
            }
            Self::MediaFoundation => {
                defaults(
                    &mut options,
                    &[
                        ("hw_encoding", "1"),
                        ("rate_control", "cbr"),
                        ("scenario", "display_remoting"),
                    ],
                );
                &[]
            }
            Self::VideoToolbox => {
                defaults(
                    &mut options,
                    &[
                        ("allow_sw", "0"),
                        ("require_sw", "0"),
                        ("realtime", "1"),
                        ("prio_speed", "1"),
                    ],
                );
                if config.codec != Codec::H264 {
                    defaults(&mut options, &[("max_ref_frames", "1")]);
                }
                if let Some(TuningValue::Text(mode)) = config.tuning.get("vt_software") {
                    let (allow, force) = match mode.as_str() {
                        "auto" => ("0", "0"),
                        "allowed" => ("1", "0"),
                        "forced" => ("1", "1"),
                        _ => return Err(invalid("Unknown VideoToolbox software encoder mode")),
                    };
                    options.insert("allow_sw", (allow.into(), true));
                    options.insert("require_sw", (force.into(), true));
                }
                &[("vt_realtime", "realtime")]
            }
        };
        for &(key, option) in mappings {
            if let Some(value) = config.tuning.get(key) {
                let value = match value {
                    TuningValue::Bool(value) => u8::from(*value).to_string(),
                    TuningValue::Integer(value) => value.to_string(),
                    TuningValue::Text(value) => value.clone(),
                };
                options.insert(option, (value, true));
            }
        }
        Ok(options)
    }
}

pub(super) type Options = BTreeMap<&'static str, (String, bool)>;

fn amf_rate_control(config: &EncoderConfig) -> EncoderResult<i64> {
    let h264 = config.codec == Codec::H264;
    Ok(match config.tuning.get("amd_rc") {
        None => {
            if h264 {
                3
            } else {
                1
            }
        }
        Some(TuningValue::Integer(mode @ -1..=6)) => *mode,
        Some(TuningValue::Text(mode)) => match mode.as_str() {
            "cqp" => 0,
            "cbr" if h264 => 1,
            "cbr" => 3,
            "vbr_peak" => 2,
            "vbr_latency" if h264 => 3,
            "vbr_latency" => 1,
            "qvbr" => 4,
            "hqvbr" => 5,
            "hqcbr" => 6,
            _ => return Err(invalid("Unknown AMD AMF rate control")),
        },
        _ => return Err(invalid("Unknown AMD AMF rate control")),
    })
}

fn freebsd_nvenc_buffer(config: &EncoderConfig) -> EncoderResult<i32> {
    let increase = match config.tuning.get("nvenc_vbv_increase") {
        Some(TuningValue::Integer(value)) if (0..=400).contains(value) => i128::from(*value),
        None => 0,
        _ => {
            return Err(invalid(
                "NVENC VBV increase must be an integer between 0 and 400",
            ));
        }
    };
    let bits_per_frame = i128::from(config.bitrate_bps) * i128::from(config.frame_rate.denominator)
        / i128::from(config.frame_rate.numerator.max(1));
    Ok((bits_per_frame * (100 + increase) / 100).clamp(1, i128::from(i32::MAX)) as i32)
}

fn nvenc_options(options: &mut Options, config: &EncoderConfig) -> EncoderResult<()> {
    match config.tuning.get("nvenc_preset") {
        Some(TuningValue::Integer(preset @ 1..=7)) => {
            options.insert("preset", (format!("p{preset}"), true));
        }
        None => (),
        _ => return Err(invalid("NVENC presets range from 1 through 7")),
    }
    let multipass = match config.tuning.get("nvenc_twopass") {
        None => "qres",
        Some(TuningValue::Text(pass)) => match pass.as_str() {
            "disabled" => "disabled",
            "quarter_res" => "qres",
            "full_res" => "fullres",
            _ => return Err(invalid("Unknown NVENC multipass mode")),
        },
        _ => return Err(invalid("Unknown NVENC multipass mode")),
    };
    options.insert("multipass", (multipass.into(), true));
    let profile = match (config.codec, config.bit_depth) {
        (Codec::H264, BitDepth::Eight) => Some("high"),
        (Codec::Hevc, BitDepth::Eight) => Some("main"),
        (Codec::Hevc, BitDepth::Ten) => Some("main10"),
        _ => None,
    };
    if let Some(profile) = profile {
        options.insert("profile", (profile.into(), true));
    }
    if config.codec == Codec::H264 {
        let coder = match config.tuning.get("nvenc_h264_cavlc") {
            Some(TuningValue::Bool(true)) => "cavlc",
            None | Some(TuningValue::Bool(false)) => "cabac",
            _ => return Err(invalid("Unknown NVENC H.264 entropy mode")),
        };
        options.insert("coder", (coder.into(), true));
    } else if let Some(TuningValue::Text(mode)) = config.tuning.get("nvenc_split_encode") {
        let mode = match mode.as_str() {
            "auto" | "driver_decides" => return Ok(()),
            "enabled" => "forced",
            "disabled" => "disabled",
            _ => return Err(invalid("Unknown NVENC split-frame mode")),
        };
        options.insert("split_encode_mode", (mode.into(), true));
    }
    Ok(())
}

#[cfg(all(target_os = "freebsd", vibeshine_ffmpeg_dma))]
pub(super) fn freebsd_render_node(config: &EncoderConfig) -> EncoderResult<&std::path::Path> {
    let selected = config
        .adapter
        .as_deref()
        .ok_or_else(|| unsupported("FreeBSD DMA-BUF input requires an explicit DRM render node"))?;
    let number = selected
        .strip_prefix("/dev/dri/renderD")
        .unwrap_or_default();
    if !number.bytes().all(|digit| digit.is_ascii_digit())
        || !number.parse::<u32>().is_ok_and(|number| number >= 128)
    {
        return Err(invalid(
            "The FreeBSD DMA-BUF adapter must be a /dev/dri/renderD device",
        ));
    }
    Ok(std::path::Path::new(selected))
}

fn device_name(backend: Backend, config: &EncoderConfig) -> EncoderResult<Option<CString>> {
    let selected = config.adapter.as_deref();
    #[cfg(target_os = "linux")]
    if matches!(backend, Backend::Vaapi | Backend::Vulkan | Backend::Nvenc)
        && std::env::var_os("VIBESHINE_RENDER_NODE").is_some()
    {
        // Resolve the configured selection against the host's render-node
        // grant. A numeric device index cannot identify a granted render node.
        let node = crate::linux_frame::render_node(selected)?;
        if backend == Backend::Nvenc {
            let node = node
                .to_str()
                .ok_or_else(|| invalid("The granted render node is not a valid path"))?;
            return super::input::cuda_adapter(node).map(Some);
        }
        return CString::new(node.as_os_str().as_encoded_bytes())
            .map(Some)
            .map_err(|_| invalid("The granted render node contains an invalid byte"));
    }
    let name = match backend {
        Backend::Vaapi => selected.map(str::to_owned),
        Backend::Vulkan if cfg!(target_os = "freebsd") => selected.map(str::to_owned),
        Backend::Vulkan | Backend::Nvenc => {
            if selected.is_some_and(|device| !device.bytes().all(|byte| byte.is_ascii_digit())) {
                return platform_adapter(backend, selected.unwrap());
            }
            selected.map(str::to_owned)
        }
        Backend::VideoToolbox | Backend::MediaCodec if selected.is_some() => {
            return Err(unsupported(
                "This route cannot bind to the requested explicit adapter",
            ));
        }
        _ => None,
    };
    name.map(|name| {
        CString::new(name).map_err(|_| invalid("The adapter identifier contains an invalid byte"))
    })
    .transpose()
}

fn platform_adapter(backend: Backend, selected: &str) -> EncoderResult<Option<CString>> {
    #[cfg(target_os = "linux")]
    {
        if backend == Backend::Nvenc {
            return super::input::cuda_adapter(selected).map(Some);
        }
        if backend == Backend::Vulkan {
            let node = crate::linux_frame::render_node(Some(selected))?;
            return CString::new(node.as_os_str().as_encoded_bytes())
                .map(Some)
                .map_err(|_| invalid("The Vulkan render node contains an invalid byte"));
        }
    }
    let _ = (backend, selected);
    Err(unsupported(
        "The backend requires a device index for the selected adapter",
    ))
}

pub(super) fn unsupported(reason: &'static str) -> EncoderError {
    EncoderError::new(EncoderErrorKind::Unsupported, reason)
}

pub(super) fn invalid(reason: &'static str) -> EncoderError {
    EncoderError::new(EncoderErrorKind::InvalidInput, reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::encoder::FrameRate;

    #[test]
    fn output_lookahead_covers_amf_and_buffered_software_routes() {
        let mut config = EncoderConfig::new(
            Codec::H264,
            320,
            180,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            2_000_000,
            FrameKind::Cpu(PixelFormat::Nv12),
        );
        config
            .tuning
            .insert("amd_preanalysis".into(), TuningValue::Bool(true));
        assert_eq!(Backend::Amd.output_lookahead(&config), 1);
        for backend in [
            Backend::VideoToolbox,
            Backend::MediaFoundation,
            Backend::MediaCodec,
            Backend::Vulkan,
        ] {
            assert_eq!(
                backend.output_lookahead(&config),
                super::super::MAX_IN_FLIGHT - 1
            );
        }

        assert_eq!(Backend::Software.output_lookahead(&config), 0);
        config
            .tuning
            .insert("sw_tune".into(), TuningValue::Text("film".into()));
        assert_eq!(
            Backend::Software.output_lookahead(&config),
            super::super::MAX_IN_FLIGHT - 1
        );

        config.codec = Codec::Av1;
        config.tuning.remove("sw_tune");
        assert_eq!(
            Backend::Software.output_lookahead(&config),
            super::super::MAX_IN_FLIGHT - 1
        );
    }

    #[test]
    fn mediacodec_uses_android_ndk_buffers_and_rejects_unavailable_formats() {
        let backend = Backend::MediaCodec;
        assert_eq!(
            Backend::platform().any(|b| b == backend),
            cfg!(target_os = "android")
        );
        assert!(
            backend
                .inputs()
                .iter()
                .all(|kind| matches!(kind, FrameKind::Cpu(_)))
        );
        let mut config = EncoderConfig::new(
            Codec::H264,
            1280,
            720,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            6_000_000,
            FrameKind::Cpu(PixelFormat::Rgba8),
        );
        for (codec, name) in [
            (Codec::H264, c"h264_mediacodec"),
            (Codec::Hevc, c"hevc_mediacodec"),
            (Codec::Av1, c"av1_mediacodec"),
        ] {
            config.codec = codec;
            let settings = backend.setup(&config, false).unwrap();
            assert_eq!(settings.codec, name);
            assert_eq!(settings.format, c"nv12");
            assert!(settings.device_type.is_none() && settings.hardware_format.is_none());
            assert_eq!(settings.options["ndk_codec"], ("1".into(), true));
            assert_eq!(settings.options["bitrate_mode"], ("cbr".into(), true));
            assert_eq!(settings.gop, 60);
            assert!(!backend.can_request_keyframe(&config));
        }
        for invalid in [
            EncoderConfig {
                bit_depth: BitDepth::Ten,
                ..config.clone()
            },
            EncoderConfig {
                chroma: Chroma::Yuv444,
                ..config.clone()
            },
            EncoderConfig {
                adapter: Some("unexpected".into()),
                ..config.clone()
            },
            EncoderConfig {
                bitrate_bps: i32::MAX as u64 + 1,
                ..config.clone()
            },
            EncoderConfig {
                max_reference_frames: 2,
                ..config.clone()
            },
            EncoderConfig {
                slices_per_frame: 4,
                ..config.clone()
            },
            EncoderConfig {
                intra_refresh: true,
                ..config
            },
        ] {
            assert!(backend.setup(&invalid, false).is_err());
        }
    }

    #[test]
    fn quick_sync_preserves_peak_bitrate_without_a_fixed_buffer() {
        let mut config = EncoderConfig::new(
            Codec::H264,
            320,
            180,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            2_000_000,
            FrameKind::Cpu(PixelFormat::Nv12),
        );
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            config.codec = codec;
            let settings = Backend::QuickSync.setup(&config, false).unwrap();
            assert_eq!(settings.device_type, Some(c"qsv"));
            assert_eq!(settings.bitrate, 2_000_000);
            assert_eq!(settings.buffer, 0);
        }
        config.bitrate_bps = 2;
        assert_eq!(Backend::QuickSync.setup(&config, false).unwrap().bitrate, 2);
        config.bitrate_bps = 1;
        assert_eq!(
            Backend::QuickSync
                .setup(&config, false)
                .err()
                .expect("one bit per second cannot leave a positive average below the peak")
                .kind(),
            EncoderErrorKind::Unsupported
        );
    }

    #[test]
    fn quick_sync_only_uses_slow_hevc_for_an_allowed_retry() {
        let mut config = EncoderConfig::new(
            Codec::Hevc,
            320,
            180,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            2_000_000,
            FrameKind::Cpu(PixelFormat::Nv12),
        );
        let backend = Backend::QuickSync;
        for enabled in [false, true] {
            config
                .tuning
                .insert("qsv_slow_hevc".into(), TuningValue::Bool(enabled));
            assert_eq!(backend.can_retry(&config), enabled);
            assert_eq!(
                backend.setup(&config, false).unwrap().options["low_power"],
                ("1".into(), false)
            );
            assert_eq!(
                backend.setup(&config, true).unwrap().options["low_power"],
                (if enabled { "0" } else { "1" }.into(), enabled)
            );
        }
        config.codec = Codec::H264;
        assert!(backend.can_retry(&config));
        assert_eq!(
            backend.setup(&config, true).unwrap().options["low_power"],
            ("0".into(), false)
        );
        config.codec = Codec::Av1;
        assert!(!backend.can_retry(&config));
    }

    #[test]
    fn ffmpeg_nvenc_vbv_increase_applies_on_freebsd() {
        let mut config = EncoderConfig::new(
            Codec::H264,
            320,
            180,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            2_000_000,
            FrameKind::Cpu(PixelFormat::Nv12),
        );
        assert_eq!(freebsd_nvenc_buffer(&config).unwrap(), 33_333);
        config
            .tuning
            .insert("nvenc_vbv_increase".into(), TuningValue::Integer(50));
        assert_eq!(freebsd_nvenc_buffer(&config).unwrap(), 49_999);
        let settings = Backend::Nvenc.setup(&config, false).unwrap();
        assert_eq!(
            settings.buffer,
            if cfg!(target_os = "freebsd") {
                49_999
            } else {
                33_333
            }
        );
        assert_eq!(settings.bitrate, 2_000_000);
        config.bitrate_bps = i64::MAX as u64;
        assert_eq!(freebsd_nvenc_buffer(&config).unwrap(), i32::MAX);
        config
            .tuning
            .insert("nvenc_vbv_increase".into(), TuningValue::Integer(401));
        assert_eq!(
            freebsd_nvenc_buffer(&config).unwrap_err().kind(),
            EncoderErrorKind::InvalidInput
        );
    }

    #[test]
    #[cfg(target_os = "freebsd")]
    fn vulkan_passes_adapter_name_through_to_ffmpeg() {
        let mut config = EncoderConfig::new(
            Codec::H264,
            320,
            180,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            2_000_000,
            FrameKind::Cpu(PixelFormat::Bgra8),
        );
        assert!(device_name(Backend::Vulkan, &config).unwrap().is_none());
        for name in ["AMD Radeon", "1", "/dev/dri/renderD128"] {
            config.adapter = Some(name.into());
            let device = device_name(Backend::Vulkan, &config).unwrap().unwrap();
            assert_eq!(device.to_str().unwrap(), name);
        }
    }
}
