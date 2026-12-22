//! Stage a shared capture texture while retaining its producer lease.
#![allow(unsafe_code)]

use super::{self as d3d11};
use std::{ptr, thread, time::Duration};
use vibeshine_sdk::encoder::{
    CpuFrame, CpuPlane, EncoderError, EncoderErrorKind, EncoderResult, NativeFormat, NativeFrame,
    PixelFormat,
};
use vibeshine_sdk::logging::Logger;
use windows::Win32::Graphics::{Direct3D11::*, Dxgi::Common::*};

pub(crate) struct Readback {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    staging: Option<ID3D11Texture2D>,
}

impl Readback {
    #[cfg(vibeshine_ffmpeg)]
    pub fn open(adapter: Option<&str>, vendor: u32) -> EncoderResult<Self> {
        let (device, context) = d3d11::open(adapter, vendor).map_err(|error| {
            EncoderError::new(
                EncoderErrorKind::Unavailable,
                format!(
                    "D3D11 could not open the selected hardware adapter (HRESULT {:#x})",
                    error.code().0
                ),
            )
        })?;
        Ok(Self::with_device(device, context))
    }

    pub fn with_device(device: ID3D11Device, context: ID3D11DeviceContext) -> Self {
        Self {
            device,
            context,
            staging: None,
        }
    }

    #[cfg(vibeshine_ffmpeg)]
    pub fn device(&self) -> *mut std::ffi::c_void {
        use windows::core::Interface;
        self.device.as_raw()
    }

    #[cfg(vibeshine_ffmpeg)]
    pub fn probe_image(&self, cpu: CpuFrame) -> EncoderResult<d3d11::probe::ProbeImage> {
        d3d11::probe::ProbeImage::new(&self.device, cpu)
    }

    #[cfg(vibeshine_ffmpeg)]
    pub fn graphics(&self) -> (ID3D11Device, ID3D11DeviceContext) {
        (self.device.clone(), self.context.clone())
    }

    pub fn qualify(&mut self, width: u32, height: u32, format: PixelFormat) -> EncoderResult<()> {
        self.ensure_staging(width, height, texture_format(format)?)
    }

