//! Source transfer and RTX HDR tuning for the Windows converters.

use vibeshine_sdk::encoder::{
    BitDepth, ColorInfo, ColorRange, ColorSpace, EncoderConfig, FrameKind, NativeFormat,
    PixelFormat, RtxHdrSettings,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RgbTransfer {
    Unorm,
    Pq,
    LinearSdr,
    SdrToPq,
}

pub(super) fn transfer(
    format: PixelFormat,
    source: ColorInfo,
    output: ColorSpace,
) -> Result<RgbTransfer, &'static str> {
    if source.range != ColorRange::Full {
        return Err("Windows PyroWave requires full-range RGB input");
    }
    match (format, source.space, output) {
        (PixelFormat::Rgba16Float, ColorSpace::Srgb, ColorSpace::Bt2020Pq) => Ok(RgbTransfer::Pq),
        (PixelFormat::Rgba16Float, ColorSpace::Srgb, ColorSpace::Bt709) => {
            Ok(RgbTransfer::LinearSdr)
        }
        (PixelFormat::Rgb10a2, ColorSpace::Bt2020Pq, ColorSpace::Bt2020Pq) => {
            Ok(RgbTransfer::Unorm)
        }
        (
            PixelFormat::Bgra8 | PixelFormat::Rgba8 | PixelFormat::Rgb10a2,
            ColorSpace::Srgb | ColorSpace::Bt709,
            ColorSpace::Bt2020Pq,
        ) => Ok(RgbTransfer::SdrToPq),
        (
            PixelFormat::Bgra8 | PixelFormat::Rgba8 | PixelFormat::Rgb10a2,
            ColorSpace::Srgb | ColorSpace::Bt709,
            ColorSpace::Bt709,
        ) => Ok(RgbTransfer::Unorm),
        _ => {
            Err("The D3D11 timeline texture color space is incompatible with the negotiated output")
        }
    }
}

pub(super) fn requested(config: &EncoderConfig) -> bool {
    RtxHdrSettings::from_tuning(&config.tuning).is_ok_and(|settings| settings.enabled)
}

pub(super) fn negotiated(config: &EncoderConfig) -> bool {
    requested(config)
        && config.color.space == ColorSpace::Bt2020Pq
        && config.bit_depth == BitDepth::Ten
}

pub(super) fn needs_plane_converter(config: &EncoderConfig) -> bool {
    match config.input {
        FrameKind::Native(NativeFormat::D3d11Texture(PixelFormat::Rgba16Float)) => {
            config.color.space == ColorSpace::Bt709
        }
        FrameKind::Native(NativeFormat::D3d11Texture(
            PixelFormat::Bgra8 | PixelFormat::Rgba8 | PixelFormat::Rgb10a2,
        )) => config.color.space == ColorSpace::Bt2020Pq,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::encoder::{Codec, FrameRate, TuningValue};

    fn full(space: ColorSpace) -> ColorInfo {
        ColorInfo {
            space,
            range: ColorRange::Full,
            hdr: None,
        }
    }

    fn config(format: PixelFormat) -> EncoderConfig {
        EncoderConfig::new(
            Codec::PyroWave,
            128,
            64,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            1_000_000,
            FrameKind::Native(NativeFormat::D3d11Texture(format)),
        )
    }

    #[test]
    fn scrgb_sdr_and_hdr_use_different_donor_shaders() {
        let source = full(ColorSpace::Srgb);
        assert_eq!(
            transfer(PixelFormat::Rgba16Float, source, ColorSpace::Bt709),
            Ok(RgbTransfer::LinearSdr)
        );
        assert_eq!(
            transfer(PixelFormat::Rgba16Float, source, ColorSpace::Bt2020Pq),
            Ok(RgbTransfer::Pq)
        );
        assert!(needs_plane_converter(&config(PixelFormat::Rgba16Float)));
    }

    #[test]
    fn an_hdr_session_distinguishes_sdr_rgb_and_native_pq() {
        assert_eq!(
            transfer(
                PixelFormat::Rgb10a2,
                full(ColorSpace::Srgb),
                ColorSpace::Bt2020Pq
            ),
            Ok(RgbTransfer::SdrToPq)
        );
        assert_eq!(
            transfer(
                PixelFormat::Rgb10a2,
                full(ColorSpace::Bt2020Pq),
                ColorSpace::Bt2020Pq
            ),
            Ok(RgbTransfer::Unorm)
        );
        assert!(
            transfer(
                PixelFormat::Rgb10a2,
                full(ColorSpace::Bt2020Pq),
                ColorSpace::Bt709
            )
            .is_err()
        );
        assert!(
            transfer(
                PixelFormat::Bgra8,
                full(ColorSpace::Bt2020Pq),
                ColorSpace::Bt2020Pq
            )
            .is_err()
        );
    }

    #[test]
    fn rtx_activation_uses_the_host_override_and_requires_a_negotiated_hdr_session() {
        let mut config = config(PixelFormat::Bgra8);
        config
            .tuning
            .insert("rtx_hdr".into(), TuningValue::Bool(true));
        assert!(requested(&config));
        assert!(!negotiated(&config));
        config.color.space = ColorSpace::Bt2020Pq;
        config.bit_depth = BitDepth::Ten;
        assert!(negotiated(&config));
        config
            .tuning
            .insert("rtx_hdr_active".into(), TuningValue::Bool(false));
        assert!(!negotiated(&config));
    }
}
