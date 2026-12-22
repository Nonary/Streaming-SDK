//! AMF settings derived from the negotiated codec and the pinned Canary policy.
use vibeshine_sdk::encoder::{Codec, EncoderConfig};

pub(super) fn av1_tiles(override_count: i64, client_slices: u16) -> Option<i64> {
    if matches!(override_count, 1 | 2 | 4) {
        Some(override_count)
    } else {
        (client_slices > 1).then_some(i64::from(client_slices))
    }
}

pub(super) fn desired_references(config: &EncoderConfig) -> Result<Option<i64>, &'static str> {
    if config.intra_refresh && config.codec == Codec::H264 {
        match config.max_reference_frames {
            0 => Ok(Some(2)),
            1 => Err("AMF H.264 intra refresh requires two references but the session allows one"),
            count => Ok(Some(i64::from(count))),
        }
    } else {
        Ok((config.max_reference_frames != 0).then_some(i64::from(config.max_reference_frames)))
    }
}

pub(super) fn refresh_blocks(config: &EncoderConfig) -> i64 {
    if config.codec == Codec::Hevc {
        let columns = config.width.div_ceil(64);
        let rows = config.height.div_ceil(64);
        i64::from(rows.div_ceil(120) * columns)
    } else {
        let blocks = config.width.div_ceil(16) * config.height.div_ceil(16);
        let frames = blocks.min(299);
        i64::from(blocks.div_ceil(frames))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::encoder::{FrameKind, FrameRate, PixelFormat};

    fn config(codec: Codec, width: u32, height: u32) -> EncoderConfig {
        EncoderConfig::new(
            codec,
            width,
            height,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            8_000_000,
            FrameKind::Cpu(PixelFormat::Nv12),
        )
    }

    #[test]
    fn av1_auto_keeps_negotiation_and_explicit_one_overwrites_it() {
        assert_eq!(av1_tiles(0, 1), None);
        assert_eq!(av1_tiles(0, 8), Some(8));
        assert_eq!(av1_tiles(3, 8), Some(8));
        assert_eq!(av1_tiles(1, 8), Some(1));
        assert_eq!(av1_tiles(2, 1), Some(2));
        assert_eq!(av1_tiles(4, 2), Some(4));
    }

    #[test]
    fn intra_refresh_preserves_the_negotiated_reference_ceiling() {
        let mut config = config(Codec::H264, 1920, 1080);
        assert_eq!(desired_references(&config), Ok(None));
        config.intra_refresh = true;
        assert_eq!(desired_references(&config), Ok(Some(2)));
        config.max_reference_frames = 1;
        assert!(desired_references(&config).is_err());
        config.codec = Codec::Hevc;
        assert_eq!(desired_references(&config), Ok(Some(1)));
    }

    #[test]
    fn hevc_uses_row_aligned_refresh_and_h264_uses_macroblocks() {
        assert_eq!(refresh_blocks(&config(Codec::Hevc, 3840, 2160)), 60);
        assert_eq!(refresh_blocks(&config(Codec::Hevc, 7680, 7744)), 240);
        assert_eq!(refresh_blocks(&config(Codec::H264, 1920, 1080)), 28);
        assert_eq!(refresh_blocks(&config(Codec::H264, 64, 64)), 1);
    }
}
