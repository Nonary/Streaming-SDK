//! Correct missing AVC/HEVC VUI at the FFmpeg provider boundary. The private
//! FFmpeg CBS ABI used by Canary is unavailable in system FFmpeg builds.
mod h264;
mod hevc;

use super::ffi::color_triplet;
use crate::annex_b::{HeaderError, annex_b_units, apply_edits, escape, unescape};
use vibeshine_sdk::encoder::{
    Codec, ColorRange, EncoderConfig, EncoderError, EncoderErrorKind, EncoderResult, TuningValue,
};

#[derive(Clone, Copy)]
struct VideoSignal {
    full_range: bool,
    primaries: u8,
    transfer: u8,
    matrix: u8,
}

enum CodecHeaders {
    H264 { refs: u16 },
    Hevc(Box<hevc::State>),
}

pub(super) struct Correction {
    codec: CodecHeaders,
    signal: VideoSignal,
    force: bool,
}

impl Correction {
    pub(super) fn for_session(config: &EncoderConfig) -> EncoderResult<Option<Self>> {
        let force = match config.tuning.get("force_video_header_replace") {
            Some(TuningValue::Bool(force)) => *force,
            Some(_) => {
                return Err(EncoderError::new(
                    EncoderErrorKind::InvalidInput,
                    "The video header replacement setting must be Boolean",
                ));
            }
            None => false,
        };
        let codec = match config.codec {
            Codec::H264 => CodecHeaders::H264 {
                refs: config.max_reference_frames,
            },
            Codec::Hevc => CodecHeaders::Hevc(Box::default()),
            _ => return Ok(None),
        };
        let (matrix, primaries, transfer) = color_triplet(config.color.space);
        Ok(Some(Self {
            codec,
            signal: VideoSignal {
                full_range: config.color.range == ColorRange::Full,
                primaries: primaries as u8,
                transfer: transfer as u8,
                matrix: matrix as u8,
            },
            force,
        }))
    }

    pub(super) fn correct(&mut self, bytes: &mut Vec<u8>) -> EncoderResult<()> {
        self.repair(bytes).map_err(|_| {
            EncoderError::new(
                EncoderErrorKind::Failed,
                "FFmpeg returned parameter sets that could not carry the negotiated video signal",
            )
            .with_requirement("Preserve stream initialization and the negotiated video signal")
        })
    }

    fn repair(&mut self, bytes: &mut Vec<u8>) -> Result<(), HeaderError> {
        let mut edits = Vec::new();
        let mut hevc_units = Vec::new();
        for range in annex_b_units(bytes) {
            let Some(&header) = bytes.get(range.start) else {
                continue;
            };
            let (header_len, parameter) = match self.codec {
                CodecHeaders::H264 { .. } => (1, header & 31),
                CodecHeaders::Hevc(_) => (2, (header >> 1) & 63),
            };
            match &mut self.codec {
                CodecHeaders::H264 { refs } if parameter == 7 => {
                    let payload = range.start + header_len..range.end;
                    let rbsp = unescape(bytes.get(payload.clone()).ok_or(HeaderError)?)?;
                    if let Some(replacement) = h264::repair(&rbsp, self.signal, *refs, self.force)?
                    {
                        edits.push((payload, escape(&replacement)));
                    }
                }
                CodecHeaders::Hevc(_) if matches!(parameter, 32 | 33) => {
                    let second = *bytes
                        .get(range.start + 1)
                        .filter(|_| range.len() >= 2)
                        .ok_or(HeaderError)?;
                    if ((header & 1) << 5) | (second >> 3) != 0 {
                        continue;
                    }
                    let payload = range.start + header_len..range.end;
                    let rbsp = unescape(bytes.get(payload.clone()).ok_or(HeaderError)?)?;
                    hevc_units.push((parameter, payload, rbsp));
                }
                _ => (),
            }
        }
        if let CodecHeaders::Hevc(state) = &mut self.codec
            && !hevc_units.is_empty()
        {
            let mut current = (**state).clone();
            current.begin_access_unit();
            for (_, _, rbsp) in hevc_units.iter().filter(|(kind, _, _)| *kind == 32) {
                current.observe_vps(rbsp)?;
            }
            for (_, range, rbsp) in hevc_units.iter().filter(|(kind, _, _)| *kind == 33) {
                if let Some(replacement) = current.repair_sps(rbsp, self.signal, self.force)? {
                    edits.push((range.clone(), escape(&replacement)));
                }
            }
            for (_, range, rbsp) in hevc_units.iter().filter(|(kind, _, _)| *kind == 32) {
                if let Some(replacement) = current.repair_vps(rbsp)? {
                    edits.push((range.clone(), escape(&replacement)));
                }
            }
            **state = current;
        }
        apply_edits(bytes, edits);
        Ok(())
    }
}

