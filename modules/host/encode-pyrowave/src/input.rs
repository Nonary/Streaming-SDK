use super::native::CpuBuffer;
use std::ptr;
use vibeshine_sdk::encoder::{
    BitDepth, Chroma, ColorInfo, ColorRange, ColorSpace, CpuFrame, EncoderConfig, EncoderError,
    EncoderErrorKind, EncoderResult, PixelFormat,
};

fn unsupported(reason: &'static str) -> EncoderError {
    EncoderError::new(EncoderErrorKind::Unsupported, reason)
        .with_requirement("The negotiated PyroWave color space, range and input format")
}

fn invalid(reason: &'static str) -> EncoderError {
    EncoderError::new(EncoderErrorKind::InvalidInput, reason)
}

pub(super) struct CpuInput {
    planes: [Vec<u8>; 3],
    strides: [usize; 3],
    width: i32,
    height: i32,
    format: i32,
}

impl CpuInput {
    pub fn allocate(config: &EncoderConfig) -> Self {
        let width = config.width as usize;
        let height = config.height as usize;
        let yuv444 = config.chroma == Chroma::Yuv444;
        let sample_bytes = if config.bit_depth == BitDepth::Ten {
            2
        } else {
            1
        };
        let chroma_width = if yuv444 { width } else { width.div_ceil(2) };
        let chroma_height = if yuv444 { height } else { height.div_ceil(2) };
        let strides = [
            width * sample_bytes,
            chroma_width * sample_bytes,
            chroma_width * sample_bytes,
        ];
        let format = match (sample_bytes, yuv444) {
            (1, false) => 1, // YUV420P
            (1, true) => 2,  // YUV444P
            (2, false) => 3, // YUV420P10
            (2, true) => 4,  // YUV444P10
            _ => unreachable!(),
        };
        Self {
            planes: std::array::from_fn(|i| {
                let rows = if i == 0 { height } else { chroma_height };
                vec![0; strides[i] * rows]
            }),
            strides,
            width: config.width as i32,
            height: config.height as i32,
            format,
        }
    }

    pub fn buffer(&mut self) -> CpuBuffer {
        let size = self.planes.each_ref().map(Vec::len);
        let mut data = [ptr::null_mut(); 3];
        for (output, input) in data.iter_mut().zip(&mut self.planes) {
            *output = input.as_mut_ptr().cast();
        }
        CpuBuffer {
            data,
            stride: self.strides,
            size,
            width: self.width,
            height: self.height,
            format: self.format,
        }
    }

    pub fn fill(&mut self, frame: &CpuFrame, config: &EncoderConfig) -> EncoderResult<()> {
        if frame.width != config.width || frame.height != config.height {
            return Err(invalid(
                "The CPU frame does not match the negotiated PyroWave geometry",
            ));
        }
        match frame.format {
            PixelFormat::Rgba8
            | PixelFormat::Bgra8
            | PixelFormat::Rgb10a2
            | PixelFormat::Bgr10a2 => self.copy_rgb(frame, config),
            PixelFormat::Nv12
            | PixelFormat::P010
            | PixelFormat::I420
            | PixelFormat::I444
            | PixelFormat::I420P10
            | PixelFormat::I444P10 => self.copy_yuv(frame, config),
            _ => Err(unsupported(
                "This CPU pixel format is incompatible with PyroWave",
            )),
        }
    }

