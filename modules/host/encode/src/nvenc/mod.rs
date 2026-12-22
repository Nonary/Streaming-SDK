//! NVIDIA Video Codec SDK 13.0, pinned by Vibeshine Canary. Vendor calls and
//! their ABI declarations are private to this provider's video thread.
#![allow(unsafe_code)]

#[cfg(target_os = "windows")]
mod async_events;
#[allow(
    dead_code,
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals
)]
#[allow(clippy::all)]
mod bindings;
mod config;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
pub(crate) mod platform;
#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod platform;

use crate::rtx_hdr_metadata::SynthesizedHdr;
use bindings::*;
use config::Api;
use libloading::Library;
use platform::Device;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::time::{Duration, Instant};
use vibeshine_sdk::encoder::{
    AccessUnit, Codec, ColorSpace, ControlResult, CpuFrame, CpuPlane, DrainResult,
    EncoderCandidate, EncoderConfig, EncoderControl, EncoderError as Error,
    EncoderErrorKind as Kind, EncoderFrame, EncoderProvider, EncoderResult as Result,
    EncoderSession, FrameKind, HdrMetadata, PixelFormat, RtxHdrSettings, SubmitResult,
};
use vibeshine_sdk::lifecycle::{Cancellation, CleanupFailure, CleanupResult, ProviderContext};
use vibeshine_sdk::logging::{FailureAction, Logger};
use vibeshine_sdk::outcome::{Decision, Disposition};

const ID: &str = "nvenc";
const FORCE_IDR: u32 = 2;
const OUTPUT_PARAMETER_SETS: u32 = 4;
const END_OF_STREAM: u32 = 8;
const MAX_OUTPUT: usize = 64 * 1024 * 1024;

#[cfg(target_os = "linux")]
fn driver_library() -> Result<Library> {
    // SAFETY: Loaded by the NVIDIA system SONAME from the host's library path.
    unsafe { Library::new("libnvidia-encode.so.1") }.map_err(|_| {
        Error::new(
            Kind::Unavailable,
            "The NVIDIA video encoding driver could not load",
        )
    })
}

#[cfg(target_os = "windows")]
fn driver_library() -> Result<Library> {
    use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library as SystemLibrary};
    // SAFETY: Load only the NVIDIA driver installed in the system directory.
    unsafe { SystemLibrary::load_with_flags("nvEncodeAPI64.dll", LOAD_LIBRARY_SEARCH_SYSTEM32) }
        .map(Library::from)
        .map_err(|_| {
            Error::new(
                Kind::Unavailable,
                "The NVIDIA video encoding driver could not load",
            )
        })
}

type GetMaxVersion = unsafe extern "system" fn(*mut u32) -> NVENCSTATUS;
type CreateInstance = unsafe extern "system" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS;

// All callers select T from the pinned vendor function declaration and keep the library alive.
fn symbol<T: Copy>(library: &Library, name: &[u8]) -> Result<T> {
    // SAFETY: the caller's declaration of T matches the symbol's NVIDIA driver ABI.
    unsafe { library.get::<T>(name) }
        .map(|value| *value)
        .map_err(|_| {
            Error::new(
                Kind::Unavailable,
                "The NVIDIA driver is missing a required encoder entry point",
            )
        })
}

fn required<T>(function: Option<T>) -> Result<T> {
    function.ok_or_else(|| {
        Error::new(
            Kind::Unavailable,
            "The negotiated NVENC function table is incomplete",
        )
    })
}

fn check(status: NVENCSTATUS, reason: &'static str) -> Result<()> {
    match status {
        _NVENCSTATUS_NV_ENC_SUCCESS => Ok(()),
        _NVENCSTATUS_NV_ENC_ERR_INVALID_VERSION
        | _NVENCSTATUS_NV_ENC_ERR_UNSUPPORTED_PARAM
        | _NVENCSTATUS_NV_ENC_ERR_UNSUPPORTED_DEVICE
        | _NVENCSTATUS_NV_ENC_ERR_UNIMPLEMENTED => Err(Error::new(Kind::Unsupported, reason)),
        _NVENCSTATUS_NV_ENC_ERR_DEVICE_NOT_EXIST
        | _NVENCSTATUS_NV_ENC_ERR_NO_ENCODE_DEVICE
        | _NVENCSTATUS_NV_ENC_ERR_INVALID_DEVICE => Err(Error::new(Kind::Unavailable, reason)),
        _ => Err(Error::new(Kind::Failed, reason)),
    }
}

/// Built-in native NVENC provider for Linux CUDA and Windows D3D11.
pub struct NvencProvider;

fn inputs() -> Vec<FrameKind> {
    let mut inputs = vec![
        FrameKind::Cpu(PixelFormat::Nv12),
        FrameKind::Cpu(PixelFormat::P010),
    ];
    #[cfg(target_os = "linux")]
    inputs.extend([
        FrameKind::Cpu(PixelFormat::I444),
        FrameKind::Cpu(PixelFormat::I444P10),
        FrameKind::DmaBuf,
    ]);
    #[cfg(target_os = "windows")]
    inputs.extend(
        [
            PixelFormat::Nv12,
            PixelFormat::P010,
            PixelFormat::Bgra8,
            PixelFormat::Rgba8,
            PixelFormat::Rgb10a2,
            PixelFormat::Rgba16Float,
        ]
        .map(|format| {
            FrameKind::Native(vibeshine_sdk::encoder::NativeFormat::D3d11Texture(format))
        }),
    );
    inputs
}

impl EncoderProvider for NvencProvider {
    fn enumerate(&self) -> Result<Vec<EncoderCandidate>> {
        Ok(vec![EncoderCandidate {
            id: ID.into(),
            name: "NVIDIA NVENC".into(),
            hardware: true,
            codecs: vec![Codec::H264, Codec::Hevc, Codec::Av1],
            inputs: inputs(),
        }])
    }

    fn probe(
        &self,
        candidate: &str,
        config: &EncoderConfig,
        context: &ProviderContext,
    ) -> Result<()> {
        let result = Session::open(candidate, config, context).and_then(|mut session| {
            let proof = session.probe(config);
            context.defer_cleanup(move || session.cleanup());
            proof
        });
        if let Err(error) = &result {
            warn(
                error,
                context.logger(),
                "encoder.probe",
                "Could not qualify native NVENC",
                "The host can assess other encoder routes.",
            );
        }
        result
    }

    fn open(
        &self,
        candidate: &str,
        config: &EncoderConfig,
        context: &ProviderContext,
    ) -> Result<Box<dyn EncoderSession>> {
        Session::open(candidate, config, context)
            .map(|session| {
                #[cfg(target_os = "windows")]
                platform::warn_host_options(config, context.logger());
                Box::new(session) as Box<dyn EncoderSession>
            })
            .inspect_err(|error| {
                warn(
                    error,
                    context.logger(),
                    "encoder.open",
                    "Could not open native NVENC",
                    "The host can assess other encoder routes.",
                )
            })
    }
}

fn warn(
    error: &Error,
    logger: &Logger,
    operation: &'static str,
    warning: &'static str,
    outcome: &'static str,
) {
    error.warn(logger, operation, warning, outcome);
}