fn rbsp_payload_bits(bytes: &[u8]) -> Result<usize, HeaderError> {
    let last = *bytes.last().filter(|&&byte| byte != 0).ok_or(HeaderError)?;
    Ok(bytes.len() * 8 - last.trailing_zeros() as usize - 1)
}

struct Bits<'a> {
    bytes: &'a [u8],
    position: usize,
    end: usize,
}

impl<'a> Bits<'a> {
    fn new(bytes: &'a [u8]) -> Result<Self, HeaderError> {
        Ok(Self {
            bytes,
            position: 0,
            end: rbsp_payload_bits(bytes)?,
        })
    }

    fn position(&self) -> usize {
        self.position
    }

    fn skip(&mut self, width: usize) -> Result<(), HeaderError> {
        let end = self.position.checked_add(width).ok_or(HeaderError)?;
        if end > self.end {
            return Err(HeaderError);
        }
        self.position = end;
        Ok(())
    }

    fn read(&mut self, width: usize) -> Result<u32, HeaderError> {
        if width > 32 {
            return Err(HeaderError);
        }
        let start = self.position;
        self.skip(width)?;
        Ok((start..self.position).fold(0, |value, index| {
            (value << 1) | u32::from(self.bytes[index / 8] >> (7 - index % 8) & 1)
        }))
    }

    fn flag(&mut self) -> Result<bool, HeaderError> {
        Ok(self.read(1)? != 0)
    }

    fn ue(&mut self) -> Result<u32, HeaderError> {
        let mut leading = 0;
        while !self.flag()? {
            leading += 1;
            if leading > 31 {
                return Err(HeaderError);
            }
        }
        Ok((1 << leading) - 1 + self.read(leading)?)
    }

    fn se(&mut self) -> Result<i32, HeaderError> {
        let code = self.ue()?;
        let magnitude = code.div_ceil(2) as i32;
        Ok(if code % 2 == 0 { -magnitude } else { magnitude })
    }
}

struct BitWriter {
    bytes: Vec<u8>,
    position: usize,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            position: 0,
        }
    }

    fn from_prefix(rbsp: &[u8], end: usize) -> Self {
        let mut writer = Self::new();
        writer.append(rbsp, 0, end);
        writer
    }

    fn put(&mut self, value: u32, width: usize) {
        for bit in (0..width).rev() {
            self.flag((value >> bit) & 1 != 0);
        }
    }

    fn flag(&mut self, value: bool) {
        if self.position.is_multiple_of(8) {
            self.bytes.push(0);
        }
        if value {
            let index = self.bytes.len() - 1;
            self.bytes[index] |= 1 << (7 - self.position % 8);
        }
        self.position += 1;
    }

    fn ue(&mut self, value: u32) {
        let bits = u64::from(value) + 1;
        let width = bits.ilog2() as usize;
        self.put(0, width);
        self.flag(true);
        self.put((bits ^ (1 << width)) as u32, width);
    }

    fn append(&mut self, rbsp: &[u8], start: usize, end: usize) {
        for index in start..end {
            self.flag(rbsp[index / 8] >> (7 - index % 8) & 1 != 0);
        }
    }

    fn finish_rbsp(mut self) -> Vec<u8> {
        self.flag(true);
        self.bytes
    }

    fn signal(&mut self, signal: VideoSignal) {
        self.flag(true); // video_signal_type_present_flag
        self.put(5, 3); // unspecified analogue video format
        self.flag(signal.full_range);
        self.flag(true); // colour_description_present_flag
        self.put(u32::from(signal.primaries), 8);
        self.put(u32::from(signal.transfer), 8);
        self.put(u32::from(signal.matrix), 8);
    }
}

#[cfg(test)]
pub(super) fn without_vui(codec: Codec, bytes: &mut Vec<u8>) -> Result<(), &'static str> {
    let mut edits = Vec::new();
    for range in annex_b_units(bytes) {
        let Some(&header) = bytes.get(range.start) else {
            continue;
        };
        let length = match codec {
            Codec::H264 if header & 31 == 7 => 1,
            Codec::Hevc if (header >> 1) & 63 == 33 => 2,
            _ => continue,
        };
        let range = range.start + length..range.end;
        let payload = bytes.get(range.clone()).ok_or("Invalid SPS header")?;
        let rbsp = unescape(payload).map_err(|_| "Invalid escaped SPS")?;
        let fixture = match codec {
            Codec::H264 => h264::without_vui(&rbsp),
            Codec::Hevc => hevc::without_vui(&rbsp),
            _ => unreachable!(),
        }
        .map_err(|_| "Could not strip the encoded fixture's VUI")?;
        edits.push((range, escape(&fixture)));
    }
    if edits.is_empty() {
        return Err("The packet did not contain a sequence parameter set");
    }
    apply_edits(bytes, edits);
    Ok(())
}
