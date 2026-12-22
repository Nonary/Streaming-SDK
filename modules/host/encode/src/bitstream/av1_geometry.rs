//! Read the signaled frame size of a shown AV1 keyframe without decoding tiles.

use super::{MAX_AV1_OBUS, take_obu};

const SEQUENCE_HEADER: u8 = 1;
const FRAME_HEADER: u8 = 3;
const FRAME: u8 = 6;

/// Frame dimensions in a low-overhead AV1 access unit with its own sequence
/// header. An AV1 render-size hint does not change the stored pixel rectangle.
pub(crate) fn dimensions(mut bytes: &[u8]) -> Option<(u32, u32)> {
    let mut sequence = None;
    let mut shown = None;
    for _ in 0..MAX_AV1_OBUS {
        if bytes.is_empty() {
            return shown;
        }
        let (kind, spatial_id, payload) = take_obu(&mut bytes)?;
        if shown.is_none() && spatial_id == 0 {
            match kind {
                SEQUENCE_HEADER => sequence = Some(Sequence::read(payload)?),
                FRAME_HEADER | FRAME => shown = sequence.as_ref()?.shown_key_size(payload)?,
                _ => (),
            }
        }
    }
    bytes.is_empty().then_some(shown).flatten()
}

struct Bits<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Bits<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn skip(&mut self, count: usize) -> Option<()> {
        let end = self.position.checked_add(count)?;
        if end.div_ceil(8) > self.bytes.len() {
            return None;
        }
        self.position = end;
        Some(())
    }

    fn read(&mut self, count: usize) -> Option<u32> {
        let start = self.position;
        self.skip(count)?;
        Some((start..self.position).fold(0, |value, bit| {
            (value << 1) | u32::from((self.bytes[bit / 8] >> (7 - bit % 8)) & 1)
        }))
    }

    fn flag(&mut self) -> Option<bool> {
        Some(self.read(1)? != 0)
    }

    fn skip_uvlc(&mut self) -> Option<()> {
        for leading_zeroes in 0..32 {
            if self.flag()? {
                return self.skip(leading_zeroes);
            }
        }
        None
    }
}

struct Sequence {
    reduced: bool,
    width_bits: usize,
    height_bits: usize,
    max_width: u32,
    max_height: u32,
    frame_id_bits: usize,
    order_hint_bits: usize,
    screen_tools: ScreenTools,
    choose_integer_mv: bool,
    enable_superres: bool,
}

enum ScreenTools {
    Disabled,
    Enabled,
    PerFrame,
}

impl Sequence {
    fn read(payload: &[u8]) -> Option<Self> {
        let mut bits = Bits::new(payload);
        if bits.read(3)? > 2 {
            return None;
        }
        let still = bits.flag()?;
        let reduced = bits.flag()?;
        if reduced {
            if !still {
                return None;
            }
            bits.skip(5)?; // seq_level_idx[0]
        } else {
            if bits.flag()? {
                bits.skip(64)?; // timing_info: display tick and time scale
                if bits.flag()? {
                    bits.skip_uvlc()?;
                }
                // AV1 decoder-model timing changes the per-frame header. The
                // geometry probe declines streams that use those extra fields.
                if bits.flag()? {
                    return None;
                }
            }
            let initial_display_delay = bits.flag()?;
            let operating_points = bits.read(5)? + 1;
            for _ in 0..operating_points {
                bits.skip(12)?; // operating_point_idc
                if bits.read(5)? > 7 {
                    bits.skip(1)?; // seq_tier
                }
                if initial_display_delay && bits.flag()? {
                    bits.skip(4)?;
                }
            }
        }

        let width_bits = bits.read(4)? as usize + 1;
        let height_bits = bits.read(4)? as usize + 1;
        let max_width = bits.read(width_bits)? + 1;
        let max_height = bits.read(height_bits)? + 1;
        let frame_id_bits = if !reduced && bits.flag()? {
            bits.read(4)? as usize + bits.read(3)? as usize + 3
        } else {
            0
        };
        // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter
        bits.skip(3)?;
        let (screen_tools, choose_integer_mv, order_hint_bits) = if reduced {
            (ScreenTools::PerFrame, true, 0)
        } else {
            // interintra_compound, masked_compound, warped_motion, dual_filter
            bits.skip(4)?;
            let order_hint = bits.flag()?;
            if order_hint {
                bits.skip(2)?; // enable_jnt_comp and enable_ref_frame_mvs
            }
            let screen_tools = if bits.flag()? {
                ScreenTools::PerFrame
            } else if bits.flag()? {
                ScreenTools::Enabled
            } else {
                ScreenTools::Disabled
            };
            let choose_integer_mv =
                !matches!(screen_tools, ScreenTools::Disabled) && bits.flag()?;
            if !matches!(screen_tools, ScreenTools::Disabled) && !choose_integer_mv {
                bits.skip(1)?; // seq_force_integer_mv
            }
            let order_hint_bits = if order_hint {
                bits.read(3)? as usize + 1
            } else {
                0
            };
            (screen_tools, choose_integer_mv, order_hint_bits)
        };

        Some(Self {
            reduced,
            width_bits,
            height_bits,
            max_width,
            max_height,
            frame_id_bits,
            order_hint_bits,
            screen_tools,
            choose_integer_mv,
            enable_superres: bits.flag()?,
        })
    }