fn probe_frame(config: &EncoderConfig) -> Result<CpuFrame> {
    let (pixel, _) = config::pixel_format(config);
    let width = config.width as usize;
    let height = config.height as usize;
    let planar = matches!(pixel, PixelFormat::I444 | PixelFormat::I444P10);
    let ten_bit = matches!(pixel, PixelFormat::P010 | PixelFormat::I444P10);
    let stride = width * if ten_bit { 2 } else { 1 };
    let first = stride
        .checked_mul(height)
        .filter(|size| *size <= MAX_OUTPUT / 3)
        .ok_or_else(|| {
            Error::new(
                Kind::Unsupported,
                "NVENC qualification frame exceeds the input budget",
            )
        })?;
    let length = if planar { first * 3 } else { first + first / 2 };
    let mut bytes = vec![128; length];
    if ten_bit {
        for sample in bytes[..first].as_chunks_mut::<2>().0 {
            *sample = (if planar { 256u16 } else { 0x4000u16 }).to_le_bytes();
        }
        for sample in bytes[first..].as_chunks_mut::<2>().0 {
            *sample = (if planar { 512u16 } else { 0x8000u16 }).to_le_bytes();
        }
    } else {
        bytes[..first].fill(64);
    }
    let mut planes = vec![
        CpuPlane { offset: 0, stride },
        CpuPlane {
            offset: first,
            stride,
        },
    ];
    if planar {
        planes.push(CpuPlane {
            offset: first * 2,
            stride,
        });
    }
    Ok(CpuFrame {
        width: config.width,
        height: config.height,
        format: pixel,
        color: Some(config.color),
        sequence: 1,
        timestamp_ns: 1,
        bytes,
        planes,
    })
}

fn pixel_format(config: &EncoderConfig) -> (PixelFormat, _NV_ENC_BUFFER_FORMAT) {
    let (pixel, driver) = config::pixel_format(config);
    #[cfg(target_os = "windows")]
    if pixel == PixelFormat::I444 {
        return (pixel, _NV_ENC_BUFFER_FORMAT_NV_ENC_BUFFER_FORMAT_AYUV);
    }
    (pixel, driver)
}

struct Session {
    library: Option<Library>,
    device: Option<Device>,
    funcs: NV_ENCODE_API_FUNCTION_LIST,
    api: Api,
    session: *mut c_void,
    bitstream: NV_ENC_OUTPUT_PTR,
    bitstream_locked: bool,
    input: NV_ENC_REGISTERED_PTR,
    mapped_input: NV_ENC_INPUT_PTR,
    saved_init: NV_ENC_INITIALIZE_PARAMS,
    saved_config: NV_ENC_CONFIG,
    picture_hdr: Option<Box<(MASTERING_DISPLAY_INFO, CONTENT_LIGHT_LEVEL)>>,
    synthesized_hdr: Option<SynthesizedHdr>,
    last_hdr: Option<HdrMetadata>,
    codec: Codec,
    params: EncoderConfig,
    logger: Logger,
    #[cfg(target_os = "linux")]
    acquire_fences: crate::linux_frame::AcquireFenceReadiness,
    cancel: Cancellation,
    ready: Option<AccessUnit>,
    #[cfg(target_os = "windows")]
    events: Option<async_events::Events>,
    #[cfg(target_os = "windows")]
    lease: Option<crate::d3d11::TextureLease>,
    current: Option<EncoderFrame>,
    submitted: bool,
    has_encoded: bool,
    force_keyframe: bool,
    after_invalidation: bool,
    supports_invalidation: bool,
    supports_bitrate: bool,
    last_sequence: Option<u64>,
    draining: bool,
    failed: bool,
}

impl Session {
    fn open(candidate: &str, config: &EncoderConfig, context: &ProviderContext) -> Result<Self> {
        if candidate != ID || !inputs().contains(&config.input) {
            return Err(Error::new(
                Kind::Unsupported,
                "Native NVENC does not accept the selected candidate or input kind",
            ));
        }
        config.validate()?;
        let rtx_hdr = RtxHdrSettings::from_tuning(&config.tuning)?;
        if config.width < 2
            || config.height < 2
            || !config.width.is_multiple_of(2)
            || !config.height.is_multiple_of(2)
            || config.frame_rate.numerator == 0
            || config.frame_rate.denominator == 0
            || config.bitrate_bps == 0
        {
            return Err(Error::new(
                Kind::InvalidInput,
                "Invalid dimensions, rate or bitrate for native NVENC",
            ));
        }
        let (expected, _) = config::pixel_format(config);
        if let FrameKind::Cpu(chosen) = config.input
            && chosen != expected
        {
            return Err(Error::new(
                Kind::Unsupported,
                "The selected CPU pixel layout does not match the negotiated NVENC output",
            ));
        }
        #[cfg(target_os = "windows")]
        {
            use vibeshine_sdk::encoder::NativeFormat;
            let converts_rgb = matches!(config.input, FrameKind::Native(NativeFormat::D3d11Texture(chosen))
                if crate::d3d11::convert::is_rgb(chosen));
            if !(matches!(expected, PixelFormat::Nv12 | PixelFormat::P010)
                || matches!(expected, PixelFormat::I444 | PixelFormat::I444P10) && converts_rgb)
            {
                return Err(Error::new(
                    Kind::Unsupported,
                    "The D3D11 NVENC route requires NV12/P010 or native RGB converted to YUV 4:4:4",
                ));
            }
            if let FrameKind::Native(NativeFormat::D3d11Texture(chosen)) = config.input {
                if !converts_rgb && chosen != expected {
                    return Err(Error::new(
                        Kind::Unsupported,
                        "The D3D11 YUV texture must match the requested NVENC output layout",
                    ));
                }
            }
        }
        if config.color.hdr.is_some() && !matches!(config.codec, Codec::Hevc | Codec::Av1) {
            return Err(Error::new(
                Kind::Unsupported,
                "Native NVENC HDR metadata requires HEVC or AV1",
            ));
        }
        let library = driver_library()?;
        let get_version: GetMaxVersion = symbol(&library, b"NvEncodeAPIGetMaxSupportedVersion\0")?;
        let create: CreateInstance = symbol(&library, b"NvEncodeAPICreateInstance\0")?;
        let mut version = 0;
        // SAFETY: function pointer comes from NVIDIA's typed entry point, with a live output word.
        check(
            unsafe { get_version(&mut version) },
            "The NVIDIA driver did not report its encoder API version",
        )?;
        let mut candidates = Api::eligible(version, config).peekable();
        if candidates.peek().is_none() {
            return Err(Error::new(
                Kind::Unsupported,
                "The NVIDIA driver is too old for this codec or format",
            ));
        }
        let mut encoder = Self {
            library: Some(library),
            device: Some(Device::open(config, context.logger())?),
            funcs: Default::default(),
            api: Api::V13,
            session: null_mut(),
            bitstream: null_mut(),
            bitstream_locked: false,
            input: null_mut(),
            mapped_input: null_mut(),
            saved_init: Default::default(),
            saved_config: Default::default(),
            picture_hdr: None,
            synthesized_hdr: rtx_hdr.enabled.then(|| SynthesizedHdr::new(rtx_hdr)),
            last_hdr: None,
            codec: config.codec,
            params: config.clone(),
            logger: context.logger().clone(),
            #[cfg(target_os = "linux")]
            acquire_fences: Default::default(),
            cancel: context.cancellation(),
            ready: None,
            #[cfg(target_os = "windows")]
            events: None,
            #[cfg(target_os = "windows")]
            lease: None,
            current: None,
            submitted: false,
            has_encoded: false,
            force_keyframe: true,
            after_invalidation: false,
            supports_invalidation: false,
            supports_bitrate: false,
            last_sequence: None,
            draining: false,
            failed: false,
        };
        if let Err(error) = encoder.open_driver_session(candidates, create) {
            context.defer_cleanup(move || encoder.cleanup());
            return Err(error);
        }
        if rtx_hdr.enabled {
            encoder.warn_legacy_hdr_metadata("encoder.open");
        }
        Ok(encoder)
    }

