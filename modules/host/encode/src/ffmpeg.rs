mod backend;
#[cfg(streaming_ffmpeg_cuda)]
mod cuda_input;
#[cfg(target_os = "macos")]
mod cv;
mod ffi;
#[cfg(all(feature = "updates", target_os = "linux"))]
pub(crate) use ffi::pinned_version;
mod hdr;
mod headers;
mod input;
#[cfg(target_os = "windows")]
pub(crate) use ffi::windows_probe_decodes;
#[cfg(target_os = "linux")]
mod probe_linux;
#[cfg(all(target_os = "linux", streaming_ffmpeg_vaapi_dma))]
mod vaapi_device;

use crate::FfmpegProvider;
#[cfg(target_os = "windows")]
use crate::amf_gate::{self, Route};
use backend::{Backend, invalid, unsupported};
use ffi::{NativeEncoder, State};
use input::Pixels;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use streaming_host_sdk::encoder::{
    AccessUnit, BitDepth, Codec, ColorInfo, ColorSpace, ControlResult, CpuFrame, DrainResult,
    EncoderCandidate, EncoderConfig, EncoderControl, EncoderError, EncoderErrorKind, EncoderFrame,
    EncoderProvider, EncoderResult, EncoderSession, FrameKind, HdrMetadata, PixelFormat,
    RtxHdrSettings, SubmitResult,
};
use streaming_host_sdk::lifecycle::{CleanupResult, ProviderContext};
use streaming_host_sdk::logging::{FailureAction, Logger, Warning};
use streaming_host_sdk::outcome::{Decision, Disposition};

const MAX_IN_FLIGHT: usize = 128;
const RTX_HDR_SOURCE_REQUIREMENT: &str =
    "Preserve HDR output through a qualified SDR-to-HDR conversion";

fn check_probe_deadline(context: &ProviderContext, deadline: Instant) -> EncoderResult<()> {
    if Instant::now() >= deadline || context.cancellation().is_cancelled() {
        return Err(EncoderError::new(
            EncoderErrorKind::Interrupted,
            "The exact encoder probe was cancelled or exceeded its deadline",
        ));
    }
    Ok(())
}

