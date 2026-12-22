//! Real offscreen qualification samples shared by Linux and FreeBSD encoders.
#![allow(unsafe_code)]

use rustix::io::{FdFlags, fcntl_setfd};
#[cfg(target_os = "linux")]
use rustix::ioctl::{Updater, ioctl, opcode};
#[cfg(target_os = "freebsd")]
use std::os::fd::AsRawFd;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::Path;
use vibeshine_sdk::encoder::{
    BitDepth, ColorInfo, ColorSpace, EncoderError, EncoderErrorKind, EncoderResult,
};
use vibeshine_sdk::stream::dmabuf::{DmaBufFrame, DmaBufPlane, FrameColor};

pub(crate) mod gbm;

pub(crate) struct Surface {
    pub(crate) dma_buf: OwnedFd,
    pub(crate) fourcc: u32,
    pub(crate) pitch: u32,
    pub(crate) offset: u32,
    pub(crate) modifier: u64,
}

pub(crate) struct ProbeImage {
    width: u32,
    height: u32,
    color: FrameColor,
    surface: Surface,
    acquire_fence: OwnedFd,
}

impl ProbeImage {
    pub(crate) fn new(
        render_node: &Path,
        width: u32,
        height: u32,
        color: ColorInfo,
        depth: BitDepth,
    ) -> EncoderResult<Self> {
        check_extent(width, height)?;
        if cfg!(target_os = "freebsd")
            && ((depth == BitDepth::Ten) != (color.space == ColorSpace::Bt2020Pq))
        {
            return Err(inconclusive(
                "FreeBSD DMA-BUF qualification needs packed 8-bit SDR or 10-bit BT.2020 PQ input.",
            ));
        }
        let sample = if depth == BitDepth::Ten {
            0xd004_0100
        } else {
            0xff40_4040
        };
        let surface = gbm::allocate(render_node, width, height, depth, |_| sample)?;
        Self::from_surface(width, height, color, surface)
    }

    pub(crate) fn from_surface(
        width: u32,
        height: u32,
        color: ColorInfo,
        surface: Surface,
    ) -> EncoderResult<Self> {
        let acquire_fence = export_fence(&surface.dma_buf)?;
        fcntl_setfd(&surface.dma_buf, FdFlags::CLOEXEC).map_err(|_| {
            inconclusive("The encoder could not secure the qualification DMA-BUF descriptor")
        })?;
        let color = if color.space == ColorSpace::Bt2020Pq {
            FrameColor::Bt2020Pq([0; 32])
        } else {
            FrameColor::Srgb
        };
        Ok(Self {
            width,
            height,
            color,
            surface,
            acquire_fence,
        })
    }

    pub(crate) fn frame(&self, sequence: u64, timestamp_ns: u64) -> EncoderResult<DmaBufFrame> {
        let duplicate = |fd: &OwnedFd| {
            fd.try_clone().map_err(|_| {
                inconclusive(
                    "The encoder could not retain the qualification DMA-BUF and acquire fence",
                )
            })
        };
        Ok(DmaBufFrame {
            width: self.width,
            height: self.height,
            fourcc: self.surface.fourcc,
            modifier: self.surface.modifier,
            sequence,
            timestamp_ns,
            color: self.color,
            gamma_lut: None,
            planes: vec![DmaBufPlane {
                dma_buf: duplicate(&self.surface.dma_buf)?,
                acquire_fence: Some(duplicate(&self.acquire_fence)?),
                pitch: self.surface.pitch,
                offset: self.surface.offset,
            }],
        })
    }
}

pub(crate) fn check_extent(width: u32, height: u32) -> EncoderResult<()> {
    if (1..=8192).contains(&width) && (1..=8192).contains(&height) {
        Ok(())
    } else {
        Err(inconclusive(
            "The offscreen DMA-BUF qualification extent is outside the allocation limits.",
        ))
    }
}

#[cfg(target_os = "linux")]
fn export_fence(dma_buf: &OwnedFd) -> EncoderResult<OwnedFd> {
    #[repr(C)]
    struct ExportFence {
        flags: u32,
        fd: i32,
    }
    const EXPORT_SYNC_FILE: rustix::ioctl::Opcode = opcode::read_write::<ExportFence>(b'b', 2);
    let mut exported = ExportFence { flags: 1, fd: -1 }; // DMA_BUF_SYNC_READ
    // SAFETY: The kernel writes the new acquire sync-file into this ABI value.
    unsafe { ioctl(dma_buf, Updater::<EXPORT_SYNC_FILE, _>::new(&mut exported)) }.map_err(
        |_| inconclusive("The qualification DMA-BUF could not export an acquire fence."),
    )?;
    if exported.fd < 0 {
        return Err(inconclusive(
            "The qualification DMA-BUF did not return an acquire fence.",
        ));
    }
    // SAFETY: The ioctl transferred ownership of this new descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(exported.fd) })
}

#[cfg(target_os = "freebsd")]
fn export_fence(dma_buf: &OwnedFd) -> EncoderResult<OwnedFd> {
    unsafe extern "C" {
        fn vibe_freebsd_export_acquire_fence(dma_buf: i32) -> i32;
    }
    // SAFETY: The bridge exports a sync-file through the native DMA-BUF ABI.
    let fd = unsafe { vibe_freebsd_export_acquire_fence(dma_buf.as_raw_fd()) };
    if fd < 0 {
        return Err(inconclusive(
            "The qualification DMA-BUF could not export an acquire fence.",
        ));
    }
    // SAFETY: The bridge returns a new owned file descriptor on success.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub(crate) fn inconclusive(reason: &str) -> EncoderError {
    EncoderError::new(EncoderErrorKind::Interrupted, reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_primary_node_cannot_qualify_a_dmabuf_input() {
        let error = ProbeImage::new(
            Path::new("/dev/dri/card0"),
            64,
            64,
            ColorInfo::default(),
            BitDepth::Eight,
        )
        .err()
        .expect("a primary node must be refused before opening the device");
        assert_eq!(error.kind(), EncoderErrorKind::Interrupted);
        assert!(error.reason().contains("requires a DRM render node"));
    }
}