    fn open_driver_session(
        &mut self,
        candidates: impl Iterator<Item = Api>,
        create: CreateInstance,
    ) -> Result<()> {
        let mut failure = None;
        for api in candidates {
            self.api = api;
            self.funcs = NV_ENCODE_API_FUNCTION_LIST {
                version: api.stamp(2),
                ..Default::default()
            };
            // SAFETY: function table has the reviewed version, layout and lifetime.
            let table = unsafe { create(&mut self.funcs) };
            if table == _NVENCSTATUS_NV_ENC_ERR_INVALID_VERSION {
                failure = Some(Error::new(
                    Kind::Unsupported,
                    "The NVIDIA driver rejected an NVENC API table version",
                ));
                continue;
            }
            check(
                table,
                "The driver could not initialize the NVENC function table",
            )?;
            let (device, kind) = self.device.as_ref().expect("opened device").handle();
            let mut open = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
                version: api.stamp(1),
                deviceType: kind,
                device,
                apiVersion: api.version(),
                ..Default::default()
            };
            let function = required(self.funcs.nvEncOpenEncodeSessionEx)?;
            // SAFETY: the device and parameter storage remain live for and beyond this call.
            let status = unsafe { function(&mut open, &mut self.session) };
            if status == _NVENCSTATUS_NV_ENC_ERR_INVALID_VERSION && self.session.is_null() {
                failure = Some(Error::new(
                    Kind::Unsupported,
                    "The NVIDIA driver rejected the versioned session open",
                ));
                continue;
            }
            check(
                status,
                "The NVIDIA driver could not open a session on this device",
            )?;
            if self.session.is_null() {
                return Err(Error::new(
                    Kind::Failed,
                    "The NVENC driver returned an empty session",
                ));
            }
            return self.initialize();
        }
        Err(failure.unwrap_or_else(|| {
            Error::new(
                Kind::Unsupported,
                "No NVENC API revision remained available",
            )
        }))
    }

    fn probe(&mut self, config: &EncoderConfig) -> Result<()> {
        #[cfg(target_os = "linux")]
        let frame = if config.input == FrameKind::DmaBuf {
            EncoderFrame::DmaBuf(
                self.device
                    .as_ref()
                    .expect("opened device")
                    .probe_dmabuf(config)?,
            )
        } else {
            EncoderFrame::Cpu(probe_frame(config)?)
        };
        #[cfg(target_os = "windows")]
        let frame = self
            .device
            .as_ref()
            .expect("opened device")
            .probe_frame(config)?;
        frame.validate()?;
        if !matches!(
            self.submit_inner(frame, &mut Decision::default())?,
            SubmitResult::Accepted
        ) {
            return Err(Error::new(
                Kind::Interrupted,
                "NVENC could not complete the qualification frame",
            ));
        }
        let packet = self.ready.take().ok_or_else(|| {
            Error::new(
                Kind::Unsupported,
                "NVENC did not return a low-latency qualification frame",
            )
        })?;
        if !packet.keyframe
            || packet.sequence != 1
            || packet.timestamp_ns != 1
            || !crate::bitstream::key_headers(config.codec, &packet.bytes)
        {
            return Err(Error::new(
                Kind::Unsupported,
                "NVENC did not produce the required keyframe and codec headers",
            ));
        }
        #[cfg(all(target_os = "windows", vibeshine_ffmpeg))]
        if matches!(config.codec, Codec::Hevc | Codec::Av1)
            && !crate::ffmpeg::windows_probe_decodes(config, &packet.bytes)
        {
            return Err(Error::new(
                Kind::Unsupported,
                "NVENC did not decode its qualification frame with the negotiated profile, color, and HDR luminance",
            ));
        }
        Ok(())
    }

    fn initialize(&mut self) -> Result<()> {
        let codec = config::codec_guid(self.codec)?;
        let preset = config::preset_guid(&self.params)?;
        let tuning = NV_ENC_TUNING_INFO_NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
        let cap = |parameter| {
            let mut input = NV_ENC_CAPS_PARAM {
                version: self.api.stamp(1),
                capsToQuery: parameter,
                ..Default::default()
            };
            let mut value = 0;
            let function = required(self.funcs.nvEncGetEncodeCaps)?;
            // SAFETY: the session is valid and both C arguments refer to local writable values.
            check(
                unsafe { function(self.session, codec, &mut input, &mut value) },
                "NVENC could not verify a requested capability",
            )?;
            Ok(value)
        };
        let width = cap(_NV_ENC_CAPS_NV_ENC_CAPS_WIDTH_MAX)?;
        let height = cap(_NV_ENC_CAPS_NV_ENC_CAPS_HEIGHT_MAX)?;
        if i64::from(self.params.width) > i64::from(width)
            || i64::from(self.params.height) > i64::from(height)
        {
            return Err(Error::new(
                Kind::Unsupported,
                "Requested dimensions exceed the selected NVENC device's limits",
            ));
        }
        let mut details = NV_ENC_PRESET_CONFIG {
            version: self.api.preset(),
            presetCfg: NV_ENC_CONFIG {
                version: self.api.config(),
                ..Default::default()
            },
            ..Default::default()
        };
        let get = required(self.funcs.nvEncGetEncodePresetConfigEx)?;
        // SAFETY: the initialized session and preset output structure are valid.
        let preset_status = unsafe { get(self.session, codec, preset, tuning, &mut details) };
        if preset_status != _NVENCSTATUS_NV_ENC_SUCCESS {
            let fallback = required(self.funcs.nvEncGetEncodePresetConfig)?;
            check(
                unsafe { fallback(self.session, codec, preset, &mut details) },
                "The NVIDIA driver did not provide the requested NVENC preset",
            )?;
            let error = Error::new(
                Kind::Unsupported,
                "The driver could not query the preset with the ultra-low-latency tuning hint",
            );
            warn(
                &error,
                &self.logger,
                "encoder.open",
                "NVENC used its legacy preset query",
                "NVENC applies explicit low-latency settings to the legacy preset.",
            );
        }
        config::apply(&self.params, self.api, &mut details.presetCfg, cap)?;
        self.supports_invalidation = cap(_NV_ENC_CAPS_NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION)?
            != 0
            && self.funcs.nvEncInvalidateRefFrames.is_some();
        self.supports_bitrate = cap(_NV_ENC_CAPS_NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE)? != 0
            && self.funcs.nvEncReconfigureEncoder.is_some();
        #[cfg(target_os = "windows")]
        {
            let events = cap(_NV_ENC_CAPS_NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT).and_then(|supported| {
                if supported == 0 {
                    return Err(Error::new(
                        Kind::Unsupported,
                        "The selected NVENC device lacks asynchronous encoding support",
                    ));
                }
                required(self.funcs.nvEncRegisterAsyncEvent)?;
                required(self.funcs.nvEncUnregisterAsyncEvent)?;
                async_events::Events::new()
            });
            self.events = match events {
                Ok(events) => Some(events),
                Err(error) => {
                    error.warn_action(
                        &self.logger,
                        "encoder.open",
                        vibeshine_sdk::logging::FailureAction::Degrade,
                        "NVENC could not enable Windows completion events",
                        "Encoding continues with synchronous output retrieval.",
                    );
                    None
                }
            };
        }
        #[cfg(target_os = "windows")]
        let asynchronous = u32::from(self.events.is_some());
        #[cfg(not(target_os = "windows"))]
        let asynchronous = 0;
        let mut init = NV_ENC_INITIALIZE_PARAMS {
            version: self.api.initialize(),
            encodeGUID: codec,
            presetGUID: preset,
            encodeWidth: self.params.width,
            encodeHeight: self.params.height,
            darWidth: self.params.width,
            darHeight: self.params.height,
            frameRateNum: self.params.frame_rate.numerator,
            frameRateDen: self.params.frame_rate.denominator,
            enableEncodeAsync: asynchronous,
            enablePTD: 1,
            encodeConfig: &mut details.presetCfg,
            tuningInfo: tuning,
            ..Default::default()
        };
        if let Some(mode) = config::split_mode(&self.params)? {
            if self.api.supports_split() && self.codec != Codec::H264 {
                init.set_splitEncodeMode(mode);
            } else if self.codec != Codec::H264 {
                let error = Error::new(
                    Kind::Unsupported,
                    "The negotiated NVIDIA driver API has no split-frame support",
                );
                warn(
                    &error,
                    &self.logger,
                    "encoder.open",
                    "Could not apply the requested NVENC split-frame mode",
                    "The session uses the driver's default encoding mode.",
                );
            }
        }
        let initialize = required(self.funcs.nvEncInitializeEncoder)?;
        // SAFETY: the initialization and selected preset remain live until the driver consumes them.
        check(
            unsafe { initialize(self.session, &mut init) },
            "The device could not initialize the exact NVENC configuration",
        )?;
        init.encodeConfig = null_mut();
        self.saved_init = init;
        self.saved_config = details.presetCfg;

        #[cfg(target_os = "windows")]
        if let Some(events) = &mut self.events {
            events.register(self.session, self.api, self.funcs.nvEncRegisterAsyncEvent)?;
        }

        let mut bitstream = NV_ENC_CREATE_BITSTREAM_BUFFER {
            version: self.api.stamp(1),
            ..Default::default()
        };
        let allocate = required(self.funcs.nvEncCreateBitstreamBuffer)?;
        // SAFETY: the session is initialized and the owned output config is writable.
        let result = unsafe { allocate(self.session, &mut bitstream) };
        self.bitstream = bitstream.bitstreamBuffer;
        check(result, "NVENC could not allocate its encoded output buffer")
    }

    fn prepare(
        &mut self,
        frame: &EncoderFrame,
        decision: &mut Decision,
    ) -> Result<Option<(NV_ENC_REGISTER_RESOURCE, bool)>> {
        let (pixel, format) = pixel_format(&self.params);
        let device = self.device.as_mut().expect("opened device");
        match frame {
            EncoderFrame::Cpu(frame) => {
                if frame.width != self.params.width
                    || frame.height != self.params.height
                    || frame.format != pixel
                {
                    return Err(Error::new(
                        Kind::InvalidInput,
                        "Submitted CPU frame differs from the negotiated NVENC dimensions or layout",
                    ));
                }
                device
                    .upload(frame, format)
                    .map(|resource| Some((resource, false)))
            }
            #[cfg(target_os = "linux")]
            EncoderFrame::DmaBuf(frame) => device
                .prepare_dmabuf(frame, &self.params, pixel, format, decision)
                .map(Some),
            #[cfg(target_os = "windows")]
            EncoderFrame::Native(frame) => {
                use vibeshine_sdk::encoder::NativeFormat;
                if matches!(frame.format, NativeFormat::D3d11Texture(pixel)
                    if crate::d3d11::convert::is_rgb(pixel))
                {
                    return device.convert_rgb(frame, &self.params, format, &self.logger, decision);
                }
                match device.borrow_texture(frame, &self.params, format, &self.logger)? {
                    Some((resource, lease)) => {
                        self.lease = Some(lease);
                        Ok(Some((resource, false)))
                    }
                    None => Ok(None),
                }
            }
            #[cfg(target_os = "linux")]
            EncoderFrame::Native(_) => Err(Error::new(
                Kind::Unsupported,
                "NVENC cannot import this native frame type",
            )),
        }
    }

    fn release_input(&mut self) -> Result<()> {
        if !self.mapped_input.is_null() {
            let unmap = required(self.funcs.nvEncUnmapInputResource)?;
            // SAFETY: this is the driver's input mapping from this session's completed picture.
            check(
                unsafe { unmap(self.session, self.mapped_input) },
                "NVENC could not release its mapped input",
            )?;
            self.mapped_input = null_mut();
        }
        if !self.input.is_null() {
            let unregister = required(self.funcs.nvEncUnregisterResource)?;
            // SAFETY: this input belongs to this session and has already been unmapped.
            check(
                unsafe { unregister(self.session, self.input) },
                "NVENC could not unregister its input resource",
            )?;
            self.input = null_mut();
        }
        #[cfg(target_os = "windows")]
        self.lease.take();
        Ok(())
    }

    fn submit_inner(
        &mut self,
        frame: EncoderFrame,
        decision: &mut Decision,
    ) -> Result<SubmitResult> {
        if self.cancel.is_cancelled() || self.draining || self.failed {
            return Err(Error::new(
                Kind::Interrupted,
                "Native NVENC is retiring or has stopped accepting frames",
            ));
        }
        if self.ready.is_some() || self.current.is_some() {
            return Ok(SubmitResult::Busy(frame));
        }
        #[cfg(target_os = "linux")]
        if let EncoderFrame::DmaBuf(input) = &frame
            && !self.acquire_fences.ready(input, &self.logger, decision)
        {
            return Ok(SubmitResult::Busy(frame));
        }
        let sequence = frame.sequence();
        let Some((mut resource, sdr_to_pq)) = self.prepare(&frame, decision)? else {
            return Ok(SubmitResult::Busy(frame));
        };
        let metadata = self.hdr_for_picture(&frame, sdr_to_pq, Instant::now());
        self.current = Some(frame);
        resource.version = self.api.register();
        let register = required(self.funcs.nvEncRegisterResource)?;
        // SAFETY: the CPU upload or native lease owns this input until we release it.
        let registration = unsafe { register(self.session, &mut resource) };
        self.input = resource.registeredResource;
        check(
            registration,
            "NVENC could not register the selected input frame",
        )?;
        let mut mapping = NV_ENC_MAP_INPUT_RESOURCE {
            version: self.api.stamp(4),
            registeredResource: self.input,
            ..Default::default()
        };
        let map = required(self.funcs.nvEncMapInputResource)?;
        // SAFETY: this input has been registered with this session and has yet to be submitted.
        let result = unsafe { map(self.session, &mut mapping) };
        self.mapped_input = mapping.mappedResource;
        check(result, "NVENC could not map the selected input frame")?;
        let mut picture = NV_ENC_PIC_PARAMS {
            version: self.api.picture(),
            inputWidth: self.params.width,
            inputHeight: self.params.height,
            inputPitch: resource.pitch,
            frameIdx: sequence as u32,
            inputTimeStamp: sequence,
            inputBuffer: self.mapped_input,
            outputBitstream: self.bitstream,
            bufferFmt: mapping.mappedBufferFmt,
            pictureStruct: _NV_ENC_PIC_STRUCT_NV_ENC_PIC_STRUCT_FRAME,
            encodePicFlags: if self.force_keyframe || self.last_hdr != metadata {
                FORCE_IDR | OUTPUT_PARAMETER_SETS
            } else {
                0
            },
            ..Default::default()
        };
        #[cfg(target_os = "windows")]
        if let Some(events) = &mut self.events {
            picture.completionEvent = events.picture.arm();
        }
        if let Some(hdr) = &metadata {
            let metadata = hdr_picture(self.codec, hdr);
            let slot = self.picture_hdr.get_or_insert_with(|| Box::new(metadata));
            **slot = metadata;
            let (mastering, content) = slot.as_mut();
            let mastering = if hdr.max_mastering_luminance != 0 {
                mastering
            } else {
                null_mut()
            };
            let content =
                if hdr.max_content_light_level != 0 || hdr.max_frame_average_light_level != 0 {
                    content
                } else {
                    null_mut()
                };
            // The codec selects the picture union member. Both boxed metadata
            // structures stay live through completion or verified retirement.
            match self.codec {
                Codec::Hevc => {
                    picture.codecPicParams.hevcPicParams.pMasteringDisplay = mastering;
                    picture.codecPicParams.hevcPicParams.pMaxCll = content;
                }
                Codec::Av1 => {
                    picture.codecPicParams.av1PicParams.pMasteringDisplay = mastering;
                    picture.codecPicParams.av1PicParams.pMaxCll = content;
                }
                _ => {}
            }
        }
        let encode = required(self.funcs.nvEncEncodePicture)?;
        // SAFETY: this session has one outstanding input at most, and its mapped
        // frame and output buffer remain valid until NVENC releases them.
        let deadline = Instant::now() + Duration::from_millis(25);
        loop {
            let status = unsafe { encode(self.session, &mut picture) };
            if status == _NVENCSTATUS_NV_ENC_ERR_ENCODER_BUSY {
                if self.cancel.is_cancelled() || Instant::now() >= deadline {
                    return Err(Error::new(
                        Kind::Unavailable,
                        "NVENC did not accept its staged input before the submission deadline",
                    ));
                }
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            self.submitted = true;
            if status == _NVENCSTATUS_NV_ENC_ERR_NEED_MORE_INPUT {
                return Err(Error::new(
                    Kind::Failed,
                    "NVENC buffered a frame with reordering and lookahead disabled",
                ));
            }
            check(status, "NVENC could not encode the submitted frame")?;
            break;
        }
        self.has_encoded = true;
        self.last_hdr = metadata;
        self.force_keyframe = false;
        self.read_output(false)?;
        Ok(SubmitResult::Accepted)
    }

    fn supports_hdr_metadata(&self) -> bool {
        self.api >= Api::V13
            && matches!(self.codec, Codec::Hevc | Codec::Av1)
            && self.params.color.space == ColorSpace::Bt2020Pq
    }

    fn hdr_for_picture(
        &mut self,
        frame: &EncoderFrame,
        sdr_to_pq: bool,
        now: Instant,
    ) -> Option<HdrMetadata> {
        if !self.supports_hdr_metadata() {
            return None;
        }
        if sdr_to_pq && let Some(synthesized) = &mut self.synthesized_hdr {
            return Some(synthesized.metadata(now));
        }
        self.params.color.hdr.or_else(|| {
            if sdr_to_pq {
                None
            } else {
                frame.color().and_then(|color| color.hdr)
            }
        })
    }

    fn update_synthesized_hdr(&mut self, settings: RtxHdrSettings) {
        if !settings.enabled {
            self.synthesized_hdr = None;
        } else if let Some(synthesized) = &mut self.synthesized_hdr {
            synthesized.update(settings, Instant::now());
        } else {
            self.warn_legacy_hdr_metadata("encoder.control");
            self.synthesized_hdr = Some(SynthesizedHdr::new(settings));
        }
    }

    fn warn_legacy_hdr_metadata(&self, operation: &'static str) {
        if self.api < Api::V13
            && matches!(self.codec, Codec::Hevc | Codec::Av1)
            && self.params.color.space == ColorSpace::Bt2020Pq
        {
            let error = Error::new(
                Kind::Unsupported,
                "The negotiated NVENC API predates explicit HDR10 mastering and content-light signaling",
            );
            warn(
                &error,
                &self.logger,
                operation,
                "NVENC cannot write synthesized HDR10 metadata",
                "The stream retains its negotiated BT.2020 PQ color signaling.",
            );
        }
    }

    fn read_output(&mut self, retiring: bool) -> Result<()> {
        let mut lock = NV_ENC_LOCK_BITSTREAM {
            version: self.api.bitstream(),
            outputBitstream: self.bitstream,
            ..Default::default()
        };
        #[cfg(target_os = "windows")]
        if let Some(events) = &mut self.events {
            events.picture.wait((!retiring).then_some(&self.cancel))?;
            lock.set_doNotWait(1);
        }
        let read = required(self.funcs.nvEncLockBitstream)?;
        // SAFETY: this buffer belongs to this live session and has an accepted picture.
        check(
            unsafe { read(self.session, &mut lock) },
            "NVENC could not retrieve the encoded access unit",
        )?;
        self.submitted = false;
        self.bitstream_locked = true;
        let size = lock.bitstreamSizeInBytes as usize;
        let output = if lock.bitstreamBufferPtr.is_null() || size == 0 || size > MAX_OUTPUT {
            Err(Error::new(
                Kind::Failed,
                "The driver returned an empty or oversized NVENC access unit",
            ))
        } else {
            // SAFETY: NVENC guaranteed these bytes until unlock below.
            Ok(
                unsafe { std::slice::from_raw_parts(lock.bitstreamBufferPtr.cast::<u8>(), size) }
                    .to_vec(),
            )
        };
        self.unlock_output()?;
        self.release_input()?;
        let frame = self
            .current
            .take()
            .expect("output belongs to one accepted frame");
        if lock.outputTimeStamp != frame.sequence() {
            return Err(Error::new(
                Kind::Failed,
                "NVENC returned a timestamp unrelated to the accepted input",
            ));
        }
        let keyframe = lock.pictureType == _NV_ENC_PIC_TYPE_NV_ENC_PIC_TYPE_IDR;
        let mut bytes = output?;
        if !retiring && keyframe && self.supports_hdr_metadata() {
            // The driver can omit supplied metadata or repeat its previous
            // fields. Match the coded keyframe to the accepted picture.
            crate::hdr_bitstream::reconcile(self.codec, &mut bytes, self.last_hdr.as_ref())?;
        }
        self.last_sequence = Some(frame.sequence());
        self.ready = Some(AccessUnit {
            bytes,
            sequence: frame.sequence(),
            timestamp_ns: frame.timestamp_ns(),
            keyframe,
            after_reference_invalidation: std::mem::take(&mut self.after_invalidation),
            pyrowave: None,
        });
        Ok(())
    }

    fn unlock_output(&mut self) -> Result<()> {
        let unlock = required(self.funcs.nvEncUnlockBitstream)?;
        // SAFETY: release precisely the bitstream locked by this session.
        check(
            unsafe { unlock(self.session, self.bitstream) },
            "NVENC could not unlock the encoded output",
        )?;
        self.bitstream_locked = false;
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if self.draining || self.session.is_null() {
            return Ok(());
        }
        let end = required(self.funcs.nvEncEncodePicture)?;
        let mut picture = NV_ENC_PIC_PARAMS {
            version: self.api.picture(),
            encodePicFlags: END_OF_STREAM,
            ..Default::default()
        };
        #[cfg(target_os = "windows")]
        if let Some(events) = &mut self.events {
            picture.completionEvent = events.flush.arm();
        }
        // SAFETY: the EOS command needs no input or output bitstream. Its completion
        // event stays owned by this session until all accepted work settles.
        check(
            unsafe { end(self.session, &mut picture) },
            "NVENC could not flush accepted work",
        )?;
        self.draining = true;
        Ok(())
    }

    #[cfg(target_os = "windows")]
    fn wait_flush(&mut self, retiring: bool) -> Result<()> {
        if let Some(events) = &mut self.events {
            events.flush.wait((!retiring).then_some(&self.cancel))?;
        }
        Ok(())
    }

    fn control_inner(
        &mut self,
        control: EncoderControl,
        decision: &mut Decision,
    ) -> Result<ControlResult> {
        if self.draining || self.failed || self.cancel.is_cancelled() {
            return Err(Error::new(
                Kind::Interrupted,
                "Native NVENC is retiring or has stopped accepting controls",
            ));
        }
        match control {
            EncoderControl::RequestKeyframe => {
                self.force_keyframe = true;
                Ok(ControlResult::Applied)
            }
            EncoderControl::InvalidateReferences { first, last } => {
                let Some(window) = last
                    .checked_sub(first)
                    .and_then(|distance| distance.checked_add(1))
                else {
                    return Err(Error::new(
                        Kind::InvalidInput,
                        "Invalid NVENC reference-invalidation range",
                    ));
                };
                let max_refs = if self.params.max_reference_frames == 0 {
                    5
                } else {
                    self.params.max_reference_frames
                };
                if !self.supports_invalidation
                    || window >= u64::from(max_refs)
                    || self.last_sequence.is_none_or(|latest| last > latest)
                {
                    let error = Error::new(
                        Kind::Unsupported,
                        "The requested reference range cannot be invalidated on this NVENC session",
                    );
                    return Ok(self.use_keyframe(&error, decision));
                }
                let invalidate = required(self.funcs.nvEncInvalidateRefFrames)?;
                for sequence in first..=last {
                    // SAFETY: the sequence was supplied as the input timestamp on this session.
                    if unsafe { invalidate(self.session, sequence) } != _NVENCSTATUS_NV_ENC_SUCCESS
                    {
                        let error = Error::new(
                            Kind::Failed,
                            "The NVIDIA driver refused reference invalidation",
                        );
                        return Ok(self.use_keyframe(&error, decision));
                    }
                }
                self.after_invalidation = true;
                Ok(ControlResult::Applied)
            }
            EncoderControl::SetBitrate(bitrate) => {
                if bitrate == 0 {
                    return Err(Error::new(
                        Kind::InvalidInput,
                        "NVENC bitrate must be positive",
                    ));
                }
                if !self.supports_bitrate {
                    let error = Error::new(
                        Kind::Unsupported,
                        "The selected NVENC device cannot change bitrate in place",
                    );
                    *decision = Decision::explained(
                        &self.logger,
                        error.warning(
                            "encoder.control",
                            FailureAction::Degrade,
                            "NVENC requires session replacement",
                            "The host can reopen the encoder at the requested bitrate.",
                        ),
                    );
                    return Ok(ControlResult::Reopen);
                }
                let bitrate = u32::try_from(bitrate).map_err(|_| {
                    Error::new(
                        Kind::Unsupported,
                        "The requested bitrate exceeds the NVIDIA API limit",
                    )
                })?;
                let mut next = self.saved_config;
                let old = next.rcParams.averageBitRate;
                next.rcParams.averageBitRate = bitrate;
                next.rcParams.maxBitRate = bitrate;
                if next.rcParams.vbvBufferSize != 0 {
                    let vbv = u64::from(next.rcParams.vbvBufferSize) * u64::from(bitrate)
                        / u64::from(old.max(1));
                    next.rcParams.vbvBufferSize = vbv.clamp(100_000, u64::from(u32::MAX)) as u32;
                }
                let mut params = NV_ENC_RECONFIGURE_PARAMS {
                    version: self.api.reconfigure(),
                    reInitEncodeParams: self.saved_init,
                    ..Default::default()
                };
                params.reInitEncodeParams.encodeConfig = &mut next;
                if bitrate > old {
                    params.set_resetEncoder(1);
                    params.set_forceIDR(1);
                }
                let change = required(self.funcs.nvEncReconfigureEncoder)?;
                // SAFETY: this fully initialized parameter block lives until the synchronous call returns.
                if unsafe { change(self.session, &mut params) } != _NVENCSTATUS_NV_ENC_SUCCESS {
                    let error = Error::new(
                        Kind::Failed,
                        "The NVIDIA driver refused the bitrate reconfiguration",
                    );
                    *decision = Decision::explained(
                        &self.logger,
                        error.warning(
                            "encoder.control",
                            FailureAction::Degrade,
                            "NVENC kept its previous bitrate",
                            "The host can reopen the encoder at the requested bitrate.",
                        ),
                    );
                    return Ok(ControlResult::Reopen);
                }
                self.saved_config = next;
                self.params.bitrate_bps = u64::from(bitrate);
                self.force_keyframe |= bitrate > old;
                Ok(ControlResult::Applied)
            }
            EncoderControl::SetHdrMetadata(metadata) => {
                if !self.supports_hdr_metadata() {
                    let error = Error::new(
                        Kind::Unsupported,
                        "The selected NVENC codec or driver API cannot update HDR metadata",
                    );
                    *decision = Decision::explained(
                        &self.logger,
                        error.warning(
                            "encoder.control",
                            FailureAction::Degrade,
                            "NVENC could not update HDR metadata",
                            "The existing encoder signaling remains active.",
                        ),
                    );
                    return Ok(ControlResult::Unsupported);
                }
                self.params.color.hdr = Some(metadata);
                self.force_keyframe = true;
                Ok(ControlResult::Applied)
            }
            EncoderControl::SetRtxHdr(settings) => {
                #[cfg(target_os = "linux")]
                {
                    use vibeshine_sdk::encoder::TuningValue;
                    settings.validate()?;
                    if !platform::supports_rtx_hdr(&self.params) {
                        if settings.enabled {
                            *decision = platform::incompatible_rtx_hdr(&self.logger);
                            return Ok(ControlResult::Unsupported);
                        }
                        return Ok(ControlResult::Applied);
                    }
                    let previous = RtxHdrSettings::from_tuning(&self.params.tuning)?;
                    if previous != settings {
                        if settings.enabled || previous.enabled {
                            self.params
                                .tuning
                                .insert("rtx_hdr".into(), TuningValue::Bool(true));
                        }
                        settings.write_tuning(&mut self.params.tuning)?;
                        if let Some(device) = self.device.as_mut() {
                            device.update_rtx_hdr(settings.enabled);
                        }
                    }
                    self.update_synthesized_hdr(settings);
                    Ok(ControlResult::Applied)
                }
                #[cfg(target_os = "windows")]
                {
                    if let Some(device) = self.device.as_mut() {
                        let control = device.set_rtx_hdr(settings, &self.logger, decision)?;
                        if control == ControlResult::Applied {
                            self.update_synthesized_hdr(settings);
                        }
                        return Ok(control);
                    }
                    if !settings.enabled {
                        return Ok(ControlResult::Applied);
                    }
                    let error = Error::new(
                        Kind::Unsupported,
                        "Native NVENC has no RTX HDR conversion stage for this session",
                    );
                    *decision = Decision::explained(
                        &self.logger,
                        error.warning(
                            "encoder.control",
                            FailureAction::Degrade,
                            "NVENC could not enable RTX HDR processing",
                            "The existing color processing remains active.",
                        ),
                    );
                    Ok(ControlResult::Unsupported)
                }
            }
        }
    }

    fn use_keyframe(&mut self, error: &Error, decision: &mut Decision) -> ControlResult {
        self.force_keyframe = true;
        *decision = Decision::explained(
            &self.logger,
            error.warning(
                "encoder.control",
                FailureAction::UseFallback,
                "NVENC could not invalidate references",
                "The next frame will be a keyframe.",
            ),
        );
        ControlResult::Applied
    }

    fn warn_cleanup(&self, error: &Error) {
        CleanupFailure::new(error.to_string()).warn(
            &self.logger,
            "Could not fully release native NVENC resources",
            "The host continues teardown and may start another encoder.",
        );
    }
}

