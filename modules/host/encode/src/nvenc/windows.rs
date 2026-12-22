use super::bindings::*;
use super::{Error, Kind, Result};
use crate::d3d11::{
    self, TextureError, TextureLease,
    convert::{self, ConvertedColor, Converter, Output},
    readback::Readback,
};
use std::ffi::c_void;
use vibeshine_sdk::encoder::{
    ColorInfo, ColorRange, ColorSpace, ControlResult, CpuFrame, CpuPlane, EncoderConfig,
    EncoderFrame, FrameKind, NativeFormat, NativeFrame, PixelFormat, RtxHdrSettings,
};
use vibeshine_sdk::logging::{FailureAction, Logger};
use vibeshine_sdk::outcome::Decision;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;

#[path = "windows/cuda444.rs"]
mod cuda444;

pub(super) struct Device {
    context: ID3D11DeviceContext,
    texture: Option<ID3D11Texture2D>,
    device: ID3D11Device,
    rgb: Option<RgbInput>,
    cuda444: Option<cuda444::Cuda444>,
}

enum RgbInput {
    Gpu(Box<(Converter, Output)>),
    Staged {
        readback: Readback,
        fallback: Decision,
    },
}

pub(super) fn warn_host_options(config: &EncoderConfig, logger: &Logger) {
    for (key, reason) in [
        (
            "nvenc_latency_over_power",
            "The NVIDIA application power profile belongs to the trusted Windows application startup",
        ),
        (
            "nvenc_opengl_vulkan_on_dxgi",
            "The NVIDIA base-profile presentation setting belongs to the trusted Windows startup and recovery workflow",
        ),
        (
            "nvenc_realtime_hags",
            "GPU scheduling priority belongs to the Windows display capture owner's process lease",
        ),
    ] {
        if config.tuning.contains_key(key) {
            Error::new(Kind::Unsupported, reason).warn_action(
                logger,
                "encoder.open",
                FailureAction::Degrade,
                &format!("NVENC cannot apply {key} from its session configuration"),
                "The encoder uses the existing NVIDIA driver and process settings.",
            );
        }
    }
}

fn dxgi_format(format: PixelFormat) -> Result<DXGI_FORMAT> {
    match format {
        PixelFormat::Nv12 => Ok(DXGI_FORMAT_NV12),
        PixelFormat::P010 => Ok(DXGI_FORMAT_P010),
        _ => Err(Error::new(
            Kind::Unsupported,
            "D3D11 NVENC requires NV12 or P010 frame surfaces",
        )),
    }
}

#[allow(clippy::unnecessary_wraps)]
impl Device {
    #[cfg(test)]
    pub(super) fn test_rtx_active(&self) -> bool {
        matches!(&self.rgb, Some(RgbInput::Gpu(resources)) if resources.0.test_rtx_active())
    }

    pub(super) fn open(config: &EncoderConfig, logger: &Logger) -> Result<Self> {
        let requested_rtx = RtxHdrSettings::from_tuning(&config.tuning)?;
        let (device, context) = d3d11::open(config.adapter.as_deref(), 0x10de).map_err(|_| {
            Error::new(
                Kind::Unavailable,
                "The requested NVIDIA D3D11 adapter could not open",
            )
        })?;
        let rgb = match config.input {
            FrameKind::Native(NativeFormat::D3d11Texture(source)) if convert::is_rgb(source) => {
                let (destination, _) = super::pixel_format(config);
                let gpu = Converter::new(device.clone(), context.clone(), config, destination)
                    .and_then(|converter| {
                        let output = converter.allocate_output()?;
                        Ok(RgbInput::Gpu(Box::new((converter, output))))
                    });
                Some(match gpu {
                    Ok(gpu) => gpu,
                    Err(error)
                        if matches!(source, PixelFormat::Bgra8 | PixelFormat::Rgba8)
                            && crate::rgb::check(config).is_ok() =>
                    {
                        let mut staged = Readback::with_device(device.clone(), context.clone());
                        staged.qualify(config.width, config.height, source)?;
                        let fallback = Decision::explained(
                            logger,
                            error.warning(
                                "encoder.open",
                                FailureAction::UseFallback,
                                "Could not enable GPU-resident D3D11 RGB conversion",
                                "NVENC uses SDR RGB readback and CPU conversion for this provider instance.",
                            ),
                        );
                        RgbInput::Staged {
                            readback: staged,
                            fallback,
                        }
                    }
                    Err(error) => return Err(error),
                })
            }
            _ => None,
        };
        let cuda444 = match &rgb {
            Some(RgbInput::Gpu(gpu)) if super::pixel_format(config).0 == PixelFormat::I444P10 => {
                Some(cuda444::Cuda444::new(
                    &device,
                    gpu.1.texture(),
                    config.width,
                    config.height,
                    logger,
                )?)
            }
            _ => None,
        };
        let mut opened = Self {
            cuda444,
            rgb,
            context,
            texture: None,
            device,
        };
        if requested_rtx.enabled {
            opened.set_rtx_hdr(requested_rtx, logger, &mut Decision::default())?;
        }
        Ok(opened)
    }

