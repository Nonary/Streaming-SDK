//! Check that a test encode produced a recoverable access unit.

#[cfg(any(target_os = "windows", test))]
use vibeshine_sdk::encoder::{EncoderError, EncoderErrorKind, EncoderResult};

#[cfg(any(target_os = "windows", test))]
pub(crate) mod av1_geometry;

#[cfg(any(target_os = "windows", test))]
pub(crate) fn verify_raw_av1_geometry(
    verified: &mut bool,
    keyframe: bool,
    bytes: &[u8],
    expected: (u32, u32),
) -> EncoderResult<()> {
    if *verified && !(keyframe && av1_access_unit_is_framed(bytes, true)) {
        return Ok(());
    }
    let reason = match av1_geometry::dimensions(bytes) {
        Some(actual) if actual == expected => {
            *verified = true;
            return Ok(());
        }
        Some((width, height)) => format!(
            "The encoder coded AV1 as {width}×{height} for a negotiated {}×{} stream",
            expected.0, expected.1,
        ),
        None => "The encoder did not provide verifiable AV1 coded dimensions".into(),
    };
    *verified = false;
    Err(EncoderError::new(EncoderErrorKind::Unsupported, reason)
        .with_requirement("Preserve the negotiated dimensions in the raw AV1 stream"))
}

#[cfg(any(
    test,
    target_os = "windows",
    all(
        feature = "native-nvenc",
        target_os = "linux",
        target_pointer_width = "64"
    )
))]
pub(crate) fn key_headers(codec: vibeshine_sdk::encoder::Codec, bytes: &[u8]) -> bool {
    use vibeshine_sdk::encoder::Codec;
    if codec == Codec::Av1 {
        // Inspect each length-delimited OBU. Bytes in payloads cannot be
        // mistaken for a sequence header.
        return av1_access_unit_is_framed(bytes, true);
    }
    if codec == Codec::PyroWave {
        return false;
    }
    let mut seen = 0u64;
    for (index, prefix) in bytes.windows(3).enumerate() {
        if prefix == [0, 0, 1]
            && let Some(&header) = bytes.get(index + 3)
        {
            let kind = if codec == Codec::H264 {
                header & 31
            } else {
                (header >> 1) & 63
            };
            seen |= 1 << kind;
        }
    }
    let needed = if codec == Codec::H264 {
        (1 << 5) | (1 << 7) | (1 << 8)
    } else {
        (1 << 32) | (1 << 33) | (1 << 34)
    };
    seen & needed == needed && (codec == Codec::H264 || seen & ((1 << 19) | (1 << 20)) != 0)
}

const MAX_AV1_OBUS: usize = 4096;

/// Validate low-overhead OBU framing and require a coded picture. The
/// encoder owns frame classification, while a keyframe must also repeat
/// its sequence header so a client can initialize or recover its decoder.
pub fn av1_access_unit_is_framed(mut bytes: &[u8], keyframe: bool) -> bool {
    let mut sequence = false;
    let mut frame = false;
    for _ in 0..MAX_AV1_OBUS {
        if bytes.is_empty() {
            break;
        }
        let Some((kind, spatial_id, payload)) = take_obu(&mut bytes) else {
            return false;
        };
        match kind {
            1 if !payload.is_empty() && spatial_id == 0 => sequence = true,
            3 | 6 if !payload.is_empty() && spatial_id == 0 => {
                if keyframe && !sequence {
                    return false;
                }
                frame = true;
            }
            _ => (),
        }
    }
    bytes.is_empty() && frame
}

fn take_obu<'a>(bytes: &mut &'a [u8]) -> Option<(u8, u8, &'a [u8])> {
    let (&header, rest) = bytes.split_first()?;
    // Low-overhead OBUs have an explicit size field and zero reserved bits.
    if header & 0x83 != 2 {
        return None;
    }
    let (rest, spatial_id) = if header & 4 != 0 {
        let (&extension, rest) = rest.split_first()?;
        if extension & 7 != 0 {
            return None;
        }
        (rest, (extension >> 3) & 3)
    } else {
        (rest, 0)
    };

    let mut size = 0u64;
    let end = rest.iter().take(8).enumerate().find_map(|(index, &byte)| {
        size |= u64::from(byte & 0x7f) << (index * 7);
        (byte & 0x80 == 0).then_some(index + 1)
    })?;
    let size = u32::try_from(size).ok()? as usize;
    let (payload, remaining) = rest.get(end..)?.split_at_checked(size)?;
    *bytes = remaining;
    Some(((header >> 3) & 15, spatial_id, payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::encoder::Codec;

    #[test]
    fn probe_requires_codec_headers_and_a_coded_picture() {
        let h264 = [0, 0, 1, 7, 1, 0, 0, 0, 1, 8, 2, 0, 0, 1, 5];
        assert!(key_headers(Codec::H264, &h264));
        assert!(!key_headers(Codec::H264, &h264[..10]));
        let hevc = [
            0, 0, 1, 64, 1, 0, 0, 1, 66, 1, 0, 0, 1, 68, 1, 0, 0, 1, 38, 1,
        ];
        assert!(key_headers(Codec::Hevc, &hevc));
        assert!(!key_headers(Codec::Hevc, &hevc[..15]));
        let av1 = [0x0a, 2, 0xff, 0xff, 0x32, 1, 0xff];
        assert!(key_headers(Codec::Av1, &av1));
        assert!(!key_headers(Codec::Av1, &av1[..6]));
        assert!(!key_headers(Codec::Av1, &[0x0a, 0x80, 0x80]));
    }
}