    fn copy_yuv(&mut self, frame: &CpuFrame, config: &EncoderConfig) -> EncoderResult<()> {
        let source = frame
            .color
            .as_ref()
            .ok_or_else(|| unsupported("CPU YUV input must identify its color space and range"))?;
        if source.space != config.color.space || source.range != config.color.range {
            return Err(unsupported(
                "CPU YUV input does not match the negotiated color space and range",
            ));
        }
        let (chroma, depth, semi_planar) = match frame.format {
            PixelFormat::Nv12 => (Chroma::Yuv420, BitDepth::Eight, true),
            PixelFormat::P010 => (Chroma::Yuv420, BitDepth::Ten, true),
            PixelFormat::I420 => (Chroma::Yuv420, BitDepth::Eight, false),
            PixelFormat::I444 => (Chroma::Yuv444, BitDepth::Eight, false),
            PixelFormat::I420P10 => (Chroma::Yuv420, BitDepth::Ten, false),
            PixelFormat::I444P10 => (Chroma::Yuv444, BitDepth::Ten, false),
            _ => unreachable!(),
        };
        if config.chroma != chroma || config.bit_depth != depth {
            return Err(unsupported(
                "CPU YUV input must match the negotiated chroma and bit depth",
            ));
        }
        let copy = |source: &[u8], dest: &mut [u8], plane: u8| {
            if depth == BitDepth::Ten {
                let step = if semi_planar && plane != 0 { 4 } else { 2 };
                let offset = if semi_planar && plane == 2 { 2 } else { 0 };
                for (word, out) in source[offset..]
                    .chunks(step)
                    .zip(dest.as_chunks_mut::<2>().0)
                {
                    let word = u16::from_le_bytes([word[0], word[1]]);
                    // P010 uses the ten high bits. The native planar API requires ten low bits.
                    let word = if semi_planar {
                        word >> 6
                    } else {
                        word.min(1023)
                    };
                    out.copy_from_slice(&word.to_le_bytes());
                }
            } else if semi_planar && plane != 0 {
                let offset = usize::from(plane == 2);
                for (&value, sample) in source[offset..].iter().step_by(2).zip(dest) {
                    *sample = value;
                }
            } else {
                dest.copy_from_slice(source);
            }
        };
        for index in 0..self.planes.len() {
            let source_index = if semi_planar && index > 0 { 1 } else { index };
            let stride = self.strides[index];
            let source_stride = if semi_planar && index > 0 {
                stride * 2
            } else {
                stride
            };
            for (row, dest) in self.planes[index].chunks_exact_mut(stride).enumerate() {
                let pixels = row_bytes(frame, source_index, row, source_stride).map_err(invalid)?;
                copy(pixels, dest, index as u8);
            }
        }
        Ok(())
    }

    fn copy_rgb(&mut self, frame: &CpuFrame, config: &EncoderConfig) -> EncoderResult<()> {
        let hdr = config.color.space == ColorSpace::Bt2020Pq;
        let ten_bit_input = matches!(frame.format, PixelFormat::Rgb10a2 | PixelFormat::Bgr10a2);
        if hdr && !ten_bit_input {
            return Err(unsupported(
                "PyroWave HDR10 requires a ten-bit PQ RGB input",
            ));
        }
        if frame
            .color
            .as_ref()
            .is_some_and(|color| color.range != ColorRange::Full)
            || hdr
                != frame
                    .color
                    .as_ref()
                    .is_some_and(|color| color.space == ColorSpace::Bt2020Pq)
        {
            return Err(unsupported(
                "The RGB input does not match the negotiated HDR transfer or full RGB range",
            ));
        }

        // Unspecified packed RGB follows the capture route's sRGB default.
        // A YCbCr matrix changes representation, not RGB primaries or transfer.
        let source_space = frame.color.map_or(ColorSpace::Srgb, |color| color.space);
        let transfer = match (source_space, config.color.space) {
            (source, target) if source == target => None,
            (ColorSpace::Srgb, ColorSpace::Bt709) | (ColorSpace::Bt709, ColorSpace::Srgb) => {
                let maximum = if ten_bit_input { 1023 } else { 255 };
                let table: Vec<f32> = (0..=maximum)
                    .map(|value| convert_sdr_transfer(value as f32 / maximum as f32, source_space))
                    .collect();
                Some((table, maximum as f32))
            }
            _ => {
                return Err(unsupported(
                    "The RGB input primaries or transfer do not match the negotiated output",
                ));
            }
        };

        let ten_bit = config.bit_depth == BitDepth::Ten;
        let coefficients = color_coefficients(&config.color, ten_bit);
        let yuv444 = config.chroma == Chroma::Yuv444;
        let step = if yuv444 { 1 } else { 2 };
        let height = frame.height as usize;
        let width = frame.width as usize;
        for y in (0..height).step_by(step) {
            let rows = [
                row_bytes(frame, 0, y, width * 4).map_err(invalid)?,
                row_bytes(frame, 0, (y + 1).min(height - 1), width * 4).map_err(invalid)?,
            ];
            for x in (0..width).step_by(step) {
                let mut rgb_sum = [0.0; 3];
                for (dy, row) in rows.iter().enumerate().take(step) {
                    for dx in 0..step {
                        let col = (x + dx).min(width - 1);
                        let mut rgb = unpack_rgb(&row[col * 4..col * 4 + 4], frame.format);
                        if let Some((table, maximum)) = &transfer {
                            rgb = rgb.map(|value| table[(value * maximum).round() as usize]);
                        }
                        for (sum, value) in rgb_sum.iter_mut().zip(rgb) {
                            *sum += value;
                        }
                        self.write_sample(
                            0,
                            col,
                            (y + dy).min(height - 1),
                            &coefficients[1],
                            rgb,
                            ten_bit,
                        );
                    }
                }
                let rgb_avg = rgb_sum.map(|sum| sum / (step * step) as f32);
                self.write_sample(1, x / step, y / step, &coefficients[2], rgb_avg, ten_bit);
                self.write_sample(2, x / step, y / step, &coefficients[0], rgb_avg, ten_bit);
            }
        }
        Ok(())
    }

