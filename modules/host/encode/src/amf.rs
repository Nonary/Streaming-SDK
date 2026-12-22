//! Native Windows D3D11 AMD encoder (`amdvce_experimental` in Canary).
#![allow(unsafe_code)]

mod abi;
mod output;
mod pipeline;
mod policy;
mod properties;
mod pump_policy;
mod pump_queue;

use std::{
    collections::BTreeMap,
    ptr,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use vibeshine_sdk::{
    encoder::{
        AccessUnit, BitDepth, Chroma, Codec, ColorSpace, ControlResult, CpuFrame, CpuPlane,
        DrainResult, EncoderCandidate, EncoderConfig, EncoderControl, EncoderError,
        EncoderErrorKind::{Failed, Unavailable, Unsupported},
        EncoderFrame, EncoderProvider, EncoderResult, EncoderSession, FrameKind, HdrMetadata,
        NativeFormat, PixelFormat, RtxHdrSettings, SubmitResult,
    },
    lifecycle::{Cancellation, CleanupFailure, CleanupResult, ProviderContext},
    logging::{FailureAction, Logger, Warning},
    outcome::{Decision, Disposition},
};
use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11Texture2D,
        },
        Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC},
    },
    core::Interface,
};

use crate::{
    amf_gate::{self, Permit, Route, Runtime},
    d3d11::{
        self, TextureError, TextureLease,
        convert::{Converter, Output, is_rgb},
        readback::Readback,
    },
    rgb,
};
use abi::{
    Component, Context, Library, Object, OutputComponent, Status, Surface, SurfaceObserver, Variant,
};
use output::{Event as OutputEvent, OutputPump, Source as OutputSource};
use pipeline::{MAX_SURFACES, Pipeline, failure_limit};
use properties::{CodecProperties, PropertyCall, Tuning};

pub const ID: &str = "amdvce_experimental";
const MAX_ACCESS_UNIT: usize = 64 * 1024 * 1024;
const LTR_MARK_INTERVAL: u64 = 4;
static ACTIVE_AMF_SESSIONS: AtomicUsize = AtomicUsize::new(0);

struct ActiveSession;
impl Drop for ActiveSession {
    fn drop(&mut self) {
        ACTIVE_AMF_SESSIONS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Default)]
pub struct NativeAmf;

impl EncoderProvider for NativeAmf {
    fn enumerate(&self) -> EncoderResult<Vec<EncoderCandidate>> {
        Ok(vec![EncoderCandidate {
            id: ID.into(),
            name: "AMD AMF native D3D11".into(),
            hardware: true,
            codecs: vec![Codec::H264, Codec::Hevc, Codec::Av1],
            inputs: [PixelFormat::Nv12, PixelFormat::P010]
                .into_iter()
                .flat_map(|format| {
                    [
                        FrameKind::Cpu(format),
                        FrameKind::Native(NativeFormat::D3d11Texture(format)),
                    ]
                })
                .chain(
                    [
                        PixelFormat::Bgra8,
                        PixelFormat::Rgba8,
                        PixelFormat::Rgb10a2,
                        PixelFormat::Rgba16Float,
                    ]
                    .map(|format| FrameKind::Native(NativeFormat::D3d11Texture(format))),
                )
                .collect(),
        }])
    }

    fn probe(
        &self,
        candidate: &str,
        config: &EncoderConfig,
        context: &ProviderContext,
    ) -> EncoderResult<()> {
        let mut session = open(candidate, config, context)?;
        let result = session.probe(context);
        context.defer_cleanup(move || session.cleanup());
        result
    }

    fn open(
        &self,
        candidate: &str,
        config: &EncoderConfig,
        context: &ProviderContext,
    ) -> EncoderResult<Box<dyn EncoderSession>> {
        open(candidate, config, context).map(|session| Box::new(session) as Box<dyn EncoderSession>)
    }
}

fn error(
    logger: &Logger,
    kind: vibeshine_sdk::encoder::EncoderErrorKind,
    reason: &str,
) -> EncoderError {
    report_failure(logger, EncoderError::new(kind, reason))
}

fn report_failure(logger: &Logger, mut error: EncoderError) -> EncoderError {
    if error.kind() == Unsupported && error.requirement().is_none() {
        error = error
            .with_requirement("Preserve the negotiated codec, pixel layout, and video settings");
    }
    let _ = logger.record_warning(failure_warning(&error));
    error
}

fn failure_warning(error: &EncoderError) -> Warning {
    error.warning(
        "encoder.amf",
        FailureAction::FailOperation,
        "AMD AMF could not complete the encoder operation",
        "This encoder attempt cannot continue. The host can assess another compatible route.",
    )
}

fn warn(logger: &Logger, warning: &str, reason: &str, outcome: &str) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        logger.log_warning(warning, reason, outcome)
    }));
}

fn warn_rtx_hdr_without_converter(logger: &Logger, operation: &str) -> Decision {
    Decision::explained(
        logger,
        Warning::new(
            "AMF could not apply RTX HDR preprocessing",
            "The selected AMF input uses preconverted pixels or CPU readback",
            "Encoding continues using the negotiated source color and output format.",
        )
        .for_operation(operation, FailureAction::Degrade),
    )
}

fn checked<T>(value: Option<T>, logger: &Logger, reason: &str) -> EncoderResult<T> {
    value.ok_or_else(|| error(logger, Unavailable, reason))
}