    pub(super) fn set_rtx_hdr(
        &mut self,
        settings: RtxHdrSettings,
        logger: &Logger,
        decision: &mut Decision,
    ) -> Result<ControlResult> {
        if let Some(RgbInput::Gpu(resources)) = &mut self.rgb {
            return resources.0.set_rtx_hdr(settings, logger, decision);
        }
        settings.validate().inspect_err(|error| {
            *decision = Decision::explained(
                logger,
                error.warning(
                    "encoder.control",
                    FailureAction::FailOperation,
                    "Could not update NVENC RTX HDR settings",
                    "The current color settings are retained.",
                ),
            );
        })?;
        if !settings.enabled {
            return Ok(decision.fulfill(ControlResult::Applied));
        }
        *decision = Decision::explained(
            logger,
            Error::new(
                Kind::Unsupported,
                "RTX HDR requires the native GPU RGB conversion route",
            )
            .warning(
                "encoder.control",
                FailureAction::Degrade,
                "NVENC could not enable RTX HDR processing",
                "The existing color processing remains active.",
            ),
        );
        Ok(ControlResult::Unsupported)
    }

    pub(super) fn handle(&self) -> (*mut c_void, _NV_ENC_DEVICE_TYPE) {
        if let Some(cuda) = &self.cuda444 {
            return (cuda.handle(), _NV_ENC_DEVICE_TYPE_NV_ENC_DEVICE_TYPE_CUDA);
        }
        (
            self.device.as_raw(),
            _NV_ENC_DEVICE_TYPE_NV_ENC_DEVICE_TYPE_DIRECTX,
        )
    }

