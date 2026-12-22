//! Annex B utilities shared by the AVC/HEVC provider packet editors.

use std::ops::Range;

const MAX_PARAMETER_SET_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HeaderError;

pub(crate) fn apply_edits(bytes: &mut Vec<u8>, mut edits: Vec<(Range<usize>, Vec<u8>)>) {
    if edits.is_empty() {
        return;
    }
    // Copy the possibly large slice payload once even if several parameter
    // sets change length. Preserve all start codes and packet padding.
    edits.sort_unstable_by_key(|(range, _)| range.start);
    let mut corrected = Vec::with_capacity(bytes.len());
    let mut previous = 0;
    for (range, replacement) in edits {
        corrected.extend_from_slice(&bytes[previous..range.start]);
        corrected.extend(replacement);
        previous = range.end;
    }
    corrected.extend_from_slice(&bytes[previous..]);
    *bytes = corrected;
}

pub(crate) fn annex_b_units(bytes: &[u8]) -> impl Iterator<Item = Range<usize>> {
    let mut codes = bytes
        .windows(3)
        .enumerate()
        .filter_map(|(offset, prefix)| (prefix == [0, 0, 1]).then_some(offset))
        .peekable();
    std::iter::from_fn(move || {
        let start = codes.next()? + 3;
        let end = codes.peek().copied().unwrap_or(bytes.len());
        // Leading zero_byte of a four-byte start code and trailing_zero_8bits
        // belong outside the RBSP and remain untouched.
        let used = bytes[start..end]
            .iter()
            .rposition(|&byte| byte != 0)
            .map_or(start, |last| start + last + 1);
        Some(start..used)
    })
}

pub(crate) fn unescape(bytes: &[u8]) -> Result<Vec<u8>, HeaderError> {
    if bytes.is_empty() || bytes.len() > MAX_PARAMETER_SET_BYTES {
        return Err(HeaderError);
    }
    let mut rbsp = Vec::with_capacity(bytes.len());
    let mut zeros = 0;
    let mut source = bytes.iter().copied().peekable();
    while let Some(byte) = source.next() {
        if zeros == 2 && byte == 3 {
            if source.peek().is_none_or(|&next| next > 3) {
                return Err(HeaderError);
            }
            zeros = 0;
            continue;
        }
        rbsp.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    Ok(rbsp)
}

pub(crate) fn escape(rbsp: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(rbsp.len());
    let mut zeros = 0;
    for &byte in rbsp {
        if zeros == 2 && byte <= 3 {
            bytes.push(3);
            zeros = 0;
        }
        bytes.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    bytes
}