fn hdr_picture(codec: Codec, hdr: &HdrMetadata) -> (MASTERING_DISPLAY_INFO, CONTENT_LIGHT_LEVEL) {
    let av1 = codec == Codec::Av1;
    let point = |point: vibeshine_sdk::encoder::Chromaticity| {
        let scale = |value: u16| {
            if av1 {
                ((u64::from(value) * 65_536 + 25_000) / 50_000).min(u64::from(u16::MAX)) as u16
            } else {
                value
            }
        };
        CHROMA_POINTS {
            x: scale(point.x),
            y: scale(point.y),
        }
    };
    let mastering = MASTERING_DISPLAY_INFO {
        g: point(hdr.primaries[1]),
        b: point(hdr.primaries[2]),
        r: point(hdr.primaries[0]),
        whitePoint: point(hdr.white_point),
        maxLuma: if av1 {
            (u64::from(hdr.max_mastering_luminance) * 256 / 10_000).min(u64::from(u32::MAX)) as u32
        } else {
            hdr.max_mastering_luminance
        },
        minLuma: if av1 {
            ((u64::from(hdr.min_mastering_luminance) * 16_384 + 5_000) / 10_000)
                .min(u64::from(u32::MAX)) as u32
        } else {
            hdr.min_mastering_luminance
        },
    };
    let light = CONTENT_LIGHT_LEVEL {
        maxContentLightLevel: hdr.max_content_light_level,
        maxPicAverageLightLevel: hdr.max_frame_average_light_level,
    };
    (mastering, light)
}