    pub(super) fn upload(
        &mut self,
        frame: &CpuFrame,
        format: _NV_ENC_BUFFER_FORMAT,
    ) -> Result<NV_ENC_REGISTER_RESOURCE> {
        frame.validate()?;
        let pixel = dxgi_format(frame.format)?;
        if self.texture.is_none() {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: frame.width,
                Height: frame.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: pixel,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                ..Default::default()
            };
            // SAFETY: the description and output slot live through the COM call.
            unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut self.texture))
            }
            .map_err(|_| {
                Error::new(
                    Kind::Unavailable,
                    "D3D11 could not allocate an NVENC upload texture",
                )
            })?;
        }
        let texture = self.texture.as_ref().ok_or_else(|| {
            Error::new(Kind::Failed, "D3D11 returned an empty NVENC input texture")
        })?;
        let stride = frame.width as usize
            * if frame.format == PixelFormat::P010 {
                2
            } else {
                1
            };
        let packed = pack_planes(frame, stride)?;
        // SAFETY: validation and packing provide one complete contiguous D3D11
        // NV12/P010 subresource. UpdateSubresource copies from CPU before return.
        unsafe {
            self.context.UpdateSubresource(
                texture,
                0,
                None,
                packed.as_ptr().cast(),
                stride as u32,
                0,
            )
        };
        Ok(register(texture, 0, frame.width, frame.height, format))
    }

    pub(super) fn convert_rgb(
        &mut self,
        frame: &NativeFrame,
        config: &EncoderConfig,
        format: _NV_ENC_BUFFER_FORMAT,
        logger: &Logger,
        decision: &mut Decision,
    ) -> Result<Option<(NV_ENC_REGISTER_RESOURCE, bool)>> {
        match &mut self.rgb {
            Some(RgbInput::Gpu(gpu)) => {
                let (converter, output) = &mut **gpu;
                let Some(color) = converter.convert_with_color(frame, output, logger, decision)?
                else {
                    return Ok(None);
                };
                let resource = if let Some(cuda) = &mut self.cuda444 {
                    cuda.prepare()?
                } else {
                    register(output.texture(), 0, config.width, config.height, format)
                };
                Ok(Some((resource, color == ConvertedColor::SdrToPq)))
            }
            Some(RgbInput::Staged { readback, fallback }) => {
                if frame.width != config.width || frame.height != config.height {
                    return Err(Error::new(
                        Kind::Unsupported,
                        "The staged D3D11 RGB texture must match the encoder output dimensions",
                    ));
                }
                let Some(pixels) = readback.read(frame, logger)? else {
                    return Ok(None);
                };
                let frame = crate::rgb::convert(&pixels, config)?;
                let fallback = fallback.clone();
                let resource = self.upload(&frame, format)?;
                *decision = fallback;
                Ok(Some((resource, false)))
            }
            None => Err(Error::new(
                Kind::Unsupported,
                "The negotiated NVENC route has no D3D11 RGB processor",
            )),
        }
    }

    pub(super) fn probe_frame(&self, config: &EncoderConfig) -> Result<EncoderFrame> {
        let FrameKind::Native(NativeFormat::D3d11Texture(pixel)) = config.input else {
            return super::probe_frame(config).map(EncoderFrame::Cpu);
        };
        let cpu = if d3d11::probe::is_scrgb_hdr(config) {
            d3d11::probe::scrgb_pattern(config, 1, 1)?
        } else if convert::is_rgb(pixel) {
            let pattern: &[u8] = match pixel {
                PixelFormat::Bgra8 | PixelFormat::Rgba8 => &[120, 100, 80, 255],
                PixelFormat::Rgb10a2 => &0xe0180601u32.to_le_bytes(),
                // 1.0, 0.5, 0.25 and 1.0 as little-endian IEEE binary16 scRGB.
                PixelFormat::Rgba16Float => &[0, 0x3c, 0, 0x38, 0, 0x34, 0, 0x3c],
                _ => {
                    return Err(Error::new(
                        Kind::Unsupported,
                        "The RGB qualification format is unavailable",
                    ));
                }
            };
            let stride = config.width as usize * pattern.len();
            let bytes = stride
                .checked_mul(config.height as usize)
                .filter(|size| *size <= super::MAX_OUTPUT)
                .ok_or_else(|| {
                    Error::new(
                        Kind::InvalidInput,
                        "The D3D11 RGB qualification texture exceeds its byte limit",
                    )
                })?;
            CpuFrame {
                width: config.width,
                height: config.height,
                format: pixel,
                color: Some(ColorInfo {
                    space: ColorSpace::Srgb,
                    range: ColorRange::Full,
                    hdr: None,
                }),
                sequence: 1,
                timestamp_ns: 1,
                bytes: pattern.repeat(bytes / pattern.len()),
                planes: vec![CpuPlane { offset: 0, stride }],
            }
        } else {
            super::probe_frame(config)?
        };
        d3d11::probe::make_texture(&self.device, cpu).map(EncoderFrame::Native)
    }

    pub(super) fn borrow_texture(
        &self,
        frame: &NativeFrame,
        config: &EncoderConfig,
        format: _NV_ENC_BUFFER_FORMAT,
        logger: &Logger,
    ) -> Result<Option<(NV_ENC_REGISTER_RESOURCE, TextureLease)>> {
        let NativeFormat::D3d11Texture(pixel) = frame.format else {
            return Err(Error::new(
                Kind::Unsupported,
                "NVENC can import only a D3D11 shared texture on Windows",
            ));
        };
        let (wanted, _) = super::config::pixel_format(config);
        if pixel != wanted || frame.width != config.width || frame.height != config.height {
            return Err(Error::new(
                Kind::InvalidInput,
                "Submitted D3D11 texture differs from the negotiated NVENC dimensions or layout",
            ));
        }
        let lease = match d3d11::acquire(&self.device, &frame.resource, logger) {
            Ok(lease) => lease,
            Err(TextureError::Busy) => return Ok(None),
            Err(TextureError::Driver(_)) => {
                return Err(Error::new(
                    Kind::Unavailable,
                    "The selected NVIDIA adapter could not acquire this D3D11 texture",
                ));
            }
        };
        let texture = lease.texture();
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the COM texture is owned by lease, held until encoding completes.
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Width != frame.width
            || desc.Height != frame.height
            || desc.Format != dxgi_format(pixel)?
            || desc.SampleDesc.Count != 1
            || desc.MipLevels != 1
            || frame.subresource_index >= desc.ArraySize
        {
            return Err(Error::new(
                Kind::InvalidInput,
                "The D3D11 texture resource does not match its NVENC frame descriptor",
            ));
        }
        Ok(Some((
            register(
                texture,
                frame.subresource_index,
                frame.width,
                frame.height,
                format,
            ),
            lease,
        )))
    }

    pub(super) fn cleanup(&mut self) -> Result<()> {
        let cuda = self
            .cuda444
            .take()
            .map(|mut cuda| cuda.cleanup())
            .transpose();
        self.texture.take();
        cuda.map(|_| ())
    }
}

fn register(
    texture: &ID3D11Texture2D,
    subresource: u32,
    width: u32,
    height: u32,
    format: _NV_ENC_BUFFER_FORMAT,
) -> NV_ENC_REGISTER_RESOURCE {
    NV_ENC_REGISTER_RESOURCE {
        resourceType: _NV_ENC_INPUT_RESOURCE_TYPE_NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX,
        width,
        height,
        pitch: 0,
        subResourceIndex: subresource,
        resourceToRegister: texture.as_raw(),
        bufferFormat: format,
        bufferUsage: _NV_ENC_BUFFER_USAGE_NV_ENC_INPUT_IMAGE,
        ..Default::default()
    }
}

fn pack_planes(frame: &CpuFrame, stride: usize) -> Result<Vec<u8>> {
    let rows = frame.height as usize;
    let len = stride
        .checked_mul(rows + rows / 2)
        .filter(|length| *length <= super::MAX_OUTPUT)
        .ok_or_else(|| {
            Error::new(
                Kind::InvalidInput,
                "D3D11 input exceeds the NVENC upload budget",
            )
        })?;
    let mut packed = Vec::with_capacity(len);
    for (plane, rows) in frame.planes.iter().zip([rows, rows / 2]) {
        for row in 0..rows {
            let start = plane.offset + row * plane.stride;
            packed.extend_from_slice(&frame.bytes[start..start + stride]);
        }
    }
    Ok(packed)
}
