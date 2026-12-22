//! Keep HDR10 mastering and light metadata synchronized with the submitted
//! picture when an encoder omits new values or repeats its cached values.

use crate::annex_b::{annex_b_units, apply_edits, escape, unescape};
use std::ops::Range;
use vibeshine_sdk::encoder::{Codec, EncoderError, EncoderErrorKind, EncoderResult, HdrMetadata};

const MASTERING: usize = 0;
const CONTENT_LIGHT: usize = 1;
const HEVC_TYPES: [u8; 2] = [137, 144];
const AV1_TYPES: [u8; 2] = [2, 1];

#[derive(Clone, Copy)]
enum Change<'a> {
    Keep,
    Remove,
    Set(&'a [u8]),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Location {
    unit: usize,
    message: usize,
}

#[derive(Clone, Copy)]
struct Choice {
    at: Location,
    matches: bool,
}

impl Change<'_> {
    fn consider(self, preferred: &mut Option<Choice>, at: Location, payload: &[u8]) {
        let Self::Set(desired) = self else {
            return;
        };
        let matches = desired == payload;
        if preferred.is_none_or(|existing| matches && !existing.matches) {
            *preferred = Some(Choice { at, matches });
        }
    }

    fn at(self, preferred: Option<Choice>, at: Location) -> Self {
        match (self, preferred) {
            (Self::Set(_), Some(chosen)) if chosen.at == at && chosen.matches => Self::Keep,
            (Self::Set(_), Some(chosen)) if chosen.at == at => self,
            (Self::Set(_), _) => Self::Remove,
            _ => self,
        }
    }
}

#[cfg(any(vibeshine_ffmpeg, test))]
pub(crate) fn insert(codec: Codec, bytes: &mut Vec<u8>, hdr: HdrMetadata) -> EncoderResult<()> {
    reconcile(codec, bytes, Some(&hdr))
}

pub(crate) fn reconcile(
    codec: Codec,
    bytes: &mut Vec<u8>,
    metadata: Option<&HdrMetadata>,
) -> EncoderResult<()> {
    let Some(metadata) = metadata else {
        return edit(codec, bytes, [Change::Remove; 2]);
    };
    let mastering = match codec {
        Codec::Hevc => hevc_mastering(*metadata),
        Codec::Av1 => av1_mastering(*metadata),
        Codec::H264 | Codec::PyroWave => return Ok(()),
    };
    let light = content_light(*metadata);
    let values = [mastering.as_slice(), light.as_slice()];
    let presence = presence(metadata);
    let changes = std::array::from_fn(|kind| {
        if presence[kind] {
            Change::Set(values[kind])
        } else {
            Change::Remove
        }
    });
    edit(codec, bytes, changes)
}

fn presence(metadata: &HdrMetadata) -> [bool; 2] {
    [
        metadata.max_mastering_luminance != 0,
        metadata.max_content_light_level != 0 || metadata.max_frame_average_light_level != 0,
    ]
}