    fn write_sample(
        &mut self,
        plane: usize,
        x: usize,
        y: usize,
        row: &[f32; 4],
        rgb: [f32; 3],
        ten_bit: bool,
    ) {
        let value = (row[0] * rgb[0] + row[1] * rgb[1] + row[2] * rgb[2] + row[3]).clamp(0.0, 1.0);
        let stride = self.strides[plane];
        if ten_bit {
            let index = y * stride + 2 * x;
            let word = (value * 1023.0).round() as u16;
            self.planes[plane][index..index + 2].copy_from_slice(&word.to_le_bytes());
        } else {
            self.planes[plane][y * stride + x] = (value * 255.0).round() as u8;
        }
    }
}

fn row_bytes(
    frame: &CpuFrame,
    plane: usize,
    row: usize,
    active: usize,
) -> Result<&[u8], &'static str> {
    const INVALID: &str = "The CPU frame contains a missing or invalid plane layout";
    let plane = frame.planes.get(plane).ok_or(INVALID)?;
    if plane.stride < active {
        return Err(INVALID);
    }
    let start = row
        .checked_mul(plane.stride)
        .and_then(|row| row.checked_add(plane.offset))
        .ok_or(INVALID)?;
    let end = start.checked_add(active).ok_or(INVALID)?;
    frame.bytes.get(start..end).ok_or(INVALID)
}

/// Convert between the distinct sRGB and BT.709 SDR transfer curves. Both
/// use the same primaries and white point; wider-gamut conversions require a
/// separate color transform and are rejected above rather than mislabeled.
fn convert_sdr_transfer(value: f32, source: ColorSpace) -> f32 {
    if source == ColorSpace::Srgb {
        let linear = if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        };
        if linear < 0.018 {
            linear * 4.5
        } else {
            1.099 * linear.powf(0.45) - 0.099
        }
    } else {
        let linear = if value < 0.081 {
            value / 4.5
        } else {
            ((value + 0.099) / 1.099).powf(1.0 / 0.45)
        };
        if linear <= 0.0031308 {
            linear * 12.92
        } else {
            1.055 * linear.powf(1.0 / 2.4) - 0.055
        }
    }
}

fn unpack_rgb(bytes: &[u8], format: PixelFormat) -> [f32; 3] {
    match format {
        PixelFormat::Rgba8 => [bytes[0], bytes[1], bytes[2]].map(|v| f32::from(v) / 255.0),
        PixelFormat::Bgra8 => [bytes[2], bytes[1], bytes[0]].map(|v| f32::from(v) / 255.0),
        PixelFormat::Rgb10a2 | PixelFormat::Bgr10a2 => {
            let packed = u32::from_le_bytes(bytes.try_into().expect("32-bit packed pixel"));
            let channels = [packed & 1023, (packed >> 10) & 1023, (packed >> 20) & 1023];
            let [a, g, b] = channels.map(|v| v as f32 / 1023.0);
            if format == PixelFormat::Rgb10a2 {
                [a, g, b]
            } else {
                [b, g, a]
            }
        }
        _ => unreachable!(),
    }
}

/// Affine RGB to Y'CbCr rows in the native shader's Cr, Y, Cb order.
pub(super) fn color_coefficients(color: &ColorInfo, ten_bit: bool) -> [[f32; 4]; 3] {
    let (kr, kb) = match color.space {
        ColorSpace::Bt601 => (0.299, 0.114),
        ColorSpace::Bt2020 | ColorSpace::Bt2020Pq => (0.2627, 0.0593),
        _ => (0.2126, 0.0722),
    };
    let kg = 1.0 - kr - kb;
    let (code_scale, maximum) = if ten_bit { (4.0, 1023.0) } else { (1.0, 255.0) };
    let (luma_gain, luma_offset, chroma_gain) = if color.range == ColorRange::Limited {
        (
            219.0 * code_scale / maximum,
            16.0 * code_scale / maximum,
            224.0 * code_scale / maximum,
        )
    } else {
        (1.0, 0.0, 1.0)
    };
    let midpoint = 128.0 * code_scale / maximum;
    let cb_scale = chroma_gain / (2.0 * (1.0 - kb));
    let cr_scale = chroma_gain / (2.0 * (1.0 - kr));
    [
        [0.5 * chroma_gain, -kg * cr_scale, -kb * cr_scale, midpoint],
        [kr * luma_gain, kg * luma_gain, kb * luma_gain, luma_offset],
        [-kr * cb_scale, -kg * cb_scale, 0.5 * chroma_gain, midpoint],
    ]
}

