//! Render packed capture pixels into a driver-native D3D11 video surface.
//! All device objects are created and used on the encoder's instance thread.
#![allow(unsafe_code)]

use super::{TextureError, acquire};
use std::{
    ffi::c_void,
    mem::size_of,
    slice, thread,
    time::{Duration, Instant},
};
use vibeshine_encode_truehdr::{Outcome, TrueHdr, WindowsTuning};
use vibeshine_sdk::{
    encoder::{
        ColorInfo, ColorRange, ColorSpace, ControlResult, EncoderConfig, EncoderError as Error,
        EncoderErrorKind as Kind, EncoderResult as Result, NativeFormat, NativeFrame, PixelFormat,
        RtxHdrSettings,
    },
    logging::{FailureAction, Logger},
    outcome::Decision,
};
use windows::{
    Win32::Graphics::{
        Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, Fxc::D3DCompile, ID3DBlob, ID3DInclude},
        Direct3D11::*,
        Dxgi::{Common::*, IDXGIDevice},
    },
    core::{Interface, PCSTR, s},
};

const SHADER: &str = include_str!("convert.hlsl");
const QUERY_WARNING: Duration = Duration::from_millis(100);
const NO_NVIDIA_RTX_HDR: &str =
    "The selected encoder device has no compatible NVIDIA D3D11 RTX HDR route";
const NEUTRAL_CONVERSION: &str = "The frame uses neutral SDR-to-PQ conversion.";
const NEUTRAL_CONFIGURED_WHITE: &str =
    "The converter uses neutral SDR-to-PQ at the configured SDR white level.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConvertedColor {
    Source,
    SdrToPq,
}

struct Source {
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
}

pub(crate) struct Output {
    texture: ID3D11Texture2D,
    luma: ID3D11RenderTargetView,
    chroma: Option<ID3D11RenderTargetView>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputLayout {
    Nv12,
    P010,
    Ayuv,
    Planar10,
    #[cfg_attr(not(vibeshine_ffmpeg), allow(dead_code))]
    Y410,
}

impl OutputLayout {
    fn ten_bit(self) -> bool {
        matches!(self, Self::P010 | Self::Planar10 | Self::Y410)
    }

    fn texture_format(self) -> DXGI_FORMAT {
        match self {
            Self::Nv12 => DXGI_FORMAT_NV12,
            Self::P010 => DXGI_FORMAT_P010,
            Self::Ayuv => DXGI_FORMAT_AYUV,
            Self::Planar10 => DXGI_FORMAT_R16_UINT,
            Self::Y410 => DXGI_FORMAT_Y410,
        }
    }
}

impl Output {
    pub(crate) fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }
}

/// A converter can draw into several independently retained outputs. The
/// caller reuses an output only after its encoder has completed reading it.
pub(crate) struct Converter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    multithread: ID3D11Multithread,
    width: u32,
    height: u32,
    destination: OutputLayout,
    color: ColorInfo,
    rtx: RtxProcessing,
    source: Option<Source>,
    vertex: ID3D11VertexShader,
    luma: ID3D11PixelShader,
    chroma: Option<ID3D11PixelShader>,
    sampler: ID3D11SamplerState,
    constants: ID3D11Buffer,
    completion: ID3D11Query,
}

struct RtxProcessing {
    settings: RtxHdrSettings,
    device: Option<ID3D11Device5>,
    feature: TrueHdr,
    last_fallback: Option<Decision>,
}

impl RtxProcessing {
    fn new(device: &ID3D11Device, settings: RtxHdrSettings) -> Self {
        let nvidia = device.cast::<IDXGIDevice>().is_ok_and(|dxgi| {
            // SAFETY: this DXGI interface and its adapter belong to the existing encoder device.
            unsafe { dxgi.GetAdapter().and_then(|adapter| adapter.GetDesc()) }
                .is_ok_and(|desc| desc.VendorId == 0x10de)
        });
        Self {
            settings,
            device: nvidia
                .then(|| device.cast::<ID3D11Device5>().ok())
                .flatten(),
            feature: TrueHdr::new(),
            last_fallback: None,
        }
    }