    /// `Some(None)` identifies a hidden frame, which does not satisfy the
    /// access unit's shown-picture qualification.
    fn shown_key_size(&self, payload: &[u8]) -> Option<Option<(u32, u32)>> {
        let mut bits = Bits::new(payload);
        if !self.reduced {
            if bits.flag()? {
                return None; // a show-existing frame requires reference state
            }
            let frame_type = bits.read(2)?;
            if !bits.flag()? {
                return Some(None);
            }
            if frame_type != 0 {
                return None;
            }
        }
        bits.skip(1)?; // disable_cdf_update
        let allow_screen_tools = match self.screen_tools {
            ScreenTools::Disabled => false,
            ScreenTools::Enabled => true,
            ScreenTools::PerFrame => bits.flag()?,
        };
        if allow_screen_tools && self.choose_integer_mv {
            bits.skip(1)?; // force_integer_mv
        }
        bits.skip(self.frame_id_bits)?;
        let override_size = !self.reduced && bits.flag()?;
        bits.skip(self.order_hint_bits)?;

        // A shown keyframe is error-resilient, has no primary reference and
        // refreshes every reference slot, so those fields are implicit.
        let (width, height) = if override_size {
            (
                bits.read(self.width_bits)? + 1,
                bits.read(self.height_bits)? + 1,
            )
        } else {
            (self.max_width, self.max_height)
        };
        if width > self.max_width || height > self.max_height {
            return None;
        }
        if self.enable_superres && bits.flag()? {
            return None;
        }
        if bits.flag()? {
            bits.skip(32)?; // render_width_minus_1 and render_height_minus_1
        }
        Some(Some((width, height)))
    }
}

#[cfg(test)]
mod tests {
    use super::dimensions;

    // libaom black 320x192 frame, with the size inherited from the sequence.
    const ALIGNED: &[u8] = &[
        0x12, 0x00, 0x0a, 0x0b, 0x00, 0x00, 0x00, 0x04, 0x3c, 0xfe, 0xfc, 0xda, 0xf9, 0x00, 0x40,
        0x32, 0x21, 0x10, 0x00, 0x84, 0x00, 0x02, 0x08, 0x20, 0x88, 0x00, 0x00, 0xb4, 0x55, 0x54,
        0xea, 0xa7, 0xd1, 0x2d, 0xe6, 0x31, 0x7e, 0xe8, 0xf1, 0xa7, 0xb4, 0xa0, 0xa8, 0x18, 0x0f,
        0xc0, 0x5c, 0xc8, 0xab, 0xf3,
    ];

