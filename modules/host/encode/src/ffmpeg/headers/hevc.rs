//! HEVC parameter-set correction for the single-layer encoder routes.
//!
//! Preserve the SPS syntax surrounding VUI. The replacement follows Canary's
//! color signaling, copies timing from the referenced VPS, and makes the
//! range-extension profile declaration consistent across the VPS and SPS.

use super::{BitWriter, Bits, HeaderError, VideoSignal, rbsp_payload_bits};

const MAX_SUB_LAYERS_MINUS_ONE: u32 = 6;
const MAX_SHORT_TERM_SETS: u32 = 64;
const MAX_REFERENCE_PICTURES: u32 = 15;
const MAX_LONG_TERM_PICTURES: u32 = 32;
const MAX_LAYER_SETS_MINUS_ONE: u32 = 1023;

// The compatibility flags follow profile space, tier flag and profile IDC.
const PROFILE_COMPATIBILITY_4: usize = 8 + 4;
const SPS_COMPATIBILITY_4: usize = 8 + PROFILE_COMPATIBILITY_4;
const VPS_COMPATIBILITY_4: usize = 32 + PROFILE_COMPATIBILITY_4;

#[derive(Clone, Copy)]
struct Timing {
    units_in_tick: u32,
    time_scale: u32,
    ticks_per_poc_minus_one: Option<u32>,
}

#[derive(Clone, Copy)]
struct VideoParameters {
    timing: Option<Timing>,
    max_sub_layers_minus_one: u32,
}

#[derive(Clone, Default)]
pub(super) struct State {
    vps: [Option<VideoParameters>; 16],
    corrected_vps: u16,
}

impl State {
    pub(super) fn begin_access_unit(&mut self) {
        self.corrected_vps = 0;
    }

    pub(super) fn observe_vps(&mut self, rbsp: &[u8]) -> Result<u8, HeaderError> {
        let mut bits = Bits::new(rbsp)?;
        let id = bits.read(4)? as u8;
        bits.skip(8)?; // Base-layer flags and vps_max_layers_minus1.
        let max_sub_layers_minus_one = sub_layers(&mut bits)?;
        bits.skip(17)?; // Temporal nesting and reserved 0xffff bits.
        skip_profile_tier_level(&mut bits, max_sub_layers_minus_one)?;
        skip_ordering_info(&mut bits, max_sub_layers_minus_one)?;

        let layer_count = bits.read(6)? as usize + 1;
        let additional_sets = bounded_ue(&mut bits, MAX_LAYER_SETS_MINUS_ONE)? as usize;
        bits.skip(additional_sets * layer_count)?;
        let timing = read_timing(&mut bits)?;

        self.vps[usize::from(id)] = Some(VideoParameters {
            timing,
            max_sub_layers_minus_one,
        });
        Ok(id)
    }

    pub(super) fn repair_sps(
        &mut self,
        rbsp: &[u8],
        signal: VideoSignal,
        force: bool,
    ) -> Result<Option<Vec<u8>>, HeaderError> {
        let mut bits = Bits::new(rbsp)?;
        let (vps_id, layers) = skip_sps_prefix(&mut bits)?;
        let vui_flag = bits.position();
        let has_vui = bits.flag()?;
        if has_vui && !force {
            return Ok(None);
        }

        let parameters = self.vps[vps_id].ok_or(HeaderError)?;
        if layers > parameters.max_sub_layers_minus_one {
            return Err(HeaderError);
        }
        if has_vui {
            skip_vui(&mut bits, layers)?;
        }
        let suffix_start = bits.position();
        let suffix_end = rbsp_payload_bits(rbsp)?;
        if suffix_start >= suffix_end {
            return Err(HeaderError);
        }
        let mut output = BitWriter::from_prefix(rbsp, vui_flag);
        output.flag(true);
        write_vui(&mut output, signal, parameters.timing);
        output.append(rbsp, suffix_start, suffix_end);

        let mut output = output.finish_rbsp();
        set_compatibility(&mut output, SPS_COMPATIBILITY_4)?;
        self.corrected_vps |= 1 << vps_id;
        Ok(Some(output))
    }