/// A completed drain without qualifying output is conclusive. An interrupted
/// wait, including cancellation during the last native call, is inconclusive.
fn drain_probe(
    context: &ProviderContext,
    deadline: Instant,
    mut poll: impl FnMut() -> EncoderResult<State<()>>,
) -> EncoderResult<bool> {
    loop {
        check_probe_deadline(context, deadline)?;
        let state = poll();
        check_probe_deadline(context, deadline)?;
        match state? {
            State::Ready(()) => return Ok(true),
            State::End => return Ok(false),
            State::Busy => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}

fn output_due_state(pending: usize, lookahead: usize, draining: bool, deferred: bool) -> bool {
    draining || deferred || pending > lookahead
}

#[cfg(target_os = "windows")]
struct WindowsRgb {
    converter: crate::d3d11::convert::Converter,
    first: Option<crate::d3d11::convert::Output>,
}

#[cfg(target_os = "windows")]
struct GpuSubmission {
    texture: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    sequence: u64,
    timestamp_ns: u64,
    pts: i64,
    keyframe: bool,
    hdr: PictureHdr,
}

#[derive(Clone, Copy, Default)]
struct PictureHdr {
    metadata: Option<HdrMetadata>,
    synthesized: bool,
}

struct PendingFrame {
    sequence: u64,
    timestamp_ns: u64,
    synthesized_hdr: Option<HdrMetadata>,
}

impl FfmpegProvider {
    fn includes_backend(&self, backend: Backend) -> bool {
        backend.ids().any(|id| self.includes(id))
    }

    fn backend(&self, candidate: &str) -> EncoderResult<Backend> {
        Backend::platform()
            .find(|backend| {
                self.includes_backend(*backend) && backend.ids().any(|id| id == candidate)
            })
            .ok_or_else(|| unsupported("This encoder family is unavailable on the platform"))
    }
}

impl EncoderProvider for FfmpegProvider {
    fn enumerate(&self) -> EncoderResult<Vec<EncoderCandidate>> {
        Ok(Backend::platform()
            .filter(|backend| self.includes_backend(*backend))
            .filter_map(|backend| {
                let codecs = [Codec::H264, Codec::Hevc, Codec::Av1]
                    .into_iter()
                    .filter(|&codec| backend.codec(codec).is_some_and(ffi::has))
                    .collect::<Vec<_>>();
                (!codecs.is_empty()).then(|| EncoderCandidate {
                    id: backend.id().into(),
                    name: backend.name().into(),
                    hardware: backend != Backend::Software,
                    codecs,
                    inputs: backend.inputs(),
                })
            })
            .collect())
    }

    fn probe(
        &self,
        candidate: &str,
        config: &EncoderConfig,
        context: &ProviderContext,
    ) -> EncoderResult<()> {
        self.backend(candidate)
            .and_then(|backend| Session::open(backend, config, context))
            .and_then(|mut encoder| {
                let result = encoder.probe(context);
                context.defer_cleanup(move || encoder.cleanup());
                result
            })
            .inspect_err(|error| {
                error.warn(
                    context.logger(),
                    "encoder.probe",
                    "FFmpeg encoder probe failed",
                    "The host can assess another backend for the negotiated format.",
                )
            })
    }

    fn open(
        &self,
        candidate: &str,
        config: &EncoderConfig,
        context: &ProviderContext,
    ) -> EncoderResult<Box<dyn EncoderSession>> {
        streaming_host_priority::raise_current_thread();
        self.backend(candidate)
            .and_then(|backend| Session::open(backend, config, context))
            .map(|session| Box::new(session) as Box<dyn EncoderSession>)
            .inspect_err(|error| {
                error.warn(
                    context.logger(),
                    "encoder.open",
                    "FFmpeg encoder could not start",
                    "The host can assess another backend for the negotiated format.",
                )
            })
    }
}

struct Session {
    backend: Backend,
    config: EncoderConfig,
    regions: FrameRegions,
    logger: Logger,
    #[cfg(target_os = "linux")]
    acquire_fences: crate::linux_frame::AcquireFenceReadiness,
    #[cfg(target_os = "linux")]
    sdr_plan: Option<streaming_host_sdk::session::ColorMatrix>,
    #[cfg(target_os = "linux")]
    planar_bypass: Option<Decision>,
    #[cfg(streaming_ffmpeg_cuda)]
    legacy_cuda: Option<cuda_input::LegacyCuda>,
    native: Option<NativeEncoder>,
    #[cfg(target_os = "linux")]
    importer: Option<crate::linux_frame::FrameReader>,
    #[cfg(target_os = "linux")]
    gpu_readback_fallback: Option<Decision>,
    #[cfg(target_os = "linux")]
    dma_fallback: Option<Decision>,
    #[cfg(target_os = "windows")]
    readback: Option<crate::d3d11::readback::Readback>,
    #[cfg(target_os = "windows")]
    windows_rgb: Option<WindowsRgb>,
    #[cfg(target_os = "windows")]
    windows_video_copy: bool,
    #[cfg(target_os = "windows")]
    windows_staging: Option<Decision>,
    #[cfg(target_os = "windows")]
    deferred_input: Option<GpuSubmission>,
    #[cfg(target_os = "windows")]
    av1_geometry_verified: bool,
    next_pts: i64,
    headers: Option<headers::Correction>,
    pending: BTreeMap<i64, PendingFrame>,
    #[cfg(target_os = "macos")]
    cv_leases: BTreeMap<i64, ffi::CvLease>,
    force_key: bool,
    output_lookahead: usize,
    hdr: Option<HdrMetadata>,
    #[cfg(any(streaming_ffmpeg_cuda, target_os = "windows"))]
    synthesized_hdr: crate::rtx_hdr_metadata::SynthesizedHdr,
    #[cfg(any(streaming_ffmpeg_cuda, target_os = "windows"))]
    last_picture_hdr: PictureHdr,
    rtx_hdr_requested: bool,
    rtx_hdr_warning_seen: bool,
    draining: bool,
    flush_sent: bool,
}

#[derive(Default)]
struct FrameRegions {
    sequence: u64,
    pending: Vec<[i32; 5]>,
    installed: bool,
    warned: bool,
}

impl FrameRegions {
    fn apply(
        &mut self,
        native: &mut NativeEncoder,
        config: &EncoderConfig,
        frame: &CpuFrame,
        log: &Logger,
    ) -> EncoderResult<()> {
        // Coordinates are in negotiated output pixels. A scaled or padded
        // source cannot safely inherit a region from another input layout.
        if self.sequence != frame.sequence
            || frame.width != config.width
            || frame.height != config.height
        {
            self.pending.clear();
        }
        if self.pending.is_empty() && !self.installed {
            return Ok(());
        }
        let update = native.set_regions(&self.pending);
        if self.installed && self.pending.is_empty() {
            // A previously applied setting must be cleared before another
            // picture is accepted. No stale hint may survive withdrawal.
            update?;
            self.installed = false;
            return Ok(());
        }
        self.pending.clear();
        self.installed = update.is_ok();
        if let Err(error) = update
            && !self.warned
        {
            self.warned = true;
            error.warn_action(
                log,
                "encoder.regions",
                FailureAction::Degrade,
                "Frame regions unavailable",
                "The encoder keeps the original quality settings.",
            );
        }
        Ok(())
    }
}

impl Session {
    fn open(
        backend: Backend,
        config: &EncoderConfig,
        context: &ProviderContext,
    ) -> EncoderResult<Self> {
        config.validate()?;
        let headers = headers::Correction::for_session(config)?;
        let rtx_hdr = RtxHdrSettings::from_tuning(&config.tuning)?;
        let rtx_hdr_requested = rtx_hdr.enabled;
        if config.color.space == ColorSpace::Bt2020Pq && config.bit_depth != BitDepth::Ten {
            return Err(unsupported("HDR output requires a ten-bit encoder"));
        }
        if config.chroma == streaming_host_sdk::encoder::Chroma::Yuv420
            && (!config.width.is_multiple_of(2) || !config.height.is_multiple_of(2))
        {
            return Err(unsupported(
                "The selected output chroma requires even dimensions",
            ));
        }
        if config.width > 16384
            || config.height > 16384
            || u64::from(config.width) * u64::from(config.height) > 64 * 1024 * 1024
        {
            return Err(invalid(
                "The requested output geometry exceeds the encoder allocation limit",
            ));
        }
        #[cfg(target_os = "windows")]
        let (readback, amd) = {
            use crate::d3d11::readback::Readback;

            if backend == Backend::Amd {
                let amf_gate::Startup {
                    selected,
                    runtime,
                    permit,
                } = amf_gate::startup(config.adapter.as_deref(), Route::Ffmpeg, context)?;
                let opened = amf_gate::start_call(&permit, || selected.open())?;
                if let Err(error) = amf_gate::ensure_eligible(&permit) {
                    if let Ok(resources) = opened {
                        std::mem::forget(resources);
                        runtime.warn_retained(&error);
                    }
                    return Err(error);
                }
                amf_gate::check_startup(&permit)?;
                let (device, immediate) = opened.map_err(|_| {
                    EncoderError::new(
                        EncoderErrorKind::Unavailable,
                        "The selected AMD DXGI adapter could not create a D3D11 video device",
                    )
                })?;
                (
                    Some(Readback::with_device(device, immediate)),
                    Some((runtime, permit)),
                )
            } else {
                let vendor = if backend == Backend::QuickSync {
                    0x8086
                } else {
                    0
                };
                let readback = (backend != Backend::Software
                    || matches!(config.input, FrameKind::Native(_)))
                .then(|| Readback::open(config.adapter.as_deref(), vendor))
                .transpose()?;
                (readback, None)
            }
        };
        #[cfg(target_os = "windows")]
        let mut windows_staging = None;
        #[cfg(target_os = "windows")]
        let mut windows_rgb = Self::prepare_windows_rgb(
            backend,
            config,
            context.logger(),
            &readback,
            &mut windows_staging,
        )?;
        let effective_config = backend.effective_config(config, context.logger())?;
        let output_lookahead = backend.output_lookahead(&effective_config);
        let open = |retry| {
            let settings = backend.setup(&effective_config, retry)?;
            #[cfg(target_os = "android")]
            if backend == Backend::MediaCodec {
                // libbinder aborts if it cannot open its driver. Reject
                // isolated Android userspaces before entering the NDK.
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open("/dev/binder")
                    .map_err(|_| {
                        EncoderError::new(
                            EncoderErrorKind::Unavailable,
                            "Android MediaCodec requires access to the Binder driver",
                        )
                    })?;
            }
            #[cfg(target_os = "windows")]
            let settings = ffi::Settings {
                d3d11_device: readback.as_ref().map_or(
                    std::ptr::null_mut(),
                    crate::d3d11::readback::Readback::device,
                ),
                ..settings
            };
            NativeEncoder::open(
                &settings,
                config,
                context,
                #[cfg(target_os = "windows")]
                amd.as_ref().map(|(_, permit)| permit),
            )
        };
        let native = match open(false) {
            Ok(native) => native,
            Err(error) if backend.can_retry(config) && !context.cancellation().is_cancelled() => {
                #[cfg(target_os = "windows")]
                if let Some((_, permit)) = &amd {
                    amf_gate::check_startup(permit)?;
                }
                error.warn(
                    context.logger(),
                    "encoder.open",
                    "FFmpeg backend needs compatibility options",
                    "The backend will retry once with its compatible driver settings.",
                );
                open(true)?
            }
            Err(error) => return Err(error),
        };
        #[cfg(target_os = "windows")]
        let mut native = native;
        #[cfg(target_os = "windows")]
        let windows_video_copy = {
            let qualification = (|| {
                native.bind_amd(amd)?;
                if let Some(output) = windows_rgb.as_ref().and_then(|route| route.first.as_ref())
                    && let Err(error) = native.qualify_d3d11(output.texture())
                {
                    let requires_gpu = config.color.space == ColorSpace::Bt2020Pq
                        || matches!(
                            config.input,
                            FrameKind::Native(
                                streaming_host_sdk::encoder::NativeFormat::D3d11Texture(
                                    PixelFormat::Rgba16Float
                                )
                            )
                        );
                    if requires_gpu {
                        return Err(
                            error.with_requirement("Preserve the negotiated D3D11 RGB conversion")
                        );
                    }
                    windows_staging = Some(Decision::explained(
                        context.logger(),
                        error.warning(
                            "encoder.open",
                            FailureAction::UseFallback,
                            "The FFmpeg encoder did not accept direct RGB conversion output",
                            "Compatible D3D11 input uses a staged copy.",
                        ),
                    ));
                    windows_rgb = None;
                }
                let direct_copy = Self::qualify_windows_video_copy(
                    backend,
                    config,
                    context.logger(),
                    &readback,
                    &mut native,
                    &mut windows_staging,
                );
                native.finish_amd_start()?;
                Ok(direct_copy)
            })();
            match qualification {
                Ok(direct_copy) => direct_copy,
                Err(error) => {
                    context.defer_cleanup(move || {
                        drop(native);
                        drop(readback);
                        drop(windows_rgb);
                        Ok(())
                    });
                    return Err(error);
                }
            }
        };
        Ok(Self {
            backend,
            config: EncoderConfig {
                adapter: effective_config.adapter,
                ..config.clone()
            },
            logger: context.logger().clone(),
            #[cfg(target_os = "linux")]
            acquire_fences: Default::default(),
            #[cfg(target_os = "linux")]
            sdr_plan: crate::linux_frame::sdr_plan(config),
            #[cfg(target_os = "linux")]
            planar_bypass: None,
            #[cfg(streaming_ffmpeg_cuda)]
            legacy_cuda: (backend == Backend::Nvenc && config.input == FrameKind::DmaBuf)
                .then(|| cuda_input::LegacyCuda::new(config, rtx_hdr)),
            native: Some(native),
            regions: FrameRegions::default(),
            #[cfg(target_os = "linux")]
            importer: None,
            #[cfg(target_os = "linux")]
            gpu_readback_fallback: None,
            #[cfg(target_os = "linux")]
            dma_fallback: None,
            #[cfg(target_os = "windows")]
            readback,
            #[cfg(target_os = "windows")]
            windows_rgb,
            #[cfg(target_os = "windows")]
            windows_video_copy,
            #[cfg(target_os = "windows")]
            windows_staging,
            #[cfg(target_os = "windows")]
            deferred_input: None,
            #[cfg(target_os = "windows")]
            av1_geometry_verified: false,
            next_pts: 0,
            headers,
            pending: BTreeMap::new(),
            #[cfg(target_os = "macos")]
            cv_leases: BTreeMap::new(),
            force_key: true,
            output_lookahead,
            hdr: config.color.hdr,
            #[cfg(any(streaming_ffmpeg_cuda, target_os = "windows"))]
            synthesized_hdr: crate::rtx_hdr_metadata::SynthesizedHdr::new(rtx_hdr),
            #[cfg(any(streaming_ffmpeg_cuda, target_os = "windows"))]
            last_picture_hdr: PictureHdr::default(),
            rtx_hdr_requested,
            rtx_hdr_warning_seen: false,
            draining: false,
            flush_sent: false,
        })
    }

    #[cfg(target_os = "windows")]
    fn prepare_windows_rgb(
        backend: Backend,
        config: &EncoderConfig,
        logger: &Logger,
        device: &Option<crate::d3d11::readback::Readback>,
        staging: &mut Option<Decision>,
    ) -> EncoderResult<Option<WindowsRgb>> {
        use crate::d3d11::convert::{Converter, is_rgb};
        use streaming_host_sdk::encoder::NativeFormat;

        let FrameKind::Native(NativeFormat::D3d11Texture(format)) = config.input else {
            return Ok(None);
        };
        if !matches!(
            backend,
            Backend::Amd | Backend::MediaFoundation | Backend::QuickSync
        ) || !is_rgb(format)
        {
            return Ok(None);
        }
        let Some(device) = device else {
            return Err(unsupported(
                "This FFmpeg route has no D3D11 conversion device",
            ));
        };
        let (device, context) = device.graphics();
        use streaming_host_sdk::encoder::Chroma;
        let route = match (config.chroma, config.bit_depth) {
            (Chroma::Yuv420, BitDepth::Eight) => {
                Converter::new(device, context, config, PixelFormat::Nv12)
            }
            (Chroma::Yuv420, BitDepth::Ten) => {
                Converter::new(device, context, config, PixelFormat::P010)
            }
            (Chroma::Yuv444, BitDepth::Eight) => {
                Converter::new(device, context, config, PixelFormat::I444)
            }
            (Chroma::Yuv444, BitDepth::Ten) => Converter::new_packed_y410(device, context, config),
        }
        .and_then(|converter| {
            let first = Some(converter.allocate_shader_readable_output()?);
            Ok(WindowsRgb { converter, first })
        });
        match route {
            Ok(route) => Ok(Some(route)),
            Err(error)
                if config.color.space != ColorSpace::Bt2020Pq
                    && format != PixelFormat::Rgba16Float =>
            {
                *staging = Some(Decision::explained(
                    logger,
                    error.warning(
                        "encoder.open",
                        FailureAction::UseFallback,
                        "Direct FFmpeg RGB conversion is unavailable",
                        "The encoder uses D3D11 readback for compatible input frames.",
                    ),
                ));
                Ok(None)
            }
            Err(error) => Err(error.with_requirement("Preserve Windows HDR RGB conversion")),
        }
    }

    #[cfg(target_os = "windows")]
    fn qualify_windows_video_copy(
        backend: Backend,
        config: &EncoderConfig,
        logger: &Logger,
        device: &Option<crate::d3d11::readback::Readback>,
        encoder: &mut NativeEncoder,
        staging: &mut Option<Decision>,
    ) -> bool {
        use streaming_host_sdk::encoder::NativeFormat;

        let output_format = match config.bit_depth {
            BitDepth::Eight => PixelFormat::Nv12,
            BitDepth::Ten => PixelFormat::P010,
        };
        if !matches!(
            backend,
            Backend::Amd | Backend::MediaFoundation | Backend::QuickSync
        ) || config.chroma != streaming_host_sdk::encoder::Chroma::Yuv420
            || config.input != FrameKind::Native(NativeFormat::D3d11Texture(output_format))
        {
            return false;
        }
        let result = device
            .as_ref()
            .ok_or_else(|| unsupported("This FFmpeg route has no D3D11 copy device"))
            .and_then(|device| {
                device.allocate_video_surface(config.width, config.height, output_format)
            })
            .and_then(|surface| encoder.qualify_d3d11(&surface));
        if let Err(error) = result {
            *staging = Some(Decision::explained(
                logger,
                error.warning(
                    "encoder.open",
                    FailureAction::UseFallback,
                    "The FFmpeg encoder did not accept a direct D3D11 video input",
                    "Compatible D3D11 input uses a staged copy.",
                ),
            ));
            return false;
        }
        true
    }

    fn native(&mut self) -> EncoderResult<&mut NativeEncoder> {
        self.native.as_mut().ok_or_else(|| {
            EncoderError::new(EncoderErrorKind::Interrupted, "The encoder was closed")
        })
    }

    fn probe(&mut self, context: &ProviderContext) -> EncoderResult<()> {
        #[cfg(target_os = "linux")]
        if self.config.input == FrameKind::DmaBuf {
            return self.probe_linux_dmabuf(context);
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if matches!(self.config.input, FrameKind::Native(_)) {
            return self.probe_native(context);
        }
        #[cfg(all(target_os = "freebsd", streaming_ffmpeg_dma))]
        if self.config.input == FrameKind::DmaBuf {
            let image = crate::dmabuf_probe::ProbeImage::new(
                backend::freebsd_render_node(&self.config)?,
                self.config.width,
                self.config.height,
                self.config.color,
                self.config.bit_depth,
            )?;
            return self.probe_input_frames(context, |sequence| {
                image.frame(sequence, sequence).map(EncoderFrame::DmaBuf)
            });
        }
        let input = match self.config.input {
            FrameKind::Cpu(format) => format,
            // A synthetic frame verifies the exact encoder output. Actual native
            // import requires the source lease and is checked on submission.
            _ if self.config.bit_depth == BitDepth::Eight => PixelFormat::Nv12,
            _ => PixelFormat::P010,
        };
        let color = self.config.color;
        let frame = input::probe_picture(self.config.width, self.config.height, input, color)?;
        let pixels = Pixels::from_cpu(&frame, color)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        let hdr = self.hdr;
        let mut accepted = 0;
        for _ in 0..16 {
            check_probe_deadline(context, deadline)?;
            match self
                .native()?
                .submit(&pixels, accepted, accepted == 0, hdr)?
            {
                State::Ready(()) => accepted += 1,
                State::Busy => (),
                State::End => break,
            }
            let output = self.probe_packet()?;
            check_probe_deadline(context, deadline)?;
            if matches!(output, State::Ready(())) {
                return Ok(());
            }
        }
        if accepted == 0 {
            return Err(EncoderError::new(
                EncoderErrorKind::Interrupted,
                "The encoder did not accept a qualification frame",
            ));
        }
        // MediaCodec can wait inside FFmpeg for end-of-stream. Poll the
        // live encoder instead, keeping cancellation and the probe deadline
        // effective even when a device never produces its first keyframe.
        let mut needs_flush = self.backend != Backend::MediaCodec;
        if drain_probe(context, deadline, || {
            if needs_flush {
                needs_flush = matches!(self.native()?.flush()?, State::Busy);
            }
            self.probe_packet()
        })? {
            return Ok(());
        }
        Err(EncoderError::new(
            EncoderErrorKind::Unavailable,
            "The encoder did not emit an independently decodable keyframe in the negotiated format",
        ))
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn probe_native(&mut self, context: &ProviderContext) -> EncoderResult<()> {
        let make_frame = self.probe_native_image()?;
        self.probe_input_frames(context, |sequence| {
            Ok(EncoderFrame::Native(make_frame(sequence)))
        })
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        all(target_os = "freebsd", streaming_ffmpeg_dma)
    ))]
    fn probe_input_frames(
        &mut self,
        context: &ProviderContext,
        mut make_frame: impl FnMut(u64) -> EncoderResult<EncoderFrame>,
    ) -> EncoderResult<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut busy = None;
        let mut accepted = false;
        for _ in 0..16 {
            check_probe_deadline(context, deadline)?;
            let frame = match busy.take() {
                Some(frame) => frame,
                None => make_frame(self.next_pts as u64)?,
            };
            match self.submit_frame(
                frame,
                cfg!(target_os = "linux") && self.backend != Backend::Software,
                &mut Decision::default(),
            )? {
                SubmitResult::Busy(frame) => busy = Some(frame),
                SubmitResult::Accepted => accepted = true,
            }
            if let State::Ready(unit) = self.next_output()?
                && self.qualify_native_output(&unit)?
            {
                return Ok(());
            }
        }
        if !accepted && busy.is_some() {
            return Err(EncoderError::new(
                EncoderErrorKind::Interrupted,
                "The native-input qualification frame could not be accepted",
            ));
        }
        drop(busy);
        if drain_probe(context, deadline, || {
            Ok(match self.drain_output()? {
                DrainResult::Output(unit) if self.qualify_native_output(&unit)? => State::Ready(()),
                DrainResult::Complete => State::End,
                _ => State::Busy,
            })
        })? {
            return Ok(());
        }
        Err(EncoderError::new(
            EncoderErrorKind::Unavailable,
            "FFmpeg did not decode its first native-input keyframe in the negotiated format",
        ))
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        all(target_os = "freebsd", streaming_ffmpeg_dma)
    ))]
    fn qualify_native_output(&mut self, unit: &AccessUnit) -> EncoderResult<bool> {
        if !unit.keyframe || unit.sequence != 0 || unit.timestamp_ns != 0 {
            return Ok(false);
        }
        #[cfg(target_os = "windows")]
        if matches!(self.config.codec, Codec::Hevc | Codec::Av1) {
            return if windows_probe_decodes(&self.config, &unit.bytes) {
                Ok(true)
            } else {
                Err(unsupported(
                    "The D3D11 keyframe did not decode with the negotiated profile, color, and HDR luminance",
                ))
            };
        }
        Ok(self.native()?.decodes(&unit.bytes))
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn probe_native_image(
        &self,
    ) -> EncoderResult<impl Fn(u64) -> streaming_host_sdk::encoder::NativeFrame + use<>> {
        use streaming_host_sdk::encoder::NativeFormat;

        let config = &self.config;
        let image = match config.input {
            #[cfg(target_os = "macos")]
            FrameKind::Native(NativeFormat::CvPixelBuffer(format)) => cv::ProbeImage::new(
                config.width,
                config.height,
                format,
                config.color,
                &self.logger,
            )?,
            #[cfg(target_os = "windows")]
            FrameKind::Native(NativeFormat::D3d11Texture(format)) => {
                let color = if crate::d3d11::convert::is_rgb(format) {
                    ffi::default_source()
                } else {
                    config.color
                };
                let frame = if crate::d3d11::probe::is_scrgb_hdr(config) {
                    crate::d3d11::probe::scrgb_pattern(config, 0, 0)?
                } else {
                    input::probe_picture(config.width, config.height, format, color)?
                };
                self.readback
                    .as_ref()
                    .ok_or_else(|| unsupported("The encoder has no D3D11 qualification device"))?
                    .probe_image(frame)?
            }
            _ => {
                return Err(unsupported(
                    "The native capture format has no qualification input",
                ));
            }
        };
        Ok(move |sequence| image.frame(sequence, sequence))
    }

    fn probe_packet(&mut self) -> EncoderResult<State<()>> {
        for _ in 0..16 {
            match self.read_packet()? {
                State::Ready(packet) if packet.keyframe && packet.pts == 0 => {
                    if self.native()?.decodes(&packet.bytes) {
                        return Ok(State::Ready(()));
                    }
                    return Err(EncoderError::new(
                        EncoderErrorKind::Unavailable,
                        "The encoder produced a keyframe that failed independent decoding",
                    ));
                }
                State::Ready(_) => (),
                State::Busy => return Ok(State::Busy),
                State::End => return Ok(State::End),
            }
        }
        Ok(State::Busy)
    }

    fn check_color(&self, color: ColorInfo) -> EncoderResult<()> {
        if (color.space == ColorSpace::Bt2020Pq)
            != (self.config.color.space == ColorSpace::Bt2020Pq)
        {
            if self.rtx_hdr_requested && self.config.color.space == ColorSpace::Bt2020Pq {
                return Err(unsupported(
                    "This FFmpeg route cannot apply RTX HDR to SDR capture input",
                )
                .with_requirement(RTX_HDR_SOURCE_REQUIREMENT));
            }
            return Err(unsupported(
                "The input transfer function needs conversion before encoding",
            )
            .with_requirement("Preserve the negotiated output transfer function"));
        }
        Ok(())
    }

    fn submit_cpu(&mut self, frame: &CpuFrame) -> EncoderResult<State<()>> {
        self.submit_cpu_with_hdr(frame, self.force_key, None)
    }

    fn submit_cpu_with_hdr(
        &mut self,
        frame: &CpuFrame,
        keyframe: bool,
        hdr: Option<HdrMetadata>,
    ) -> EncoderResult<State<()>> {
        let pixels = Pixels::from_cpu(frame, self.config.color)?;
        self.check_color(pixels.color)?;
        let pts = self.next_pts;
        let hdr = hdr.or(self.hdr).or(pixels.color.hdr);
        if let Some(native) = self.native.as_mut() {
            self.regions
                .apply(native, &self.config, frame, &self.logger)?;
        }
        self.native()?.submit(&pixels, pts, keyframe, hdr)
    }

    #[cfg(any(streaming_ffmpeg_cuda, target_os = "windows"))]
    fn picture_hdr(&mut self, source: Option<HdrMetadata>, sdr_to_pq: bool) -> PictureHdr {
        let synthesized = sdr_to_pq && self.rtx_hdr_requested;
        let metadata = if synthesized {
            Some(self.synthesized_hdr.metadata(Instant::now()))
        } else {
            self.hdr.or(source)
        };
        PictureHdr {
            metadata,
            synthesized,
        }
    }

    #[cfg(any(streaming_ffmpeg_cuda, target_os = "windows"))]
    fn request_picture_keyframe(&self, picture: PictureHdr) -> bool {
        self.force_key
            || ((picture.synthesized || self.last_picture_hdr.synthesized)
                && picture.metadata != self.last_picture_hdr.metadata
                && self.backend.can_request_keyframe(&self.config))
    }

    #[cfg(target_os = "linux")]
    fn read_dma_buf(
        &mut self,
        frame: &streaming_host_sdk::stream::dmabuf::DmaBufFrame,
        color: Option<ColorInfo>,
        decision: &mut Decision,
    ) -> EncoderResult<CpuFrame> {
        let apply_gamma = frame.gamma_lut.is_some();
        if !apply_gamma && self.gpu_readback_fallback.is_none() {
            match input::read_linear(frame, color, self.sdr_plan) {
                Ok(frame) => {
                    if self.sdr_plan.is_some()
                        && matches!(frame.format, PixelFormat::Nv12 | PixelFormat::P010)
                    {
                        let bypass = self.planar_bypass.get_or_insert_with(|| {
                            Decision::explained(
                                &self.logger,
                                unsupported("The input DMA-BUF contains YUV planes").warning(
                                    "encoder.submit",
                                    FailureAction::Degrade,
                                    "The SDR RGB frame effect requires packed RGB input",
                                    "The encoder preserves the original YUV samples.",
                                ),
                            )
                        });
                        if decision.disposition() == Disposition::Pending {
                            *decision = bypass.clone();
                        }
                    }
                    return Ok(frame);
                }
                Err(error) if error.kind() == EncoderErrorKind::Unsupported => {
                    self.gpu_readback_fallback = Some(Decision::explained(
                        &self.logger,
                        error.warning(
                            "encoder.submit",
                            FailureAction::UseFallback,
                            "Direct CPU readback is unavailable",
                            "The encoder imports this capture lease on the render device.",
                        ),
                    ));
                }
                Err(error) => return Err(error),
            }
        }
        self.ensure_dmabuf_reader()?;
        let importer = self.importer.as_mut().expect("importer created above");
        if apply_gamma {
            importer.read(frame, &self.config)
        } else {
            let pixels = importer.read_without_display_gamma(frame, &self.config)?;
            if decision.disposition() == Disposition::Pending
                && let Some(fallback) = &self.gpu_readback_fallback
            {
                *decision = fallback.clone();
            }
            Ok(pixels)
        }
    }

    #[cfg(target_os = "linux")]
    fn ensure_dmabuf_reader(&mut self) -> EncoderResult<()> {
        if self.importer.is_none() {
            let selected = self
                .config
                .adapter
                .as_deref()
                .filter(|adapter| !adapter.bytes().all(|byte| byte.is_ascii_digit()));
            let render_node = crate::linux_frame::render_node(selected)?;
            self.importer = Some(crate::linux_frame::FrameReader::open(
                &render_node,
                &self.logger,
            )?);
        }
        Ok(())
    }

    fn submit_frame(
        &mut self,
        frame: EncoderFrame,
        require_hardware_input: bool,
        decision: &mut Decision,
    ) -> EncoderResult<SubmitResult> {
        #[cfg(not(target_os = "linux"))]
        let _ = require_hardware_input;
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        let _ = decision;
        if self.draining || self.next_pts == i64::MAX {
            return Err(EncoderError::new(
                EncoderErrorKind::Interrupted,
                "The encoder session no longer accepts frames",
            ));
        }
        if self.pending.len() == MAX_IN_FLIGHT || self.native()?.has_deferred() {
            return Ok(SubmitResult::Busy(frame));
        }
        #[cfg(target_os = "windows")]
        if self.deferred_input.is_some() {
            return Ok(SubmitResult::Busy(frame));
        }
        frame.validate()?;
        if frame.kind() != self.config.input {
            return Err(invalid(
                "The input frame does not match the negotiated frame kind",
            ));
        }
        #[cfg(target_os = "linux")]
        if let EncoderFrame::DmaBuf(input) = &frame
            && !self.acquire_fences.ready(input, &self.logger, decision)
        {
            return Ok(SubmitResult::Busy(frame));
        }
        let sequence = frame.sequence();
        let timestamp = frame.timestamp_ns();
        #[cfg(any(
            target_os = "linux",
            target_os = "macos",
            all(target_os = "freebsd", streaming_ffmpeg_dma)
        ))]
        let hdr = frame.color();
        let (state, picture) = match frame {
            EncoderFrame::Cpu(ref cpu) => (self.submit_cpu(cpu)?, PictureHdr::default()),
            #[cfg(streaming_ffmpeg_cuda)]
            EncoderFrame::DmaBuf(ref dma_buf) if self.legacy_cuda.is_some() => {
                self.submit_legacy_cuda(dma_buf, hdr, require_hardware_input, decision)?
            }
            #[cfg(target_os = "linux")]
            EncoderFrame::DmaBuf(ref dma_buf) => (
                self.submit_dma_buf(
                    dma_buf,
                    hdr,
                    require_hardware_input,
                    decision,
                    Self::read_dma_buf,
                )?,
                PictureHdr::default(),
            ),
            #[cfg(all(target_os = "freebsd", streaming_ffmpeg_dma))]
            EncoderFrame::DmaBuf(ref dma_buf) => (
                self.submit_freebsd_dmabuf(dma_buf, hdr)?,
                PictureHdr::default(),
            ),
            #[cfg(all(target_os = "freebsd", not(streaming_ffmpeg_dma)))]
            EncoderFrame::DmaBuf(_) => {
                return Err(unsupported(
                    "The FreeBSD FFmpeg build lacks direct DMA-BUF intake",
                ));
            }
            #[cfg(target_os = "macos")]
            EncoderFrame::Native(native) if self.backend == Backend::VideoToolbox => {
                if let Some(color) = hdr {
                    self.check_color(color)?;
                }
                let pts = self.next_pts;
                let force_key = self.force_key;
                let metadata = self.hdr.or(hdr.and_then(|color| color.hdr));
                return match self.native()?.submit_cv(native, pts, force_key, metadata)? {
                    State::Ready(ffi::CvSubmission::Accepted(lease)) => {
                        self.cv_leases.insert(pts, lease);
                        Ok(self.accept(sequence, timestamp, PictureHdr::default()))
                    }
                    State::Ready(ffi::CvSubmission::Busy(frame)) => {
                        Ok(SubmitResult::Busy(EncoderFrame::Native(frame)))
                    }
                    State::Busy | State::End => Err(EncoderError::new(
                        EncoderErrorKind::Interrupted,
                        "VideoToolbox did not accept the capture lease",
                    )),
                };
            }
            #[cfg(target_os = "windows")]
            EncoderFrame::Native(ref native) => {
                if self.windows_rgb.is_some() {
                    let Some(submission) = self.convert_windows_rgb(native, decision)? else {
                        return Ok(SubmitResult::Busy(frame));
                    };
                    return self.submit_or_defer_windows_gpu(submission);
                }
                let readback = self
                    .readback
                    .as_mut()
                    .ok_or_else(|| unsupported("The encoder has no D3D11 readback device"))?;
                if self.windows_video_copy
                    && native.width == self.config.width
                    && native.height == self.config.height
                    && native.color.is_none_or(|color| {
                        color.space == self.config.color.space
                            && color.range == self.config.color.range
                    })
                {
                    let Some(texture) = readback.copy_video_surface(native, &self.logger)? else {
                        return Ok(SubmitResult::Busy(frame));
                    };
                    let submission = self.windows_gpu_submission(native, texture, false);
                    return self.submit_or_defer_windows_gpu(submission);
                }
                let Some(cpu) = readback.read(native, &self.logger)? else {
                    return Ok(SubmitResult::Busy(frame));
                };
                let state = self.submit_cpu(&cpu)?;
                if matches!(state, State::Ready(()))
                    && let Some(staging) = &self.windows_staging
                {
                    *decision = staging.clone();
                }
                (state, PictureHdr::default())
            }
            #[cfg(not(target_os = "windows"))]
            EncoderFrame::Native(_) => {
                return Err(unsupported(
                    "This backend cannot import the native capture resource",
                ));
            }
        };
        match state {
            State::Ready(()) => Ok(self.accept(sequence, timestamp, picture)),
            State::Busy => Ok(SubmitResult::Busy(frame)),
            State::End => Err(EncoderError::new(
                EncoderErrorKind::Interrupted,
                "FFmpeg has finished its output stream",
            )),
        }
    }

    #[cfg(target_os = "windows")]
    fn convert_windows_rgb(
        &mut self,
        frame: &streaming_host_sdk::encoder::NativeFrame,
        decision: &mut Decision,
    ) -> EncoderResult<Option<GpuSubmission>> {
        let route = self
            .windows_rgb
            .as_mut()
            .ok_or_else(|| unsupported("The FFmpeg D3D11 conversion route has no RGB processor"))?;
        let output = match route.first.take() {
            Some(output) => output,
            None => route.converter.allocate_shader_readable_output()?,
        };
        let Some(color) =
            route
                .converter
                .convert_with_color(frame, &output, &self.logger, decision)?
        else {
            route.first = Some(output);
            return Ok(None);
        };
        let synthesized = color == crate::d3d11::convert::ConvertedColor::SdrToPq;
        Ok(Some(self.windows_gpu_submission(
            frame,
            output.texture().clone(),
            synthesized,
        )))
    }

    #[cfg(target_os = "windows")]
    fn windows_gpu_submission(
        &mut self,
        frame: &streaming_host_sdk::encoder::NativeFrame,
        texture: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
        sdr_to_pq: bool,
    ) -> GpuSubmission {
        let hdr = self.picture_hdr(frame.color.and_then(|color| color.hdr), sdr_to_pq);
        GpuSubmission {
            texture,
            sequence: frame.sequence,
            timestamp_ns: frame.timestamp_ns,
            pts: self.next_pts,
            keyframe: self.request_picture_keyframe(hdr),
            hdr,
        }
    }

    #[cfg(target_os = "windows")]
    fn set_windows_rtx_hdr(
        &mut self,
        settings: RtxHdrSettings,
        decision: &mut Decision,
    ) -> EncoderResult<ControlResult> {
        let route = self
            .windows_rgb
            .as_mut()
            .ok_or_else(|| unsupported("The FFmpeg route has no Direct3D RGB conversion stage"))?;
        let result = route
            .converter
            .set_rtx_hdr(settings, &self.logger, decision)?;
        if result == ControlResult::Applied {
            self.synthesized_hdr.update(settings, Instant::now());
            self.rtx_hdr_requested = settings.enabled;
            self.rtx_hdr_warning_seen = false;
        }
        Ok(result)
    }

    #[cfg(target_os = "windows")]
    fn submit_windows_gpu(&mut self, frame: &GpuSubmission) -> EncoderResult<State<()>> {
        self.native()?.submit_d3d11(
            &frame.texture,
            frame.pts,
            frame.keyframe,
            frame.hdr.metadata,
        )
    }

    #[cfg(target_os = "windows")]
    fn submit_or_defer_windows_gpu(
        &mut self,
        submission: GpuSubmission,
    ) -> EncoderResult<SubmitResult> {
        match self.submit_windows_gpu(&submission)? {
            state @ (State::Ready(()) | State::Busy) => {
                let accepted =
                    self.accept(submission.sequence, submission.timestamp_ns, submission.hdr);
                if matches!(state, State::Busy) {
                    self.deferred_input = Some(submission);
                }
                Ok(accepted)
            }
            State::End => Err(EncoderError::new(
                EncoderErrorKind::Interrupted,
                "FFmpeg finished before accepting the D3D11 frame",
            )),
        }
    }

    fn accept(&mut self, sequence: u64, timestamp_ns: u64, hdr: PictureHdr) -> SubmitResult {
        self.pending.insert(
            self.next_pts,
            PendingFrame {
                sequence,
                timestamp_ns,
                synthesized_hdr: hdr.metadata.filter(|_| hdr.synthesized),
            },
        );
        #[cfg(any(streaming_ffmpeg_cuda, target_os = "windows"))]
        {
            self.last_picture_hdr = hdr;
        }
        self.next_pts += 1;
        self.force_key = false;
        SubmitResult::Accepted
    }

    #[cfg(all(target_os = "freebsd", streaming_ffmpeg_dma))]
    fn submit_freebsd_dmabuf(
        &mut self,
        frame: &streaming_host_sdk::stream::dmabuf::DmaBufFrame,
        source: Option<ColorInfo>,
    ) -> EncoderResult<State<()>> {
        let fourcc = frame.fourcc.to_le_bytes();
        let packed_rgb10 = matches!(&fourcc, b"XR30" | b"AR30" | b"XB30" | b"AB30");
        let packed_rgb8 = matches!(&fourcc, b"XR24" | b"AR24" | b"XB24" | b"AB24");
        if frame.planes.len() != 1 || frame.modifier != 0 || !(packed_rgb8 || packed_rgb10) {
            return Err(unsupported(
                "FreeBSD DMA-BUF input requires single-plane linear packed RGB",
            )
            .with_requirement("Import the leased capture pixels on the selected render device"));
        }
        if frame.gamma_lut.is_some() {
            return Err(unsupported(
                "The FreeBSD DMA-BUF converter cannot apply a source gamma table",
            )
            .with_requirement("Preserve the supplied capture calibration"));
        }
        if self.config.color.space == ColorSpace::Bt2020Pq && !packed_rgb10 {
            return Err(
                unsupported("FreeBSD DMA-BUF PQ input requires packed 10-bit RGB")
                    .with_requirement("Preserve the negotiated HDR source precision"),
            );
        }
        self.check_color(source.unwrap_or_else(ffi::default_source))?;
        let metadata = ffi::DmaMetadata {
            source,
            output: self.config.color,
            pts: self.next_pts,
            keyframe: self.force_key,
            hdr: self.hdr.or(source.and_then(|color| color.hdr)),
        };
        let logger = self.logger.clone();
        match self.native()?.submit_dmabuf(frame, metadata, &logger)? {
            ffi::DmaSubmission::Converted(state) => Ok(state),
            ffi::DmaSubmission::Incompatible => Err(unsupported(
                "The selected FreeBSD encoder could not import this DMA-BUF layout",
            )
            .with_requirement("Import the leased capture pixels on the selected render device")),
        }
    }

    #[cfg(target_os = "linux")]
    fn submit_dma_buf(
        &mut self,
        frame: &streaming_host_sdk::stream::dmabuf::DmaBufFrame,
        source: Option<ColorInfo>,
        require_hardware_input: bool,
        decision: &mut Decision,
        read_capture: fn(
            &mut Self,
            &streaming_host_sdk::stream::dmabuf::DmaBufFrame,
            Option<ColorInfo>,
            &mut Decision,
        ) -> EncoderResult<CpuFrame>,
    ) -> EncoderResult<State<()>> {
        let direct = (self.backend == Backend::Vaapi && cfg!(streaming_ffmpeg_vaapi_dma))
            || (self.backend == Backend::Vulkan && cfg!(streaming_ffmpeg_vulkan_dma));
        if self.backend == Backend::Vulkan && frame.gamma_lut.is_some() {
            if require_hardware_input {
                return Err(unsupported(
                    "The Vulkan DMA-BUF processor cannot apply the captured CRTC gamma table",
                )
                .with_requirement("Preserve the supplied capture calibration"));
            }
            self.warn_dma_fallback(
                &unsupported(
                    "The Vulkan DMA-BUF processor cannot apply the captured CRTC gamma table",
                ),
                decision,
            );
            let owned = read_capture(self, frame, source, decision)?;
            return self.submit_cpu(&owned);
        }
        if require_hardware_input && !direct {
            return Err(unsupported(
                "This FFmpeg build lacks a direct DMA-BUF input route for the selected encoder",
            ));
        }
        if self.backend == Backend::Nvenc {
            self.warn_dma_fallback(
                &unsupported("The FFmpeg build lacks CUDA hardware-frame conversion support"),
                decision,
            );
        }
        if self.backend == Backend::Vaapi && frame.gamma_lut.is_some() {
            #[cfg(streaming_ffmpeg_vaapi_dma)]
            if let Some(state) =
                self.submit_calibrated_vaapi(frame, source, require_hardware_input, decision)?
            {
                self.dma_fallback = None;
                return Ok(state);
            }
            if require_hardware_input {
                return Err(unsupported(
                    "The VA-API direct processor could not apply the DMA-BUF gamma table",
                ));
            }
            if decision.disposition() == Disposition::Pending {
                self.warn_dma_fallback(
                    &unsupported(
                        "The VA-API direct processor cannot apply the captured CRTC gamma table",
                    ),
                    decision,
                );
            }
            let owned = read_capture(self, frame, source, decision)?;
            return self.submit_cpu(&owned);
        }
        #[cfg(streaming_ffmpeg_dma)]
        if direct {
            if let Some(source) = source {
                self.check_color(source)?;
            }
            let metadata = ffi::DmaMetadata {
                source,
                output: self.config.color,
                pts: self.next_pts,
                keyframe: self.force_key,
                hdr: self.hdr.or(source.and_then(|color| color.hdr)),
            };
            let logger = self.logger.clone();
            match self.native()?.submit_dmabuf(frame, metadata, &logger)? {
                ffi::DmaSubmission::Converted(state) => {
                    self.dma_fallback = None;
                    return Ok(state);
                }
                ffi::DmaSubmission::Incompatible if require_hardware_input => {
                    return Err(unsupported("The selected FFmpeg hardware encoder could not import the qualification DMA-BUF")
                        .with_requirement("Import the capture lease on the selected GPU"));
                }
                ffi::DmaSubmission::Incompatible => self.warn_dma_fallback(
                    &unsupported("The driver cannot process this DMA-BUF on the encoder device"),
                    decision,
                ),
            }
        }
        if !direct && matches!(self.backend, Backend::Vaapi | Backend::Vulkan) {
            self.warn_dma_fallback(
                &unsupported("The FFmpeg build lacks the native DMA-BUF processing interface"),
                decision,
            );
        }
        let owned = read_capture(self, frame, source, decision)?;
        self.submit_cpu(&owned)
    }

    #[cfg(all(target_os = "linux", streaming_ffmpeg_vaapi_dma))]
    fn submit_calibrated_vaapi(
        &mut self,
        frame: &streaming_host_sdk::stream::dmabuf::DmaBufFrame,
        source: Option<ColorInfo>,
        require_hardware_input: bool,
        decision: &mut Decision,
    ) -> EncoderResult<Option<State<()>>> {
        self.check_color(source.unwrap_or_else(ffi::default_source))?;
        let Some(output) = self.native()?.prepare_vaapi_lut()? else {
            return Ok(None);
        };
        let rendered = (|| {
            if self.importer.is_none() {
                let node = crate::linux_frame::render_node(self.config.adapter.as_deref())?;
                self.importer = Some(crate::linux_frame::FrameReader::open(&node, &self.logger)?);
            }
            self.importer
                .as_mut()
                .expect("the selected EGL reader is open")
                .render_vaapi_gamma(frame, &output.0, &self.config)
        })();
        if let Err(error) = rendered {
            if require_hardware_input {
                return Err(error.with_requirement("Preserve the supplied capture calibration"));
            }
            self.warn_dma_fallback(&error, decision);
            return Ok(None);
        }
        let metadata = ffi::DmaMetadata {
            source,
            output: self.config.color,
            pts: self.next_pts,
            keyframe: self.force_key,
            hdr: self.hdr.or(source.and_then(|color| color.hdr)),
        };
        self.native()?.submit_vaapi_lut(metadata).map(Some)
    }

    #[cfg(target_os = "linux")]
    fn warn_dma_fallback(&mut self, error: &EncoderError, decision: &mut Decision) {
        let warning = error.warning(
            "encoder.submit",
            FailureAction::UseFallback,
            "Direct GPU DMA-BUF processing is unavailable",
            "The encoder uses the compatible staged capture path.",
        );
        if self.dma_fallback.as_ref().and_then(Decision::explanation) != Some(&warning) {
            self.dma_fallback = Some(Decision::explained(&self.logger, warning));
        }
        *decision = self.dma_fallback.as_ref().unwrap().clone();
    }

    fn read_output(&mut self) -> EncoderResult<State<AccessUnit>> {
        match self.read_packet()? {
            State::Ready(packet) => {
                #[cfg(target_os = "macos")]
                self.cv_leases.remove(&packet.pts);
                let accepted = self.pending.remove(&packet.pts).ok_or_else(|| {
                    EncoderError::new(
                        EncoderErrorKind::Failed,
                        "FFmpeg returned an access unit without its source timestamp",
                    )
                })?;
                #[cfg(target_os = "windows")]
                if self.backend == Backend::Amd && self.config.codec == Codec::Av1 {
                    crate::bitstream::verify_raw_av1_geometry(
                        &mut self.av1_geometry_verified,
                        packet.keyframe,
                        &packet.bytes,
                        (self.config.width, self.config.height),
                    )?;
                }
                Ok(State::Ready(AccessUnit {
                    bytes: packet.bytes,
                    sequence: accepted.sequence,
                    timestamp_ns: accepted.timestamp_ns,
                    keyframe: packet.keyframe,
                    after_reference_invalidation: false,
                    pyrowave: None,
                }))
            }
            State::Busy => Ok(State::Busy),
            State::End => Ok(State::End),
        }
    }

    fn read_packet(&mut self) -> EncoderResult<State<ffi::Packet>> {
        let mut packet = self.native()?.poll()?;
        if let State::Ready(packet) = &mut packet {
            if let Some(headers) = &mut self.headers {
                headers.correct(&mut packet.bytes)?;
            }
            if packet.keyframe
                && let Some(metadata) = self
                    .pending
                    .get(&packet.pts)
                    .and_then(|frame| frame.synthesized_hdr)
            {
                hdr::insert(self.config.codec, &mut packet.bytes, metadata)?;
            }
        }
        Ok(packet)
    }

    fn next_output(&mut self) -> EncoderResult<State<AccessUnit>> {
        let output = self.read_output()?;
        #[cfg(target_os = "windows")]
        if matches!(output, State::Busy)
            && let Some(frame) = self.deferred_input.take()
        {
            match self.submit_windows_gpu(&frame)? {
                State::Ready(()) => return self.read_output(),
                State::Busy => self.deferred_input = Some(frame),
                State::End => {
                    return Err(EncoderError::new(
                        EncoderErrorKind::Interrupted,
                        "FFmpeg reached end of stream before accepting its staged input",
                    ));
                }
            }
        }
        Ok(output)
    }

    fn drain_output(&mut self) -> EncoderResult<DrainResult> {
        self.draining = true;
        #[cfg(target_os = "windows")]
        if self.deferred_input.is_some() {
            return match self.next_output()? {
                State::Ready(frame) => Ok(DrainResult::Output(frame)),
                _ => Ok(DrainResult::Pending),
            };
        }
        if self.backend == Backend::MediaCodec {
            // FFmpeg can block inside the MediaCodec EOS wait. Poll the live
            // no-B-frame encoder until every accepted picture is accounted
            // for, so a stalled device stays subject to the host deadline.
            if self.pending.is_empty() {
                return Ok(DrainResult::Complete);
            }
        } else if !self.flush_sent {
            self.flush_sent = !matches!(self.native()?.flush()?, State::Busy);
        }
        match self.next_output()? {
            State::Ready(frame) => Ok(DrainResult::Output(frame)),
            State::Busy => Ok(DrainResult::Pending),
            State::End if self.pending.is_empty() => Ok(DrainResult::Complete),
            State::End => Err(EncoderError::new(
                EncoderErrorKind::Failed,
                "FFmpeg finished draining before producing every accepted frame",
            )),
        }
    }
}

