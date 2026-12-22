use super::{BitWriter, Bits, HeaderError, VideoSignal};

struct Sps {
    refs_start: usize,
    refs_end: usize,
    refs: u32,
    vui: usize,
    has_vui: bool,
}

fn read_sps(rbsp: &[u8]) -> Result<Sps, HeaderError> {
    let mut bits = Bits::new(rbsp)?;
    let profile = bits.read(8)?;
    bits.skip(16)?; // constraint flags and level
    bits.ue()?; // seq_parameter_set_id
    if matches!(
        profile,
        44 | 83 | 86 | 100 | 110 | 118 | 122 | 128 | 134 | 135 | 138 | 139 | 144 | 244
    ) {
        let chroma = bits.ue()?;
        if chroma > 3 {
            return Err(HeaderError);
        }
        if chroma == 3 {
            bits.skip(1)?; // separate_colour_plane_flag
        }
        bits.ue()?; // bit_depth_luma_minus8
        bits.ue()?; // bit_depth_chroma_minus8
        bits.skip(1)?; // qpprime_y_zero_transform_bypass_flag
        if bits.flag()? {
            for index in 0..if chroma == 3 { 12 } else { 8 } {
                if !bits.flag()? {
                    continue;
                }
                let mut scale = 8;
                for _ in 0..if index < 6 { 16 } else { 64 } {
                    let delta = bits.se()?;
                    if !(-128..=127).contains(&delta) {
                        return Err(HeaderError);
                    }
                    scale = (scale + delta).rem_euclid(256);
                    if scale == 0 {
                        break;
                    }
                }
            }
        }
    }
    bits.ue()?; // log2_max_frame_num_minus4
    match bits.ue()? {
        0 => {
            bits.ue()?;
        } // log2_max_pic_order_cnt_lsb_minus4
        1 => {
            bits.skip(1)?; // delta_pic_order_always_zero_flag
            bits.se()?; // offset_for_non_ref_pic
            bits.se()?; // offset_for_top_to_bottom_field
            let cycle = bits.ue()?;
            if cycle > 255 {
                return Err(HeaderError);
            }
            for _ in 0..cycle {
                bits.se()?;
            }
        }
        2 => (),
        _ => return Err(HeaderError),
    }
    let refs_start = bits.position();
    let refs = bits.ue()?;
    let refs_end = bits.position();
    bits.skip(1)?; // gaps_in_frame_num_allowed_flag
    bits.ue()?; // pic_width_in_mbs_minus1
    bits.ue()?; // pic_height_in_map_units_minus1
    if !bits.flag()? {
        // frame_mbs_only_flag
        bits.skip(1)?; // mb_adaptive_frame_field_flag
    }
    bits.skip(1)?; // direct_8x8_inference_flag
    if bits.flag()? {
        // frame_cropping_flag
        for _ in 0..4 {
            bits.ue()?;
        }
    }
    Ok(Sps {
        refs_start,
        refs_end,
        refs,
        vui: bits.position(),
        has_vui: bits.flag()?,
    })
}

pub(super) fn repair(
    rbsp: &[u8],
    signal: VideoSignal,
    requested_refs: u16,
    force: bool,
) -> Result<Option<Vec<u8>>, HeaderError> {
    let sps = read_sps(rbsp)?;
    if sps.has_vui && !force {
        return Ok(None);
    }

    let refs = if requested_refs != 0 {
        u32::from(requested_refs)
    } else {
        sps.refs
    };
    if refs > 16 {
        return Err(HeaderError);
    }
    let mut writer = BitWriter::from_prefix(rbsp, sps.refs_start);
    writer.ue(refs);
    writer.append(rbsp, sps.refs_end, sps.vui);
    writer.flag(true); // vui_parameters_present_flag
    writer.flag(false); // aspect_ratio_info_present_flag
    writer.flag(false); // overscan_info_present_flag
    writer.signal(signal);
    writer.flag(false); // chroma_loc_info_present_flag
    writer.flag(false); // timing_info_present_flag
    writer.flag(false); // nal_hrd_parameters_present_flag
    writer.flag(false); // vcl_hrd_parameters_present_flag
    writer.flag(false); // pic_struct_present_flag
    writer.flag(true); // bitstream_restriction_flag
    writer.flag(true); // motion_vectors_over_pic_boundaries_flag
    writer.ue(0); // max_bytes_per_pic_denom
    writer.ue(0); // max_bits_per_mb_denom
    writer.ue(16); // log2_max_mv_length_horizontal
    writer.ue(16); // log2_max_mv_length_vertical
    writer.ue(0); // max_num_reorder_frames
    writer.ue(refs); // max_dec_frame_buffering
    Ok(Some(writer.finish_rbsp()))
}

#[cfg(test)]
pub(super) fn without_vui(rbsp: &[u8]) -> Result<Vec<u8>, HeaderError> {
    let sps = read_sps(rbsp)?;
    let mut writer = BitWriter::from_prefix(rbsp, sps.vui);
    writer.flag(false);
    Ok(writer.finish_rbsp())
}