    pub(super) fn repair_vps(&self, rbsp: &[u8]) -> Result<Option<Vec<u8>>, HeaderError> {
        let id = Bits::new(rbsp)?.read(4)?;
        if self.corrected_vps & (1 << id) == 0 {
            return Ok(None);
        }
        let mut output = rbsp.to_vec();
        if set_compatibility(&mut output, VPS_COMPATIBILITY_4)? {
            Ok(Some(output))
        } else {
            Ok(None)
        }
    }
}

fn set_compatibility(rbsp: &mut [u8], position: usize) -> Result<bool, HeaderError> {
    let mask = 0x80 >> (position % 8);
    let byte = rbsp.get_mut(position / 8).ok_or(HeaderError)?;
    let changed = *byte & mask == 0;
    *byte |= mask;
    Ok(changed)
}

fn bounded_ue(bits: &mut Bits<'_>, max: u32) -> Result<u32, HeaderError> {
    let value = bits.ue()?;
    if value > max {
        return Err(HeaderError);
    }
    Ok(value)
}

fn sub_layers(bits: &mut Bits<'_>) -> Result<u32, HeaderError> {
    let layers = bits.read(3)?;
    if layers > MAX_SUB_LAYERS_MINUS_ONE {
        return Err(HeaderError);
    }
    Ok(layers)
}

fn skip_profile_tier_level(bits: &mut Bits<'_>, layers: u32) -> Result<(), HeaderError> {
    const PROFILE_BITS: usize = 88;
    const LEVEL_BITS: usize = 8;
    bits.skip(PROFILE_BITS + LEVEL_BITS)?;
    let mut sublayer_fields = [(false, false); MAX_SUB_LAYERS_MINUS_ONE as usize];
    let present = &mut sublayer_fields[..layers as usize];
    for (profile, level) in present.iter_mut() {
        *profile = bits.flag()?;
        *level = bits.flag()?;
    }
    if layers != 0 {
        bits.skip((8 - layers as usize) * 2)?;
    }
    for &(profile, level) in present.iter() {
        let width = usize::from(profile) * PROFILE_BITS + usize::from(level) * LEVEL_BITS;
        bits.skip(width)?;
    }
    Ok(())
}

fn skip_ordering_info(bits: &mut Bits<'_>, layers: u32) -> Result<(), HeaderError> {
    let first = if bits.flag()? { 0 } else { layers };
    for _ in first..=layers {
        let buffering = bounded_ue(bits, MAX_REFERENCE_PICTURES)?;
        bounded_ue(bits, buffering)?;
        bits.ue()?; // max_latency_increase_plus1
    }
    Ok(())
}

fn skip_sps_prefix(bits: &mut Bits<'_>) -> Result<(usize, u32), HeaderError> {
    let vps_id = bits.read(4)? as usize;
    let layers = sub_layers(bits)?;
    bits.skip(1)?; // sps_temporal_id_nesting_flag
    skip_profile_tier_level(bits, layers)?;
    bounded_ue(bits, 15)?; // sps_seq_parameter_set_id
    let chroma = bounded_ue(bits, 3)?;
    if chroma == 3 {
        bits.skip(1)?; // separate_colour_plane_flag
    }
    bits.ue()?; // pic_width_in_luma_samples
    bits.ue()?; // pic_height_in_luma_samples
    if bits.flag()? {
        skip_ue(bits, 4)?; // conformance window
    }
    bounded_ue(bits, 8)?; // bit_depth_luma_minus8
    bounded_ue(bits, 8)?; // bit_depth_chroma_minus8
    let poc_width = bounded_ue(bits, 12)? as usize + 4;
    skip_ordering_info(bits, layers)?;
    skip_ue(bits, 6)?; // coding block sizes, transform block sizes and transform depths
    if bits.flag()? && bits.flag()? {
        skip_scaling_lists(bits)?;
    }
    bits.skip(2)?; // amp_enabled_flag and sample_adaptive_offset_enabled_flag
    if bits.flag()? {
        bits.skip(8)?; // PCM luma/chroma depths
        skip_ue(bits, 2)?; // PCM block sizes
        bits.skip(1)?; // pcm_loop_filter_disabled_flag
    }
    skip_short_term_sets(bits)?;
    if bits.flag()? {
        let count = bounded_ue(bits, MAX_LONG_TERM_PICTURES)? as usize;
        bits.skip(count * (poc_width + 1))?;
    }
    bits.skip(2)?; // temporal MVP and strong intra smoothing
    Ok((vps_id, layers))
}

