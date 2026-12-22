//! Convert packed SDR D3D11 readback to encoder-ready NV12 or P010.

use vibeshine_sdk::encoder::{
    BitDepth, Chroma, ColorInfo, ColorRange, ColorSpace, CpuFrame, CpuPlane, EncoderConfig,
    EncoderError as Error, EncoderErrorKind as Kind, EncoderResult as Result, PixelFormat,
};

const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

pub(crate) fn check(config: &EncoderConfig) -> Result<()> {
    if config.chroma != Chroma::Yuv420
        || !matches!(config.color.space, ColorSpace::Bt709 | ColorSpace::Srgb)
    {
        return Err(Error::new(
            Kind::Unsupported,
            "The staged D3D11 RGB route requires SDR BT.709 or sRGB with 4:2:0 output",
        ));
    }
    Ok(())
}

fn transfer_table(source: ColorSpace, output: ColorSpace) -> [f64; 256] {
    std::array::from_fn(|code| {
        let value = code as f64 / 255.0;
        if source == output {
            return value;
        }
        let linear = if source == ColorSpace::Srgb {
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        } else if value < 0.081 {
            value / 4.5
        } else {
            ((value + 0.099) / 1.099).powf(1.0 / 0.45)
        };
        if output == ColorSpace::Srgb {
            if linear <= 0.0031308 {
                linear * 12.92
            } else {
                1.055 * linear.powf(1.0 / 2.4) - 0.055
            }
        } else if linear < 0.018 {
            linear * 4.5
        } else {
            1.099 * linear.powf(0.45) - 0.099
        }
    })
}

