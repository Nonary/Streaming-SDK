//! Native DMA-BUF frames for providers and hooks on Linux and FreeBSD.

use std::{fmt, os::fd::OwnedFd, sync::Arc};

/// Bound the transfer size for a single immutable DRM gamma table.
pub const MAX_GAMMA_LUT_ENTRIES: usize = 16_384;

/// Identity of the CRTC's immutable DRM `GAMMA_LUT` property blob.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GammaLutSource {
    pub drm_card: u32,
    pub crtc_id: u32,
    pub blob_id: u32,
}

/// Per-presentation RGB16 calibration. Cloning shares the immutable entries.
#[derive(Clone, Eq, PartialEq)]
pub struct GammaLut {
    source: GammaLutSource,
    entries: Arc<[[u16; 3]]>,
}

impl GammaLut {
    /// Private frame-sidecar bound, including the DRM source identity.
    #[doc(hidden)]
    pub const MAX_WIRE_BYTES: usize = 12 + MAX_GAMMA_LUT_ENTRIES * 6;

    pub fn new(source: GammaLutSource, entries: Vec<[u16; 3]>) -> Option<Self> {
        (source.crtc_id != 0
            && source.blob_id != 0
            && (2..=MAX_GAMMA_LUT_ENTRIES).contains(&entries.len()))
        .then(|| Self {
            source,
            entries: entries.into(),
        })
    }

    pub fn source(&self) -> GammaLutSource {
        self.source
    }

    pub fn entries(&self) -> &[[u16; 3]] {
        &self.entries
    }

    /// Apply the LUT independently to normalized RGB16 values with linear
    /// interpolation. The two endpoints are sampled exactly.
    pub fn sample(&self, rgb: [u16; 3]) -> [u16; 3] {
        std::array::from_fn(|channel| {
            let full = u32::from(u16::MAX);
            let last = self.entries.len() - 1;
            let position = u32::from(rgb[channel]) * last as u32;
            let lower = (position / full) as usize;
            let upper = (lower + 1).min(last);
            let fraction = position % full;
            let low = u32::from(self.entries[lower][channel]);
            let high = u32::from(self.entries[upper][channel]);
            ((low * (full - fraction) + high * fraction + full / 2) / full) as u16
        })
    }

    #[doc(hidden)]
    pub fn to_le_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(12 + self.entries.len() * 6);
        bytes.extend_from_slice(&self.source.drm_card.to_le_bytes());
        bytes.extend_from_slice(&self.source.crtc_id.to_le_bytes());
        bytes.extend_from_slice(&self.source.blob_id.to_le_bytes());
        for rgb in self.entries.iter() {
            for value in rgb {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        bytes
    }

    #[doc(hidden)]
    pub fn from_le_bytes(bytes: &[u8]) -> Option<Self> {
        if !(24..=Self::MAX_WIRE_BYTES).contains(&bytes.len()) || !bytes.len().is_multiple_of(6) {
            return None;
        }
        let source = GammaLutSource {
            drm_card: u32::from_le_bytes(bytes[0..4].try_into().ok()?),
            crtc_id: u32::from_le_bytes(bytes[4..8].try_into().ok()?),
            blob_id: u32::from_le_bytes(bytes[8..12].try_into().ok()?),
        };
        let entries = bytes[12..]
            .as_chunks::<6>()
            .0
            .iter()
            .map(|entry| {
                [
                    u16::from_le_bytes([entry[0], entry[1]]),
                    u16::from_le_bytes([entry[2], entry[3]]),
                    u16::from_le_bytes([entry[4], entry[5]]),
                ]
            })
            .collect();
        Self::new(source, entries)
    }
}

impl fmt::Debug for GammaLut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GammaLut")
            .field("source", &self.source)
            .field("entry_count", &self.entries.len())
            .finish()
    }
}

/// Color interpretation reported by the source for this frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameColor {
    Unknown,
    Srgb,
    /// BT.2020 RGB with PQ transfer and DRM `hdr_output_metadata`
    /// bytes in native byte order, including padding.
    Bt2020Pq([u8; 32]),
}

/// One plane in DRM fourcc plane order.
#[derive(Debug)]
pub struct DmaBufPlane {
    /// Owned descriptor suitable for import on a compatible device. The
    /// producer can restrict this descriptor to device import and read access.
    pub dma_buf: OwnedFd,
    /// Owned native sync-file descriptor. If present, wait for successful
    /// completion before accessing the plane's contents.
    ///
    /// Direct VA-API and Vulkan import on FreeBSD require a supplied sync-file. The
    /// encoder checks its type and completion status before reading.
    pub acquire_fence: Option<OwnedFd>,
    /// Bytes between rows according to the buffer's DRM modifier.
    pub pitch: u32,
    /// Byte offset of the plane in its DMA-BUF.
    pub offset: u32,
}

/// An owned native frame for sharing between a source and an encoder.
///
/// Preserve the fourcc, modifier, and all plane layout information when
/// importing. A frame's storage must remain valid until the consumer finishes
/// reading. Retain the frame or an equivalent importer reference until any
/// asynchronous GPU work completes, then release it promptly. An importer
/// may retain a producer lease even after its original descriptor is closed.
#[derive(Debug)]
pub struct DmaBufFrame {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    /// Opaque DRM format modifier. An implicit layout is not necessarily linear.
    pub modifier: u64,
    /// Producer-defined sequence within this capture source.
    pub sequence: u64,
    /// Completed presentation timestamp in nanoseconds on CLOCK_MONOTONIC.
    pub timestamp_ns: u64,
    pub color: FrameColor,
    /// Optional CRTC calibration verified for this presentation. Apply to
    /// the captured RGB values before color-space conversion.
    pub gamma_lut: Option<GammaLut>,
    pub planes: Vec<DmaBufPlane>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: GammaLutSource = GammaLutSource {
        drm_card: 2,
        crtc_id: 19,
        blob_id: 47,
    };

    #[test]
    fn gamma_lut_samples_endpoints_and_interpolates_each_channel() {
        let lut = GammaLut::new(SOURCE, vec![[0, 65_535, 8], [65_535, 0, 40]]).unwrap();
        assert_eq!(lut.sample([0; 3]), [0, 65_535, 8]);
        assert_eq!(lut.sample([65_535; 3]), [65_535, 0, 40]);
        assert_eq!(lut.sample([32_768; 3]), [32_768, 32_767, 24]);
        assert_eq!(lut.source(), SOURCE);
        assert!(std::ptr::eq(lut.entries(), lut.clone().entries()));
    }

    #[test]
    fn gamma_lut_wire_format_keeps_source_identity_and_bounds_payload() {
        let lut = GammaLut::new(SOURCE, vec![[42, 32, 1]; MAX_GAMMA_LUT_ENTRIES]).unwrap();
        let wire = lut.to_le_bytes();
        assert_eq!(wire.len(), GammaLut::MAX_WIRE_BYTES);
        assert_eq!(GammaLut::from_le_bytes(&wire).unwrap(), lut);
        assert!(GammaLut::from_le_bytes(&wire[..wire.len() - 1]).is_none());
        assert!(GammaLut::from_le_bytes(&vec![0; wire.len() + 6]).is_none());
        assert!(
            GammaLut::new(
                GammaLutSource {
                    blob_id: 0,
                    ..SOURCE
                },
                vec![[0; 3]; 2]
            )
            .is_none()
        );
    }
}