fn skip_ue(bits: &mut Bits<'_>, fields: u32) -> Result<(), HeaderError> {
    for _ in 0..fields {
        bits.ue()?;
    }
    Ok(())
}

fn skip_scaling_lists(bits: &mut Bits<'_>) -> Result<(), HeaderError> {
    for size in 0..4 {
        let matrices = if size == 3 { 2 } else { 6 };
        for _ in 0..matrices {
            if bits.flag()? {
                if size > 1 {
                    bits.se()?; // scaling_list_dc_coef_minus8
                }
                for _ in 0..64.min(1 << (4 + 2 * size)) {
                    bits.se()?; // scaling_list_delta_coef
                }
            } else {
                bits.ue()?; // scaling_list_pred_matrix_id_delta
            }
        }
    }
    Ok(())
}

fn skip_short_term_sets(bits: &mut Bits<'_>) -> Result<(), HeaderError> {
    let count = bounded_ue(bits, MAX_SHORT_TERM_SETS)?;
    let mut previous = Vec::new();
    for index in 0..count {
        // SPS sets only predict from their immediate predecessor. In a slice
        // header the additional set may instead carry delta_idx_minus1.
        previous = if index != 0 && bits.flag()? {
            predicted_set(bits, &previous)?
        } else {
            explicit_set(bits)?
        };
    }
    Ok(())
}

fn explicit_set(bits: &mut Bits<'_>) -> Result<Vec<i32>, HeaderError> {
    let negative = bounded_ue(bits, MAX_REFERENCE_PICTURES)?;
    let positive = bounded_ue(bits, MAX_REFERENCE_PICTURES - negative)?;
    let mut deltas = Vec::with_capacity((negative + positive) as usize);
    for (count, sign) in [(negative, -1), (positive, 1)] {
        let mut delta = 0;
        for _ in 0..count {
            delta += sign * (bounded_ue(bits, i16::MAX as u32)? as i32 + 1);
            bits.skip(1)?; // used_by_curr_pic_s{0,1}_flag
            deltas.push(delta);
        }
    }
    Ok(deltas)
}

fn predicted_set(bits: &mut Bits<'_>, previous: &[i32]) -> Result<Vec<i32>, HeaderError> {
    let sign = if bits.flag()? { -1 } else { 1 };
    let offset = sign * (bounded_ue(bits, i16::MAX as u32)? as i32 + 1);
    let mut deltas = Vec::with_capacity(previous.len() + 1);
    for reference in previous.iter().copied().chain([0]) {
        let used = bits.flag()?;
        let use_delta = used || bits.flag()?;
        let adjusted = reference.checked_add(offset).ok_or(HeaderError)?;
        if use_delta && adjusted != 0 {
            deltas.push(adjusted);
        }
    }
    if deltas.len() > MAX_REFERENCE_PICTURES as usize {
        return Err(HeaderError);
    }
    // Inferred negative pictures precede positive pictures. Within each
    // group the closest picture is first for the next prediction.
    deltas.sort_unstable_by_key(|&delta| (delta > 0, delta.unsigned_abs()));
    Ok(deltas)
}

fn read_timing(bits: &mut Bits<'_>) -> Result<Option<Timing>, HeaderError> {
    if !bits.flag()? {
        return Ok(None);
    }
    let units_in_tick = bits.read(32)?;
    let time_scale = bits.read(32)?;
    if units_in_tick == 0 || time_scale == 0 {
        return Err(HeaderError);
    }
    let ticks_per_poc_minus_one = if bits.flag()? {
        Some(bounded_ue(bits, u32::MAX - 1)?)
    } else {
        None
    };
    Ok(Some(Timing {
        units_in_tick,
        time_scale,
        ticks_per_poc_minus_one,
    }))
}