    fn fallback(&mut self, reason: &'static str, outcome: &str, logger: &Logger) -> Decision {
        if let Some(previous) = &self.last_fallback
            && previous
                .explanation()
                .is_some_and(|warning| warning.reason == reason && warning.outcome == outcome)
        {
            return previous.clone();
        }
        let decision = Decision::explained(
            logger,
            unsupported(reason).warning(
                "encoder.convert",
                FailureAction::Degrade,
                "The D3D11 encoder could not use RTX HDR",
                outcome,
            ),
        );
        self.last_fallback = Some(decision.clone());
        decision
    }

    fn source(&mut self, parent: &Source) -> std::result::Result<ID3D11Texture2D, &'static str> {
        let Some(device) = &self.device else {
            return Err(NO_NVIDIA_RTX_HDR);
        };
        let tuning = WindowsTuning::from(self.settings);
        match self
            .feature
            .prepare(device, &parent.texture, tuning.parameters)
        {
            Outcome::Ready(texture) => Ok(texture),
            Outcome::Fallback(reason) => Err(reason),
        }
    }
}

/// Keep the conversion draw bindings together when the encoder also uses its
/// immediate context on a driver thread.
struct ContextLock<'a>(&'a ID3D11Multithread);

impl<'a> ContextLock<'a> {
    fn enter(multithread: &'a ID3D11Multithread) -> Self {
        // SAFETY: Leave is paired on this same encoder thread by Drop.
        unsafe { multithread.Enter() };
        Self(multithread)
    }
}

impl Drop for ContextLock<'_> {
    fn drop(&mut self) {
        // SAFETY: this guard entered the context lock on the same thread.
        unsafe { self.0.Leave() };
    }
}

fn unsupported(reason: &'static str) -> Error {
    Error::new(Kind::Unsupported, reason)
}

fn driver(operation: &str, error: windows::core::Error) -> Error {
    Error::new(
        Kind::Unavailable,
        format!("{operation} failed (HRESULT {:#x})", error.code().0),
    )
}

fn missing(object: &str) -> Error {
    Error::new(Kind::Failed, format!("D3D11 returned no {object}"))
}

pub(crate) fn is_rgb(format: PixelFormat) -> bool {
    matches!(
        format,
        PixelFormat::Bgra8 | PixelFormat::Rgba8 | PixelFormat::Rgb10a2 | PixelFormat::Rgba16Float
    )
}

pub(crate) fn texture_format(format: PixelFormat) -> Result<DXGI_FORMAT> {
    match format {
        PixelFormat::Bgra8 => Ok(DXGI_FORMAT_B8G8R8A8_UNORM),
        PixelFormat::Rgba8 => Ok(DXGI_FORMAT_R8G8B8A8_UNORM),
        PixelFormat::Rgb10a2 => Ok(DXGI_FORMAT_R10G10B10A2_UNORM),
        PixelFormat::Rgba16Float => Ok(DXGI_FORMAT_R16G16B16A16_FLOAT),
        PixelFormat::Nv12 => Ok(DXGI_FORMAT_NV12),
        PixelFormat::P010 => Ok(DXGI_FORMAT_P010),
        // The SDK has planar I444 CPU pixels. For GPU output the corresponding
        // 8-bit 4:4:4 NVENC format is the packed Direct3D AYUV surface.
        PixelFormat::I444 => Ok(DXGI_FORMAT_AYUV),
        PixelFormat::I444P10 => Ok(DXGI_FORMAT_R16_UINT),
        _ => Err(unsupported(
            "The requested format has no D3D11 encoder texture representation",
        )),
    }
}

fn descriptor(
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    bind: D3D11_BIND_FLAG,
) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind.0 as u32,
        ..Default::default()
    }
}

