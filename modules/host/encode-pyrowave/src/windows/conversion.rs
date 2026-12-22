//! Shared shader contract for DXGI RGB conversion to PyroWave's three YUV planes.
use super::Result;
use vibeshine_sdk::encoder::{BitDepth, ColorRange, ColorSpace, EncoderConfig};
use windows::{
    Win32::Graphics::Direct3D::{
        D3D_SHADER_MACRO,
        Fxc::{D3DCOMPILE_ENABLE_STRICTNESS, D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile},
        ID3DBlob, ID3DInclude,
    },
    core::{PCSTR, s},
};

const CONVERT: &[u8] = include_bytes!("../../native/windows-convert.hlsl");

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum Transfer {
    Unorm,
    Pq,
    LinearSdr,
    SdrToPq,
    TrueHdrPq,
}

#[allow(unsafe_code)]
pub(super) fn compile(transfer: Transfer, yuv444: bool) -> Result<ID3DBlob> {
    let transfer = match transfer {
        Transfer::Unorm => None,
        Transfer::Pq => Some(s!("PQ")),
        Transfer::LinearSdr => Some(s!("LINEAR")),
        Transfer::SdrToPq => Some(s!("SDR_TO_PQ")),
        Transfer::TrueHdrPq => Some(s!("TRUEHDR_PEAK")),
    };
    let mut defines = [D3D_SHADER_MACRO::default(); 3];
    for (define, name) in defines.iter_mut().zip(
        transfer
            .into_iter()
            .chain((!yuv444).then_some(s!("SUBSAMPLE_420"))),
    ) {
        *define = D3D_SHADER_MACRO {
            Name: name,
            Definition: s!("1"),
        };
    }

    let mut bytecode = None;
    // SAFETY: the byte slice and terminated macro list remain live for the
    // synchronous compiler call. All source includes are expanded at generation.
    unsafe {
        D3DCompile(
            CONVERT.as_ptr().cast(),
            CONVERT.len(),
            PCSTR::null(),
            Some(defines.as_ptr()),
            None::<&ID3DInclude>,
            s!("main_cs"),
            s!("cs_5_0"),
            D3DCOMPILE_ENABLE_STRICTNESS | D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut bytecode,
            None,
        )
    }
    .map_err(|_| "D3DCompiler could not compile the PyroWave RGB conversion shader")?;
    bytecode.ok_or("D3DCompiler returned no PyroWave RGB conversion bytecode")
}

/// Canary's UNORM conversion coefficients in shader b0's Y, U, V order.
/// Calculate in double precision as in the donor, then store one float per word.
pub(super) fn color_constants(config: &EncoderConfig) -> [u32; 16] {
    let (kr, kb) = match config.color.space {
        ColorSpace::Bt601 => (0.299, 0.114),
        ColorSpace::Srgb | ColorSpace::Bt709 => (0.2126, 0.0722),
        ColorSpace::Bt2020 | ColorSpace::Bt2020Pq => (0.2627, 0.0593),
    };
    let kg = 1.0 - kr - kb;
    let scale = if config.bit_depth == BitDepth::Ten {
        4.0
    } else {
        1.0
    };
    let max_code = scale * 256.0 - 1.0;
    let (y_gain, y_offset, uv_gain) = if config.color.range == ColorRange::Full {
        (1.0, 0.0, 1.0)
    } else {
        (
            scale * 219.0 / max_code,
            scale * 16.0 / max_code,
            scale * 224.0 / max_code,
        )
    };
    let uv_offset = scale * 128.0 / max_code;
    [
        kr * y_gain,
        kg * y_gain,
        kb * y_gain,
        y_offset,
        -0.5 * kr / (1.0 - kb) * uv_gain,
        -0.5 * kg / (1.0 - kb) * uv_gain,
        0.5 * uv_gain,
        uv_offset,
        0.5 * uv_gain,
        -0.5 * kg / (1.0 - kr) * uv_gain,
        -0.5 * kb / (1.0 - kr) * uv_gain,
        uv_offset,
        1.0,
        0.0,
        1.0,
        0.0,
    ]
    .map(|value| (value as f32).to_bits())
}

pub(super) fn luminance_constants(value: f32) -> [u32; 4] {
    [value.to_bits(), 0, 0, 0]
}