fn skip_vui(bits: &mut Bits<'_>, layers: u32) -> Result<(), HeaderError> {
    if bits.flag()? && bits.read(8)? == 255 {
        bits.skip(32)?; // Extended SAR dimensions
    }
    if bits.flag()? {
        bits.skip(1)?; // overscan_appropriate_flag
    }
    if bits.flag()? {
        bits.skip(4)?; // video_format and range
        if bits.flag()? {
            bits.skip(24)?; // primaries, transfer and matrix
        }
    }
    if bits.flag()? {
        skip_ue(bits, 2)?; // chroma sample locations
    }
    bits.skip(3)?; // neutral chroma, field sequence and frame field info
    if bits.flag()? {
        skip_ue(bits, 4)?; // default display window
    }
    if read_timing(bits)?.is_some() && bits.flag()? {
        skip_hrd(bits, layers)?;
    }
    if bits.flag()? {
        bits.skip(3)?; // tiles, motion vector boundaries and restricted references
        skip_ue(bits, 5)?;
    }
    Ok(())
}

fn skip_hrd(bits: &mut Bits<'_>, layers: u32) -> Result<(), HeaderError> {
    let nal = bits.flag()?;
    let vcl = bits.flag()?;
    let sub_picture = if nal || vcl { bits.flag()? } else { false };
    if nal || vcl {
        // Scales and delay lengths, and optional sub-picture fields.
        bits.skip(if sub_picture { 46 } else { 23 })?;
    }
    for _ in 0..=layers {
        let constant_rate = bits.flag()? || bits.flag()?;
        let low_delay = if constant_rate {
            bits.ue()?; // elemental_duration_in_tc_minus1
            false
        } else {
            bits.flag()?
        };
        let count = if low_delay {
            1
        } else {
            bounded_ue(bits, 31)? + 1
        };
        for present in [nal, vcl] {
            if present {
                for _ in 0..count {
                    skip_ue(bits, if sub_picture { 4 } else { 2 })?;
                    bits.skip(1)?; // cbr_flag
                }
            }
        }
    }
    Ok(())
}

fn write_vui(output: &mut BitWriter, signal: VideoSignal, timing: Option<Timing>) {
    output.flag(false); // aspect_ratio_info_present_flag
    output.flag(false); // overscan_info_present_flag
    output.signal(signal);
    output.put(0, 5); // chroma location, neutral chroma, field details and display window
    output.flag(timing.is_some());
    if let Some(timing) = timing {
        output.put(timing.units_in_tick, 32);
        output.put(timing.time_scale, 32);
        output.flag(timing.ticks_per_poc_minus_one.is_some());
        if let Some(ticks) = timing.ticks_per_poc_minus_one {
            output.ue(ticks);
        }
        output.flag(false); // vui_hrd_parameters_present_flag
    }
    output.flag(true); // bitstream_restriction_flag
    output.flag(false); // tiles_fixed_structure_flag
    output.flag(true); // motion_vectors_over_pic_boundaries_flag
    output.flag(true); // restricted_ref_pic_lists_flag
    output.ue(0); // min_spatial_segmentation_idc
    output.ue(0); // max_bytes_per_pic_denom
    output.ue(0); // max_bits_per_min_cu_denom
    output.ue(15); // log2_max_mv_length_horizontal
    output.ue(15); // log2_max_mv_length_vertical
}

