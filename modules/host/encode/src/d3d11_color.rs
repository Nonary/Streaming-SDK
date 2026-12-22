//! Color transformations available to the D3D11 RGB conversion shader.

use vibeshine_sdk::encoder::{ColorSpace, PixelFormat};

/// Values correspond to the shader's transfer selector. A missing value means
/// the source primaries or transfer cannot be represented by this route.
pub(crate) fn transfer(pixel: PixelFormat, source: ColorSpace, output: ColorSpace) -> Option<f32> {
    use ColorSpace::{Bt709, Bt2020Pq, Srgb};

    if pixel == PixelFormat::Rgba16Float {
        // Windows scRGB is linear with BT.709 primaries and 80-nit reference white.
        return match (source, output) {
            (Srgb | Bt709, Srgb) => Some(1.0),
            (Srgb | Bt709, Bt2020Pq) => Some(2.0),
            (Srgb | Bt709, Bt709) => Some(6.0),
            _ => None,
        };
    }

    match (source, output) {
        (Srgb, Bt2020Pq) => Some(3.0),
        (Srgb, Bt709) => Some(4.0),
        (Bt709, Srgb) => Some(5.0),
        (Bt709, Bt2020Pq) => Some(7.0),
        (source, output) if source == output => Some(0.0),
        // Matching only a YCbCr matrix does not convert differing RGB primaries.
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_the_actual_source_and_output_transfers() {
        use ColorSpace::{Bt601, Bt709, Bt2020, Bt2020Pq, Srgb};
        let packed = PixelFormat::Bgra8;
        assert_eq!(transfer(packed, Srgb, Bt709), Some(4.0));
        assert_eq!(transfer(packed, Bt709, Srgb), Some(5.0));
        assert_eq!(transfer(packed, Srgb, Bt2020Pq), Some(3.0));
        assert_eq!(transfer(packed, Bt709, Bt2020Pq), Some(7.0));
        assert_eq!(transfer(packed, Bt709, Bt709), Some(0.0));
        assert_eq!(transfer(packed, Bt2020Pq, Bt2020Pq), Some(0.0));
        assert_eq!(transfer(packed, Srgb, Bt2020), None);
        assert_eq!(transfer(packed, Bt2020, Bt709), None);
        assert_eq!(transfer(packed, Bt601, Bt709), None);
        assert_eq!(transfer(packed, Bt2020Pq, Bt709), None);
        assert_eq!(transfer(PixelFormat::Rgba16Float, Srgb, Bt709), Some(6.0));
        assert_eq!(
            transfer(PixelFormat::Rgba16Float, Srgb, Bt2020Pq),
            Some(2.0)
        );
        assert_eq!(transfer(PixelFormat::Rgba16Float, Bt2020, Bt2020), None);
    }
}