fn compile(entry: PCSTR, profile: PCSTR) -> Result<ID3DBlob> {
    let mut bytecode = None;
    // SAFETY: the included shader and static C strings outlive compilation.
    unsafe {
        D3DCompile(
            SHADER.as_ptr().cast(),
            SHADER.len(),
            s!("convert.hlsl"),
            None,
            None::<&ID3DInclude>,
            entry,
            profile,
            0,
            0,
            &mut bytecode,
            None,
        )
    }
    .map_err(|error| driver("D3D11 RGB conversion shader compilation", error))?;
    let bytecode = bytecode.ok_or_else(|| missing("shader bytecode"))?;
    // SAFETY: both accessors query this successfully compiled, owned blob.
    if unsafe { bytecode.GetBufferSize() == 0 || bytecode.GetBufferPointer().is_null() } {
        return Err(missing("shader bytecode"));
    }
    Ok(bytecode)
}

fn bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: the SDK-owned bytecode buffer lives for the lifetime of its blob.
    unsafe { slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}

impl Converter {
    #[cfg(all(test, feature = "native-nvenc", target_pointer_width = "64"))]
    pub(crate) fn test_rtx_active(&self) -> bool {
        self.rtx.settings.enabled && self.rtx.device.is_some() && self.rtx.last_fallback.is_none()
    }