impl EncoderSession for Session {
    fn submit_reported(
        &mut self,
        frame: EncoderFrame,
        decision: &mut Decision,
    ) -> Result<SubmitResult> {
        let result = if frame.kind() == self.params.input {
            frame.validate().and_then(|()| {
                #[cfg(target_os = "windows")]
                let converts_rgb = matches!(
                    frame.kind(),
                    FrameKind::Native(vibeshine_sdk::encoder::NativeFormat::D3d11Texture(pixel))
                        if crate::d3d11::convert::is_rgb(pixel)
                );
                #[cfg(not(target_os = "windows"))]
                let converts_rgb = false;
                if !converts_rgb
                    && !matches!(frame.kind(), FrameKind::DmaBuf)
                    && let Some(color) = frame.color()
                    && (color.space != self.params.color.space
                        || color.range != self.params.color.range)
                {
                    return Err(Error::new(
                        Kind::Unsupported,
                        "The NVENC input color interpretation differs from its negotiated output",
                    ));
                }
                self.submit_inner(frame, decision)
            })
        } else {
            Err(Error::new(
                Kind::InvalidInput,
                "Submitted input kind differs from the negotiated NVENC route",
            ))
        };
        match result {
            Ok(status) if decision.disposition() == Disposition::Pending => {
                Ok(decision.fulfill(status))
            }
            Ok(status) => Ok(status),
            Err(error) => {
                self.failed = true;
                *decision = Decision::explained(
                    &self.logger,
                    error.warning(
                        "encoder.submit",
                        FailureAction::FailOperation,
                        "Native NVENC did not encode the requested frame",
                        "The host can recover the affected stream with a compatible encoder.",
                    ),
                );
                Err(error)
            }
        }
    }