    pub fn read(
        &mut self,
        frame: &NativeFrame,
        logger: &Logger,
    ) -> EncoderResult<Option<CpuFrame>> {
        let Some((format, lease)) = self.acquire_matching(frame, logger)? else {
            return Ok(None);
        };
        self.qualify(frame.width, frame.height, format)?;
        let staging = self.staging.as_ref().expect("staging allocated above");
        let completion = self.completion_query()?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // A successful Map waits for the earlier copy. If Map fails, the event
        // query independently proves when the GPU stopped reading the producer's
        // texture. In both cases the frame and TextureLease remain in this scope.
        let map_result = unsafe {
            self.copy_frame(frame, &lease, staging, &completion);
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        };
        if let Err(error) = map_result {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                logger.log_warning("Could not map the captured D3D11 frame", "The GPU staging map failed after the copy was queued", "The encoder will hold the texture until the GPU completes the copy or the device is removed.")
            }));
            let _ = self.finish_copy(&completion, logger);
            return Err(driver_error("D3D11 staging readback", &error));
        }
        let map = Mapped {
            context: &self.context,
            staging,
            data: mapped,
        };
        copy_frame(frame, format, &map).map(Some)
    }

    #[cfg(vibeshine_ffmpeg)]
    pub fn copy_video_surface(
        &self,
        frame: &NativeFrame,
        logger: &Logger,
    ) -> EncoderResult<Option<ID3D11Texture2D>> {
        let NativeFormat::D3d11Texture(format @ (PixelFormat::Nv12 | PixelFormat::P010)) =
            frame.format
        else {
            return Err(unsupported(
                "Direct D3D11 copy requires an NV12 or P010 video texture",
            ));
        };
        let texture = self.allocate_video_surface(frame.width, frame.height, format)?;
        let completion = self.completion_query()?;
        let Some((_, lease)) = self.acquire_matching(frame, logger)? else {
            return Ok(None);
        };
        // Wait for definite completion, or verified device removal, before
        // releasing either the producer's texture or its synchronization key.
        unsafe { self.copy_frame(frame, &lease, &texture, &completion) };
        self.finish_copy(&completion, logger)?;
        Ok(Some(texture))
    }

    #[cfg(vibeshine_ffmpeg)]
    pub fn allocate_video_surface(
        &self,
        width: u32,
        height: u32,
        format: PixelFormat,
    ) -> EncoderResult<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: texture_format(format)?,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        // Prepare an independent output before acquiring the producer's lease.
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(|error| driver_error("D3D11 video copy allocation", &error))?;
        texture.ok_or_else(|| unsupported("D3D11 returned no video copy texture"))
    }

    fn acquire_matching(
        &self,
        frame: &NativeFrame,
        logger: &Logger,
    ) -> EncoderResult<Option<(PixelFormat, d3d11::TextureLease)>> {
        let NativeFormat::D3d11Texture(format) = frame.format else {
            return Err(unsupported(
                "Only shared D3D11 textures can use Windows readback",
            ));
        };
        let expected = texture_format(format)?;
        let lease = match d3d11::acquire(&self.device, &frame.resource, logger) {
            Ok(lease) => lease,
            Err(d3d11::TextureError::Busy) => return Ok(None),
            Err(d3d11::TextureError::Driver(error)) => {
                return Err(driver_error("D3D11 shared texture acquisition", &error));
            }
        };
        let mut description = D3D11_TEXTURE2D_DESC::default();
        // Inspect the actual shared resource rather than trusting the frame header.
        unsafe { lease.texture().GetDesc(&mut description) };
        if description.Format != expected
            || description.SampleDesc.Count != 1
            || description.MipLevels == 0
            || frame.subresource_index
                >= description.ArraySize.saturating_mul(description.MipLevels)
        {
            return Err(invalid(
                "The shared D3D11 texture format or subresource does not match the frame",
            ));
        }
        let level = frame.subresource_index % description.MipLevels;
        if description.Width.checked_shr(level).unwrap_or(0).max(1) != frame.width
            || description.Height.checked_shr(level).unwrap_or(0).max(1) != frame.height
        {
            return Err(invalid(
                "The shared texture dimensions did not match the capture frame",
            ));
        }
        Ok(Some((format, lease)))
    }

    fn completion_query(&self) -> EncoderResult<ID3D11Query> {
        let mut completion = None;
        let query_description = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        unsafe {
            self.device
                .CreateQuery(&query_description, Some(&mut completion))
        }
        .map_err(|error| driver_error("D3D11 copy completion query setup", &error))?;
        completion.ok_or_else(|| unsupported("D3D11 returned no copy completion query"))
    }

    /// The caller keeps source, destination and query alive until the
    /// immediate context has proved that the copy has settled.
    unsafe fn copy_frame(
        &self,
        frame: &NativeFrame,
        source: &d3d11::TextureLease,
        target: &ID3D11Texture2D,
        completion: &ID3D11Query,
    ) {
        unsafe {
            self.context.CopySubresourceRegion(
                target,
                0,
                0,
                0,
                0,
                source.texture(),
                frame.subresource_index,
                None,
            );
            self.context.End(completion);
        }
    }

    fn finish_copy(&self, completion: &ID3D11Query, logger: &Logger) -> EncoderResult<()> {
        unsafe { self.context.Flush() };
        let started = std::time::Instant::now();
        let mut reported = false;
        loop {
            let mut done: i32 = 0;
            let query = unsafe {
                self.context
                    .GetData(completion, Some((&mut done as *mut i32).cast()), 4, 0)
            };
            if query.is_ok() && done != 0 {
                return Ok(());
            }
            if let Err(error) = unsafe { self.device.GetDeviceRemovedReason() } {
                return Err(driver_error("D3D11 device during video copy", &error));
            }
            if !reported && started.elapsed() >= Duration::from_millis(100) {
                reported = true;
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    logger.log_warning(
                        "The D3D11 video copy is delayed",
                        "The GPU has not signaled the copy-completion query",
                        "The provider will hold the source lease until the GPU stops reading it.",
                    )
                }));
            }
            // The layer host supervises retirement separately if the device is
            // stalled. The old provider keeps the lease until this wait settles.
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn ensure_staging(
        &mut self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> EncoderResult<()> {
        if self.staging.as_ref().is_some_and(|texture| {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { texture.GetDesc(&mut desc) };
            desc.Width == width && desc.Height == height && desc.Format == format
        }) {
            return Ok(());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut texture = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(|error| driver_error("D3D11 staging allocation", &error))?;
        self.staging =
            Some(texture.ok_or_else(|| unsupported("D3D11 returned no staging texture"))?);
        Ok(())
    }
}

struct Mapped<'a> {
    context: &'a ID3D11DeviceContext,
    staging: &'a ID3D11Texture2D,
    data: D3D11_MAPPED_SUBRESOURCE,
}