#[cfg(test)]
impl CpuInput {
    pub fn luma_for_test(&self) -> &[u8] {
        &self.planes[0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::encoder::{Codec, CpuPlane, FrameKind, FrameRate};

    fn config(output: ColorSpace, format: PixelFormat) -> EncoderConfig {
        let mut config = EncoderConfig::new(
            Codec::PyroWave,
            2,
            2,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            1_000_000,
            FrameKind::Cpu(format),
        );
        config.color.space = output;
        config
    }

    fn gray_frame(source: Option<ColorSpace>, value: u8) -> CpuFrame {
        CpuFrame {
            width: 2,
            height: 2,
            format: PixelFormat::Bgra8,
            color: source.map(|space| ColorInfo {
                space,
                range: ColorRange::Full,
                hdr: None,
            }),
            sequence: 1,
            timestamp_ns: 0,
            bytes: [value, value, value, 255].repeat(4),
            planes: vec![CpuPlane {
                offset: 0,
                stride: 8,
            }],
        }
    }

    #[test]
    fn cpu_rgb_converts_srgb_and_bt709_transfer_before_ycbcr() {
        for (source, target, expected_luma) in [
            (Some(ColorSpace::Srgb), ColorSpace::Bt709, 115_u8),
            (None, ColorSpace::Bt709, 115_u8),
            (Some(ColorSpace::Bt709), ColorSpace::Srgb, 136_u8),
            (Some(ColorSpace::Bt709), ColorSpace::Bt709, 126_u8),
        ] {
            let config = config(target, PixelFormat::Bgra8);
            let mut input = CpuInput::allocate(&config);
            input.fill(&gray_frame(source, 128), &config).unwrap();
            assert!(
                input
                    .luma_for_test()
                    .iter()
                    .all(|value| value.abs_diff(expected_luma) <= 1),
                "unexpected luma for {source:?} to {target:?}: {:?}",
                input.luma_for_test()
            );
        }
    }

    #[test]
    fn cpu_rgb_refuses_unimplemented_primaries_conversion() {
        for (source, target) in [
            (ColorSpace::Bt2020, ColorSpace::Bt709),
            (ColorSpace::Bt709, ColorSpace::Bt2020),
            (ColorSpace::Bt601, ColorSpace::Bt709),
        ] {
            let config = config(target, PixelFormat::Bgra8);
            let mut input = CpuInput::allocate(&config);
            let error = input
                .fill(&gray_frame(Some(source), 128), &config)
                .unwrap_err();
            assert_eq!(error.kind(), EncoderErrorKind::Unsupported);
            assert!(error.reason().contains("primaries or transfer"));
            assert!(error.requirement().unwrap().contains("color space"));
        }
    }

    #[test]
    fn cpu_rgb_distinguishes_malformed_storage_from_unsupported_color() {
        let config = config(ColorSpace::Bt709, PixelFormat::Bgra8);
        let mut input = CpuInput::allocate(&config);
        let mut frame = gray_frame(Some(ColorSpace::Srgb), 128);
        frame.bytes.clear();
        let error = input.fill(&frame, &config).unwrap_err();
        assert_eq!(error.kind(), EncoderErrorKind::InvalidInput);
    }

    #[test]
    fn cpu_rgb_accepts_matching_wide_gamut_and_pq() {
        let wide_config = config(ColorSpace::Bt2020, PixelFormat::Bgra8);
        let mut input = CpuInput::allocate(&wide_config);
        input
            .fill(&gray_frame(Some(ColorSpace::Bt2020), 128), &wide_config)
            .unwrap();
        assert!(
            input
                .luma_for_test()
                .iter()
                .all(|value| value.abs_diff(126) <= 1)
        );

        let mut config = config(ColorSpace::Bt2020Pq, PixelFormat::Rgb10a2);
        config.bit_depth = BitDepth::Ten;
        let pixel = 512_u32 | (512 << 10) | (512 << 20) | (3 << 30);
        let frame = CpuFrame {
            width: 2,
            height: 2,
            format: PixelFormat::Rgb10a2,
            color: Some(ColorInfo {
                space: ColorSpace::Bt2020Pq,
                range: ColorRange::Full,
                hdr: None,
            }),
            sequence: 1,
            timestamp_ns: 0,
            bytes: pixel.to_le_bytes().repeat(4),
            planes: vec![CpuPlane {
                offset: 0,
                stride: 8,
            }],
        };
        let mut input = CpuInput::allocate(&config);
        input.fill(&frame, &config).unwrap();
        assert!(
            input
                .luma_for_test()
                .as_chunks::<2>()
                .0
                .iter()
                .all(|word| u16::from_le_bytes(*word).abs_diff(503) <= 1)
        );
    }
}