impl EncoderSession for Session {
    fn set_regions(
        &mut self,
        sequence: u64,
        regions: &[streaming_host_sdk::participation::Region],
    ) {
        self.regions.sequence = sequence;
        self.regions.pending.clear();
        if self.backend != Backend::Software
            || self.config.codec != Codec::H264
            || self.config.bit_depth != BitDepth::Eight
            || !matches!(self.config.input, FrameKind::Cpu(_))
        {
            return;
        }
        for region in regions.iter().take(16) {
            if region.qp_delta != 0 && region.fits(self.config.width, self.config.height) {
                self.regions.pending.push([
                    region.x as i32,
                    region.y as i32,
                    (region.x + region.width) as i32,
                    (region.y + region.height) as i32,
                    region.qp_delta.into(),
                ]);
            }
        }
    }

    fn submit_reported(
        &mut self,
        frame: EncoderFrame,
        decision: &mut Decision,
    ) -> EncoderResult<SubmitResult> {
        match self.submit_frame(frame, false, decision) {
            Ok(status) if decision.disposition() == Disposition::Pending => {
                Ok(decision.fulfill(status))
            }
            Ok(status) => Ok(status),
            Err(error) => {
                let hdr_unavailable = error.requirement() == Some(RTX_HDR_SOURCE_REQUIREMENT);
                let (warning, effect) = if hdr_unavailable {
                    (
                        "RTX HDR conversion is unavailable on this encoder route",
                        "The host can use an HDR capture source or an encoder that can perform the conversion.",
                    )
                } else {
                    (
                        "FFmpeg could not encode the input frame",
                        "The host can assess another encoder for subsequent frames.",
                    )
                };
                let warning = error.warning(
                    "encoder.submit",
                    FailureAction::FailOperation,
                    warning,
                    effect,
                );
                *decision = if hdr_unavailable && self.rtx_hdr_warning_seen {
                    Decision::with_explanation(warning)
                } else {
                    self.rtx_hdr_warning_seen |= hdr_unavailable;
                    Decision::explained(&self.logger, warning)
                };
                Err(error)
            }
        }
    }

