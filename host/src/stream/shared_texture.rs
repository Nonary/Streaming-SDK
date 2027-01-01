//! Local video v1 for D3D11. The trusted broker allocates a single SDR BGRA8
//! texture. It duplicates an unnamed NT handle into each authenticated process.
//! No process sends its own handles to a more privileged process.
//!
//! Capture acquires key 0, writes the picture, releases 1 and sends a frame.
//! The processor acquires 1, renders in place, releases 2 and acknowledges.
//! The encoder consumes 2 and releases 0. The broker acknowledges capture only
//! after the last reader retires. A failed exchange retires the whole texture.
//! Callers own authorization, bounded I/O, device checks and fallback policy.
use crate::encoder::{
    ColorInfo, ColorRange, ColorSpace, NativeFormat, NativeFrame, NativeResource, NativeSync,
    PixelFormat,
};
use std::{
    io::{self, Read, Write},
    num::NonZeroUsize,
};

pub const CAPTURE: u64 = 0;
pub const PROCESS: u64 = 1;
pub const ENCODE: u64 = 2;
pub const FORMAT: NativeFormat = NativeFormat::D3d11Texture(PixelFormat::Bgra8);

/// The handle has meaning only in the receiving process. The recipient must
/// close it even when its actual texture description fails qualification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offer {
    pub handle: NonZeroUsize,
    pub width: u32,
    pub height: u32,
}

impl Offer {
    pub fn send(self, mut output: impl Write) -> io::Result<()> {
        let mut data = *b"DXV1................";
        data[4..12].copy_from_slice(&(self.handle.get() as u64).to_le_bytes());
        data[12..16].copy_from_slice(&self.width.to_le_bytes());
        data[16..].copy_from_slice(&self.height.to_le_bytes());
        output.write_all(&data)
    }

    pub fn receive(mut input: impl Read) -> io::Result<Self> {
        let mut data = [0; 20];
        input.read_exact(&mut data)?;
        if &data[..4] != b"DXV1" {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let handle = u64::from_le_bytes(data[4..12].try_into().unwrap());
        Ok(Self {
            handle: usize::try_from(handle)
                .ok()
                .and_then(NonZeroUsize::new)
                .ok_or(io::ErrorKind::InvalidData)?,
            width: u32::from_le_bytes(data[12..16].try_into().unwrap()),
            height: u32::from_le_bytes(data[16..].try_into().unwrap()),
        })
    }

    pub fn accepts(self, frame: &NativeFrame) -> bool {
        self.width != 0
            && self.height != 0
            && (self.width, self.height) == (frame.width, frame.height)
            && frame.format == FORMAT
            && frame.subresource_index == 0
            && frame.color.is_some_and(|c| {
                matches!(c.space, ColorSpace::Srgb | ColorSpace::Bt709) && c.hdr.is_none()
            })
            && frame.resource.synchronization() == NativeSync::Ready
    }

    /// Keep the broker's allocation and completion guard alive through all
    /// retained encoder reads, including frames skipped before submission.
    pub fn output(self, frame: Picture, owner: impl Send + 'static) -> NativeFrame {
        NativeFrame {
            width: self.width,
            height: self.height,
            format: FORMAT,
            subresource_index: 0,
            sequence: frame.sequence,
            timestamp_ns: frame.timestamp_ns,
            color: Some(ColorInfo {
                space: ColorSpace::Srgb,
                range: ColorRange::Full,
                hdr: None,
            }),
            resource: NativeResource::new(
                self.handle,
                NativeSync::WindowsKeyedMutex {
                    acquire_key: ENCODE,
                    release_key: CAPTURE,
                },
                owner,
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Picture {
    pub sequence: u64,
    pub timestamp_ns: u64,
}
impl Picture {
    pub fn receive(mut input: impl Read) -> io::Result<Self> {
        let mut data = [0; 16];
        input.read_exact(&mut data)?;
        Ok(Self {
            sequence: u64::from_le_bytes(data[..8].try_into().unwrap()),
            timestamp_ns: u64::from_le_bytes(data[8..].try_into().unwrap()),
        })
    }
    /// Acknowledgements echo both fields. Only one picture may be outstanding.
    pub fn send(self, mut output: impl Write) -> io::Result<()> {
        let mut data = [0; 16];
        data[..8].copy_from_slice(&self.sequence.to_le_bytes());
        data[8..].copy_from_slice(&self.timestamp_ns.to_le_bytes());
        output.write_all(&data)
    }
    /// A processor must explicitly distinguish a completed draw from a busy
    /// presenter. Both responses transfer the mutex back to the broker.
    pub fn complete(self, mut output: impl Write, rendered: bool) -> io::Result<()> {
        let mut data = [0; 17];
        self.send(&mut data[..16])?;
        data[16] = u8::from(rendered);
        output.write_all(&data)
    }

    pub fn processed(self, mut input: impl Read) -> io::Result<bool> {
        self.confirm(&mut input)?;
        let mut status = [0];
        input.read_exact(&mut status)?;
        match status[0] {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    pub fn confirm(self, input: impl Read) -> io::Result<()> {
        if Self::receive(input)? != self {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn texture_wire_and_lifetime() {
        let offer = Offer {
            handle: NonZeroUsize::new(71).unwrap(),
            width: 640,
            height: 480,
        };
        let mut bytes = Vec::new();
        offer.send(&mut bytes).unwrap();
        assert_eq!(Offer::receive(&bytes[..]).unwrap(), offer);
        bytes[3] = b'2';
        assert!(Offer::receive(&bytes[..]).is_err());
        bytes[3] = b'1';
        bytes[4..12].fill(0);
        assert!(Offer::receive(&bytes[..]).is_err());
        let frame = Picture {
            sequence: 1,
            timestamp_ns: 3,
        };
        bytes.clear();
        frame.send(&mut bytes).unwrap();
        frame.confirm(&bytes[..]).unwrap();
        assert!(frame.confirm(&bytes[..15]).is_err());
        bytes[8] = 4;
        assert!(frame.confirm(&bytes[..]).is_err());
        for rendered in [true, false] {
            bytes.clear();
            frame.complete(&mut bytes, rendered).unwrap();
            assert_eq!(frame.processed(&bytes[..]).unwrap(), rendered);
            bytes[16] = 2;
            assert!(frame.processed(&bytes[..]).is_err());
        }
        let guard = std::sync::Arc::new(());
        let mut picture = offer.output(frame, guard.clone());
        assert!(!offer.accepts(&picture));
        let retired = picture.resource.retain();
        picture.resource = NativeResource::new(offer.handle, NativeSync::Ready, ());
        assert_eq!(std::sync::Arc::strong_count(&guard), 2);
        drop(retired);
        assert_eq!(std::sync::Arc::strong_count(&guard), 1);
        assert!(offer.accepts(&picture));
        picture.width += 1;
        assert!(!offer.accepts(&picture));
        picture.width -= 1;
        picture.format = NativeFormat::D3d11Texture(PixelFormat::Rgba16Float);
        assert!(!offer.accepts(&picture));
    }
}