/// Shader b2. Its mixed integers and floats are passed as raw DWORD values.
pub(super) fn picture_constants(output: [u32; 2], source: Option<([u32; 2], i32)>) -> [u32; 8] {
    let [width, height] = output;
    let Some(([mut source_width, mut source_height], rotation)) =
        source.filter(|([w, h], _)| *w != 0 && *h != 0)
    else {
        return [width, height, 0, 0, 0, 0, 1, 0];
    };
    if rotation & 1 != 0 {
        std::mem::swap(&mut source_width, &mut source_height);
    }
    let source_width = source_width as f32;
    let source_height = source_height as f32;
    let [output_width, output_height] = output.map(|size| size as f32);
    let scale = (output_width / source_width).min(output_height / source_height);
    let content_width = source_width * scale;
    let content_height = source_height * scale;
    [
        width,
        height,
        ((output_width - content_width) * 0.5).to_bits(),
        ((output_height - content_height) * 0.5).to_bits(),
        content_width.recip().to_bits(),
        content_height.recip().to_bits(),
        0,
        rotation as u32,
    ]
}

pub(super) fn dispatch_groups(output: [u32; 2], yuv444: bool) -> [u32; 2] {
    // Each 4:2:0 shader lane handles one 2x2 luma block.
    let pixels_per_group = if yuv444 { 8 } else { 16 };
    output.map(|size| size.div_ceil(pixels_per_group))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::encoder::{
        Chroma, Codec, ColorInfo, FrameKind, FrameRate, NativeFormat, PixelFormat,
    };

    #[test]
    fn compiles_all_donor_transfers_in_both_chroma_layouts() {
        for transfer in [
            Transfer::Unorm,
            Transfer::Pq,
            Transfer::LinearSdr,
            Transfer::SdrToPq,
            Transfer::TrueHdrPq,
        ] {
            for yuv444 in [false, true] {
                assert!(
                    compile(transfer, yuv444).is_ok(),
                    "{transfer:?}, 4:4:4={yuv444}"
                );
            }
        }
    }

    #[test]
    fn b0_holds_limited_pq_luma_and_neutral_chroma_codes() {
        let mut config = EncoderConfig::new(
            Codec::PyroWave,
            1280,
            720,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            80_000_000,
            FrameKind::Native(NativeFormat::D3d11Texture(PixelFormat::Rgba16Float)),
        );
        config.bit_depth = BitDepth::Ten;
        config.chroma = Chroma::Yuv420;
        config.color = ColorInfo {
            space: ColorSpace::Bt2020Pq,
            range: ColorRange::Limited,
            hdr: None,
        };
        let coeff = color_constants(&config).map(f32::from_bits);
        assert_eq!((coeff[3] * 1023.0).round() as u32, 64);
        assert_eq!(
            (coeff[..4].iter().sum::<f32>() * 1023.0).round() as u32,
            940
        );
        assert_eq!((coeff[7] * 1023.0).round() as u32, 512);
        assert_eq!((coeff[11] * 1023.0).round() as u32, 512);
        assert_eq!(&coeff[12..16], &[1.0, 0.0, 1.0, 0.0]);
    }

    #[test]
    fn b2_centers_rotated_content_and_dispatch_covers_partial_groups() {
        let p = picture_constants([1920, 1080], Some(([720, 1280], -1)));
        assert_eq!(&p[0..2], &[1920, 1080]);
        assert_eq!(f32::from_bits(p[2]), 0.0);
        assert_eq!(f32::from_bits(p[3]), 0.0);
        assert_eq!(f32::from_bits(p[4]), 1.0 / 1920.0);
        assert_eq!(f32::from_bits(p[5]), 1.0 / 1080.0);
        assert_eq!((p[6], p[7] as i32), (0, -1));
        let pillarbox = picture_constants([1920, 1080], Some(([640, 480], 0)));
        assert_eq!(f32::from_bits(pillarbox[2]), 240.0);
        assert_eq!(picture_constants([1920, 1080], None)[6], 1);
        assert_eq!(dispatch_groups([1920, 1080], false), [120, 68]);
        assert_eq!(dispatch_groups([1920, 1080], true), [240, 135]);
    }
}