fn open(
    candidate: &str,
    config: &EncoderConfig,
    context: &ProviderContext,
) -> EncoderResult<Session> {
    let logger = context.logger();
    config
        .validate()
        .map_err(|failure| report_failure(logger, failure))?;
    let format = if config.bit_depth == BitDepth::Ten {
        PixelFormat::P010
    } else {
        PixelFormat::Nv12
    };
    let matching_input = matches!(config.input, FrameKind::Cpu(f) | FrameKind::Native(NativeFormat::D3d11Texture(f)) if f == format);
    let rgb_input = match config.input {
        FrameKind::Native(NativeFormat::D3d11Texture(pixel)) if is_rgb(pixel) => Some(pixel),
        _ => None,
    };
    if candidate != ID
        || config.codec == Codec::PyroWave
        || config.chroma != Chroma::Yuv420
        || (!matching_input && rgb_input.is_none())
        || config.width % 2 != 0
        || config.height % 2 != 0
        || config.width > 16384
        || config.height > 16384
        || config.bitrate_bps > i64::MAX as u64
        || (config.bit_depth == BitDepth::Eight && config.color.space == ColorSpace::Bt2020Pq)
    {
        return Err(error(
            logger,
            Unsupported,
            "Native AMF requires a compatible 4:2:0 input route with valid dimensions, color, and codec",
        ));
    }
    let rtx_hdr = RtxHdrSettings::from_tuning(&config.tuning)
        .map_err(|failure| report_failure(logger, failure))?;
    let properties = CodecProperties::for_codec(config.codec);
    let concurrent = ACTIVE_AMF_SESSIONS.fetch_add(1, Ordering::AcqRel) != 0;
    let active = ActiveSession;
    let tuning = Tuning::read(config, logger, concurrent)
        .map_err(|reason| error(logger, Unsupported, reason))?;
    let amf_gate::Startup {
        selected,
        runtime,
        permit,
    } = amf_gate::startup(config.adapter.as_deref(), Route::Native, context)
        .map_err(|failure| report_failure(logger, failure))?;
    let opened = startup_call(&permit, logger, || selected.open())?;
    if let Err(failure) = amf_gate::ensure_eligible(&permit) {
        if let Ok(resources) = opened {
            std::mem::forget(resources);
            runtime.warn_retained(&failure);
        }
        return Err(report_failure(logger, failure));
    }
    startup_eligible(&permit, logger)?;
    let (device, device_context) = opened.map_err(|_| {
        error(
            logger,
            Unavailable,
            "The selected AMD DXGI adapter could not create a D3D11 video device",
        )
    })?;
    let mut converter = rgb_input.map(|pixel| -> EncoderResult<_> {
        let gpu = Converter::new(device.clone(), device_context.clone(), config, format)
            .and_then(|converter| {
                let output = conversion_output(&converter, tuning.preanalysis)?;
                Ok(InputConverter::Gpu { converter: Box::new(converter), available: vec![output] })
            });
        match gpu {
            Ok(converter) => Ok(converter),
            Err(reason) if matches!(pixel, PixelFormat::Bgra8 | PixelFormat::Rgba8) && rgb::check(config).is_ok() => {
                warn(
                    logger,
                    "AMF could not open the D3D11 GPU conversion route",
                    reason.reason(),
                    "The encoder uses SDR readback and software color conversion on this adapter.",
                );
                Ok(InputConverter::Cpu(Readback::with_device(device.clone(), device_context)))
            }
            Err(reason) => Err(report_failure(logger, reason)),
        }
    }).transpose()?;
    match &mut converter {
        Some(InputConverter::Gpu { converter, .. }) => {
            converter
                .set_rtx_hdr(rtx_hdr, logger, &mut Decision::default())
                .map_err(|failure| report_failure(logger, failure))?;
        }
        _ if rtx_hdr.enabled => {
            warn_rtx_hdr_without_converter(logger, "encoder.open");
        }
        _ => (),
    }
    let mut session = Session {
        component: None,
        context: None,
        library: None,
        runtime,
        initializing: Some(permit),
        converter,
        device: Some(device),
        logger: logger.clone(),
        config: config.clone(),
        properties,
        pipeline: Pipeline::new(
            tuning.lookahead,
            tuning.queue_depth,
            config.frame_rate.numerator,
            config.frame_rate.denominator,
        ),
        output_pump: None,
        tuning,
        queued: None,
        pending: BTreeMap::new(),
        leases: Vec::new(),
        next_pts: 0,
        force_key: true,
        recovery_slot: None,
        anchors: [None; 4],
        next_mark_slot: 0,
        cancel: context.cancellation(),
        draining: false,
        drain_started: false,
        eof: false,
        av1_geometry_verified: false,
        active: Some(active),
    };
    match initialize(&mut session, config, context) {
        Ok(()) => Ok(session),
        Err(error) => {
            context.defer_cleanup(move || session.cleanup());
            Err(error)
        }
    }
}