    pub(crate) fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        config: &EncoderConfig,
        destination: PixelFormat,
    ) -> Result<Self> {
        let layout = match destination {
            PixelFormat::Nv12 => OutputLayout::Nv12,
            PixelFormat::P010 => OutputLayout::P010,
            PixelFormat::I444 => OutputLayout::Ayuv,
            PixelFormat::I444P10 => OutputLayout::Planar10,
            _ => {
                return Err(unsupported(
                    "The negotiated output has no D3D11 conversion layout",
                ));
            }
        };
        Self::with_layout(device, context, config, layout)
    }

    /// Intel Quick Sync's XV30 surface stores 10-bit U, Y and V in a single
    /// D3D11 pixel. NVENC's CUDA path continues to use stacked R16_UINT planes.
    #[cfg(vibeshine_ffmpeg)]
    pub(crate) fn new_packed_y410(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        config: &EncoderConfig,
    ) -> Result<Self> {
        use vibeshine_sdk::encoder::{BitDepth, Chroma};
        if config.bit_depth != BitDepth::Ten || config.chroma != Chroma::Yuv444 {
            return Err(unsupported(
                "D3D11 Y410 requires negotiated 10-bit 4:4:4 output",
            ));
        }
        Self::with_layout(device, context, config, OutputLayout::Y410)
    }

    fn with_layout(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        config: &EncoderConfig,
        destination: OutputLayout,
    ) -> Result<Self> {
        if matches!(destination, OutputLayout::Nv12 | OutputLayout::P010)
            && (!config.width.is_multiple_of(2) || !config.height.is_multiple_of(2))
        {
            return Err(unsupported(
                "D3D11 semi-planar conversion requires even dimensions",
            ));
        }
        if config.color.space == ColorSpace::Bt2020Pq && !destination.ten_bit() {
            return Err(unsupported("D3D11 PQ conversion requires 10-bit output"));
        }
        if destination == OutputLayout::Planar10
            && config.height > D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION / 3
        {
            return Err(unsupported(
                "Three stacked 4:4:4 planes exceed the D3D11 texture height limit",
            ));
        }

        let vertex = compile(s!("fullscreen"), s!("vs_4_0"))?;
        let mut vertex_shader = None;
        // SAFETY: the blob contains compiled vertex bytecode and the output is writable.
        unsafe {
            device.CreateVertexShader(
                bytes(&vertex),
                None::<&ID3D11ClassLinkage>,
                Some(&mut vertex_shader),
            )
        }
        .map_err(|error| driver("D3D11 RGB vertex shader creation", error))?;
        let pixel = |entry| {
            let blob = compile(entry, s!("ps_4_0"))?;
            let mut shader = None;
            // SAFETY: the blob contains compiled pixel bytecode.
            unsafe {
                device.CreatePixelShader(
                    bytes(&blob),
                    None::<&ID3D11ClassLinkage>,
                    Some(&mut shader),
                )
            }
            .map_err(|error| driver("D3D11 RGB pixel shader creation", error))?;
            shader.ok_or_else(|| missing("pixel shader"))
        };
        let (luma, chroma) = match destination {
            OutputLayout::Ayuv => (pixel(s!("ayuv"))?, None),
            OutputLayout::Planar10 => (pixel(s!("planar10"))?, None),
            OutputLayout::Y410 => (pixel(s!("y410"))?, None),
            OutputLayout::Nv12 | OutputLayout::P010 => {
                (pixel(s!("luma"))?, Some(pixel(s!("chroma"))?))
            }
        };
        let mut sampler = None;
        let mut constants = None;
        let mut completion = None;
        // SAFETY: the descriptors fully specify objects on this live D3D11 device.
        unsafe {
            device
                .CreateSamplerState(
                    &D3D11_SAMPLER_DESC {
                        Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
                        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                        MaxAnisotropy: 1,
                        ComparisonFunc: D3D11_COMPARISON_NEVER,
                        ..Default::default()
                    },
                    Some(&mut sampler),
                )
                .map_err(|error| driver("D3D11 RGB sampler setup", error))?;
            device
                .CreateBuffer(
                    &D3D11_BUFFER_DESC {
                        ByteWidth: size_of::<[f32; 20]>() as u32,
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                        ..Default::default()
                    },
                    None,
                    Some(&mut constants),
                )
                .map_err(|error| driver("D3D11 RGB constant buffer setup", error))?;
            device
                .CreateQuery(
                    &D3D11_QUERY_DESC {
                        Query: D3D11_QUERY_EVENT,
                        MiscFlags: 0,
                    },
                    Some(&mut completion),
                )
                .map_err(|error| driver("D3D11 conversion completion query setup", error))?;
        }
        let rtx = RtxProcessing::new(&device, RtxHdrSettings::from_tuning(&config.tuning)?);
        let multithread = context
            .cast::<ID3D11Multithread>()
            .map_err(|error| driver("D3D11 conversion context protection", error))?;
        let mut result = Self {
            context,
            multithread,
            device,
            width: config.width,
            height: config.height,
            destination,
            color: config.color,
            rtx,
            source: None,
            vertex: vertex_shader.ok_or_else(|| missing("vertex shader"))?,
            luma,
            chroma,
            sampler: sampler.ok_or_else(|| missing("RGB sampler"))?,
            constants: constants.ok_or_else(|| missing("conversion constant buffer"))?,
            completion: completion.ok_or_else(|| missing("conversion completion query"))?,
        };
        if let vibeshine_sdk::encoder::FrameKind::Native(NativeFormat::D3d11Texture(format)) =
            config.input
            && is_rgb(format)
        {
            result.prepare_source(config.width, config.height, texture_format(format)?)?;
        }
        Ok(result)
    }

    pub(crate) fn set_rtx_hdr(
        &mut self,
        settings: RtxHdrSettings,
        logger: &Logger,
        decision: &mut Decision,
    ) -> Result<ControlResult> {
        settings.validate().inspect_err(|error| {
            *decision = Decision::explained(
                logger,
                error.warning(
                    "encoder.control",
                    FailureAction::FailOperation,
                    "Could not update D3D11 RTX HDR settings",
                    "The current D3D11 color settings are retained.",
                ),
            );
        })?;
        if settings.enabled && self.color.space != ColorSpace::Bt2020Pq {
            *decision = self.rtx.fallback(
                "RTX HDR needs negotiated 10-bit BT.2020 PQ output",
                "The existing negotiated color conversion continues.",
                logger,
            );
            return Ok(ControlResult::Unsupported);
        }
        if settings.enabled != self.rtx.settings.enabled {
            self.rtx.last_fallback = None;
        }
        self.rtx.settings = settings;
        if settings.enabled && self.rtx.device.is_none() {
            *decision = self
                .rtx
                .fallback(NO_NVIDIA_RTX_HDR, NEUTRAL_CONFIGURED_WHITE, logger);
        } else {
            *decision = Decision::fulfilled();
        }
        Ok(ControlResult::Applied)
    }

    pub(crate) fn allocate_output(&self) -> Result<Output> {
        self.allocate_with_bindings(D3D11_BIND_RENDER_TARGET)
    }

    /// AMF PreAnalysis samples its input via a shader resource view.
    pub(crate) fn allocate_shader_readable_output(&self) -> Result<Output> {
        self.allocate_with_bindings(D3D11_BIND_FLAG(
            D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0,
        ))
    }

    fn allocate_with_bindings(&self, bind: D3D11_BIND_FLAG) -> Result<Output> {
        let format = self.destination.texture_format();
        let mut texture = None;
        // SAFETY: the description is a single GPU-only renderable video subresource.
        unsafe {
            self.device.CreateTexture2D(
                &descriptor(self.width, self.target_height(), format, bind),
                None,
                Some(&mut texture),
            )
        }
        .map_err(|error| driver("D3D11 encoder output allocation", error))?;
        let texture = texture.ok_or_else(|| missing("encoder output texture"))?;
        let create_view = |format| {
            let mut view = None;
            // D3D11 selects the Y or UV plane from compatible view format, as
            // in Canary's D3D11 converter. This also works on devices with no Device3.
            let description = D3D11_RENDER_TARGET_VIEW_DESC {
                Format: format,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
                },
            };
            // SAFETY: the target and matching plane description live through view creation.
            unsafe {
                self.device
                    .CreateRenderTargetView(&texture, Some(&description), Some(&mut view))
            }
            .map_err(|error| driver("D3D11 encoder output plane binding", error))?;
            view.ok_or_else(|| missing("encoder output plane"))
        };
        let (luma, chroma) = match self.destination {
            OutputLayout::Nv12 => (
                create_view(DXGI_FORMAT_R8_UNORM)?,
                Some(create_view(DXGI_FORMAT_R8G8_UNORM)?),
            ),
            OutputLayout::P010 => (
                create_view(DXGI_FORMAT_R16_UNORM)?,
                Some(create_view(DXGI_FORMAT_R16G16_UNORM)?),
            ),
            OutputLayout::Ayuv => (create_view(DXGI_FORMAT_R8G8B8A8_UINT)?, None),
            OutputLayout::Planar10 => (create_view(DXGI_FORMAT_R16_UINT)?, None),
            OutputLayout::Y410 => (create_view(DXGI_FORMAT_R10G10B10A2_UINT)?, None),
        };
        Ok(Output {
            texture,
            luma,
            chroma,
        })
    }

    fn prepare_source(&mut self, width: u32, height: u32, format: DXGI_FORMAT) -> Result<()> {
        if self.source.as_ref().is_some_and(|source| {
            source.width == width && source.height == height && source.format == format
        }) {
            return Ok(());
        }
        let mut texture = None;
        // SAFETY: shaders sample only the dedicated RGB copy on their own device.
        unsafe {
            self.device.CreateTexture2D(
                &descriptor(width, height, format, D3D11_BIND_SHADER_RESOURCE),
                None,
                Some(&mut texture),
            )
        }
        .map_err(|error| driver("D3D11 RGB shader input allocation", error))?;
        let texture = texture.ok_or_else(|| missing("RGB shader input texture"))?;
        let mut view = None;
        // SAFETY: default view describes the sole compatible RGB mip.
        unsafe {
            self.device
                .CreateShaderResourceView(&texture, None, Some(&mut view))
        }
        .map_err(|error| driver("D3D11 RGB shader input binding", error))?;
        self.source = Some(Source {
            format,
            width,
            height,
            texture,
            view: view.ok_or_else(|| missing("RGB shader input view"))?,
        });
        Ok(())
    }

    fn target_height(&self) -> u32 {
        if self.destination == OutputLayout::Planar10 {
            self.height * 3
        } else {
            self.height
        }
    }

    pub(crate) fn convert(
        &mut self,
        frame: &NativeFrame,
        output: &Output,
        logger: &Logger,
        decision: &mut Decision,
    ) -> Result<bool> {
        self.convert_with_color(frame, output, logger, decision)
            .map(|converted| converted.is_some())
    }

    pub(crate) fn convert_with_color(
        &mut self,
        frame: &NativeFrame,
        output: &Output,
        logger: &Logger,
        decision: &mut Decision,
    ) -> Result<Option<ConvertedColor>> {
        if frame.width == 0 || frame.height == 0 {
            return Err(Error::new(
                Kind::InvalidInput,
                "D3D11 RGB input dimensions must be positive",
            ));
        }
        let NativeFormat::D3d11Texture(pixel) = frame.format else {
            return Err(unsupported(
                "The D3D11 GPU conversion route requires a shared RGB texture",
            ));
        };
        if !is_rgb(pixel) {
            return Err(unsupported(
                "The capture texture uses an unsupported D3D11 RGB format",
            ));
        }
        let format = texture_format(pixel)?;
        let mut constants = self.parameters(frame, pixel)?;
        let converted_color = if matches!(constants[16], 3.0 | 7.0) {
            ConvertedColor::SdrToPq
        } else {
            ConvertedColor::Source
        };
        let mut lease = match acquire(&self.device, &frame.resource, logger) {
            Ok(lease) => Some(lease),
            Err(TextureError::Busy) => return Ok(None),
            Err(TextureError::Driver(error)) => {
                return Err(driver("D3D11 RGB source acquire", error));
            }
        };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: compare metadata with the actual opened producer subresource.
        unsafe {
            lease
                .as_ref()
                .expect("the source was acquired")
                .texture()
                .GetDesc(&mut desc)
        };
        if desc.Format != format
            || desc.MipLevels == 0
            || desc.SampleDesc.Count != 1
            || frame.subresource_index >= desc.MipLevels.saturating_mul(desc.ArraySize)
        {
            return Err(Error::new(
                Kind::InvalidInput,
                "The shared D3D11 RGB resource differs from its advertised format or subresource",
            ));
        }
        let mip = frame.subresource_index % desc.MipLevels;
        if desc.Width.checked_shr(mip).unwrap_or(0).max(1) != frame.width
            || desc.Height.checked_shr(mip).unwrap_or(0).max(1) != frame.height
        {
            return Err(Error::new(
                Kind::InvalidInput,
                "The shared D3D11 RGB resource differs from its advertised dimensions",
            ));
        }
        self.prepare_source(frame.width, frame.height, format)?;
        let source = self
            .source
            .as_ref()
            .ok_or_else(|| missing("RGB conversion input"))?;
        let mut model_view = None;
        let fallback = if self.rtx.settings.enabled && self.color.space != ColorSpace::Bt2020Pq {
            Some((
                "RTX HDR needs negotiated 10-bit BT.2020 PQ output",
                "The existing negotiated color conversion continues.",
            ))
        } else if self.rtx.settings.enabled && converted_color == ConvertedColor::SdrToPq {
            if self.rtx.device.is_some() {
                // Copy before calling the vendor model. Only the verified
                // private copy can be retained by a stalled NGX call.
                // SAFETY: the acquired capture subresource and private source are live and layout-matched.
                unsafe {
                    let _context_lock = ContextLock::enter(&self.multithread);
                    self.context.CopySubresourceRegion(
                        &source.texture,
                        0,
                        0,
                        0,
                        0,
                        lease.as_ref().expect("the source was acquired").texture(),
                        frame.subresource_index,
                        None,
                    );
                    self.context.End(&self.completion);
                    self.context.Flush();
                }
                self.finish(logger)?;
                drop(lease.take());
                match self.rtx.source(source) {
                    Ok(texture) => {
                        // SAFETY: the shared model wrapper verified this owned, same-device FP16 texture.
                        if unsafe {
                            self.device.CreateShaderResourceView(
                                &texture,
                                None,
                                Some(&mut model_view),
                            )
                        }
                        .is_ok()
                            && model_view.is_some()
                        {
                            constants[16] = 2.0;
                            constants[18] = WindowsTuning::from(self.rtx.settings).luminance_scale;
                            None
                        } else {
                            model_view = None;
                            Some((
                                "D3D11 could not sample the NVIDIA scRGB output",
                                NEUTRAL_CONVERSION,
                            ))
                        }
                    }
                    Err(reason) => Some((reason, NEUTRAL_CONVERSION)),
                }
            } else {
                Some((NO_NVIDIA_RTX_HDR, NEUTRAL_CONFIGURED_WHITE))
            }
        } else {
            None
        };
        // SAFETY: the fixed input/output resources and the producer lease are
        // retained through the event query marking completion of both draws.
        unsafe {
            let _context_lock = ContextLock::enter(&self.multithread);
            let context = &self.context;
            if let Some(lease) = &lease {
                context.CopySubresourceRegion(
                    &source.texture,
                    0,
                    0,
                    0,
                    0,
                    lease.texture(),
                    frame.subresource_index,
                    None,
                );
            }
            context.UpdateSubresource(&self.constants, 0, None, constants.as_ptr().cast(), 0, 0);
            context.IASetInputLayout(None::<&ID3D11InputLayout>);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vertex, None);
            context.GSSetShader(None::<&ID3D11GeometryShader>, None);
            context.RSSetState(None::<&ID3D11RasterizerState>);
            context.OMSetBlendState(None::<&ID3D11BlendState>, None, u32::MAX);
            context.OMSetDepthStencilState(None::<&ID3D11DepthStencilState>, 0);
            context.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            let view = model_view.as_ref().unwrap_or(&source.view);
            context.PSSetShaderResources(0, Some(&[Some(view.clone())]));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.draw(&output.luma, &self.luma, self.width, self.target_height());
            if let (Some(target), Some(shader)) = (&output.chroma, &self.chroma) {
                self.draw(target, shader, self.width / 2, self.height / 2);
            }
            context.OMSetRenderTargets(None, None::<&ID3D11DepthStencilView>);
            context.PSSetShaderResources(0, Some(&[None]));
            context.End(&self.completion);
            context.Flush();
        }
        self.finish(logger)?;
        drop(lease);
        if let Some((reason, effect)) = fallback {
            *decision = self.rtx.fallback(reason, effect, logger);
        } else if model_view.is_some() {
            self.rtx.last_fallback = None;
        }
        Ok(Some(converted_color))
    }

    unsafe fn draw(
        &self,
        target: &ID3D11RenderTargetView,
        shader: &ID3D11PixelShader,
        width: u32,
        height: u32,
    ) {
        // SAFETY: the requested plane belongs to the converter's GPU device and
        // is retained until its ordered event query completes.
        unsafe {
            self.context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: width as f32,
                Height: height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            self.context.OMSetRenderTargets(
                Some(&[Some(target.clone())]),
                None::<&ID3D11DepthStencilView>,
            );
            self.context.PSSetShader(shader, None);
            self.context.Draw(3, 0);
        }
    }

    fn finish(&self, logger: &Logger) -> Result<()> {
        let started = Instant::now();
        let mut warned = false;
        loop {
            let mut completed = 0i32;
            // SAFETY: the query is ordered after the final GPU texture read.
            let status = unsafe {
                self.context.GetData(
                    &self.completion,
                    Some((&mut completed as *mut i32).cast::<c_void>()),
                    4,
                    0,
                )
            };
            if status.is_ok() && completed != 0 {
                return Ok(());
            }
            // A removed device can no longer read the producer texture.
            if let Err(error) = unsafe { self.device.GetDeviceRemovedReason() } {
                return Err(driver("D3D11 RGB conversion device", error));
            }
            if !warned && (status.is_err() || started.elapsed() >= QUERY_WARNING) {
                warned = true;
                Error::new(Kind::Interrupted, "D3D11 has not confirmed completion of the RGB GPU read").warn_action(
                    logger, "encoder.convert", FailureAction::Degrade, "D3D11 RGB conversion is delayed",
                    "The retiring encoder keeps the capture lease until the GPU settles or the device is removed.");
            }
            thread::sleep(Duration::from_micros(200));
        }
    }

    fn parameters(&self, frame: &NativeFrame, pixel: PixelFormat) -> Result<[f32; 20]> {
        let source_color = frame
            .color
            .map(|color| color.space)
            .unwrap_or(ColorSpace::Srgb);
        if frame
            .color
            .is_some_and(|color| color.range != ColorRange::Full)
        {
            return Err(unsupported(
                "D3D11 RGB conversion requires full-range RGB input",
            ));
        }
        let transfer = crate::d3d11_color::transfer(pixel, source_color, self.color.space)
            .ok_or_else(|| {
                unsupported("D3D11 conversion cannot preserve these source and output color spaces")
                    .with_requirement(
                        "Preserve the captured primaries and the negotiated output transfer",
                    )
            })?;
        let src_ratio = frame.width as f32 / frame.height as f32;
        let dst_ratio = self.width as f32 / self.height as f32;
        let scale_x = (src_ratio / dst_ratio).min(1.0);
        let scale_y = (dst_ratio / src_ratio).min(1.0);
        let (red, blue) = match self.color.space {
            ColorSpace::Bt601 => (0.299, 0.114),
            ColorSpace::Bt2020 | ColorSpace::Bt2020Pq => (0.2627, 0.0593),
            _ => (0.2126, 0.0722),
        };
        let ten = self.destination.ten_bit();
        let (luma_span, luma_min, chroma_span, midpoint) = match (ten, self.color.range) {
            (false, ColorRange::Limited) => (219.0, 16.0, 224.0, 128.0),
            (true, ColorRange::Limited) => (876.0, 64.0, 896.0, 512.0),
            (false, ColorRange::Full) => (255.0, 0.0, 255.0, 128.0),
            (true, ColorRange::Full) => (1023.0, 0.0, 1023.0, 512.0),
        };
        Ok([
            (1.0 - scale_x) / 2.0,
            (1.0 - scale_y) / 2.0,
            scale_x,
            scale_y,
            red,
            1.0 - red - blue,
            blue,
            0.0,
            luma_span,
            luma_min,
            chroma_span,
            midpoint,
            1.0 / self.width as f32,
            1.0 / self.height as f32,
            if ten { 64.0 / 65535.0 } else { 1.0 / 255.0 },
            if ten { 1023.0 } else { 255.0 },
            transfer,
            WindowsTuning::from(self.rtx.settings).sdr_white_nits,
            1.0,
            0.0,
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::logging::Diagnostic;

    #[test]
    fn persistent_rtx_fallback_keeps_its_explanation_when_logging_fails() {
        let (sent, logged) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |diagnostic| {
            if let Diagnostic::Warning(warning) = diagnostic {
                sent.send(warning.clone()).unwrap();
            }
            Err(std::io::ErrorKind::BrokenPipe.into())
        });
        let mut rtx = RtxProcessing {
            settings: RtxHdrSettings::default(),
            device: None,
            feature: TrueHdr::new(),
            last_fallback: None,
        };
        let fallback = rtx.fallback(NO_NVIDIA_RTX_HDR, NEUTRAL_CONFIGURED_WHITE, &logger);
        fallback.check_result(true).unwrap();
        assert_eq!(fallback.explanation(), logged.try_recv().ok().as_ref());
        assert_eq!(
            rtx.fallback(NO_NVIDIA_RTX_HDR, NEUTRAL_CONFIGURED_WHITE, &logger),
            fallback
        );
        assert!(logged.try_recv().is_err());

        let different = rtx.fallback(
            "D3D11 could not sample the NVIDIA scRGB output",
            NEUTRAL_CONVERSION,
            &logger,
        );
        different.check_result(true).unwrap();
        assert_ne!(different, fallback);
        assert_eq!(different.explanation(), logged.try_recv().ok().as_ref());
    }
}