#[cfg(test)]
pub(super) fn without_vui(rbsp: &[u8]) -> Result<Vec<u8>, HeaderError> {
    let mut bits = Bits::new(rbsp)?;
    let (_, layers) = skip_sps_prefix(&mut bits)?;
    let flag = bits.position();
    if !bits.flag()? {
        return Ok(rbsp.to_vec());
    }
    skip_vui(&mut bits, layers)?;
    let mut output = BitWriter::from_prefix(rbsp, flag);
    output.flag(false);
    output.append(rbsp, bits.position(), rbsp_payload_bits(rbsp)?);
    Ok(output.finish_rbsp())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PQ: VideoSignal = VideoSignal {
        full_range: false,
        primaries: 9,
        transfer: 16,
        matrix: 9,
    };

    fn profile(output: &mut BitWriter) {
        output.put(2, 8); // Main 10 profile
        output.put(0x2000_0000, 32); // profile compatibility 2
        output.put(0, 32);
        output.put(0, 16);
        output.put(120, 8); // Level 4
    }

    fn ordering_info(output: &mut BitWriter) {
        output.flag(false);
        output.ue(3);
        output.ue(0);
        output.ue(0);
    }

    fn vps(id: u32, timing: bool) -> Vec<u8> {
        let mut output = BitWriter::new();
        output.put(id, 4);
        output.put(0xc0, 8); // base layer present, a single layer
        output.put(1, 4); // single sub-layer, temporal nesting
        output.put(0xffff, 16);
        profile(&mut output);
        ordering_info(&mut output);
        output.put(0, 6); // max layer ID
        output.ue(0); // a single layer set
        output.flag(timing);
        if timing {
            output.put(1001, 32);
            output.put(60000, 32);
            output.flag(true);
            output.ue(1); // one plus the named value is ticks per POC
            output.ue(0); // no HRD sets
        }
        output.flag(false); // no extensions
        output.finish_rbsp()
    }

    fn sps(id: u32) -> Vec<u8> {
        let mut output = BitWriter::new();
        output.put(id, 4);
        output.put(1, 4); // single sub-layer, temporal nesting
        profile(&mut output);
        for field in [0, 1, 128, 96] {
            output.ue(field); // SPS ID, chroma, dimensions
        }
        output.flag(false); // no conformance crop
        for field in [2, 2, 0] {
            output.ue(field); // luma/chroma bit depth minus eight and POC width
        }
        ordering_info(&mut output);
        for field in [0, 3, 0, 3, 0, 0] {
            output.ue(field);
        }
        output.put(0, 4); // no scaling-list data, AMP, SAO or PCM
        output.ue(0); // no short-term sets
        output.put(0, 3); // no long-term references, MVP or strong intra smoothing
        output.flag(false); // missing VUI
        output.flag(true); // SPS extension present
        output.put(0x80, 8); // range extension only
        output.put(0b10001, 9); // range extension fields
        output.finish_rbsp()
    }

    #[test]
    fn inserts_pq_color_and_referenced_vps_timing_preserving_sps_extension() {
        let mut state = State::default();
        let original_vps = vps(7, true);
        let unrelated_vps = vps(0, false);
        assert_eq!(state.observe_vps(&original_vps), Ok(7));
        assert_eq!(state.observe_vps(&unrelated_vps), Ok(0));
        let original_sps = sps(7);
        let corrected = state.repair_sps(&original_sps, PQ, false).unwrap().unwrap();
        let corrected_vps = state.repair_vps(&original_vps).unwrap().unwrap();
        assert_eq!(state.repair_vps(&unrelated_vps).unwrap(), None);
        assert_eq!(state.repair_vps(&corrected_vps).unwrap(), None);
        let mut expected_vps = original_vps.clone();
        assert!(set_compatibility(&mut expected_vps, VPS_COMPATIBILITY_4).unwrap());
        assert_eq!(corrected_vps, expected_vps);

        let mut bits = Bits::new(&corrected).unwrap();
        assert_eq!(skip_sps_prefix(&mut bits), Ok((7, 0)));
        assert!(bits.flag().unwrap());
        assert_eq!(bits.read(2), Ok(0)); // aspect and overscan
        assert!(bits.flag().unwrap()); // video_signal_type_present_flag
        assert_eq!(bits.read(3), Ok(5));
        assert!(!bits.flag().unwrap()); // limited range
        assert!(bits.flag().unwrap()); // colour_description_present_flag
        assert_eq!(bits.read(24), Ok(0x09_10_09));
        assert_eq!(bits.read(5), Ok(0));
        let timing = read_timing(&mut bits).unwrap().unwrap();
        assert_eq!((timing.units_in_tick, timing.time_scale), (1001, 60000));
        assert_eq!(timing.ticks_per_poc_minus_one, Some(1));
        assert_eq!(bits.read(5), Ok(0b01011)); // no HRD, restrictions, no fixed tiles, MV, lists
        assert_eq!(bits.read(3), Ok(0b111)); // three zero Exp-Golomb values
        assert_eq!(bits.ue(), Ok(15));
        assert_eq!(bits.ue(), Ok(15));
        assert_eq!(bits.read(18), Ok(0b11_0000_0000_0001_0001));
        assert_eq!(bits.position(), rbsp_payload_bits(&corrected).unwrap());
        assert_eq!(state.repair_sps(&corrected, PQ, false).unwrap(), None);

        let mut expected_sps = original_sps.clone();
        assert!(set_compatibility(&mut expected_sps, SPS_COMPATIBILITY_4).unwrap());
        assert_eq!(without_vui(&corrected).unwrap(), expected_sps);
        // A later valid SPS may reuse the same VPS ID. Preserve its original
        // profile declaration while retaining the VPS timing for future loss.
        state.begin_access_unit();
        assert_eq!(state.repair_vps(&original_vps).unwrap(), None);
        assert!(
            state
                .repair_sps(&original_sps, PQ, false)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn forced_replacement_updates_vui_and_preserves_extensions() {
        let mut state = State::default();
        let vps = vps(3, false);
        state.observe_vps(&vps).unwrap();
        let original = sps(3);
        let pq = state.repair_sps(&original, PQ, false).unwrap().unwrap();
        let sdr = VideoSignal {
            full_range: true,
            primaries: 1,
            transfer: 1,
            matrix: 1,
        };
        let forced = state.repair_sps(&pq, sdr, true).unwrap().unwrap();
        assert_ne!(forced, pq);
        assert_eq!(without_vui(&forced), without_vui(&pq));
        let mut bits = Bits::new(&forced).unwrap();
        skip_sps_prefix(&mut bits).unwrap();
        assert!(bits.flag().unwrap());
        assert_eq!(bits.read(8), Ok(0b0011_0111));
        assert_eq!(bits.read(24), Ok(0x01_01_01));
        bits.skip(5).unwrap();
        assert!(read_timing(&mut bits).unwrap().is_none());
    }

    #[test]
    fn forced_replacement_skips_existing_hrd_before_copying_extension_bits() {
        let original = sps(4);
        let mut bits = Bits::new(&original).unwrap();
        skip_sps_prefix(&mut bits).unwrap();
        let vui_flag = bits.position();
        assert!(!bits.flag().unwrap());
        let mut hrd_vui = BitWriter::from_prefix(&original, vui_flag);
        hrd_vui.flag(true);
        hrd_vui.put(0, 8); // Optional fields preceding timing are absent.
        hrd_vui.flag(true);
        hrd_vui.put(1001, 32);
        hrd_vui.put(60000, 32);
        hrd_vui.flag(false); // No proportional POC timing.
        hrd_vui.flag(true); // HRD present.
        hrd_vui.put(0b101, 3); // NAL HRD with sub-picture data.
        hrd_vui.put(0, 23);
        hrd_vui.put(0, 23);
        hrd_vui.put(0b001, 3); // Variable frame rate, low delay, one implied CPB.
        for value in [24, 79, 4, 1] {
            hrd_vui.ue(value);
        }
        hrd_vui.flag(true); // cbr_flag
        hrd_vui.flag(false); // No original bitstream restrictions.
        hrd_vui.append(
            &original,
            bits.position(),
            rbsp_payload_bits(&original).unwrap(),
        );
        let hrd_vui = hrd_vui.finish_rbsp();
        assert_eq!(without_vui(&hrd_vui).unwrap(), original);

        let mut state = State::default();
        state.observe_vps(&vps(4, false)).unwrap();
        let corrected = state.repair_sps(&hrd_vui, PQ, true).unwrap().unwrap();
        let mut expected = original;
        set_compatibility(&mut expected, SPS_COMPATIBILITY_4).unwrap();
        assert_eq!(without_vui(&corrected).unwrap(), expected);
    }

    #[test]
    fn truncated_or_unknown_parameter_sets_do_not_authorize_a_vps_update() {
        let mut state = State::default();
        let vps = vps(2, true);
        assert_eq!(state.repair_sps(&sps(2), PQ, false), Err(HeaderError));
        state.observe_vps(&vps).unwrap();
        assert_eq!(state.repair_sps(&[0x20, 0x80], PQ, false), Err(HeaderError));
        assert_eq!(state.repair_vps(&vps).unwrap(), None);
    }
}