    fn poll(&mut self) -> EncoderResult<Option<AccessUnit>> {
        self.next_output()
            .map(|state| match state {
                State::Ready(frame) => Some(frame),
                _ => None,
            })
            .inspect_err(|error| {
                error.warn(
                    &self.logger,
                    "encoder.poll",
                    "FFmpeg could not return encoded video",
                    "The host can assess another encoder for subsequent frames.",
                )
            })
    }

    fn output_due(&mut self) -> EncoderResult<bool> {
        let deferred = self
            .native
            .as_ref()
            .is_some_and(NativeEncoder::has_deferred);
        #[cfg(target_os = "windows")]
        let deferred = deferred || self.deferred_input.is_some();
        Ok(output_due_state(
            self.pending.len(),
            self.output_lookahead,
            self.draining,
            deferred,
        ))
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
            #[cfg(streaming_ffmpeg_cuda)]
            if let EncoderControl::SetRtxHdr(settings) = control
                && self.apply_legacy_cuda_rtx_hdr(settings)?
            {
                return Ok(ControlResult::Applied);
            }
            let (status, warning) = match control {
                EncoderControl::RequestKeyframe | EncoderControl::InvalidateReferences { .. }
                    if self.backend == Backend::MediaCodec =>
                {
                    // The FFmpeg byte-buffer route ignores AVFrame's I-frame hint.
                    (
                        ControlResult::Reopen,
                        Some(Warning::new(
                            "MediaCodec needs a new session for an immediate keyframe",
                            "The FFmpeg MediaCodec adapter cannot force the next picture to refresh",
                            "The host can reopen the encoder or wait for the periodic keyframe.",
                        ).for_operation("encoder.control", FailureAction::Degrade)),
                    )
                }
                EncoderControl::RequestKeyframe if self.backend.can_request_keyframe(&self.config) => {
                    self.force_key = true;
                    (ControlResult::Applied, None)
                }
                EncoderControl::SetHdrMetadata(metadata)
                    if self.config.color.space == ColorSpace::Bt2020Pq =>
                {
                    self.hdr = Some(metadata);
                    (ControlResult::Applied, None)
                }
                #[cfg(target_os = "windows")]
                EncoderControl::SetRtxHdr(settings) if self.windows_rgb.is_some() => {
                    return self.set_windows_rtx_hdr(settings, decision);
                }
                EncoderControl::SetRtxHdr(settings) if !settings.enabled => {
                    self.rtx_hdr_requested = false;
                    self.rtx_hdr_warning_seen = false;
                    (ControlResult::Applied, None)
                }
                EncoderControl::SetRtxHdr(_) => (
                    ControlResult::Unsupported,
                    Some(Warning::new(
                        "RTX HDR settings could not be applied",
                        "This FFmpeg encoder does not control the capture conversion stage",
                        "The encoder continues to accept frames with the negotiated source transfer function.",
                    ).for_operation("encoder.control", FailureAction::Degrade)),
                ),
                EncoderControl::SetBitrate(bitrate) if bitrate > 0 => (
                    ControlResult::Reopen,
                    Some(Warning::new(
                        "Could not update the encoder bitrate in place",
                        "This FFmpeg route applies rate control when it opens",
                        "The host can reopen the encoder at the requested bitrate.",
                    ).for_operation("encoder.control", FailureAction::Degrade)),
                ),
                EncoderControl::InvalidateReferences { .. }
                    if self.backend.can_request_keyframe(&self.config) =>
                {
                    self.force_key = true;
                    (
                        ControlResult::Unsupported,
                        Some(Warning::new(
                            "Reference invalidation is unavailable",
                            "FFmpeg does not expose the requested reference range on this route",
                            "The encoder will refresh the stream with a keyframe.",
                        ).for_operation("encoder.control", FailureAction::UseFallback)),
                    )
                }
                _ => (
                    ControlResult::Unsupported,
                    Some(Warning::new(
                        "Encoder control could not be applied",
                        "The control is unsupported for the current codec settings",
                        "The encoder continues with its existing settings.",
                    ).for_operation("encoder.control", FailureAction::Degrade)),
                ),
            };
            if let Some(warning) = warning {
                *decision = Decision::explained(&self.logger, warning);
            }
            Ok(status)
        })();
        match result {
            Ok(status) if decision.disposition() == Disposition::Pending => {
                Ok(decision.fulfill(status))
            }
            Ok(status) => Ok(status),
            Err(error) => {
                if decision.disposition() != Disposition::Changed(FailureAction::FailOperation) {
                    *decision = Decision::explained(
                        &self.logger,
                        error.warning(
                            "encoder.control",
                            FailureAction::FailOperation,
                            "FFmpeg could not apply the requested encoder control",
                            "The requested change did not take effect.",
                        ),
                    );
                }
                Err(error)
            }
        }
    }

    fn drain(&mut self) -> EncoderResult<DrainResult> {
        self.drain_output().inspect_err(|error| {
            error.warn(
                &self.logger,
                "encoder.drain",
                "FFmpeg could not finish its encoded output",
                "Output collection ends and the host can retire this encoder.",
            )
        })
    }

    fn cleanup(&mut self) -> CleanupResult {
        let svt_result = if self.backend == Backend::Software && self.config.codec == Codec::Av1 {
            self.native
                .as_mut()
                .map_or(Ok(()), NativeEncoder::retire_svt)
        } else {
            Ok(())
        };
        #[cfg(streaming_ffmpeg_cuda)]
        self.retire_legacy_cuda();
        #[cfg(streaming_ffmpeg_dma)]
        let dma_result = self
            .native
            .as_mut()
            .map_or(Ok(()), |native| native.stop_dmabuf(&self.logger));
        drop(self.native.take());
        #[cfg(target_os = "macos")]
        self.cv_leases.clear();
        #[cfg(target_os = "linux")]
        drop(self.importer.take());
        if let Err(failure) = svt_result {
            failure.warn(
                &self.logger,
                "SVT-AV1 did not finish its encoder retirement",
                "The encoder is released and the stream can close or start a replacement",
            );
        }
        #[cfg(streaming_ffmpeg_dma)]
        return dma_result;
        #[cfg(not(streaming_ffmpeg_dma))]
        Ok(())
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(
    test,
    target_os = "linux",
    any(streaming_ffmpeg_dma, streaming_ffmpeg_cuda)
))]
mod dmabuf_tests;
