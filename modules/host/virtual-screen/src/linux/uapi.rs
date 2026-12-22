//! The read-only KMS queries and the fixed-width Vibeshine DRM capture ABI.
//! The only unsafe operations are typed kernel calls and adoption of the
//! descriptors installed for the caller on a successful frame export.
#![allow(unsafe_code)]

use super::{context, invalid_data, source_context};
use crate::{FrameColor, FramePlane, VirtualFrame};
use rustix::io::Errno;
use rustix::ioctl::{NoArg, Updater, ioctl, opcode};
use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr::null_mut;

const DRM: u8 = b'd';
const MAX_PLANES: usize = 4;
pub(super) const DRM_MODE_CONNECTOR_VIRTUAL: u32 = 15;
pub(super) const DRM_MODE_CONNECTED: u32 = 1;

const PRESENT_ABI_VERSION: u32 = 1;
const PRESENT_CHANGED: u32 = 1;
const PRESENT_TIMEOUT: u32 = 2;
const PRESENT_PENDING: u32 = 4;

const FRAME_NATIVE_ABI_VERSION: u32 = 1;
const FRAME_COLOR_ABI_VERSION: u32 = 2;
const FRAME_NEXT_ABI_VERSION: u32 = 3;
const FRAME_READY: u32 = 1;
const FRAME_EMPTY: u32 = 2;
const FRAME_LEASED: u32 = 4;
const FRAME_FULL_VIEWPORT: u32 = 8;
const FRAME_TIMEOUT: u32 = 16;
const FRAME_UNSUPPORTED_VIEWPORT: u32 = 32;