fn edit(codec: Codec, bytes: &mut Vec<u8>, changes: [Change<'_>; 2]) -> EncoderResult<()> {
    if changes.iter().all(|change| matches!(change, Change::Keep)) {
        return Ok(());
    }
    match codec {
        Codec::Hevc => edit_hevc(bytes, changes),
        Codec::Av1 => edit_av1(bytes, changes),
        Codec::H264 | Codec::PyroWave => Some(()),
    }
    .ok_or_else(|| {
        EncoderError::new(
            EncoderErrorKind::Failed,
            "The encoded keyframe could not carry the correct HDR10 metadata",
        )
        .with_requirement("Signal the mastering and content light values for the coded picture")
    })
}

struct Sei {
    unit: Range<usize>,
    rbsp: Vec<u8>,
    messages: Vec<SeiMessage>,
}

struct SeiMessage {
    kind: Option<usize>,
    encoded: Range<usize>,
    payload: Range<usize>,
}

impl Sei {
    fn parse(bytes: &[u8], unit: Range<usize>) -> Option<Self> {
        let mut rbsp = unescape(bytes.get(unit.start + 2..unit.end)?).ok()?;
        if rbsp.pop() != Some(0x80) {
            return None;
        }
        let mut messages = Vec::new();
        let mut remaining = rbsp.as_slice();
        while !remaining.is_empty() {
            let start = rbsp.len() - remaining.len();
            let (kind, rest) = sei_number(remaining)?;
            let (size, rest) = sei_number(rest)?;
            let payload_start = rbsp.len() - rest.len();
            let (_, next) = rest.split_at_checked(size)?;
            let end = payload_start + size;
            messages.push(SeiMessage {
                kind: HEVC_TYPES
                    .iter()
                    .position(|&known| usize::from(known) == kind),
                encoded: start..end,
                payload: payload_start..end,
            });
            remaining = next;
        }
        Some(Self {
            unit,
            rbsp,
            messages,
        })
    }

    fn location(&self, message: &SeiMessage) -> Location {
        Location {
            unit: self.unit.start,
            message: message.encoded.start,
        }
    }

    fn edit(
        self,
        bytes: &[u8],
        changes: [Change<'_>; 2],
        preferred: [Option<Choice>; 2],
    ) -> Option<(Range<usize>, Vec<u8>)> {
        let mut changed = false;
        let mut rbsp = Vec::with_capacity(self.rbsp.len());
        for message in &self.messages {
            let change = message.kind.map_or(Change::Keep, |kind| {
                changes[kind].at(preferred[kind], self.location(message))
            });
            match change {
                Change::Keep => rbsp.extend_from_slice(&self.rbsp[message.encoded.clone()]),
                Change::Remove => changed = true,
                Change::Set(value) => {
                    append_sei(
                        &mut rbsp,
                        HEVC_TYPES[message.kind.expect("HDR message")],
                        value,
                    );
                    changed = true;
                }
            }
        }
        if !changed {
            return None;
        }
        if rbsp.is_empty() {
            return Some((
                start_code(bytes, self.unit.start)..self.unit.end,
                Vec::new(),
            ));
        }
        rbsp.push(0x80);
        Some((self.unit.start + 2..self.unit.end, escape(&rbsp)))
    }
}

fn edit_hevc(bytes: &mut Vec<u8>, changes: [Change<'_>; 2]) -> Option<()> {
    let mut prefix = Vec::new();
    let (slice, header, layer) = {
        let mut units = annex_b_units(bytes);
        loop {
            let unit = units.next()?;
            let header = *bytes[unit.clone()].first_chunk::<2>()?;
            let [first, second] = header;
            if first & 0x80 != 0 || second & 7 == 0 {
                return None;
            }
            let kind = (first >> 1) & 63;
            let layer = (first & 1) << 5 | second >> 3;
            if kind < 32 {
                break (unit.start, header, layer);
            }
            if kind == 39 {
                prefix.push((layer, unit));
            }
        }
    };

    let mut preferred = [None; 2];
    let mut groups = Vec::new();
    for (id, unit) in prefix {
        if id != layer {
            continue;
        }
        let sei = Sei::parse(bytes, unit)?;
        for message in &sei.messages {
            if let Some(kind) = message.kind {
                changes[kind].consider(
                    &mut preferred[kind],
                    sei.location(message),
                    &sei.rbsp[message.payload.clone()],
                );
            }
        }
        groups.push(sei);
    }

    let mut edits = groups
        .into_iter()
        .filter_map(|sei| sei.edit(bytes, changes, preferred))
        .collect::<Vec<_>>();
    let mut missing = Vec::new();
    for kind in [MASTERING, CONTENT_LIGHT] {
        if let (Change::Set(value), None) = (changes[kind], preferred[kind]) {
            append_sei(&mut missing, HEVC_TYPES[kind], value);
        }
    }
    if !missing.is_empty() {
        missing.push(0x80);
        let mut prefix = vec![0, 0, 0, 1, 39 << 1 | (header[0] & 1), header[1]];
        prefix.extend(escape(&missing));
        let at = start_code(bytes, slice);
        edits.push((at..at, prefix));
    }
    apply_edits(bytes, edits);
    Some(())
}

fn start_code(bytes: &[u8], unit: usize) -> usize {
    let start = unit - 3;
    if start > 0 && bytes[start - 1] == 0 {
        start - 1
    } else {
        start
    }
}

fn sei_number(bytes: &[u8]) -> Option<(usize, &[u8])> {
    let index = bytes.iter().position(|&byte| byte != 0xff)?;
    let value = index
        .checked_mul(255)?
        .checked_add(usize::from(bytes[index]))?;
    Some((value, &bytes[index + 1..]))
}

fn append_sei(bytes: &mut Vec<u8>, kind: u8, payload: &[u8]) {
    bytes.extend([
        kind,
        u8::try_from(payload.len()).expect("fixed HDR payload size"),
    ]);
    bytes.extend_from_slice(payload);
}

struct MetadataObu {
    kind: usize,
    extension: Option<u8>,
    unit: Range<usize>,
    payload: Range<usize>,
}

impl MetadataObu {
    fn location(&self) -> Location {
        Location {
            unit: self.unit.start,
            message: 0,
        }
    }
}

fn edit_av1(bytes: &mut Vec<u8>, changes: [Change<'_>; 2]) -> Option<()> {
    let mut metadata = Vec::new();
    let (frame_start, frame_extension) = {
        let mut offset = 0usize;
        loop {
            let (&header, rest) = bytes.get(offset..)?.split_first()?;
            // FFmpeg and native NVENC emit low-overhead OBUs with sizes.
            if header & 0x83 != 2 {
                return None;
            }
            let extension = if header & 4 != 0 {
                Some(*rest.first().filter(|byte| **byte & 7 == 0)?)
            } else {
                None
            };
            let extension_size = usize::from(extension.is_some());
            let (size, size_field) = leb128(rest.get(extension_size..)?)?;
            let payload_start = offset + 1 + extension_size + size_field;
            let end = payload_start.checked_add(size)?;
            let payload = bytes.get(payload_start..end)?;
            match (header >> 3) & 15 {
                5 => {
                    let (kind, field) = leb128(payload)?;
                    if let Some(kind) = AV1_TYPES
                        .iter()
                        .position(|&known| usize::from(known) == kind)
                    {
                        metadata.push(MetadataObu {
                            kind,
                            extension,
                            unit: offset..end,
                            payload: payload_start + field..end,
                        });
                    }
                }
                3 | 6 if !payload.is_empty() => break (offset, extension),
                _ => (),
            }
            offset = end;
        }
    };

    let mut preferred = [None; 2];
    metadata.retain(|obu| {
        obu.extension
            .is_none_or(|id| id == frame_extension.unwrap_or(0))
    });
    for obu in &metadata {
        let payload = &bytes[obu.payload.clone()];
        // Metadata payloads are byte-aligned. Unchanged OBUs keep their
        // original size field, extension, and permissible trailing zeros.
        let data = payload
            .iter()
            .rposition(|byte| *byte != 0)
            .filter(|&stop| payload[stop] == 0x80)
            .map_or(&[][..], |stop| &payload[..stop]);
        changes[obu.kind].consider(&mut preferred[obu.kind], obu.location(), data);
    }

    let mut edits = Vec::new();
    for obu in metadata {
        let replacement = match changes[obu.kind].at(preferred[obu.kind], obu.location()) {
            Change::Keep => continue,
            Change::Remove => Vec::new(),
            Change::Set(value) => {
                let mut bytes = Vec::new();
                append_metadata_obu(&mut bytes, AV1_TYPES[obu.kind], obu.extension, value);
                bytes
            }
        };
        edits.push((obu.unit, replacement));
    }
    let mut missing = Vec::new();
    for kind in [MASTERING, CONTENT_LIGHT] {
        if let (Change::Set(value), None) = (changes[kind], preferred[kind]) {
            append_metadata_obu(&mut missing, AV1_TYPES[kind], frame_extension, value);
        }
    }
    if !missing.is_empty() {
        edits.push((frame_start..frame_start, missing));
    }
    apply_edits(bytes, edits);
    Some(())
}

fn leb128(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut value = 0u64;
    for (index, &byte) in bytes.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            return Some((usize::try_from(value).ok()?, index + 1));
        }
    }
    None
}

fn append_metadata_obu(bytes: &mut Vec<u8>, kind: u8, extension: Option<u8>, payload: &[u8]) {
    bytes.push(0x2a | if extension.is_some() { 4 } else { 0 });
    bytes.extend(extension);
    bytes.extend([
        u8::try_from(payload.len() + 2).expect("fixed HDR payload size"),
        kind,
    ]);
    bytes.extend_from_slice(payload);
    bytes.push(0x80);
}

fn hevc_mastering(hdr: HdrMetadata) -> Vec<u8> {
    let mut payload = Vec::with_capacity(24);
    // HEVC uses G, B, R order and the same units as the SDK.
    for point in [
        hdr.primaries[1],
        hdr.primaries[2],
        hdr.primaries[0],
        hdr.white_point,
    ] {
        payload.extend(point.x.to_be_bytes());
        payload.extend(point.y.to_be_bytes());
    }
    payload.extend(hdr.max_mastering_luminance.to_be_bytes());
    payload.extend(hdr.min_mastering_luminance.to_be_bytes());
    payload
}

fn av1_mastering(hdr: HdrMetadata) -> Vec<u8> {
    let mut payload = Vec::with_capacity(24);
    // AV1 uses RGB order and fixed-point denominators distinct from HDR10.
    for point in hdr.primaries.into_iter().chain([hdr.white_point]) {
        let chroma = |value: u16| {
            let scaled = ((u32::from(value) << 16) + 25_000) / 50_000;
            u16::try_from(scaled).unwrap_or(u16::MAX)
        };
        payload.extend(chroma(point.x).to_be_bytes());
        payload.extend(chroma(point.y).to_be_bytes());
    }
    let luminance = |value: u32, denominator: u32| {
        let scaled = (u64::from(value) * u64::from(denominator) + 5_000) / 10_000;
        u32::try_from(scaled).unwrap_or(u32::MAX)
    };
    payload.extend(luminance(hdr.max_mastering_luminance, 1 << 8).to_be_bytes());
    payload.extend(luminance(hdr.min_mastering_luminance, 1 << 14).to_be_bytes());
    payload
}

fn content_light(hdr: HdrMetadata) -> [u8; 4] {
    let [max0, max1] = hdr.max_content_light_level.to_be_bytes();
    let [avg0, avg1] = hdr.max_frame_average_light_level.to_be_bytes();
    [max0, max1, avg0, avg1]
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::encoder::RtxHdrSettings;

    fn hdr(peak: i16) -> HdrMetadata {
        RtxHdrSettings {
            peak_brightness: peak,
            ..Default::default()
        }
        .mastering_metadata()
    }

    fn sei_unit(layer: u8, messages: &[(u8, &[u8])]) -> Vec<u8> {
        let mut rbsp = Vec::new();
        for &(kind, value) in messages {
            append_sei(&mut rbsp, kind, value);
        }
        rbsp.push(0x80);
        let mut unit = vec![0, 0, 0, 1, 78, layer << 3 | 1];
        unit.extend(escape(&rbsp));
        unit
    }

    fn metadata_obu(kind: u8, value: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        append_metadata_obu(&mut bytes, kind, None, value);
        bytes
    }

    #[test]
    fn hevc_keeps_exact_metadata_in_the_picture_layer_and_copies_user_messages() {
        let headers = [0, 0, 1, 64, 1, 0x80, 0, 0, 1, 68, 1, 0x80];
        let slice = [0, 0, 0, 1, 38, 1, 0x80];
        let desired = hevc_mastering(hdr(1200));
        let old_mastering = hevc_mastering(hdr(700));
        let light = content_light(hdr(1200));
        let old_light = content_light(hdr(700));
        let user = [0, 0, 0, 1, 2, 3, 4, 32, 33, 35, 0, 3, 2, 2, 1, 0, 9];
        let foreign = sei_unit(1, &[(137, &old_mastering), (144, &old_light)]);
        let stale = sei_unit(0, &[(137, &old_mastering)]);
        let group = sei_unit(0, &[(5, &user), (137, &desired), (144, &old_light)]);
        let duplicate = sei_unit(0, &[(137, &desired), (144, &old_light)]);
        let mut packet = [
            headers.as_slice(),
            &foreign,
            &stale,
            &group,
            &duplicate,
            &slice,
        ]
        .concat();
        let edited = sei_unit(0, &[(5, &user), (137, &desired), (144, &light)]);
        let expected = [headers.as_slice(), &foreign, &edited, &slice].concat();
        insert(Codec::Hevc, &mut packet, hdr(1200)).unwrap();
        assert_eq!(packet, expected);
        insert(Codec::Hevc, &mut packet, hdr(1200)).unwrap();
        assert_eq!(packet, expected);

        let units: Vec<_> = annex_b_units(&packet).collect();
        let sei = Sei::parse(&packet, units[3].clone()).unwrap();
        assert_eq!(&sei.rbsp[sei.messages[0].payload.clone()], &user);
        let mastering = &sei.rbsp[sei.messages[1].payload.clone()];
        assert_eq!(&mastering[..4], &[0x21, 0x34, 0x9b, 0xaa]);
        assert_eq!(&mastering[16..20], &12_000_000u32.to_be_bytes());
    }

    #[test]
    fn av1_keeps_the_correct_obu_envelope_and_rewrites_conflicting_metadata() {
        let prefix = [0x12, 0, 0x0a, 2, 0xff, 0xff];
        let frame = [0x32, 1, 0xff];
        let user = metadata_obu(4, &[0xb5, 0, 0x31, 0x47, 0x41, 0x39, 0x34]);
        let desired = av1_mastering(hdr(1200));
        let stale = metadata_obu(2, &av1_mastering(hdr(700)));
        let mut exact = metadata_obu(2, &desired);
        exact[1] += 2;
        exact.extend([0, 0]);
        let old_light = metadata_obu(1, &content_light(hdr(700)));
        let light = metadata_obu(1, &content_light(hdr(1200)));
        let foreign_layer = {
            let mut bytes = Vec::new();
            append_metadata_obu(&mut bytes, 1, Some(8), &content_light(hdr(700)));
            bytes
        };
        let mut packet = [
            prefix.as_slice(),
            &stale,
            &user,
            &exact,
            &old_light,
            &old_light,
            &foreign_layer,
            &frame,
        ]
        .concat();
        let expected = [
            prefix.as_slice(),
            &user,
            &exact,
            &light,
            &foreign_layer,
            &frame,
        ]
        .concat();
        insert(Codec::Av1, &mut packet, hdr(1200)).unwrap();
        assert_eq!(packet, expected);
        insert(Codec::Av1, &mut packet, hdr(1200)).unwrap();
        assert_eq!(packet, expected);
        assert_eq!(&desired[16..20], &(1200u32 << 8).to_be_bytes());
    }

    #[test]
    fn missing_metadata_is_inserted_and_absent_native_types_are_cleared() {
        let mut only_light = hdr(1200);
        only_light.max_mastering_luminance = 0;
        let mut only_mastering = hdr(1200);
        only_mastering.max_content_light_level = 0;
        only_mastering.max_frame_average_light_level = 0;
        for codec in [Codec::Hevc, Codec::Av1] {
            let (mut packet, mastering, light, anchor) = if codec == Codec::Hevc {
                let picture = vec![0, 0, 1, 38, 1, 0x80];
                let mastered = sei_unit(0, &[(137, &hevc_mastering(hdr(1200)))]);
                let lit = sei_unit(0, &[(144, &content_light(hdr(1200)))]);
                (picture.clone(), mastered, lit, picture)
            } else {
                let picture = vec![0x12, 0, 0x0a, 2, 0x11, 0x22, 0x32, 1, 0xff];
                let mastered = metadata_obu(2, &av1_mastering(hdr(1200)));
                let lit = metadata_obu(1, &content_light(hdr(1200)));
                (picture.clone(), mastered, lit, picture)
            };
            insert(codec, &mut packet, hdr(1200)).unwrap();
            assert!(packet.len() > anchor.len());
            let mut enabled = packet.clone();
            reconcile(codec, &mut enabled, Some(&hdr(1200))).unwrap();
            assert_eq!(enabled, packet);

            let mut light_only = packet.clone();
            reconcile(codec, &mut light_only, Some(&only_light)).unwrap();
            assert!(
                light_only
                    .windows(4)
                    .any(|window| window == content_light(hdr(1200)))
            );
            assert!(
                !light_only
                    .windows(mastering.len())
                    .any(|window| window == mastering)
            );
            let mut mastering_only = packet.clone();
            reconcile(codec, &mut mastering_only, Some(&only_mastering)).unwrap();
            assert!(
                mastering_only
                    .windows(mastering.len())
                    .any(|window| window == mastering)
            );
            assert!(
                !mastering_only
                    .windows(light.len())
                    .any(|window| window == light)
            );
            reconcile(codec, &mut packet, None).unwrap();
            assert_eq!(packet, anchor);
        }
    }

    #[test]
    fn truncated_units_are_not_changed() {
        let mut av1 = vec![0x0a, 0x80];
        assert!(insert(Codec::Av1, &mut av1, hdr(1200)).is_err());
        assert_eq!(av1, [0x0a, 0x80]);
        let mut hevc = vec![0, 0, 0, 1, 78, 1, 137, 24, 0x80];
        assert!(insert(Codec::Hevc, &mut hevc, hdr(1200)).is_err());
        assert_eq!(hevc, [0, 0, 0, 1, 78, 1, 137, 24, 0x80]);
    }
}