    fn poll(&mut self) -> Result<Option<AccessUnit>> {
        Ok(self.ready.take())
    }

    fn output_due(&mut self) -> Result<bool> {
        Ok(true)
    }

    fn control(&mut self, control: EncoderControl) -> Result<ControlResult> {
        self.control_reported(control, &self.logger.clone(), &mut Decision::default())
    }

    fn control_reported(
        &mut self,
        control: EncoderControl,
        _logger: &Logger,
        decision: &mut Decision,
    ) -> Result<ControlResult> {
        match self.control_inner(control, decision) {
            Ok(result) if decision.disposition() == Disposition::Pending => {
                Ok(decision.fulfill(result))
            }
            Ok(result) => Ok(result),
            Err(error) => {
                if decision.disposition() != Disposition::Changed(FailureAction::FailOperation) {
                    *decision = Decision::explained(
                        &self.logger,
                        error.warning(
                            "encoder.control",
                            FailureAction::FailOperation,
                            "Native NVENC could not apply a control",
                            "The requested change did not take effect.",
                        ),
                    );
                }
                Err(error)
            }
        }
    }

    fn drain(&mut self) -> Result<DrainResult> {
        let drain = (|| {
            if self.bitstream_locked {
                self.unlock_output()?;
            }
            self.flush()?;
            if self.submitted {
                self.read_output(false)?;
            }
            #[cfg(target_os = "windows")]
            self.wait_flush(false)?;
            Ok(self
                .ready
                .take()
                .map_or(DrainResult::Complete, DrainResult::Output))
        })();
        drain.inspect_err(|error| {
            warn(
                error,
                &self.logger,
                "encoder.drain",
                "Native NVENC could not drain accepted work",
                "The host can retire the encoder.",
            )
        })
    }