pub(crate) fn convert(frame: &CpuFrame, config: &EncoderConfig) -> Result<CpuFrame> {
    check(config)?;
    frame.validate()?;
    if frame.width != config.width
        || frame.height != config.height
        || !matches!(frame.format, PixelFormat::Bgra8 | PixelFormat::Rgba8)
    {
        return Err(Error::new(
            Kind::Unsupported,
            "The staged D3D11 RGB texture must match the output dimensions",
        ));
    }
    let color = frame.color.unwrap_or(ColorInfo {
        range: ColorRange::Full,
        space: ColorSpace::Srgb,
        hdr: None,
    });
    if color.range != ColorRange::Full
        || !matches!(color.space, ColorSpace::Srgb | ColorSpace::Bt709)
    {
        return Err(Error::new(
            Kind::Unsupported,
            "The staged D3D11 RGB texture must contain full-range sRGB or BT.709",
        ));
    }

    let ten_bit = config.bit_depth == BitDepth::Ten;
    let bytes_per_sample = if ten_bit { 2 } else { 1 };
    let width = frame.width as usize;
    let height = frame.height as usize;
    let pixels = width
        .checked_mul(height)
        .filter(|pixels| *pixels <= MAX_FRAME_BYTES / 3)
        .ok_or_else(|| {
            Error::new(
                Kind::Unsupported,
                "The staged D3D11 frame exceeds the RGB conversion budget",
            )
        })?;
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(Error::new(
            Kind::InvalidInput,
            "YUV 4:2:0 dimensions must be even",
        ));
    }
    let mut bytes = vec![0; (pixels + pixels / 2) * bytes_per_sample];
    let sample_max = if ten_bit { 1023.0 } else { 255.0 };
    let limited = config.color.range == ColorRange::Limited;
    let scaling = if ten_bit { 4.0 } else { 1.0 };
    let y_bias = if limited { 16.0 * scaling } else { 0.0 };
    let y_span = if limited { 219.0 * scaling } else { sample_max };
    let uv_bias = 128.0 * scaling;
    let uv_span = if limited { 224.0 * scaling } else { sample_max };
    let table = transfer_table(color.space, config.color.space);
    let plane = &frame.planes[0];
    let rgb = |x: usize, y: usize| {
        let offset = plane.offset + y * plane.stride + x * 4;
        let p = &frame.bytes[offset..offset + 4];
        let (red, blue) = if frame.format == PixelFormat::Bgra8 {
            (p[2], p[0])
        } else {
            (p[0], p[2])
        };
        let red = table[usize::from(red)];
        let green = table[usize::from(p[1])];
        let blue = table[usize::from(blue)];
        let luma = 0.2126 * red + 0.7152 * green + 0.0722 * blue;
        (luma, (blue - luma) / 1.8556, (red - luma) / 1.5748)
    };
    let mut store = |index: usize, value: f64| {
        let quantized = value.round().clamp(0.0, sample_max) as u16;
        if ten_bit {
            bytes[index * 2..index * 2 + 2].copy_from_slice(&(quantized << 6).to_le_bytes());
        } else {
            bytes[index] = quantized as u8;
        }
    };

    for y in (0..height).step_by(2) {
        for x in (0..width).step_by(2) {
            let (mut u, mut v) = (0.0, 0.0);
            for dy in 0..2 {
                for dx in 0..2 {
                    let (luma, cb, cr) = rgb(x + dx, y + dy);
                    store((y + dy) * width + x + dx, y_bias + y_span * luma);
                    u += cb;
                    v += cr;
                }
            }
            let output = pixels + (y / 2) * width + x;
            store(output, uv_bias + uv_span * u / 4.0);
            store(output + 1, uv_bias + uv_span * v / 4.0);
        }
    }
    let stride = width * bytes_per_sample;
    Ok(CpuFrame {
        width: frame.width,
        height: frame.height,
        format: if ten_bit {
            PixelFormat::P010
        } else {
            PixelFormat::Nv12
        },
        color: Some(config.color),
        sequence: frame.sequence,
        timestamp_ns: frame.timestamp_ns,
        bytes,
        planes: vec![
            CpuPlane { stride, offset: 0 },
            CpuPlane {
                stride,
                offset: stride * height,
            },
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::encoder::{Codec, FrameKind, FrameRate};

    fn fixture() -> (CpuFrame, EncoderConfig) {
        let frame = CpuFrame {
            width: 2,
            height: 2,
            format: PixelFormat::Bgra8,
            color: Some(ColorInfo {
                range: ColorRange::Full,
                space: ColorSpace::Bt709,
                hdr: None,
            }),
            sequence: 12,
            timestamp_ns: 300,
            bytes: vec![0, 0, 0, 0, 255, 255, 255, 0, 0, 0, 0, 0, 255, 255, 255, 0],
            planes: vec![CpuPlane {
                offset: 0,
                stride: 8,
            }],
        };
        let settings = EncoderConfig::new(
            Codec::H264,
            2,
            2,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            1_000_000,
            FrameKind::Cpu(PixelFormat::Bgra8),
        );
        (frame, settings)
    }

    #[test]
    fn black_and_white_use_exact_709_video_range_at_both_depths() {
        let (frame, mut config) = fixture();
        config.color.range = ColorRange::Limited;
        let result = convert(&frame, &config).unwrap();
        assert_eq!(result.bytes, [16, 235, 16, 235, 128, 128]);
        assert_eq!(result.timestamp_ns, frame.timestamp_ns);
        config.bit_depth = BitDepth::Ten;
        assert_eq!(
            convert(&frame, &config).unwrap().bytes,
            [0, 16, 0, 235, 0, 16, 0, 235, 0, 128, 0, 128]
        );
    }

    #[test]
    fn bgra_red_produces_cr_and_rejects_pq() {
        let (mut frame, mut config) = fixture();
        for pixel in frame.bytes.as_chunks_mut::<4>().0 {
            pixel[2] = 255;
            pixel[0] = 0;
            pixel[1] = 0;
        }
        config.color.range = ColorRange::Limited;
        assert_eq!(
            convert(&frame, &config).unwrap().bytes,
            [63, 63, 63, 63, 102, 240]
        );
        config.color.space = ColorSpace::Bt2020Pq;
        assert!(convert(&frame, &config).is_err());
    }

    #[test]
    fn srgb_midpoint_is_transferred_into_bt709() {
        let table = transfer_table(ColorSpace::Srgb, ColorSpace::Bt709);
        assert!((table[128] - 0.4523).abs() < 0.002);
    }
}