    // libaom g_forced_max_frame_height=192, g_h=180. The first shown key
    // overrides the sequence maximum. FFmpeg independently decodes 320x180.
    const OVERRIDE: &[u8] = &[
        0x12, 0x00, 0x0a, 0x0b, 0x00, 0x00, 0x00, 0x04, 0x3c, 0xfe, 0xfc, 0xda, 0xf9, 0x00, 0x40,
        0x32, 0x42, 0x12, 0x02, 0x7f, 0x66, 0x44, 0xc0, 0x04, 0x10, 0x41, 0x04, 0x82, 0x08, 0x00,
        0xb4, 0x83, 0xe9, 0xfc, 0xe9, 0x2c, 0x53, 0xeb, 0x8b, 0x31, 0xb3, 0x96, 0x19, 0x61, 0x2b,
        0xee, 0xd1, 0x84, 0x23, 0x23, 0x5a, 0xae, 0xc6, 0xa7, 0xa9, 0x67, 0xdf, 0xbc, 0x71, 0x04,
        0x18, 0x2c, 0x90, 0xe2, 0xfb, 0x07, 0x22, 0x48, 0xda, 0xaa, 0x09, 0x74, 0x27, 0x69, 0x90,
        0x6c, 0x80, 0x9b, 0x63, 0x97, 0x5b, 0x75, 0x80,
    ];

    // libaom AV1E_SET_RENDER_SIZE=(320, 180) on a coded 320x192 frame.
    const RENDER_HINT: &[u8] = &[
        0x12, 0x00, 0x0a, 0x0b, 0x00, 0x00, 0x00, 0x04, 0x3c, 0xfe, 0xfc, 0xda, 0xf9, 0x00, 0x40,
        0x32, 0x26, 0x10, 0x02, 0x02, 0x7e, 0x01, 0x66, 0x89, 0x80, 0x08, 0x20, 0x82, 0x09, 0x04,
        0x10, 0xb4, 0x83, 0xe9, 0xfc, 0xe9, 0x2c, 0x53, 0xeb, 0x8b, 0x31, 0xb3, 0x96, 0x19, 0x61,
        0x2b, 0xee, 0xd1, 0x84, 0x23, 0x23, 0x04, 0x72, 0x14, 0x2c,
    ];

    #[test]
    fn shown_key_inherits_sequence_geometry() {
        assert_eq!(dimensions(ALIGNED), Some((320, 192)));
    }

    #[test]
    fn shown_key_can_override_the_sequence_height() {
        assert_eq!(dimensions(OVERRIDE), Some((320, 180)));
    }

    #[test]
    fn render_hint_leaves_the_signaled_frame_geometry_unchanged() {
        assert_eq!(dimensions(RENDER_HINT), Some((320, 192)));
    }

    #[test]
    fn requires_a_shown_keyframe_and_its_sequence() {
        assert_eq!(dimensions(&ALIGNED[15..]), None);
        assert_eq!(dimensions(&ALIGNED[..15]), None);
        let mut hidden = ALIGNED.to_vec();
        hidden[17] &= !0x10;
        assert_eq!(dimensions(&hidden), None);
        let mut inter = ALIGNED.to_vec();
        inter[17] |= 0x20;
        assert_eq!(dimensions(&inter), None);
        let mut show_existing = ALIGNED.to_vec();
        show_existing[17] |= 0x80;
        assert_eq!(dimensions(&show_existing), None);
    }

    #[test]
    fn rejects_truncation_and_invalid_obu_sizes() {
        for end in 0..OVERRIDE.len() {
            assert_eq!(dimensions(&OVERRIDE[..end]), None);
        }
        let mut trailing = ALIGNED.to_vec();
        trailing.extend_from_slice(&[0x2a, 0x80]);
        assert_eq!(dimensions(&trailing), None);
        assert_eq!(dimensions(&[0x0a, 0x80, 0x80, 0x80, 0x80, 0x10]), None);
    }

    #[test]
    fn mismatched_keyframe_clears_geometry_confirmation() {
        use super::super::verify_raw_av1_geometry;

        let mut verified = false;
        let negotiated = (320, 180);
        verify_raw_av1_geometry(&mut verified, true, OVERRIDE, negotiated).unwrap();
        assert!(verified);
        assert!(verify_raw_av1_geometry(&mut verified, true, ALIGNED, negotiated).is_err());
        assert!(!verified);
        assert!(verify_raw_av1_geometry(&mut verified, false, &[], negotiated).is_err());
        verify_raw_av1_geometry(&mut verified, true, OVERRIDE, negotiated).unwrap();
        assert!(verified);
    }
}