    fn cleanup(&mut self) -> CleanupResult {
        if !self.session.is_null() {
            if self.bitstream_locked
                && let Err(error) = self.unlock_output()
            {
                self.warn_cleanup(&error);
            }
            if (self.has_encoded || self.submitted)
                && let Err(error) = self.flush()
            {
                self.warn_cleanup(&error);
            }
            if self.submitted && self.draining {
                if let Err(error) = self.read_output(true) {
                    self.warn_cleanup(&error);
                }
                if self.bitstream_locked
                    && let Err(error) = self.unlock_output()
                {
                    self.warn_cleanup(&error);
                }
            }
            #[cfg(target_os = "windows")]
            let flush_settled = if self.draining {
                self.wait_flush(true)
                    .inspect_err(|error| self.warn_cleanup(error))
                    .is_ok()
            } else {
                self.events.is_none() || !(self.has_encoded || self.submitted)
            };
            #[cfg(not(target_os = "windows"))]
            let flush_settled = true;
            #[cfg(target_os = "windows")]
            if self.events.is_some() && self.draining && flush_settled {
                // EOS completion also settles a picture whose output could not be read.
                self.submitted = false;
            }
            if !self.submitted {
                if let Err(error) = self.release_input() {
                    self.warn_cleanup(&error);
                }
                if flush_settled && !self.bitstream.is_null() && !self.bitstream_locked {
                    let status =
                        required(self.funcs.nvEncDestroyBitstreamBuffer).and_then(|destroy| {
                            // SAFETY: this session owns the corresponding settled output buffer.
                            check(
                                unsafe { destroy(self.session, self.bitstream) },
                                "NVENC could not destroy its bitstream buffer",
                            )
                        });
                    if let Err(error) = status {
                        self.warn_cleanup(&error);
                    }
                    self.bitstream = null_mut();
                }
            }
            #[cfg(target_os = "windows")]
            if flush_settled
                && !self.submitted
                && let Some(events) = &self.events
            {
                events.unregister(
                    self.session,
                    self.api,
                    self.funcs.nvEncUnregisterAsyncEvent,
                    |error| self.warn_cleanup(error),
                );
            }
            let destroyed = required(self.funcs.nvEncDestroyEncoder).and_then(|destroy| {
                // SAFETY: this call releases the encoder on its original worker thread.
                check(
                    unsafe { destroy(self.session) },
                    "NVENC could not destroy its session",
                )
            });
            self.session = null_mut();
            if let Err(error) = destroyed {
                // The driver still owns this instance's handles. Keep libraries and
                // surface leases alive for the rest of this process.
                std::mem::forget(self.device.take());
                std::mem::forget(self.library.take());
                std::mem::forget(self.current.take());
                std::mem::forget(self.picture_hdr.take());
                #[cfg(target_os = "windows")]
                std::mem::forget(self.lease.take());
                #[cfg(target_os = "windows")]
                std::mem::forget(self.events.take());
                return Err(CleanupFailure::new(error.to_string()));
            }
        }
        #[cfg(target_os = "windows")]
        {
            self.events.take();
            self.lease.take();
        }
        self.current.take();
        self.picture_hdr.take();
        if let Some(mut device) = self.device.take() {
            device
                .cleanup()
                .map_err(|error| CleanupFailure::new(error.to_string()))?;
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            error.warn(
                &self.logger,
                "Could not retire native NVENC",
                "The host continues teardown and may use another encoder.",
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::encoder::{BitDepth, Chroma, ColorInfo, ColorRange, ColorSpace, FrameRate};
    use vibeshine_sdk::lifecycle::ProviderScope;

    fn settings(codec: Codec, pixel: PixelFormat, bit_depth: BitDepth) -> EncoderConfig {
        EncoderConfig {
            width: 640,
            height: 360,
            frame_rate: FrameRate {
                numerator: 60000,
                denominator: 1001,
            },
            bitrate_bps: 5_000_000,
            codec,
            bit_depth,
            chroma: if matches!(pixel, PixelFormat::I444 | PixelFormat::I444P10) {
                Chroma::Yuv444
            } else {
                Chroma::Yuv420
            },
            color: ColorInfo {
                space: ColorSpace::Bt709,
                range: ColorRange::Limited,
                hdr: None,
            },
            slices_per_frame: 1,
            max_reference_frames: 1,
            intra_refresh: false,
            low_latency: true,
            adapter: std::env::var("VIBESHINE_TEST_NVENC_ADAPTER").ok(),
            input: FrameKind::Cpu(pixel),
            pyrowave: None,
            tuning: Default::default(),
        }
    }

    #[test]
    #[ignore = "requires a GPU with NVENC HEVC and AV1 encode and a working NVIDIA driver"]
    fn live_native_qualification() {
        let provider = NvencProvider;
        let scope = ProviderScope::new(Logger::stderr("nvenc-qualification"));
        let context = scope.context();
        for (codec, pixel, depth, extension) in [
            (Codec::H264, PixelFormat::Nv12, BitDepth::Eight, "h264"),
            (Codec::Hevc, PixelFormat::Nv12, BitDepth::Eight, "hevc"),
            (Codec::Hevc, PixelFormat::P010, BitDepth::Ten, "hevc10"),
            (Codec::Av1, PixelFormat::Nv12, BitDepth::Eight, "av1"),
            (Codec::Av1, PixelFormat::P010, BitDepth::Ten, "av110"),
        ] {
            let settings = settings(codec, pixel, depth);
            provider
                .probe(ID, &settings, &context)
                .unwrap_or_else(|error| panic!("{extension} probe: {error}"));
            let mut session = provider
                .open(ID, &settings, &context)
                .expect("open qualified codec");
            let mut all_output = Vec::new();
            for sequence in 1..=4 {
                if sequence == 2 {
                    assert_eq!(
                        session
                            .control(EncoderControl::SetBitrate(6_000_000))
                            .unwrap(),
                        ControlResult::Applied
                    );
                }
                if sequence == 3 {
                    assert_eq!(
                        session.control(EncoderControl::RequestKeyframe).unwrap(),
                        ControlResult::Applied
                    );
                }
                let mut frame = probe_frame(&settings).expect("test pixels");
                frame.sequence = sequence;
                frame.timestamp_ns = sequence * 16_683_333;
                assert!(matches!(
                    session.submit(EncoderFrame::Cpu(frame)).unwrap(),
                    SubmitResult::Accepted
                ));
                let packet = session.poll().unwrap().expect("encoded access unit");
                assert_eq!(packet.sequence, sequence);
                assert_eq!(packet.timestamp_ns, sequence * 16_683_333);
                if sequence <= 3 {
                    assert!(packet.keyframe && crate::bitstream::key_headers(codec, &packet.bytes));
                }
                all_output.extend_from_slice(&packet.bytes);
            }
            assert!(matches!(session.drain().unwrap(), DrainResult::Complete));
            session.cleanup().unwrap();
            if let Some(dir) = std::env::var_os("VIBESHINE_TEST_NVENC_OUTPUT") {
                std::fs::write(std::path::Path::new(&dir).join(extension), all_output)
                    .expect("save encoded output");
            }
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "requires Windows and a GPU with D3D11 asynchronous NVENC"]
    fn live_windows_completion_events() {
        let scope = ProviderScope::new(Logger::stderr("nvenc-events-qualification"));
        let config = settings(Codec::H264, PixelFormat::Nv12, BitDepth::Eight);
        let mut session = Session::open(ID, &config, &scope.context()).unwrap();
        assert_eq!(session.saved_init.enableEncodeAsync, 1);
        for sequence in 1..=2 {
            let mut frame = probe_frame(&config).unwrap();
            frame.sequence = sequence;
            frame.timestamp_ns = sequence * 16_683_333;
            assert!(matches!(
                session.submit(EncoderFrame::Cpu(frame)).unwrap(),
                SubmitResult::Accepted
            ));
            let output = session.poll().unwrap().unwrap();
            assert_eq!(output.sequence, sequence);
            assert_eq!(output.timestamp_ns, sequence * 16_683_333);
        }
        assert!(matches!(session.drain().unwrap(), DrainResult::Complete));
        assert!(matches!(session.drain().unwrap(), DrainResult::Complete));
        session.cleanup().unwrap();
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "requires Windows, a GPU with NVENC, and Canary's NVIDIA TrueHDR runtime"]
    fn live_windows_truehdr_produces_hevc_main10() {
        use std::time::{Duration, Instant};
        use vibeshine_sdk::encoder::{NativeFormat, RtxHdrSettings};

        let scope = ProviderScope::new(Logger::stderr("nvenc-truehdr-qualification"));
        let mut config = settings(Codec::Hevc, PixelFormat::P010, BitDepth::Ten);
        config.input = FrameKind::Native(NativeFormat::D3d11Texture(PixelFormat::Bgra8));
        config.color.space = ColorSpace::Bt2020Pq;
        let mut session = Session::open(ID, &config, &scope.context()).unwrap();
        assert_eq!(
            session
                .control(EncoderControl::SetRtxHdr(RtxHdrSettings {
                    enabled: true,
                    peak_brightness: 1500,
                    ..Default::default()
                }))
                .unwrap(),
            ControlResult::Applied
        );
        let deadline = Instant::now() + Duration::from_secs(12);
        let unit = loop {
            session.control(EncoderControl::RequestKeyframe).unwrap();
            let input = session
                .device
                .as_ref()
                .unwrap()
                .probe_frame(&config)
                .unwrap();
            let mut decision = Decision::default();
            assert!(matches!(
                session.submit_reported(input, &mut decision).unwrap(),
                SubmitResult::Accepted
            ));
            let output = session.poll().unwrap().expect("Coded HEVC RTX HDR fixture");
            if session.device.as_ref().unwrap().test_rtx_active() {
                assert_eq!(decision, Decision::fulfilled());
                break output;
            }
            let explanation = decision.explanation().expect("neutral conversion cause");
            assert_eq!(explanation.action, FailureAction::Degrade);
            assert!(explanation.outcome.contains("neutral SDR-to-PQ"));
            assert!(
                Instant::now() < deadline,
                "NVENC stayed on neutral SDR-to-PQ"
            );
            std::thread::sleep(Duration::from_millis(25));
        };
        assert!(unit.keyframe && crate::bitstream::key_headers(Codec::Hevc, &unit.bytes));
        if let Some(directory) = std::env::var_os("VIBESHINE_TEST_NVENC_OUTPUT") {
            std::fs::write(
                std::path::Path::new(&directory).join("truehdr-main10.hevc"),
                unit.bytes,
            )
            .expect("save NVENC TrueHDR output for independent decoding");
        }
        session.drain().unwrap();
        session.cleanup().unwrap();
    }
}
