//! Publish a synthetic D3D11 texture using the same lease as captured frames.
#![allow(unsafe_code)]

use std::num::NonZeroUsize;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::sync::Arc;
use vibeshine_sdk::encoder::{
    ColorInfo, ColorRange, ColorSpace, CpuFrame, CpuPlane, EncoderConfig, EncoderError as Error,
    EncoderErrorKind as Kind, EncoderResult as Result, FrameKind, NativeFormat, NativeFrame,
    NativeResource, NativeSync, PixelFormat,
};
use windows::Win32::Graphics::{
    Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
        D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11Texture2D,
    },
    Dxgi::{Common::DXGI_SAMPLE_DESC, DXGI_SHARED_RESOURCE_READ, IDXGIResource1},
};
use windows::core::Interface;

#[cfg(all(feature = "native-nvenc", target_pointer_width = "64"))]
pub(crate) fn make_texture(device: &ID3D11Device, frame: CpuFrame) -> Result<NativeFrame> {
    let sequence = frame.sequence;
    let timestamp_ns = frame.timestamp_ns;
    Ok(ProbeImage::new(device, frame)?.frame(sequence, timestamp_ns))
}

pub(crate) fn is_scrgb_hdr(config: &EncoderConfig) -> bool {
    config.input == FrameKind::Native(NativeFormat::D3d11Texture(PixelFormat::Rgba16Float))
        && config.color.space == ColorSpace::Bt2020Pq
}

pub(crate) fn scrgb_pattern(
    config: &EncoderConfig,
    sequence: u64,
    timestamp_ns: u64,
) -> Result<CpuFrame> {
    let stride = config.width as usize * 8;
    let len = stride
        .checked_mul(config.height as usize)
        .filter(|&len| len != 0 && len <= 128 * 1024 * 1024)
        .ok_or_else(|| {
            Error::new(
                Kind::InvalidInput,
                "The scRGB probe texture exceeds its byte limit",
            )
        })?;
    let mut bytes = vec![0; len];
    // Binary16 1.0 and 12.5 represent 80 and 1000 cd/m² in Windows scRGB.
    for row in bytes.chunks_exact_mut(stride) {
        for (x, pixel) in row.chunks_exact_mut(8).enumerate() {
            let value: u16 = if x < config.width as usize / 2 {
                0x3c00
            } else {
                0x4a40
            };
            for (sample, component) in pixel.chunks_exact_mut(2).zip([value, value, value, 0x3c00])
            {
                sample.copy_from_slice(&component.to_le_bytes());
            }
        }
    }
    Ok(CpuFrame {
        width: config.width,
        height: config.height,
        format: PixelFormat::Rgba16Float,
        color: Some(ColorInfo {
            space: ColorSpace::Srgb,
            range: ColorRange::Full,
            hdr: config.color.hdr,
        }),
        sequence,
        timestamp_ns,
        bytes,
        planes: vec![CpuPlane { offset: 0, stride }],
    })
}

#[cfg(any(vibeshine_ffmpeg, test))]
pub(crate) fn scrgb_luma(range: ColorRange) -> (u16, u16) {
    let (offset, span) = if range == ColorRange::Full {
        (0.0, 1023.0)
    } else {
        (64.0, 876.0)
    };
    let pq_code = |nits: f64| {
        let normalized = (nits / 10_000.0).powf(2610.0 / 16384.0);
        let pq = ((3424.0 / 4096.0 + (2413.0 / 128.0) * normalized)
            / (1.0 + (2392.0 / 128.0) * normalized))
            .powf(2523.0 / 32.0);
        (offset + span * pq).round() as u16
    };
    (pq_code(80.0), pq_code(1000.0))
}

pub(crate) struct ProbeImage {
    raw: NonZeroUsize,
    owner: Arc<(OwnedHandle, ID3D11Texture2D)>,
    width: u32,
    height: u32,
    format: PixelFormat,
    color: Option<ColorInfo>,
}