#[repr(C)]
struct DrmVersion {
    version_major: i32,
    version_minor: i32,
    version_patchlevel: i32,
    name_len: usize,
    name: *mut u8,
    date_len: usize,
    date: *mut u8,
    desc_len: usize,
    desc: *mut u8,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct Connector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    pub encoder_id: u32,
    pub connector_id: u32,
    pub connector_type: u32,
    pub connector_type_id: u32,
    pub connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct Encoder {
    encoder_id: u32,
    encoder_type: u32,
    pub crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct ModeInfo {
    clock: u32,
    pub hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    pub vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    mode_type: u32,
    name: [u8; 32],
}

#[repr(C)]
#[derive(Default)]
pub(super) struct Crtc {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    pub fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    pub mode_valid: u32,
    pub mode: ModeInfo,
}

/// `struct vibeshine_drm_wait_present` from vibeshine_drm_uapi.h.
#[repr(C)]
#[derive(Default)]
struct WaitPresent {
    abi_version: u32,
    crtc_id: u32,
    sequence: u64,
    timestamp_ns: u64,
    timeout_ms: u32,
    flags: u32,
    reserved: [u64; 2],
}

/// `struct vibeshine_drm_frame` as used by GET_FRAME_COLOR in the same header.
#[repr(C)]
#[derive(Default)]
struct FrameRecord {
    abi_version: u32,
    crtc_id: u32,
    sequence: u64,
    timestamp_ns: u64,
    flags: u32,
    width: u32,
    height: u32,
    fourcc: u32,
    modifier: u64,
    plane_count: u32,
    dma_buf_fds: [i32; MAX_PLANES],
    pitches: [u32; MAX_PLANES],
    offsets: [u32; MAX_PLANES],
    sync_file_fds: [i32; MAX_PLANES],
    color: u32,
    hdr_metadata: [u64; 4],
}

/// `struct vibeshine_drm_wait_frame` from vibeshine_drm_uapi.h.
#[repr(C)]
struct WaitFrame {
    frame: FrameRecord,
    after_sequence: u64,
    timeout_ms: u32,
    connector_id: u32,
}

/// Exact frame-bound CRTC calibration queried through the frame's lease fd.
#[repr(C)]
struct FrameGamma {
    abi_version: u32,
    crtc_id: u32,
    sequence: u64,
    entries_ptr: u64,
    capacity: u32,
    count: u32,
    blob_id: u32,
    frame_fd: i32,
}

const _: () = {
    assert!(size_of::<Connector>() == 80);
    assert!(size_of::<Encoder>() == 20);
    assert!(size_of::<ModeInfo>() == 68);
    assert!(size_of::<Crtc>() == 104);
    assert!(size_of::<WaitPresent>() == 48);
    assert!(size_of::<FrameRecord>() == 152);
    assert!(size_of::<WaitFrame>() == 168);
    assert!(size_of::<FrameGamma>() == 40);
};

const DRM_VERSION: rustix::ioctl::Opcode = opcode::read_write::<DrmVersion>(DRM, 0x00);
const DRM_AUTH_MAGIC: rustix::ioctl::Opcode = opcode::write::<u32>(DRM, 0x11);
const DRM_DROP_MASTER: rustix::ioctl::Opcode = opcode::none(DRM, 0x1F);
const DRM_GETCRTC: rustix::ioctl::Opcode = opcode::read_write::<Crtc>(DRM, 0xA1);
const DRM_GETENCODER: rustix::ioctl::Opcode = opcode::read_write::<Encoder>(DRM, 0xA6);
const DRM_GETCONNECTOR: rustix::ioctl::Opcode = opcode::read_write::<Connector>(DRM, 0xA7);
const VKMS_WAIT_PRESENT: rustix::ioctl::Opcode = opcode::read_write::<WaitPresent>(DRM, 0x40);
const VKMS_GET_FRAME: rustix::ioctl::Opcode = opcode::read_write::<FrameRecord>(DRM, 0x41);
const VKMS_GET_FRAME_COLOR: rustix::ioctl::Opcode = opcode::read_write::<FrameRecord>(DRM, 0x44);
const VKMS_NEXT_FRAME: rustix::ioctl::Opcode = opcode::read_write::<WaitFrame>(DRM, 0x45);
const VKMS_FRAME_GAMMA: rustix::ioctl::Opcode = opcode::read_write::<FrameGamma>(DRM, 0x46);

pub(super) fn frame_gamma(
    device: &OwnedFd,
    crtc_id: u32,
    frame: &VirtualFrame,
    entries: &mut [[u16; 4]],
) -> io::Result<Option<(u32, usize)>> {
    let plane = frame
        .planes
        .first()
        .ok_or_else(|| invalid_data("missing frame lease"))?;
    let mut request = FrameGamma {
        abi_version: 1,
        crtc_id,
        sequence: frame.sequence,
        entries_ptr: entries.as_mut_ptr() as u64,
        capacity: entries.len() as u32,
        count: 0,
        blob_id: 0,
        frame_fd: plane.dma_buf.as_raw_fd(),
    };
    // SAFETY: the fixed-width ABI accepts one FrameGamma. Its pointer has
    // capacity entries of native drm_color_lut and the live lease remains
    // owned by frame for the whole read-only query.
    unsafe { ioctl(device, Updater::<VKMS_FRAME_GAMMA, _>::new(&mut request)) }?;
    let count = request.count as usize;
    if request.abi_version != 1
        || request.crtc_id != crtc_id
        || request.sequence != frame.sequence
        || request.entries_ptr != entries.as_mut_ptr() as u64
        || request.capacity as usize != entries.len()
        || request.frame_fd != plane.dma_buf.as_raw_fd()
        || !(count == 0 && request.blob_id == 0
            || (2..=entries.len()).contains(&count) && request.blob_id != 0)
    {
        return Err(invalid_data(
            "invalid frame calibration reply from Vibeshine DRM",
        ));
    }
    Ok((count != 0).then_some((request.blob_id, count)))
}

pub(super) struct Driver {
    pub name: Vec<u8>,
    pub version: (i32, i32),
}

pub(super) fn driver(device: &OwnedFd) -> io::Result<Driver> {
    let mut name = [0; 32];
    let mut version = DrmVersion {
        version_major: 0,
        version_minor: 0,
        version_patchlevel: 0,
        name_len: name.len(),
        name: name.as_mut_ptr(),
        date_len: 0,
        date: null_mut(),
        desc_len: 0,
        desc: null_mut(),
    };
    // SAFETY: VERSION accepts a DrmVersion. Only name has a nonzero
    // length, and its buffer remains writable for the whole call.
    unsafe { ioctl(device, Updater::<DRM_VERSION, _>::new(&mut version)) }
        .map_err(|error| context("reading the DRM driver name", error.into()))?;
    if version.name_len > name.len() {
        return Err(invalid_data("unexpected DRM driver name length"));
    }
    Ok(Driver {
        name: name[..version.name_len].to_vec(),
        version: (version.version_major, version.version_minor),
    })
}

pub(super) fn release_unintended_master(device: &OwnedFd) -> io::Result<()> {
    // The first opener of an ownerless primary node can become DRM master.
    // AUTH_MAGIC(0) is a master-only membership probe; zero is never issued.
    let mut invalid_magic = 0_u32;
    // SAFETY: AUTH_MAGIC accepts one drm_auth, which contains one u32.
    let probe = unsafe {
        ioctl(
            device,
            Updater::<DRM_AUTH_MAGIC, _>::new(&mut invalid_magic),
        )
    };
    if probe == Err(Errno::ACCESS) {
        return Ok(());
    }
    // SAFETY: DROP_MASTER has no input record and affects only this file.
    match unsafe { ioctl(device, NoArg::<DRM_DROP_MASTER>::new()) } {
        Ok(()) | Err(Errno::INVAL) => Ok(()),
        Err(error) => Err(context("releasing DRM master", error.into())),
    }
}

pub(super) fn connector(device: &OwnedFd, id: u32) -> io::Result<Connector> {
    // Supplying space for one mode also avoids a forced probe if DRM
    // master status changes. The driver reports its cached connection.
    let mut mode = ModeInfo::default();
    let mut connector = Connector {
        connector_id: id,
        count_modes: 1,
        modes_ptr: (&mut mode as *mut ModeInfo) as u64,
        ..Connector::default()
    };
    // SAFETY: GETCONNECTOR takes Connector and can write at most one
    // mode to `mode`. All other array pointers and counts are zero.
    unsafe { ioctl(device, Updater::<DRM_GETCONNECTOR, _>::new(&mut connector)) }
        .map_err(|error| source_context("querying the selected KMS connector", error.into()))?;
    Ok(connector)
}

pub(super) fn encoder(device: &OwnedFd, id: u32) -> io::Result<Encoder> {
    let mut encoder = Encoder {
        encoder_id: id,
        ..Encoder::default()
    };
    // SAFETY: GETENCODER reads and writes one Encoder; it has no pointers.
    unsafe { ioctl(device, Updater::<DRM_GETENCODER, _>::new(&mut encoder)) }
        .map_err(|error| source_context("querying the selected KMS encoder", error.into()))?;
    if encoder.encoder_id != id {
        return Err(invalid_data("mismatched KMS encoder ID"));
    }
    Ok(encoder)
}

pub(super) fn crtc(device: &OwnedFd, id: u32) -> io::Result<Crtc> {
    let mut crtc = Crtc {
        crtc_id: id,
        ..Crtc::default()
    };
    // SAFETY: GETCRTC reads and writes one Crtc. The SETCRTC-specific
    // connector pointer/count are unused and zero.
    unsafe { ioctl(device, Updater::<DRM_GETCRTC, _>::new(&mut crtc)) }
        .map_err(|error| source_context("querying the selected KMS CRTC", error.into()))?;
    if crtc.crtc_id != id {
        return Err(invalid_data("mismatched KMS CRTC ID"));
    }
    Ok(crtc)
}

pub(super) struct Presentation {
    pub sequence: u64,
    pub pending: bool,
}

pub(super) fn presentation(
    device: &OwnedFd,
    crtc_id: u32,
    sequence: u64,
    timeout_ms: u32,
) -> io::Result<Presentation> {
    let mut wait = WaitPresent {
        abi_version: PRESENT_ABI_VERSION,
        crtc_id,
        sequence,
        timeout_ms,
        ..WaitPresent::default()
    };
    // SAFETY: WAIT_PRESENT updates this fixed-size record and waits for at
    // most timeout_ms for a newer completed presentation.
    unsafe { ioctl(device, Updater::<VKMS_WAIT_PRESENT, _>::new(&mut wait)) }?;
    let status = wait.flags & !PRESENT_PENDING;
    let expected = if wait.sequence == sequence {
        PRESENT_TIMEOUT
    } else {
        PRESENT_CHANGED
    };
    if wait.abi_version != PRESENT_ABI_VERSION
        || wait.crtc_id != crtc_id
        || wait.sequence < sequence
        || status != expected
        || wait.reserved != [0; 2]
        || wait.timeout_ms != timeout_ms
    {
        return Err(invalid_data(
            "invalid completed presentation from Vibeshine DRM",
        ));
    }
    Ok(Presentation {
        sequence: wait.sequence,
        pending: wait.flags & PRESENT_PENDING != 0,
    })
}

pub(super) fn export_frame(device: &OwnedFd, crtc_id: u32) -> io::Result<Option<VirtualFrame>> {
    let mut frame = FrameRecord {
        abi_version: FRAME_COLOR_ABI_VERSION,
        crtc_id,
        ..FrameRecord::default()
    };
    // SAFETY: GET_FRAME_COLOR updates this fixed-size record and installs
    // owned descriptors on success. On failure it installs none.
    unsafe { ioctl(device, Updater::<VKMS_GET_FRAME_COLOR, _>::new(&mut frame)) }?;
    match frame.into_reply(crtc_id, FRAME_COLOR_ABI_VERSION)? {
        FrameReply::Ready(frame) => Ok(Some(frame)),
        FrameReply::Empty(_) => Ok(None),
        _ => Err(invalid_data("invalid legacy export from Vibeshine DRM")),
    }
}

/// Acquire the original exporter identity in the trusted broker while the
/// wrapped framebuffer continues to pin this completed presentation.
pub(super) fn snapshot_source(
    device: &OwnedFd,
    crtc_id: u32,
    leased: &VirtualFrame,
) -> io::Result<Option<Vec<FramePlane>>> {
    let mut frame = FrameRecord {
        abi_version: FRAME_NATIVE_ABI_VERSION,
        crtc_id,
        ..FrameRecord::default()
    };
    // SAFETY: GET_FRAME takes the same fixed-size record as GET_FRAME_COLOR.
    // Every successful reply owns its installed descriptors, even if rejected.
    unsafe { ioctl(device, Updater::<VKMS_GET_FRAME, _>::new(&mut frame)) }?;
    frame.into_snapshot_source(crtc_id, leased)
}

#[derive(Debug)]
pub(super) enum FrameReply {
    Ready(VirtualFrame),
    Empty(u64),
    Timeout(u64),
    UnsupportedViewport,
}

pub(super) fn publication_baseline(
    device: &OwnedFd,
    crtc_id: u32,
    connector_id: u32,
) -> io::Result<u64> {
    // No sequence can exceed this value, so the probe cannot acquire a lease.
    match next_frame(device, crtc_id, connector_id, u64::MAX, 0)? {
        FrameReply::Timeout(sequence) => Ok(sequence),
        _ => Err(invalid_data("invalid frame baseline from Vibeshine DRM")),
    }
}

pub(super) fn next_frame(
    device: &OwnedFd,
    crtc_id: u32,
    connector_id: u32,
    after_sequence: u64,
    timeout_ms: u32,
) -> io::Result<FrameReply> {
    let mut wait = WaitFrame {
        frame: FrameRecord {
            abi_version: FRAME_NEXT_ABI_VERSION,
            crtc_id,
            ..FrameRecord::default()
        },
        after_sequence,
        timeout_ms,
        connector_id,
    };
    // SAFETY: NEXT_FRAME updates one fixed-size WaitFrame, with no pointers.
    // On success each returned descriptor is owned by this process. On error
    // the driver installs none.
    unsafe { ioctl(device, Updater::<VKMS_NEXT_FRAME, _>::new(&mut wait)) }?;
    wait.into_reply(crtc_id, connector_id, after_sequence, timeout_ms)
}

impl WaitFrame {
    fn into_reply(
        self,
        crtc_id: u32,
        connector_id: u32,
        after_sequence: u64,
        timeout_ms: u32,
    ) -> io::Result<FrameReply> {
        let sequence = self.frame.sequence;
        // Adopt descriptors even when the surrounding wait record is invalid.
        let reply = self.frame.into_reply(crtc_id, FRAME_NEXT_ABI_VERSION)?;
        let fresh = match reply {
            FrameReply::Timeout(_) => after_sequence == u64::MAX || sequence >= after_sequence,
            _ => sequence > after_sequence,
        };
        if self.after_sequence != after_sequence
            || self.timeout_ms != timeout_ms
            || self.connector_id != connector_id
            || !fresh
        {
            return Err(invalid_data("invalid frame wait reply from Vibeshine DRM"));
        }
        Ok(reply)
    }
}

impl FrameRecord {
    fn into_snapshot_source(
        self,
        crtc_id: u32,
        leased: &VirtualFrame,
    ) -> io::Result<Option<Vec<FramePlane>>> {
        let FrameReply::Ready(native) = self.into_reply(crtc_id, FRAME_NATIVE_ABI_VERSION)? else {
            return Ok(None);
        };
        if native.sequence != leased.sequence
            || native.timestamp_ns != leased.timestamp_ns
            || (native.width, native.height) != (leased.width, leased.height)
            || native.fourcc != leased.fourcc
            || native.modifier != leased.modifier
            || native.planes.len() != leased.planes.len()
            || native
                .planes
                .iter()
                .zip(&leased.planes)
                .any(|(src, guard)| (src.pitch, src.offset) != (guard.pitch, guard.offset))
        {
            return Ok(None);
        }
        Ok(Some(native.planes))
    }

    fn into_reply(self, crtc_id: u32, abi_version: u32) -> io::Result<FrameReply> {
        let mut used = [-1; MAX_PLANES * 2];
        let mut count = 0;
        let mut malformed = false;
        let mut adopt = |fd| {
            if fd == -1 {
                return None;
            }
            if fd < 0 || used[..count].contains(&fd) {
                malformed = true;
                return None;
            }
            used[count] = fd;
            count += 1;
            // SAFETY: on a successful export each distinct nonnegative
            // descriptor was installed for this process to own.
            Some(unsafe { OwnedFd::from_raw_fd(fd) })
        };
        let dma_bufs = self.dma_buf_fds.map(&mut adopt);
        let fences = self.sync_file_fds.map(&mut adopt);
        if malformed || self.abi_version != abi_version || self.crtc_id != crtc_id {
            return Err(invalid_data("invalid frame reply from Vibeshine DRM"));
        }
        let native = abi_version == FRAME_NATIVE_ABI_VERSION;
        let ready = FRAME_READY
            | match abi_version {
                FRAME_NATIVE_ABI_VERSION => 0,
                FRAME_NEXT_ABI_VERSION => FRAME_LEASED | FRAME_FULL_VIEWPORT,
                _ => FRAME_LEASED,
            };
        if self.flags != ready {
            return self.without_frame(count, abi_version);
        }
        if self.width == 0
            || self.height == 0
            || self.fourcc == 0
            || self.sequence == 0
            || self.timestamp_ns == 0
            || !(1..=MAX_PLANES as u32).contains(&self.plane_count)
        {
            return Err(invalid_data("invalid framebuffer geometry or flags"));
        }
        let color = match self.color {
            0 if self.hdr_metadata == [0; 4] => FrameColor::Unknown,
            1 if !native && self.hdr_metadata == [0; 4] => FrameColor::Srgb,
            2 if !native => {
                let mut metadata = [0; 32];
                let (words, _) = metadata.as_chunks_mut::<8>();
                for (destination, word) in words.iter_mut().zip(self.hdr_metadata) {
                    *destination = word.to_ne_bytes();
                }
                FrameColor::Bt2020Pq(metadata)
            }
            _ => return Err(invalid_data("invalid color metadata from Vibeshine DRM")),
        };
        let mut planes = Vec::with_capacity(self.plane_count as usize);
        for (index, (dma_buf, acquire_fence)) in dma_bufs.into_iter().zip(fences).enumerate() {
            let pitch = self.pitches[index];
            let offset = self.offsets[index];
            if index < self.plane_count as usize {
                let dma_buf =
                    dma_buf.ok_or_else(|| invalid_data("missing leased DMA-BUF plane"))?;
                if pitch == 0 {
                    return Err(invalid_data("zero pitch for a leased DMA-BUF plane"));
                }
                planes.push(FramePlane {
                    dma_buf,
                    acquire_fence,
                    pitch,
                    offset,
                });
            } else if dma_buf.is_some() || acquire_fence.is_some() || pitch != 0 || offset != 0 {
                return Err(invalid_data(
                    "unexpected metadata on an unused DMA-BUF plane",
                ));
            }
        }
        Ok(FrameReply::Ready(VirtualFrame {
            width: self.width,
            height: self.height,
            fourcc: self.fourcc,
            modifier: self.modifier,
            sequence: self.sequence,
            timestamp_ns: self.timestamp_ns,
            color,
            gamma_lut: None,
            planes,
        }))
    }

    fn without_frame(&self, count: usize, abi_version: u32) -> io::Result<FrameReply> {
        let empty = count == 0 && self.plane_count == 0;
        if abi_version == FRAME_COLOR_ABI_VERSION && empty && self.flags == FRAME_EMPTY {
            return Ok(FrameReply::Empty(self.sequence));
        }
        if !empty
            || self.width != 0
            || self.height != 0
            || self.fourcc != 0
            || self.modifier != 0
            || self.pitches != [0; MAX_PLANES]
            || self.offsets != [0; MAX_PLANES]
            || self.color != 0
            || self.hdr_metadata != [0; 4]
            || ((self.sequence == 0) != (self.timestamp_ns == 0))
        {
            return Err(invalid_data("invalid leased framebuffer geometry or flags"));
        }
        match self.flags {
            FRAME_EMPTY => Ok(FrameReply::Empty(self.sequence)),
            FRAME_TIMEOUT if abi_version == FRAME_NEXT_ABI_VERSION => {
                Ok(FrameReply::Timeout(self.sequence))
            }
            FRAME_UNSUPPORTED_VIEWPORT if abi_version == FRAME_NEXT_ABI_VERSION => {
                Ok(FrameReply::UnsupportedViewport)
            }
            _ => Err(invalid_data("invalid frame status from Vibeshine DRM")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;

    fn ready(fd: i32) -> FrameRecord {
        FrameRecord {
            abi_version: FRAME_COLOR_ABI_VERSION,
            crtc_id: 43,
            sequence: 27,
            timestamp_ns: 1000,
            flags: FRAME_READY | FRAME_LEASED,
            width: 3840,
            height: 2160,
            fourcc: u32::from_le_bytes(*b"XR30"),
            modifier: 0x0300_0000_0000_0001,
            plane_count: 1,
            dma_buf_fds: [fd, -1, -1, -1],
            pitches: [15616, 0, 0, 0],
            offsets: [512, 0, 0, 0],
            sync_file_fds: [-1; 4],
            color: 2,
            hdr_metadata: [3, 19, 965, 312],
        }
    }

    fn native(fd: i32) -> FrameRecord {
        FrameRecord {
            abi_version: FRAME_NATIVE_ABI_VERSION,
            flags: FRAME_READY,
            color: 0,
            hdr_metadata: [0; 4],
            ..ready(fd)
        }
    }

    #[test]
    #[cfg(target_arch = "x86_64")]
    fn requests_match_the_kernel_headers() {
        assert_eq!(DRM_VERSION, 0xC040_6400);
        assert_eq!(DRM_AUTH_MAGIC, 0x4004_6411);
        assert_eq!(DRM_DROP_MASTER, 0x0000_641F);
        assert_eq!(DRM_GETCRTC, 0xC068_64A1);
        assert_eq!(DRM_GETENCODER, 0xC014_64A6);
        assert_eq!(DRM_GETCONNECTOR, 0xC050_64A7);
        assert_eq!(VKMS_WAIT_PRESENT, 0xC030_6440);
        assert_eq!(VKMS_GET_FRAME, 0xC098_6441);
        assert_eq!(VKMS_GET_FRAME_COLOR, 0xC098_6444);
        assert_eq!(VKMS_NEXT_FRAME, 0xC0A8_6445);
        assert_eq!(VKMS_FRAME_GAMMA, 0xC028_6446);
    }

    #[test]
    fn a_tiled_hdr_frame_preserves_layout_timing_color_and_the_lease() {
        let (lease, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let mut record = ready(lease.into_raw_fd());
        let (fence, mut fence_peer) = UnixStream::pair().unwrap();
        fence_peer.set_nonblocking(true).unwrap();
        record.sync_file_fds[0] = fence.into_raw_fd();
        let FrameReply::Ready(frame) = record.into_reply(43, FRAME_COLOR_ABI_VERSION).unwrap()
        else {
            panic!("expected a leased frame");
        };
        assert_eq!((frame.width, frame.height), (3840, 2160));
        assert_eq!(frame.fourcc, u32::from_le_bytes(*b"XR30"));
        assert_eq!(frame.modifier, 0x0300_0000_0000_0001);
        assert_eq!((frame.sequence, frame.timestamp_ns), (27, 1000));
        let FrameColor::Bt2020Pq(metadata) = frame.color else {
            panic!("expected PQ color");
        };
        assert_eq!(metadata[..8], 3_u64.to_ne_bytes());
        assert_eq!(metadata[16..24], 965_u64.to_ne_bytes());
        assert_eq!(
            (frame.planes[0].pitch, frame.planes[0].offset),
            (15616, 512)
        );
        assert!(frame.planes[0].acquire_fence.is_some());
        assert_eq!(
            peer.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(frame);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        assert_eq!(fence_peer.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn malformed_driver_replies_release_all_owned_descriptors() {
        for condition in 0..3 {
            let (lease, mut peer) = UnixStream::pair().unwrap();
            peer.set_nonblocking(true).unwrap();
            let raw = lease.into_raw_fd();
            let mut record = ready(raw);
            match condition {
                0 => record.crtc_id = 44,
                1 => record.flags = FRAME_READY,
                _ => record.sync_file_fds[0] = raw,
            }
            assert_eq!(
                record
                    .into_reply(43, FRAME_COLOR_ABI_VERSION)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        }
    }

    #[test]
    fn paired_native_planes_keep_their_fences_and_leave_the_color_on_the_lease() {
        let (guard, mut guard_peer) = UnixStream::pair().unwrap();
        let (source, mut source_peer) = UnixStream::pair().unwrap();
        let (fence, mut fence_peer) = UnixStream::pair().unwrap();
        guard_peer.set_nonblocking(true).unwrap();
        let FrameReply::Ready(leased) = ready(guard.into_raw_fd())
            .into_reply(43, FRAME_COLOR_ABI_VERSION)
            .unwrap()
        else {
            panic!("expected a leased frame");
        };
        let mut record = native(source.into_raw_fd());
        record.sync_file_fds[0] = fence.into_raw_fd();
        let planes = record.into_snapshot_source(43, &leased).unwrap().unwrap();
        assert_eq!((planes[0].pitch, planes[0].offset), (15616, 512));
        assert!(planes[0].acquire_fence.is_some());
        assert!(matches!(leased.color, FrameColor::Bt2020Pq(_)));
        drop(planes);
        assert_eq!(source_peer.read(&mut [0]).unwrap(), 0);
        assert_eq!(fence_peer.read(&mut [0]).unwrap(), 0);
        assert_eq!(
            guard_peer.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(leased);
        assert_eq!(guard_peer.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn competing_native_presentation_or_invalid_reply_releases_its_descriptors() {
        let (guard, _peer) = UnixStream::pair().unwrap();
        let FrameReply::Ready(leased) = ready(guard.into_raw_fd())
            .into_reply(43, FRAME_COLOR_ABI_VERSION)
            .unwrap()
        else {
            panic!("expected a leased frame");
        };
        for condition in 0..11 {
            let (source, mut peer) = UnixStream::pair().unwrap();
            peer.set_nonblocking(true).unwrap();
            let mut record = native(source.into_raw_fd());
            match condition {
                0 => record.sequence += 1,
                1 => record.timestamp_ns += 1,
                2 => record.width += 1,
                3 => record.height += 1,
                4 => record.fourcc = u32::from_le_bytes(*b"AR30"),
                5 => record.modifier += 1,
                6 => record.pitches[0] += 1,
                7 => record.offsets[0] += 1,
                8 => record.color = 1,
                9 => record.flags |= FRAME_LEASED,
                _ => record.crtc_id += 1,
            }
            let paired = record.into_snapshot_source(43, &leased);
            if condition < 8 {
                assert!(paired.unwrap().is_none());
            } else {
                assert_eq!(paired.unwrap_err().kind(), io::ErrorKind::InvalidData);
            }
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        }
    }

    #[test]
    fn a_completed_blank_scanout_does_not_export_a_frame() {
        let blank = FrameRecord {
            abi_version: FRAME_COLOR_ABI_VERSION,
            crtc_id: 43,
            flags: FRAME_EMPTY,
            dma_buf_fds: [-1; 4],
            sync_file_fds: [-1; 4],
            ..FrameRecord::default()
        };
        assert!(matches!(
            blank.into_reply(43, FRAME_COLOR_ABI_VERSION).unwrap(),
            FrameReply::Empty(0)
        ));
    }

    #[test]
    fn next_frame_requires_fresh_sequence_and_full_viewport_and_drops_invalid_leases() {
        for (after_sequence, full_viewport, connector_id) in [
            (27, true, 17),
            (26, false, 17),
            (26, true, 18),
            (26, true, 17),
        ] {
            let (lease, mut peer) = UnixStream::pair().unwrap();
            peer.set_nonblocking(true).unwrap();
            let mut record = ready(lease.into_raw_fd());
            record.abi_version = FRAME_NEXT_ABI_VERSION;
            if full_viewport {
                record.flags |= FRAME_FULL_VIEWPORT;
            }
            let wait = WaitFrame {
                frame: record,
                after_sequence,
                timeout_ms: 24,
                connector_id,
            };
            let reply = wait.into_reply(43, 17, after_sequence, 24);
            if after_sequence == 26 && full_viewport && connector_id == 17 {
                assert!(
                    matches!(reply.as_ref().unwrap(), FrameReply::Ready(frame) if frame.sequence == 27)
                );
                assert_eq!(
                    peer.read(&mut [0]).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
                drop(reply);
            } else {
                assert_eq!(reply.unwrap_err().kind(), io::ErrorKind::InvalidData);
            }
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        }
    }

    #[test]
    fn next_frame_distinguishes_blank_unsafe_and_timed_out_presentations() {
        let record = |flags| FrameRecord {
            abi_version: FRAME_NEXT_ABI_VERSION,
            crtc_id: 43,
            sequence: 9,
            timestamp_ns: 1000,
            flags,
            dma_buf_fds: [-1; MAX_PLANES],
            sync_file_fds: [-1; MAX_PLANES],
            ..FrameRecord::default()
        };
        let wait = |flags, after_sequence, timeout_ms| WaitFrame {
            frame: record(flags),
            after_sequence,
            timeout_ms,
            connector_id: 17,
        };
        assert!(matches!(
            wait(FRAME_EMPTY, 8, 24).into_reply(43, 17, 8, 24).unwrap(),
            FrameReply::Empty(9)
        ));
        assert!(matches!(
            wait(FRAME_UNSUPPORTED_VIEWPORT, 8, 24)
                .into_reply(43, 17, 8, 24)
                .unwrap(),
            FrameReply::UnsupportedViewport
        ));
        assert!(matches!(
            wait(FRAME_TIMEOUT, u64::MAX, 0)
                .into_reply(43, 17, u64::MAX, 0)
                .unwrap(),
            FrameReply::Timeout(9)
        ));
        assert!(wait(FRAME_EMPTY, 9, 24).into_reply(43, 17, 9, 24).is_err());
    }
}