fn initialize(
    session: &mut Session,
    config: &EncoderConfig,
    context: &ProviderContext,
) -> EncoderResult<()> {
    let logger = context.logger();
    let properties = session.properties;
    let permit = session.initializing.as_ref().unwrap();
    session.library = startup_call(permit, logger, Library::load)?;
    startup_eligible(permit, logger)?;
    let library = checked(
        session.library.as_ref(),
        logger,
        "The system AMD AMF runtime is unavailable",
    )?;
    let (factory, table) = checked(
        startup_call(permit, logger, || library.factory())?,
        logger,
        "The AMD AMF runtime does not expose the required encoder ABI",
    )?;
    let create_component = table.create_component;
    let mut native = ptr::null_mut();
    let status = startup_call(permit, logger, || unsafe {
        (table.create_context)(factory, &mut native)
    })?;
    session.context = unsafe { Object::from_raw(native) };
    startup_eligible(permit, logger)?;
    let amf_context = checked(
        session.context.as_ref().filter(|_| status == abi::OK),
        logger,
        "The AMD AMF runtime could not create a context",
    )?;
    let _ = startup_call(permit, logger, || {
        amf_context.set("DeviceSurfaceCacheSize", Variant::integer(50))
    })?;
    let status = startup_call(permit, logger, || unsafe {
        (amf_context.table().init_dx11)(amf_context.raw(), session.device().as_raw(), abi::DX11_1)
    })?;
    startup_eligible(permit, logger)?;
    if status != abi::OK {
        return Err(error(
            logger,
            Unavailable,
            "The AMD AMF context could not initialize the selected D3D11 device",
        ));
    }
    let codec_name = abi::wide(properties.component);
    let mut h264_retry =
        config.codec == Codec::H264 && session.tuning.usage.is_none_or(|usage| usage == 1);
    let requested_tuning = session.tuning.clone();
    let mut usage = requested_tuning.usage;
    let mut av1_8x2 = requested_tuning.av1_8x2;
    let mut preanalysis_fallback: Option<String> = None;
    loop {
        let permit = session.initializing.as_ref().unwrap();
        session.tuning = requested_tuning.clone();
        session.tuning.av1_8x2 = av1_8x2;
        if preanalysis_fallback.is_some() {
            session.tuning.disable_optional_h264_preanalysis();
        }
        let mut component = ptr::null_mut();
        let amf_context = session.context.as_ref().unwrap();
        let status = startup_call(permit, logger, || unsafe {
            create_component(
                factory,
                amf_context.raw(),
                codec_name.as_ptr(),
                &mut component,
            )
        })?;
        session.component = unsafe { Object::from_raw(component) };
        startup_eligible(permit, logger)?;
        let amf_format = session.amf_format();
        let mut init_failure = None;
        let configured =
            if let Some(component) = session.component.as_ref().filter(|_| status == abi::OK) {
                if properties.configure(
                    component,
                    config,
                    &mut session.tuning,
                    usage,
                    logger,
                    permit,
                ) && (preanalysis_fallback.is_none()
                    || session.tuning.rate_control == requested_tuning.rate_control)
                {
                    let status = startup_call(permit, logger, || unsafe {
                        (component.table().init)(
                            component.raw(),
                            amf_format,
                            config.width as i32,
                            config.height as i32,
                        )
                    })?;
                    if status == abi::OK {
                        properties.confirm(component, config, &mut session.tuning, logger, permit)
                            && (preanalysis_fallback.is_none()
                                || properties.confirm_rate_control(
                                    component,
                                    requested_tuning.rate_control,
                                    permit,
                                ))
                    } else {
                        init_failure = Some((
                            status,
                            init_failure_reason(status, config, &session.tuning, usage),
                        ));
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };
        startup_eligible(permit, logger)?;
        if configured {
            if let Some(depth) = startup_call(permit, logger, || {
                properties.queue_depth(session.component())
            })? {
                session.tuning.queue_depth = depth;
            } else if session.tuning.queue_depth == pipeline::DEFAULT_QUEUE {
                warn(
                    logger,
                    "AMF did not report its input queue size",
                    "The runtime did not return a valid applied queue depth",
                    "The encoder will use the documented queue limit for ownership checks.",
                );
            }
            session.pipeline = Pipeline::new(
                session.tuning.lookahead,
                session.tuning.queue_depth,
                config.frame_rate.numerator,
                config.frame_rate.denominator,
            );
            if session.tuning.lookahead > session.tuning.queue_depth {
                return Err(error(
                    logger,
                    Unsupported,
                    "The verified AMF input queue cannot hold the requested PreAnalysis lookahead",
                ));
            }
            if let Some(metadata) = config.color.hdr {
                session.hdr(metadata)?;
            }
            let query_timeout = startup_call(permit, logger, || {
                properties.query_timeout_supported(session.component())
            })?;
            let output_ref = startup_call(permit, logger, || {
                OutputComponent::acquire(session.component())
            })?;
            if let Err(failure) = amf_gate::ensure_eligible(permit) {
                std::mem::forget(output_ref);
                return Err(report_failure(logger, failure));
            }
            let output_ref = checked(
                output_ref,
                logger,
                "The AMF output helper could not retain the AMD runtime",
            )?;
            session.output_pump = Some(
                OutputPump::start(
                    context,
                    session.output_source(),
                    output_ref,
                    session.tuning.lookahead,
                    failure_limit(config.frame_rate.numerator, config.frame_rate.denominator),
                    query_timeout,
                )
                .map_err(|reason| error(logger, Unavailable, reason))?,
            );
            startup_eligible(permit, logger)?;
            session.initializing.take();
            if let Some(reason) = preanalysis_fallback.as_deref() {
                warn(
                    logger,
                    "AMF disabled H.264 PreAnalysis for this session",
                    reason,
                    "H.264 continues at the negotiated dimensions, frame rate, color and rate control, without PreAnalysis lookahead.",
                );
            }
            return Ok(());
        }
        if startup_call(permit, logger, || unsafe {
            session.device().GetDeviceRemovedReason()
        })?
        .is_err()
        {
            return Err(error(
                logger,
                Unavailable,
                "The selected AMD D3D11 device was lost during encoder initialization",
            ));
        }
        let reason = init_failure
            .as_ref()
            .map(|(_, reason)| reason.as_str())
            .unwrap_or("The driver rejected the codec component or its configuration");
        if h264_retry {
            h264_retry = false;
            usage = Some(2);
            warn(
                logger,
                "AMD AMF H.264 could not initialize with the requested usage preset",
                reason,
                "Retrying H.264 once with AMF's compatible low-latency preset.",
            );
        } else if session.tuning.av1_8x2 && init_failure.is_some() {
            av1_8x2 = false;
            warn(
                logger,
                "AMD AMF AV1 could not initialize in 8×2 alignment mode",
                reason,
                "The encoder will test coded dimensions with the general alignment mode.",
            );
        } else if config.codec == Codec::H264
            && preanalysis_fallback.is_none()
            && requested_tuning.optional_preanalysis()
            && init_failure
                .as_ref()
                .is_some_and(|(status, _)| matches!(*status, abi::INVALID_ARG | abi::NOT_SUPPORTED))
        {
            preanalysis_fallback = Some(reason.into());
            usage = requested_tuning.usage;
        } else {
            return Err(error(logger, Unsupported, reason));
        }
        let permit = session.initializing.take().unwrap();
        let terminated = session.terminate_component(&permit);
        session.initializing = Some(permit);
        terminated.map_err(|failure| report_failure(logger, failure))?;
    }
}

fn init_failure_reason(
    status: Status,
    config: &EncoderConfig,
    tuning: &Tuning,
    usage: Option<i64>,
) -> String {
    let usage = usage.map_or_else(|| "automatic".into(), |preset| preset.to_string());
    if config.codec == Codec::H264 && tuning.preanalysis {
        return format!(
            "AMF Init status {status} for H.264 PreAnalysis at {}×{}, usage {usage}, lookahead {}",
            config.width, config.height, tuning.lookahead
        );
    }
    format!(
        "AMD AMF Init returned status {status} for the requested codec settings and usage {usage}"
    )
}

fn startup_call<T>(
    permit: &Permit,
    logger: &Logger,
    operation: impl FnOnce() -> T,
) -> EncoderResult<T> {
    amf_gate::start_call(permit, operation).map_err(|failure| report_failure(logger, failure))
}

fn startup_eligible(permit: &Permit, logger: &Logger) -> EncoderResult<()> {
    amf_gate::check_startup(permit).map_err(|failure| report_failure(logger, failure))
}

struct InputLease {
    observer: Box<SurfaceObserver>,
    // Release the temporary mutex before dropping the capture-owned lease.
    texture: HeldTexture,
    _frame: Option<EncoderFrame>,
}

enum HeldTexture {
    Uploaded(ID3D11Texture2D),
    Shared(TextureLease),
    Converted(Output),
}
impl HeldTexture {
    fn texture(&self) -> &ID3D11Texture2D {
        match self {
            Self::Uploaded(texture) => texture,
            Self::Shared(lease) => lease.texture(),
            Self::Converted(output) => output.texture(),
        }
    }
}

enum InputConverter {
    Cpu(Readback),
    Gpu {
        converter: Box<Converter>,
        available: Vec<Output>,
    },
}

fn conversion_output(converter: &Converter, preanalysis: bool) -> EncoderResult<Output> {
    if preanalysis {
        converter.allocate_shader_readable_output()
    } else {
        converter.allocate_output()
    }
}

struct Input {
    surface: Object<Surface>,
    lease: InputLease,
    pts: i64,
    stamp: Stamp,
    mark: Option<usize>,
    recovered_from: Option<usize>,
    keyframe: bool,
}

#[derive(Clone, Copy)]
struct Stamp {
    sequence: u64,
    timestamp_ns: u64,
    recovery: bool,
}

struct Session {
    component: Option<Object<Component>>,
    context: Option<Object<Context>>,
    library: Option<Library>,
    runtime: Runtime,
    initializing: Option<Permit>,
    device: Option<ID3D11Device>,
    converter: Option<InputConverter>,
    logger: Logger,
    config: EncoderConfig,
    properties: CodecProperties,
    tuning: Tuning,
    pipeline: Pipeline,
    output_pump: Option<OutputPump>,
    queued: Option<Input>,
    pending: BTreeMap<i64, Stamp>,
    leases: Vec<InputLease>,
    next_pts: i64,
    force_key: bool,
    recovery_slot: Option<usize>,
    anchors: [Option<u64>; 4],
    next_mark_slot: usize,
    cancel: Cancellation,
    draining: bool,
    drain_started: bool,
    eof: bool,
    av1_geometry_verified: bool,
    active: Option<ActiveSession>,
}

impl Session {
    fn device(&self) -> &ID3D11Device {
        self.device.as_ref().unwrap()
    }

    fn component(&self) -> &Object<Component> {
        self.component.as_ref().unwrap()
    }

    fn pump(&self) -> &OutputPump {
        self.output_pump.as_ref().unwrap()
    }

    fn output_source(&self) -> OutputSource<'_> {
        OutputSource {
            component: self.component(),
            device: self.device(),
            runtime: &self.runtime,
            picture_type: self.properties.output_type,
        }
    }

    fn amf_format(&self) -> i32 {
        if self.config.bit_depth == BitDepth::Ten {
            abi::P010
        } else {
            abi::NV12
        }
    }

    fn dxgi_format(&self) -> DXGI_FORMAT {
        if self.config.bit_depth == BitDepth::Ten {
            DXGI_FORMAT_P010
        } else {
            DXGI_FORMAT_NV12
        }
    }

    fn fail(&self, reason: &str) -> EncoderError {
        error(&self.logger, Failed, reason)
    }

    fn upload(&self, frame: &CpuFrame) -> EncoderResult<ID3D11Texture2D> {
        frame
            .validate()
            .map_err(|_| self.fail("AMF received an invalid CPU plane layout"))?;
        let height = frame.height as usize;
        let (format, sample_bytes, rows) = match frame.format {
            PixelFormat::Nv12 => (DXGI_FORMAT_NV12, 1, [height, height / 2]),
            PixelFormat::P010 => (DXGI_FORMAT_P010, 2, [height, height / 2]),
            PixelFormat::Bgra8 => (
                windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                4,
                [height, 0],
            ),
            PixelFormat::Rgba8 => (
                windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
                4,
                [height, 0],
            ),
            PixelFormat::Rgb10a2 | PixelFormat::Rgba16Float => (
                crate::d3d11::convert::texture_format(frame.format)
                    .map_err(|error| self.fail(error.reason()))?,
                if frame.format == PixelFormat::Rgba16Float {
                    8
                } else {
                    4
                },
                [height, 0],
            ),
            _ => return Err(self.fail("AMF cannot upload the supplied CPU pixel format")),
        };
        let pitch = frame.width as usize * sample_bytes;
        let mut bytes = Vec::with_capacity(pitch * (rows[0] + rows[1]));
        for (plane, rows) in frame.planes.iter().zip(rows) {
            for row in 0..rows {
                let start = plane.offset + row * plane.stride;
                bytes.extend_from_slice(&frame.bytes[start..start + pitch]);
            }
        }
        let description = D3D11_TEXTURE2D_DESC {
            Width: frame.width,
            Height: frame.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: bytes.as_ptr().cast(),
            SysMemPitch: pitch as u32,
            SysMemSlicePitch: 0,
        };
        let mut texture = None;
        unsafe {
            self.device()
                .CreateTexture2D(&description, Some(&data), Some(&mut texture))
        }
        .map_err(|_| self.fail("D3D11 could not upload the supplied YUV frame for AMF"))?;
        texture.ok_or_else(|| self.fail("D3D11 returned no texture for the CPU upload"))
    }

    fn queue(
        &mut self,
        texture: HeldTexture,
        frame: Option<EncoderFrame>,
        mut stamp: Stamp,
        decision: &mut Decision,
    ) -> EncoderResult<()> {
        let pts = self.next_pts;
        let next_pts = pts.checked_add(1).ok_or_else(|| {
            self.fail("The AMF encoder input sequence exhausted its timestamp range")
        })?;
        let lease = InputLease {
            observer: Box::new(SurfaceObserver::new()),
            texture,
            _frame: frame,
        };
        let amf_context = self.context.as_ref().unwrap();
        let mut pointer = ptr::null_mut();
        let status = self.runtime.observe(|| unsafe {
            (amf_context.table().surface_from_dx11)(
                amf_context.raw(),
                lease.texture.texture().as_raw(),
                &mut pointer,
                &*lease.observer,
            )
        });
        let surface = unsafe { Object::from_raw(pointer) };
        if self.runtime.retirement_quarantined() {
            std::mem::forget(surface);
            std::mem::forget(lease);
            return Err(self.fail("The retiring AMF adapter stopped returning native surfaces"));
        }
        let surface: Object<Surface> = match surface {
            Some(surface) if status == abi::OK => surface,
            Some(surface) => {
                self.leases.push(lease);
                self.runtime.observe(|| drop(surface));
                return Err(self.fail("AMF could not wrap the D3D11 input texture"));
            }
            None => return Err(self.fail("AMF could not wrap the D3D11 input texture")),
        };
        if self.config.codec == Codec::Av1 {
            // An AMF surface may have aligned backing planes. Mark the video
            // rectangle before submission independently of the texture pitch.
            let crop = self.runtime.observe(|| unsafe {
                (surface.table().set_crop)(
                    surface.raw(),
                    0,
                    0,
                    self.config.width as i32,
                    self.config.height as i32,
                )
            });
            if self.runtime.retirement_quarantined() {
                self.leases.push(lease);
                std::mem::forget(surface);
                return Err(self.fail(
                    "The retiring AMF adapter did not settle the input crop before the watchdog",
                ));
            }
            if crop != abi::OK {
                self.leases.push(lease);
                self.runtime.observe(|| drop(surface));
                return Err(self.fail("AMD AMF rejected the negotiated AV1 input rectangle"));
            }
        }
        self.next_pts = next_pts;
        unsafe { (surface.table().data.set_pts)(surface.raw(), pts) };
        let mut keyframe = self.force_key;
        let mut recovered_from = None;
        if let Some(slot) = self.recovery_slot.take().filter(|_| !keyframe) {
            if surface.set(self.properties.force_ltr, Variant::integer(1 << slot)) == abi::OK {
                recovered_from = Some(slot);
                stamp.recovery = true;
            } else {
                self.anchors.fill(None);
                self.tuning.ltr_slots = 0;
                keyframe = true;
                *decision = Decision::explained(
                    &self.logger,
                    Warning::new(
                        "AMF could not apply reference invalidation",
                        "The encoder rejected the long-term reference",
                        "The next picture will be an IDR or AV1 keyframe.",
                    )
                    .for_operation("encoder.submit", FailureAction::UseFallback),
                );
            }
        }
        if keyframe && !self.properties.force_keyframe(&surface) {
            self.leases.push(lease);
            self.runtime.observe(|| drop(surface));
            return Err(self.fail("AMF rejected the keyframe or codec-header request"));
        }
        let mark = match self.tuning.ltr_slots {
            0 => None,
            _ if keyframe => Some(0),
            _ if recovered_from.is_none() && stamp.sequence.is_multiple_of(LTR_MARK_INTERVAL) => {
                Some(self.next_mark_slot)
            }
            _ => None,
        };
        let mark = mark.filter(|&slot| {
            if surface.set(self.properties.mark_ltr, Variant::integer(slot as i64)) == abi::OK {
                return true;
            }
            self.tuning.ltr_slots = 0;
            self.anchors.fill(None);
            *decision = Decision::explained(
                &self.logger,
                Warning::new(
                    "AMF could not mark a long-term reference",
                    "The driver rejected the requested reference slot",
                    "Future reference recovery will use a keyframe.",
                )
                .for_operation("encoder.submit", FailureAction::Degrade),
            );
            false
        });
        self.force_key = false;
        self.queued = Some(Input {
            surface,
            lease,
            pts,
            stamp,
            mark,
            recovered_from,
            keyframe,
        });
        self.submit_queued()
    }

    fn submit_queued(&mut self) -> EncoderResult<()> {
        let Some(input) = self.queued.as_ref() else {
            return Ok(());
        };
        if !self
            .pipeline
            .may_submit(self.pending.len(), self.leases.len())
        {
            self.pump().request();
            if self
                .pipeline
                .backpressure(Instant::now(), input.stamp.sequence)
            {
                return Err(
                    self.fail("AMD AMF input ownership remained saturated without progress")
                );
            }
            return Ok(());
        }
        let component = self.component();
        let status = self.runtime.observe(|| unsafe {
            (component.table().submit)(component.raw(), input.surface.raw())
        });
        if self.runtime.retirement_quarantined() {
            return Err(self.fail(
                "The retiring AMF adapter did not settle its native submission before the watchdog",
            ));
        }
        match status {
            abi::INPUT_FULL | abi::DECODER_NO_FREE_SURFACES => {
                self.pump().request();
                if self
                    .pipeline
                    .backpressure(Instant::now(), input.stamp.sequence)
                {
                    return Err(self.fail("AMD AMF reported a full input queue without progress"));
                }
                Ok(())
            }
            abi::OK | abi::NEED_MORE_INPUT => {
                let input = self.queued.take().unwrap();
                self.pending.insert(input.pts, input.stamp);
                self.pipeline.accepted(Instant::now(), self.pending.len());
                if input.keyframe {
                    self.anchors.fill(None);
                } else if let Some(anchor) = input.recovered_from {
                    for (index, slot) in self.anchors.iter_mut().enumerate() {
                        if index != anchor {
                            *slot = None;
                        }
                    }
                }
                if let Some(mark) = input.mark {
                    self.anchors[mark] = Some(input.stamp.sequence);
                    self.next_mark_slot = if self.tuning.ltr_slots <= 1 {
                        0
                    } else if mark + 1 < self.tuning.ltr_slots {
                        mark + 1
                    } else {
                        1
                    };
                }
                // Drop our reference. AMF keeps the observer and frame lease alive
                // until it releases its last reference to the wrapped surface.
                self.leases.push(input.lease);
                self.runtime.observe(|| drop(input.surface));
                self.reap_leases();
                self.pump()
                    .accepted(self.tuning.preanalysis || self.draining);
                Ok(())
            }
            _ => Err(self.fail("AMF rejected the prepared encode input")),
        }
    }

    fn reap_leases(&mut self) {
        let before = self.leases.len();
        for index in (0..self.leases.len()).rev() {
            if self.leases[index].observer.released.load(Ordering::Acquire) {
                let lease = self.leases.swap_remove(index);
                if let HeldTexture::Converted(output) = lease.texture
                    && let Some(InputConverter::Gpu { available, .. }) = &mut self.converter
                {
                    available.push(output);
                }
            }
        }
        if self.leases.len() < before {
            self.pipeline.released();
        }
    }

    fn settle_output(&mut self, event: Option<OutputEvent>) -> EncoderResult<Option<AccessUnit>> {
        self.reap_leases();
        let packet = match event {
            Some(OutputEvent::Packet(packet)) => packet,
            Some(OutputEvent::Eof) if self.pending.is_empty() && self.drain_started => {
                self.eof = true;
                return Ok(None);
            }
            Some(OutputEvent::Eof) => {
                return Err(self.fail("AMF exhausted output with accepted frames still pending"));
            }
            Some(OutputEvent::Failure(reason)) => return Err(self.fail(reason)),
            None => {
                if self.pipeline.output_stalled(Instant::now()) {
                    return Err(self.fail("AMD AMF made no output progress for two seconds"));
                }
                return Ok(None);
            }
        };
        let stamp = self
            .pending
            .remove(&packet.pts)
            .ok_or_else(|| self.fail("AMF returned an unknown output timestamp"))?;
        self.pipeline
            .output(Instant::now(), self.pending.len(), self.draining);
        if self.config.codec == Codec::Av1 {
            crate::bitstream::verify_raw_av1_geometry(
                &mut self.av1_geometry_verified,
                packet.keyframe,
                &packet.bytes,
                (self.config.width, self.config.height),
            )
            .map_err(|failure| report_failure(&self.logger, failure))?;
        }
        Ok(Some(AccessUnit {
            bytes: packet.bytes,
            sequence: stamp.sequence,
            timestamp_ns: stamp.timestamp_ns,
            keyframe: packet.keyframe,
            after_reference_invalidation: stamp.recovery,
            pyrowave: None,
        }))
    }

    fn probe(&mut self, context: &ProviderContext) -> EncoderResult<()> {
        let format = if self.config.bit_depth == BitDepth::Ten {
            PixelFormat::P010
        } else {
            PixelFormat::Nv12
        };
        let pitch = self.config.width as usize * if format == PixelFormat::P010 { 2 } else { 1 };
        let chroma = pitch * self.config.height as usize;
        let mut bytes = vec![128; chroma + chroma / 2];
        if format == PixelFormat::P010 {
            // Neutral limited-range P010 samples occupy the high ten bits.
            for sample in bytes[..chroma].chunks_exact_mut(2) {
                sample.copy_from_slice(&0x1000u16.to_le_bytes());
            }
            for sample in bytes[chroma..].chunks_exact_mut(2) {
                sample.copy_from_slice(&0x8000u16.to_le_bytes());
            }
        } else {
            bytes[..chroma].fill(16);
        }
        let mut frame = CpuFrame {
            width: self.config.width,
            height: self.config.height,
            format,
            color: Some(self.config.color),
            sequence: 0,
            timestamp_ns: 1,
            bytes,
            planes: vec![
                CpuPlane {
                    offset: 0,
                    stride: pitch,
                },
                CpuPlane {
                    offset: chroma,
                    stride: pitch,
                },
            ],
        };
        if d3d11::probe::is_scrgb_hdr(&self.config) {
            frame = d3d11::probe::scrgb_pattern(&self.config, 0, 1)
                .map_err(|failure| report_failure(&self.logger, failure))?;
        } else if let FrameKind::Native(NativeFormat::D3d11Texture(format)) = self.config.input
            && is_rgb(format)
        {
            let pixel: &[u8] = match format {
                PixelFormat::Rgb10a2 => &[0, 2, 8, 224],
                PixelFormat::Rgba16Float => &[0, 56, 0, 56, 0, 56, 0, 60],
                _ => &[128, 128, 128, 255],
            };
            let stride = frame.width as usize * pixel.len();
            frame.format = format;
            frame.color = None;
            frame.bytes = pixel.repeat(frame.width as usize * frame.height as usize);
            frame.planes = vec![CpuPlane { offset: 0, stride }];
        }
        let mut frame = if matches!(self.config.input, FrameKind::Native(_)) {
            let (sequence, timestamp_ns) = (frame.sequence, frame.timestamp_ns);
            let image = d3d11::probe::ProbeImage::new(self.device(), frame)
                .map_err(|failure| report_failure(&self.logger, failure))?;
            EncoderFrame::Native(image.frame(sequence, timestamp_ns))
        } else {
            EncoderFrame::Cpu(frame)
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.submit(frame)? {
                SubmitResult::Accepted => break,
                SubmitResult::Busy(pending) => frame = pending,
            }
            if context.cancellation().is_cancelled() || Instant::now() >= deadline {
                return Err(self.fail("The AMD AMF probe texture stayed busy until its deadline"));
            }
            thread::sleep(Duration::from_millis(1));
        }
        let mut qualified = false;
        while !context.cancellation().is_cancelled() && Instant::now() < deadline {
            match self.drain()? {
                DrainResult::Output(unit) => {
                    let matching_key = unit.keyframe
                        && unit.sequence == 0
                        && unit.timestamp_ns == 1
                        && crate::bitstream::key_headers(self.config.codec, &unit.bytes);
                    #[cfg(vibeshine_ffmpeg)]
                    if matching_key
                        && matches!(self.config.codec, Codec::Hevc | Codec::Av1)
                        && !crate::ffmpeg::windows_probe_decodes(&self.config, &unit.bytes)
                    {
                        return Err(report_failure(
                            &self.logger,
                            EncoderError::new(
                                Unsupported,
                                "AMD AMF did not decode its qualification frame with the negotiated profile, color, and HDR luminance",
                            ),
                        ));
                    }
                    qualified |= matching_key;
                }
                DrainResult::Pending => thread::sleep(Duration::from_millis(1)),
                DrainResult::Complete if qualified => return Ok(()),
                DrainResult::Complete => break,
            }
        }
        Err(self.fail("The AMD AMF probe did not produce the requested codec's keyframe with sequence headers"))
    }

    fn hdr(&self, metadata: HdrMetadata) -> EncoderResult<()> {
        let context = self.context.as_ref().unwrap();
        let mut pointer = ptr::null_mut();
        let status = self.driver_call(|| unsafe {
            (context.table().alloc_buffer)(
                context.raw(),
                abi::MEMORY_HOST,
                size_of::<abi::HdrMetadata>(),
                &mut pointer,
            )
        })?;
        // The driver can write a referenced buffer even on partial failure.
        let mut buffer = unsafe { Object::<abi::Buffer>::from_raw(pointer) };
        let result = match buffer.as_ref().filter(|_| status == abi::OK) {
            Some(buffer) => self.write_hdr(buffer, metadata),
            None => Err(self.fail("AMF could not allocate an HDR metadata buffer")),
        };
        if let Some(permit) = self.initializing.as_ref() {
            if let Err(failure) = amf_gate::release(permit, &mut buffer) {
                std::mem::forget(buffer);
                self.runtime.warn_retained(&failure);
                return result.and(Err(failure));
            }
        } else if self.runtime.retirement_quarantined() {
            std::mem::forget(buffer);
        } else {
            self.runtime.observe(|| drop(buffer));
        }
        result
    }

    fn write_hdr(&self, buffer: &Object<abi::Buffer>, metadata: HdrMetadata) -> EncoderResult<()> {
        let native = self
            .driver_call(|| unsafe { (buffer.table().native)(buffer.raw()) })?
            .cast::<abi::HdrMetadata>();
        let size = self.driver_call(|| unsafe { (buffer.table().size)(buffer.raw()) })?;
        if native.is_null() || size < size_of::<abi::HdrMetadata>() {
            return Err(self.fail("AMF returned an invalid HDR metadata buffer"));
        }
        unsafe {
            native.write_unaligned(abi::HdrMetadata {
                primaries: metadata.primaries.map(|point| [point.x, point.y]),
                white: [metadata.white_point.x, metadata.white_point.y],
                max_luminance_10k: metadata.max_mastering_luminance,
                min_luminance_10k: metadata.min_mastering_luminance,
                max_content_light: metadata.max_content_light_level,
                max_frame_average_light: metadata.max_frame_average_light_level,
            })
        };
        if self.driver_call(|| {
            self.component()
                .set(self.properties.hdr, Variant::interface(Some(buffer)))
        })? != abi::OK
        {
            return Err(self.fail("AMF rejected the negotiated HDR metadata"));
        }
        Ok(())
    }

    fn driver_call<T>(&self, operation: impl FnOnce() -> T) -> EncoderResult<T> {
        if let Some(permit) = self.initializing.as_ref() {
            return startup_call(permit, &self.logger, operation);
        }
        if self.runtime.retirement_quarantined() {
            return Err(self.fail("The retiring AMF adapter exceeded its driver watchdog"));
        }
        Ok(self.runtime.observe(operation))
    }

    fn terminate_component(&mut self, permit: &Permit) -> EncoderResult<()> {
        if let Some(component) = self.component.as_ref() {
            let status = amf_gate::call(permit, || unsafe {
                (component.table().terminate)(component.raw())
            })?;
            amf_gate::release(permit, &mut self.component)?;
            if !matches!(status, abi::OK | abi::NOT_INITIALIZED) {
                CleanupFailure::new("The AMD AMF component did not acknowledge termination").warn(
                    &self.logger,
                    "AMF could not terminate its encoder component",
                    "The host continues retiring the instance and can start its replacement.",
                );
            }
        }
        Ok(())
    }

    fn retain_driver(&mut self, failure: &EncoderError) {
        std::mem::forget(self.component.take());
        std::mem::forget(self.context.take());
        std::mem::forget(self.library.take());
        std::mem::forget(self.queued.take());
        std::mem::forget(std::mem::take(&mut self.leases));
        std::mem::forget(self.converter.take());
        std::mem::forget(self.device.take());
        self.runtime.warn_retained(failure);
    }

    fn close_driver(&mut self, permit: &Permit) -> EncoderResult<Status> {
        if self.queued.is_some() {
            amf_gate::call(permit, || {
                // Move both owners only after the watchdog has admitted this release.
                let input = self.queued.take().unwrap();
                self.leases.push(input.lease);
                drop(input.surface);
            })?;
        }
        self.terminate_component(permit)?;
        let context_status = if let Some(context) = self.context.as_ref() {
            let status = amf_gate::call(permit, || unsafe {
                (context.table().terminate)(context.raw())
            })?;
            amf_gate::release(permit, &mut self.context)?;
            status
        } else {
            abi::OK
        };
        Ok(context_status)
    }

    fn submit_frame(
        &mut self,
        frame: EncoderFrame,
        decision: &mut Decision,
    ) -> EncoderResult<SubmitResult> {
        frame
            .validate()
            .map_err(|failure| report_failure(&self.logger, failure))?;
        self.reap_leases();
        if self.draining {
            return Err(self.fail("The AMD AMF encoder is draining"));
        }
        if self.pump().has_ready() {
            // Prefer an older completed packet over conversion/submission of
            // this frame. The SDK hands the still-owned capture back to poll.
            return Ok(SubmitResult::Busy(frame));
        }
        if self.queued.is_some()
            || self.leases.len() >= MAX_SURFACES
            || !self
                .pipeline
                .may_submit(self.pending.len(), self.leases.len())
        {
            self.pump().request();
            if self.pipeline.backpressure(Instant::now(), frame.sequence()) {
                return Err(
                    self.fail("AMD AMF could not accept another captured frame without progress")
                );
            }
            return Ok(SubmitResult::Busy(frame));
        }
        let requires_exact_geometry = !matches!(&self.converter, Some(InputConverter::Gpu { .. }));
        if frame.kind() != self.config.input
            || (requires_exact_geometry
                && frame.dimensions() != (self.config.width, self.config.height))
            || (self.converter.is_none()
                && frame.color().is_some_and(|color| {
                    color.space != self.config.color.space || color.range != self.config.color.range
                }))
        {
            return Err(
                self.fail("The AMF input differs from the negotiated format, size, or color")
            );
        }
        let texture = match &frame {
            EncoderFrame::Cpu(frame) => HeldTexture::Uploaded(self.upload(frame)?),
            EncoderFrame::Native(native) if self.converter.is_some() => {
                let warn_failure = |failure| report_failure(&self.logger, failure);
                match self.converter.as_mut().unwrap() {
                    InputConverter::Gpu {
                        converter,
                        available,
                    } => {
                        let output = available
                            .pop()
                            .map(Ok)
                            .unwrap_or_else(|| {
                                conversion_output(converter, self.tuning.preanalysis)
                            })
                            .map_err(warn_failure)?;
                        if !converter
                            .convert(native, &output, &self.logger, decision)
                            .map_err(warn_failure)?
                        {
                            available.push(output);
                            return Ok(SubmitResult::Busy(frame));
                        }
                        HeldTexture::Converted(output)
                    }
                    InputConverter::Cpu(readback) => {
                        let Some(captured) =
                            readback.read(native, &self.logger).map_err(warn_failure)?
                        else {
                            return Ok(SubmitResult::Busy(frame));
                        };
                        let converted =
                            rgb::convert(&captured, &self.config).map_err(warn_failure)?;
                        HeldTexture::Uploaded(self.upload(&converted)?)
                    }
                }
            }
            EncoderFrame::Native(native) => {
                if native.subresource_index != 0 {
                    return Err(self.fail("Native AMF requires a non-array D3D11 input surface"));
                }
                let lease = match d3d11::acquire(self.device(), &native.resource, &self.logger) {
                    Ok(lease) => lease,
                    Err(TextureError::Busy) => {
                        return Ok(SubmitResult::Busy(frame));
                    }
                    Err(TextureError::Driver(error)) => {
                        return Err(self.fail(&format!(
                            "D3D11 could not import or synchronize the AMF input ({:#010x})",
                            error.code().0
                        )));
                    }
                };
                let mut description = D3D11_TEXTURE2D_DESC::default();
                unsafe { lease.texture().GetDesc(&mut description) };
                if description.Format != self.dxgi_format()
                    || description.Width != native.width
                    || description.Height != native.height
                    || description.ArraySize != 1
                    || description.MipLevels != 1
                    || description.SampleDesc.Count != 1
                {
                    return Err(self.fail(
                        "The imported D3D11 texture does not match the negotiated AMF frame layout",
                    ));
                }
                if self.tuning.preanalysis
                    && description.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 == 0
                {
                    return Err(self.fail("The imported AMF texture cannot be read by the configured PreAnalysis stage"));
                }
                HeldTexture::Shared(lease)
            }
        };
        let stamp = Stamp {
            sequence: frame.sequence(),
            timestamp_ns: frame.timestamp_ns(),
            recovery: false,
        };
        let source = matches!(texture, HeldTexture::Shared(_)).then_some(frame);
        self.queue(texture, source, stamp, decision)?;
        Ok(SubmitResult::Accepted)
    }
}

impl EncoderSession for Session {
    fn submit_reported(
        &mut self,
        frame: EncoderFrame,
        decision: &mut Decision,
    ) -> EncoderResult<SubmitResult> {
        match self.submit_frame(frame, decision) {
            Err(error) => {
                // The failing branch already recorded this warning.
                *decision = Decision::with_explanation(failure_warning(&error));
                Err(error)
            }
            Ok(status) if decision.disposition() == Disposition::Pending => {
                Ok(decision.fulfill(status))
            }
            Ok(status) => Ok(status),
        }
    }

    fn output_due(&mut self) -> EncoderResult<bool> {
        Ok(self.draining || self.pending.len() > self.tuning.lookahead)
    }

    fn poll(&mut self) -> EncoderResult<Option<AccessUnit>> {
        // Deliver any ready packet before retrying an unconsumed submission.
        let event = self.pump().take_ready();
        let output = self.settle_output(event)?;
        if output.is_some() {
            return Ok(output);
        }
        self.submit_queued()?;
        if self.draining {
            return Ok(None);
        }
        if let Some(deadline) = self.pipeline.coalesce_deadline(Instant::now()) {
            let direct = (!self.tuning.preanalysis).then(|| self.output_source());
            let event = self.pump().wait_ready(deadline, &self.cancel, direct);
            return self.settle_output(event);
        }
        if !self.pending.is_empty() || self.pipeline.driver_saturated(self.leases.len()) {
            self.pump().request();
        }
        Ok(None)
    }

    fn control(&mut self, control: EncoderControl) -> EncoderResult<ControlResult> {
        self.control_reported(control, &self.logger.clone(), &mut Decision::default())
    }

    fn control_reported(
        &mut self,
        control: EncoderControl,
        _logger: &Logger,
        decision: &mut Decision,
    ) -> EncoderResult<ControlResult> {
        let result: EncoderResult<ControlResult> = (|| {
            match control {
                EncoderControl::RequestKeyframe => {
                    self.force_key = true;
                    self.recovery_slot = None;
                }
                EncoderControl::InvalidateReferences { first, last } => {
                    let anchor = self
                        .anchors
                        .iter()
                        .enumerate()
                        .filter_map(|(slot, anchor)| anchor.map(|sequence| (sequence, slot)))
                        .filter(|(sequence, _)| *sequence < first)
                        .max();
                    if first > last
                        || self.tuning.ltr_slots == 0
                        || anchor.is_none()
                        || self.force_key
                    {
                        *decision = Decision::explained(
                            &self.logger,
                            Warning::new(
                                "AMF could not invalidate references for this frame range",
                                "No usable long-term reference precedes the loss",
                                "The host can request a keyframe for recovery.",
                            )
                            .for_operation("encoder.control", FailureAction::Degrade),
                        );
                        return Ok(ControlResult::Unsupported);
                    }
                    self.recovery_slot = anchor.map(|(_, slot)| slot);
                }
                EncoderControl::SetBitrate(bitrate) => {
                    if bitrate == 0 || bitrate > i64::MAX as u64 {
                        return Err(self.fail("The requested AMF payload bitrate is out of range"));
                    }
                    if !self.properties.bitrate(
                        self.component(),
                        &self.config,
                        &self.tuning,
                        bitrate,
                        &PropertyCall::Running(&self.runtime),
                    ) {
                        *decision = Decision::explained(
                            &self.logger,
                            Warning::new(
                                "AMF could not update the bitrate in place",
                                "The driver rejected a rate control property",
                                "The host can reopen the encoder with the requested bitrate.",
                            )
                            .for_operation("encoder.control", FailureAction::Degrade),
                        );
                        return Ok(ControlResult::Reopen);
                    }
                    self.config.bitrate_bps = bitrate;
                }
                EncoderControl::SetHdrMetadata(metadata) => {
                    if self.config.color.space != ColorSpace::Bt2020Pq {
                        return Err(self.fail("HDR metadata requires negotiated BT.2020 PQ output"));
                    }
                    self.hdr(metadata)?;
                    self.config.color.hdr = Some(metadata);
                }
                EncoderControl::SetRtxHdr(settings) => {
                    settings
                        .validate()
                        .map_err(|failure| report_failure(&self.logger, failure))?;
                    if let Some(InputConverter::Gpu { converter, .. }) = &mut self.converter {
                        return converter.set_rtx_hdr(settings, &self.logger, decision);
                    }
                    if settings.enabled {
                        *decision = warn_rtx_hdr_without_converter(&self.logger, "encoder.control");
                        return Ok(ControlResult::Unsupported);
                    }
                }
            }
            Ok(ControlResult::Applied)
        })();
        match result {
            Ok(status) if decision.disposition() == Disposition::Pending => {
                Ok(decision.fulfill(status))
            }
            Ok(status) => Ok(status),
            Err(error) => {
                if decision.disposition() != Disposition::Changed(FailureAction::FailOperation) {
                    *decision = Decision::with_explanation(failure_warning(&error));
                }
                Err(error)
            }
        }
    }

    fn drain(&mut self) -> EncoderResult<DrainResult> {
        self.draining = true;
        self.pipeline.start_drain(Instant::now());
        if self.eof {
            return Ok(DrainResult::Complete);
        }
        let event = self.pump().take_ready();
        if let Some(unit) = self.settle_output(event)? {
            return Ok(DrainResult::Output(unit));
        }
        if self.queued.is_some() {
            return Ok(self
                .poll()?
                .map_or(DrainResult::Pending, DrainResult::Output));
        }
        if !self.drain_started {
            // Arm before the native transition. A concurrent query may see
            // the drain's EOF before Drain itself returns to this thread.
            self.pump().start_drain();
            let component = self.component();
            let status = self
                .runtime
                .observe(|| unsafe { (component.table().drain)(component.raw()) });
            match status {
                abi::OK | abi::EOF => {
                    self.drain_started = true;
                }
                abi::INPUT_FULL | abi::REPEAT if !self.pipeline.output_stalled(Instant::now()) => {
                    self.pump().request();
                }
                _ => return Err(self.fail("AMF failed to begin draining")),
            }
        }
        let event = self.pump().take_ready();
        let output = self.settle_output(event)?;
        Ok(output.map_or(
            if self.eof {
                DrainResult::Complete
            } else {
                DrainResult::Pending
            },
            DrainResult::Output,
        ))
    }

    fn cleanup(&mut self) -> CleanupResult {
        self.draining = true;
        self.runtime.mark_retiring();
        if let Some(mut pump) = self.output_pump.take() {
            pump.close();
        }
        if self.library.is_none() && self.initializing.is_none() {
            return Ok(());
        }
        let permit = match self
            .initializing
            .take()
            .map_or_else(|| self.runtime.retirement(), Ok)
        {
            Ok(permit) => permit,
            Err(failure) => {
                self.retain_driver(&failure);
                return Ok(());
            }
        };
        let context_status = match self.close_driver(&permit) {
            Ok(status) => status,
            Err(failure) => {
                self.retain_driver(&failure);
                return Ok(());
            }
        };
        self.reap_leases();
        if !self.leases.is_empty() {
            // A broken runtime did not return its AMF surface references after
            // termination. Keep their observers and source leases alive rather
            // than invalidating pointers a driver thread may still use.
            std::mem::forget(std::mem::take(&mut self.leases));
            std::mem::forget(self.library.take());
            // Retained driver ownership also counts for the concurrent-session
            // interlock when the host starts an independent replacement.
            std::mem::forget(self.active.take());
            return Err(CleanupFailure::new(
                "AMD AMF retained native surfaces after termination",
            ));
        }
        if let Err(failure) = amf_gate::release(&permit, &mut self.library) {
            self.retain_driver(&failure);
            return Ok(());
        }
        if !matches!(context_status, abi::OK | abi::NOT_INITIALIZED) {
            return Err(CleanupFailure::new(
                "The AMD AMF context did not acknowledge termination",
            ));
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            error.warn(
                &self.logger,
                "AMF cleanup did not finish",
                "The host continues retiring this encoder instance.",
            );
        }
    }
}