impl ProbeImage {
    pub(crate) fn new(device: &ID3D11Device, frame: CpuFrame) -> Result<Self> {
        frame.validate()?;
        let format = super::convert::texture_format(frame.format)?;
        let width = frame.width as usize;
        let height = frame.height as usize;
        let (pitch, rows) = match frame.format {
            PixelFormat::Nv12 | PixelFormat::P010 => {
                if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
                    return Err(Error::new(
                        Kind::InvalidInput,
                        "D3D11 semi-planar probe textures require even dimensions",
                    ));
                }
                (
                    width
                        * if frame.format == PixelFormat::Nv12 {
                            1
                        } else {
                            2
                        },
                    [height, height / 2],
                )
            }
            PixelFormat::Rgba16Float => (width * 8, [height, 0]),
            PixelFormat::Bgra8 | PixelFormat::Rgba8 | PixelFormat::Rgb10a2 => {
                (width * 4, [height, 0])
            }
            _ => {
                return Err(Error::new(
                    Kind::Unsupported,
                    "This pixel format cannot be uploaded to a shared D3D11 probe texture",
                ));
            }
        };
        let size = pitch
            .checked_mul(rows.iter().sum())
            .filter(|size| *size <= 512 * 1024 * 1024)
            .ok_or_else(|| {
                Error::new(
                    Kind::InvalidInput,
                    "The D3D11 probe texture exceeds its byte limit",
                )
            })?;
        let mut pixels = Vec::with_capacity(size);
        for (plane, rows) in frame.planes.iter().zip(rows) {
            for row in 0..rows {
                let start = plane.offset + row * plane.stride;
                pixels.extend_from_slice(&frame.bytes[start..start + pitch]);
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
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0
                | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0) as u32,
            ..Default::default()
        };
        let mut texture = None;
        let initial = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: pitch as u32,
            SysMemSlicePitch: 0,
        };
        // SAFETY: The bytes cover all rows of the single packed or semi-planar subresource.
        unsafe { device.CreateTexture2D(&description, Some(&initial), Some(&mut texture)) }
            .map_err(|_| {
                Error::new(
                    Kind::Unavailable,
                    "D3D11 could not allocate the shared probe texture",
                )
            })?;
        let texture =
            texture.ok_or_else(|| Error::new(Kind::Failed, "D3D11 returned no probe texture"))?;
        let resource = texture.cast::<IDXGIResource1>().map_err(|_| {
            Error::new(Kind::Unavailable, "D3D11 could not share the probe texture")
        })?;
        // SAFETY: The resource is live, shareable and exported once.
        let handle =
            unsafe { resource.CreateSharedHandle(None, DXGI_SHARED_RESOURCE_READ.0, None) }
                .map_err(|_| {
                    Error::new(
                        Kind::Unavailable,
                        "D3D11 could not export the probe texture",
                    )
                })?;
        let raw = NonZeroUsize::new(handle.0 as usize)
            .filter(|_| !handle.is_invalid())
            .ok_or_else(|| {
                Error::new(
                    Kind::Failed,
                    "D3D11 returned an invalid probe texture handle",
                )
            })?;
        // SAFETY: CreateSharedHandle returned ownership of a nonzero NT handle.
        let owner = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        Ok(Self {
            raw,
            owner: Arc::new((owner, texture)),
            width: frame.width,
            height: frame.height,
            format: frame.format,
            color: frame.color,
        })
    }

    pub(crate) fn frame(&self, sequence: u64, timestamp_ns: u64) -> NativeFrame {
        NativeFrame {
            width: self.width,
            height: self.height,
            format: NativeFormat::D3d11Texture(self.format),
            color: self.color,
            sequence,
            timestamp_ns,
            subresource_index: 0,
            resource: NativeResource::new(
                self.raw,
                NativeSync::WindowsKeyedMutex {
                    acquire_key: 0,
                    release_key: 0,
                },
                self.owner.clone(),
            ),
        }
    }
}