impl Drop for Mapped<'_> {
    fn drop(&mut self) {
        unsafe { self.context.Unmap(self.staging, 0) };
    }
}

fn copy_frame(
    frame: &NativeFrame,
    format: PixelFormat,
    map: &Mapped<'_>,
) -> EncoderResult<CpuFrame> {
    if frame.width > 16384 || frame.height > 16384 {
        return Err(invalid(
            "The mapped D3D11 texture exceeds its dimension limit",
        ));
    }
    let width = frame.width as usize;
    let height = frame.height as usize;
    let (luma_stride, chroma) = match format {
        PixelFormat::Nv12 => (width, Some((width.div_ceil(2) * 2, height.div_ceil(2)))),
        PixelFormat::P010 => (width * 2, Some((width.div_ceil(2) * 4, height.div_ceil(2)))),
        _ => (width * 4, None),
    };
    let plane_shapes = std::iter::once((luma_stride, height)).chain(chroma);
    let mut result = CpuFrame {
        width: frame.width,
        height: frame.height,
        format,
        color: frame.color,
        timestamp_ns: frame.timestamp_ns,
        sequence: frame.sequence,
        bytes: Vec::new(),
        planes: Vec::new(),
    };
    let data = map.data.pData.cast::<u8>();
    let pitch = map.data.RowPitch as usize;
    if data.is_null() {
        return Err(invalid("The mapped D3D11 texture has an invalid layout"));
    }
    let mut mapped_offset = 0;
    for (stride, rows) in plane_shapes {
        let offset = result.bytes.len();
        let Some(end) = rows
            .checked_mul(stride)
            .and_then(|span| span.checked_add(offset))
            .filter(|end| *end <= 128 * 1024 * 1024)
        else {
            return Err(invalid(
                "The mapped D3D11 texture exceeds its readback limit",
            ));
        };
        if stride > pitch
            || rows
                .checked_mul(pitch)
                .and_then(|span| span.checked_add(mapped_offset))
                .is_none_or(|span| span > isize::MAX as usize)
        {
            return Err(invalid("The mapped D3D11 texture has an invalid layout"));
        }
        result.planes.push(CpuPlane { offset, stride });
        result.bytes.resize(end, 0);
        for (row, output) in result.bytes[offset..end]
            .chunks_exact_mut(stride)
            .enumerate()
        {
            // NV12 and P010 put chroma after luma in the mapped resource.
            unsafe {
                ptr::copy_nonoverlapping(
                    data.add(mapped_offset + pitch * row),
                    output.as_mut_ptr(),
                    stride,
                )
            };
        }
        mapped_offset += rows * pitch;
    }
    Ok(result)
}

fn driver_error(operation: &str, error: &windows::core::Error) -> EncoderError {
    EncoderError::new(
        EncoderErrorKind::Failed,
        format!("{operation} failed (HRESULT {:#x})", error.code().0),
    )
}

fn invalid(reason: &str) -> EncoderError {
    EncoderError::new(EncoderErrorKind::InvalidInput, reason)
}
fn unsupported(reason: &str) -> EncoderError {
    EncoderError::new(EncoderErrorKind::Unsupported, reason)
}

fn texture_format(format: PixelFormat) -> EncoderResult<DXGI_FORMAT> {
    Ok(match format {
        PixelFormat::Rgba8 => DXGI_FORMAT_R8G8B8A8_UNORM,
        PixelFormat::Bgra8 => DXGI_FORMAT_B8G8R8A8_UNORM,
        PixelFormat::Rgb10a2 => DXGI_FORMAT_R10G10B10A2_UNORM,
        PixelFormat::Nv12 => DXGI_FORMAT_NV12,
        PixelFormat::P010 => DXGI_FORMAT_P010,
        _ => {
            return Err(unsupported(
                "The D3D11 texture format cannot be staged for CPU access",
            ));
        }
    })
}
