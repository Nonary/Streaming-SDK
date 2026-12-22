use crate::{FrameColor, FramePlane, VirtualFrame, VirtualScreenSource};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, UCred, recvmsg, sendmsg,
};
use std::io::{self, ErrorKind, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use vibeshine_sdk::{
    logging::{FailureAction, Warning},
    outcome::{Decision, Disposition},
    stream::dmabuf::GammaLut,
};

pub(super) const READY: u8 = 1;
const OPEN: u8 = 2;
pub(super) const OPENED: u8 = 3;
pub(super) const CAPTURE: u8 = 4;
pub(super) const EMPTY: u8 = 5;
const FRAME: u8 = 6;
pub(super) const DENIED: u8 = 7;
pub(super) const FAILED: u8 = 8;
pub(super) const GRANT_DENIED: u8 = 9;
const OPEN_WITH_GAMMA: u8 = 10;
// Version 11 used warning packets on the capture socket. A different OPEN
// tag ensures older peers retry the gamma protocol instead of mixing formats.
const OPEN_WITH_DIAGNOSTICS: u8 = 13;
const OPEN_WITH_OUTCOMES: u8 = 14;
const OPEN_WITH_VERIFIED_GRANTS: u8 = 15;
pub(super) const WARNING: u8 = 12;
const WARNING_HEADER: usize = 19;
const MAX_DIAGNOSTIC_PACKET: usize = 1024;
const GAMMA_LENGTH_BYTES: usize = 4;
const PENDING: u8 = 0;
const FULFILLED: u8 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Version {
    Legacy,
    Gamma,
    Diagnostics,
    Outcomes,
    VerifiedGrants,
}

impl Version {
    pub(super) const PREFERRED: [Self; 5] = [
        Self::VerifiedGrants,
        Self::Outcomes,
        Self::Diagnostics,
        Self::Gamma,
        Self::Legacy,
    ];

    pub(super) fn transfers_gamma(self) -> bool {
        self != Self::Legacy
    }

    pub(super) fn transfers_diagnostics(self) -> bool {
        self == Self::Diagnostics || self.transfers_outcomes()
    }

    pub(super) fn transfers_outcomes(self) -> bool {
        matches!(self, Self::Outcomes | Self::VerifiedGrants)
    }

    fn open_tag(self) -> u8 {
        match self {
            Self::Legacy => OPEN,
            Self::Gamma => OPEN_WITH_GAMMA,
            Self::Diagnostics => OPEN_WITH_DIAGNOSTICS,
            Self::Outcomes => OPEN_WITH_OUTCOMES,
            Self::VerifiedGrants => OPEN_WITH_VERIFIED_GRANTS,
        }
    }
}

pub(super) fn send_failure(socket: BorrowedFd<'_>, error: &io::Error) -> io::Result<()> {
    send(
        socket,
        &[FAILED, failure_code(error)],
        &[],
        SendFlags::DONTWAIT,
    )
}

pub(super) fn send_grant_check_failure(socket: BorrowedFd<'_>) -> io::Result<()> {
    send(socket, &[FAILED, 7], &[], SendFlags::DONTWAIT)
}

pub(super) fn failure_code(error: &io::Error) -> u8 {
    match error.kind() {
        ErrorKind::NotConnected => 1,
        ErrorKind::Unsupported => 2,
        ErrorKind::PermissionDenied => 3,
        ErrorKind::NotFound => 4,
        ErrorKind::InvalidData | ErrorKind::InvalidInput => 5,
        ErrorKind::TimedOut | ErrorKind::WouldBlock => 6,
        _ => 0,
    }
}

// A snapshot timeout is not the lease-contention timeout represented by code
// 6. Use the existing generic failure so older clients can still decode it.
pub(super) fn send_snapshot_failure(
    socket: BorrowedFd<'_>,
    version: Version,
    decision: &Decision,
) -> io::Result<()> {
    let mut bytes = vec![FAILED, 0];
    if version.transfers_outcomes() {
        append_decision(&mut bytes, decision);
    }
    send(socket, &bytes, &[], SendFlags::DONTWAIT)
}

pub(super) fn failure(cause: u8) -> io::Error {
    let (kind, description) = match cause {
        0 => (ErrorKind::Other, "the DRM capture operation failed"),
        1 => (
            ErrorKind::NotConnected,
            "the selected virtual display has no active scanout",
        ),
        2 => (
            ErrorKind::Unsupported,
            "the DRM driver cannot capture this output's configuration",
        ),
        3 => (
            ErrorKind::PermissionDenied,
            "the capture broker could not access the virtual DRM device",
        ),
        4 => (
            ErrorKind::NotFound,
            "the managed virtual display pool or DRM device is unavailable",
        ),
        5 => (
            ErrorKind::InvalidData,
            "the virtual DRM device returned incompatible capture data",
        ),
        6 => (
            ErrorKind::TimedOut,
            "the managed virtual display is still busy",
        ),
        7 => (
            ErrorKind::Other,
            "the capture broker could not verify its socket grant",
        ),
        _ => return invalid(),
    };
    io::Error::new(kind, description)
}

const MAX_PLANES: usize = 4;
const MAX_FDS: usize = MAX_PLANES * 2;
const FRAME_HEADER: usize = 72;
const FRAME_PACKET: usize = FRAME_HEADER + MAX_PLANES * 8;
const ANY_CARD: u32 = u32::MAX;

pub(super) fn invalid() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        "invalid virtual capture broker packet",
    )
}

pub(super) struct Packet {
    bytes: Vec<u8>,
    len: usize,
    fds: Vec<OwnedFd>,
    credentials: Option<UCred>,
}

pub(super) fn open_result(
    socket: BorrowedFd<'_>,
    result: &[u8],
    diagnostics: Option<BorrowedFd<'_>>,
) -> io::Result<()> {
    if let Some(fd) = diagnostics {
        // SOCK_SEQPACKET delivers data and rights atomically. If the optional
        // descriptor cannot be transferred, retry the original result alone.
        if send(socket, result, &[fd], SendFlags::DONTWAIT).is_ok() {
            return Ok(());
        }
    }
    send(socket, result, &[], SendFlags::DONTWAIT)
}

impl Packet {
    pub(super) fn command(&self, credentials: Option<UCred>) -> io::Result<&[u8]> {
        if self.credentials != credentials || !self.fds.is_empty() {
            return Err(invalid());
        }
        Ok(&self.bytes[..self.len])
    }

    /// Only a negotiated open result can attach the optional broker-created
    /// diagnostics endpoint. Frames and all other commands keep their FD rules.
    pub(super) fn take_diagnostics(&mut self) -> io::Result<Option<OwnedFd>> {
        if self.fds.is_empty() {
            return Ok(None);
        }
        if self.credentials.is_some()
            || self.fds.len() != 1
            || !matches!(&self.bytes[..self.len], [OPENED] | [FAILED, _])
        {
            return Err(invalid());
        }
        let fd = self.fds.pop().expect("checked one diagnostic descriptor");
        // A bad optional endpoint cannot prevent use of the authoritative reply.
        Ok((rustix::net::sockopt::socket_type(&fd).ok()
            == Some(rustix::net::SocketType::SEQPACKET))
        .then_some(fd))
    }

    pub(super) fn warning(self) -> io::Result<Warning> {
        if self.credentials.is_some() || !self.fds.is_empty() {
            return Err(invalid());
        }
        decode_warning(&self.bytes[..self.len])
    }

    pub(super) fn source(&self, peer: UCred) -> io::Result<(VirtualScreenSource, Version)> {
        if self.command(Some(peer))?.len() != 9 {
            return Err(invalid());
        }
        let version = match self.bytes[0] {
            OPEN => Version::Legacy,
            OPEN_WITH_GAMMA => Version::Gamma,
            OPEN_WITH_DIAGNOSTICS => Version::Diagnostics,
            OPEN_WITH_OUTCOMES => Version::Outcomes,
            OPEN_WITH_VERIFIED_GRANTS => Version::VerifiedGrants,
            _ => return Err(invalid()),
        };
        let card = self.u32(1);
        let connector = self.u32(5);
        if connector == 0 || connector > i32::MAX as u32 {
            return Err(invalid());
        }
        Ok((
            VirtualScreenSource {
                card: (card != ANY_CARD).then_some(card),
                connector,
            },
            version,
        ))
    }

    pub(super) fn is_frame(&self) -> bool {
        self.bytes[0] == FRAME
    }

    pub(super) fn frame(
        mut self,
        version: Version,
    ) -> io::Result<(VirtualFrame, Option<Decision>)> {
        if self.credentials.is_some() || !self.is_frame() || self.len < FRAME_HEADER {
            return Err(invalid());
        }
        let count = usize::from(self.bytes[1]);
        let fences = self.bytes[2];
        let width = self.u32(4);
        let height = self.u32(8);
        let frame_len = FRAME_HEADER + count * 8;
        if !(1..=MAX_PLANES).contains(&count)
            || fences >> count != 0
            || self.len < frame_len
            || self.fds.len() != count + fences.count_ones() as usize
            || width == 0
            || height == 0
        {
            return Err(invalid());
        }
        let (gamma, decision) = frame_sidecars(&self.bytes[frame_len..self.len], version)?;
        let gamma_lut = match gamma {
            [] => None,
            bytes if version.transfers_gamma() => {
                Some(GammaLut::from_le_bytes(bytes).ok_or_else(invalid)?)
            }
            _ => return Err(invalid()),
        };
        let color = match self.bytes[3] {
            0 => FrameColor::Unknown,
            1 => FrameColor::Srgb,
            2 => FrameColor::Bt2020Pq(self.bytes[40..FRAME_HEADER].try_into().unwrap()),
            _ => return Err(invalid()),
        };
        let mut fds = std::mem::take(&mut self.fds).into_iter();
        let mut planes = Vec::with_capacity(count);
        for index in 0..count {
            let pitch = self.u32(FRAME_HEADER + index * 8);
            if pitch == 0 {
                return Err(invalid());
            }
            planes.push(FramePlane {
                dma_buf: fds.next().ok_or_else(invalid)?,
                acquire_fence: (fences & (1 << index) != 0).then(|| fds.next()).flatten(),
                pitch,
                offset: self.u32(FRAME_HEADER + index * 8 + 4),
            });
        }
        let frame = VirtualFrame {
            width,
            height,
            fourcc: self.u32(12),
            modifier: self.u64(16),
            sequence: self.u64(24),
            timestamp_ns: self.u64(32),
            color,
            gamma_lut,
            planes,
        };
        Ok((frame, decision))
    }

    fn u32(&self, index: usize) -> u32 {
        u32::from_le_bytes(self.bytes[index..index + 4].try_into().unwrap())
    }

    fn u64(&self, index: usize) -> u64 {
        u64::from_le_bytes(self.bytes[index..index + 8].try_into().unwrap())
    }
}

fn frame_sidecars(bytes: &[u8], version: Version) -> io::Result<(&[u8], Option<Decision>)> {
    if !version.transfers_outcomes() {
        return Ok((bytes, None));
    }
    let (length, data) = bytes
        .split_first_chunk::<GAMMA_LENGTH_BYTES>()
        .ok_or_else(invalid)?;
    let gamma_size = u32::from_le_bytes(*length) as usize;
    if gamma_size > GammaLut::MAX_WIRE_BYTES {
        return Err(invalid());
    }
    let (gamma, outcome) = data.split_at_checked(gamma_size).ok_or_else(invalid)?;
    Ok((gamma, Some(decode_decision(outcome))))
}

pub(super) fn decode_decision(bytes: &[u8]) -> Decision {
    if bytes == [FULFILLED] {
        Decision::fulfilled()
    } else {
        // A malformed explanation leaves the independently framed result intact.
        decode_warning(bytes)
            .map(Decision::with_explanation)
            .unwrap_or_default()
    }
}

pub(super) fn recv(socket: BorrowedFd<'_>) -> io::Result<Packet> {
    recv_frame(socket, Version::Legacy)
}

pub(super) fn recv_frame(socket: BorrowedFd<'_>, version: Version) -> io::Result<Packet> {
    recv_packet(socket, version, RecvFlags::empty())
}

pub(super) fn recv_warning(socket: BorrowedFd<'_>) -> io::Result<Warning> {
    recv_packet(socket, Version::Legacy, RecvFlags::DONTWAIT)?.warning()
}

fn recv_packet(socket: BorrowedFd<'_>, version: Version, flags: RecvFlags) -> io::Result<Packet> {
    let limit = match version {
        Version::Legacy => MAX_DIAGNOSTIC_PACKET,
        Version::Gamma | Version::Diagnostics => FRAME_PACKET + GammaLut::MAX_WIRE_BYTES,
        Version::Outcomes | Version::VerifiedGrants => {
            FRAME_PACKET + GammaLut::MAX_WIRE_BYTES + GAMMA_LENGTH_BYTES + MAX_DIAGNOSTIC_PACKET
        }
    };
    let mut bytes = vec![0; limit];
    let mut space =
        [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS), ScmCredentials(1))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut space);
    let result = recvmsg(
        socket,
        &mut [IoSliceMut::new(&mut bytes)],
        &mut ancillary,
        RecvFlags::CMSG_CLOEXEC | flags,
    )?;
    if result
        .flags
        .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC)
    {
        return Err(invalid());
    }
    let mut fds = Vec::new();
    let mut credentials = None;
    for message in ancillary.drain() {
        match message {
            RecvAncillaryMessage::ScmRights(new_fds) => fds.extend(new_fds),
            RecvAncillaryMessage::ScmCredentials(peer) if credentials.is_none() => {
                credentials = Some(peer);
            }
            _ => return Err(invalid()),
        }
    }
    if result.bytes == 0 && fds.is_empty() && credentials.is_none() {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "virtual capture broker connection closed",
        ));
    }
    Ok(Packet {
        bytes,
        len: result.bytes,
        fds,
        credentials,
    })
}

pub(super) fn open(
    socket: BorrowedFd<'_>,
    source: VirtualScreenSource,
    version: Version,
) -> io::Result<()> {
    if source.card == Some(ANY_CARD) {
        return Err(invalid());
    }
    let mut bytes = [0; 9];
    bytes[0] = version.open_tag();
    bytes[1..5].copy_from_slice(&source.card.unwrap_or(ANY_CARD).to_le_bytes());
    bytes[5..9].copy_from_slice(&source.connector.to_le_bytes());
    send(socket, &bytes, &[], SendFlags::empty())
}

pub(super) fn command(socket: BorrowedFd<'_>, command: u8) -> io::Result<()> {
    send(socket, &[command], &[], SendFlags::DONTWAIT)
}

pub(super) fn send_warning(socket: BorrowedFd<'_>, warning: &Warning) -> io::Result<()> {
    send(socket, &encode_warning(warning)?, &[], SendFlags::DONTWAIT)
}

fn encode_warning(warning: &Warning) -> io::Result<Vec<u8>> {
    let fields = [
        warning.operation.as_str(),
        warning.warning.as_str(),
        warning.reason.as_str(),
        warning.outcome.as_str(),
    ];
    let lengths = fields
        .map(|field| u16::try_from(field.len()).map_err(|_| invalid()))
        .into_iter()
        .collect::<io::Result<Vec<_>>>()?;
    let total = fields.iter().try_fold(WARNING_HEADER, |total, field| {
        total.checked_add(field.len())
    });
    if !matches!(total, Some(total) if total <= MAX_DIAGNOSTIC_PACKET) {
        return Err(invalid());
    }
    let mut bytes = vec![0; total.unwrap()];
    bytes[0] = WARNING;
    bytes[1] = match warning.action {
        FailureAction::FailOperation => 0,
        FailureAction::UseFallback => 1,
        FailureAction::Degrade => 2,
    };
    if let Some(audit_id) = warning.audit_id {
        bytes[2] = 1;
        bytes[3..11].copy_from_slice(&audit_id.to_le_bytes());
    }
    for (index, length) in lengths.iter().enumerate() {
        let offset = 11 + index * 2;
        bytes[offset..offset + 2].copy_from_slice(&length.to_le_bytes());
    }
    let mut offset = WARNING_HEADER;
    for field in fields {
        bytes[offset..offset + field.len()].copy_from_slice(field.as_bytes());
        offset += field.len();
    }
    Ok(bytes)
}

fn decode_warning(bytes: &[u8]) -> io::Result<Warning> {
    if !(WARNING_HEADER..=MAX_DIAGNOSTIC_PACKET).contains(&bytes.len()) || bytes[0] != WARNING {
        return Err(invalid());
    }
    let action = match bytes[1] {
        0 => FailureAction::FailOperation,
        1 => FailureAction::UseFallback,
        2 => FailureAction::Degrade,
        _ => return Err(invalid()),
    };
    let audit_id = match bytes[2] {
        0 => None,
        1 => Some(u64::from_le_bytes(bytes[3..11].try_into().unwrap())),
        _ => return Err(invalid()),
    };
    let lengths = [
        usize::from(u16::from_le_bytes(bytes[11..13].try_into().unwrap())),
        usize::from(u16::from_le_bytes(bytes[13..15].try_into().unwrap())),
        usize::from(u16::from_le_bytes(bytes[15..17].try_into().unwrap())),
        usize::from(u16::from_le_bytes(bytes[17..19].try_into().unwrap())),
    ];
    if WARNING_HEADER + lengths.iter().sum::<usize>() != bytes.len() {
        return Err(invalid());
    }
    let mut start = WARNING_HEADER;
    let operation = read_field(bytes, &mut start, lengths[0])?;
    let message = read_field(bytes, &mut start, lengths[1])?;
    let reason = read_field(bytes, &mut start, lengths[2])?;
    let outcome = read_field(bytes, &mut start, lengths[3])?;
    let mut warning = Warning::new(&message, &reason, &outcome).for_operation(&operation, action);
    warning.audit_id = audit_id;
    Ok(warning)
}

fn read_field(bytes: &[u8], start: &mut usize, length: usize) -> io::Result<String> {
    let end = start.checked_add(length).ok_or_else(invalid)?;
    let value = std::str::from_utf8(bytes.get(*start..end).ok_or_else(invalid)?)
        .map_err(|_| invalid())?
        .to_owned();
    *start = end;
    Ok(value)
}

pub(super) fn frame(
    socket: BorrowedFd<'_>,
    frame: &VirtualFrame,
    version: Version,
    decision: &Decision,
) -> io::Result<()> {
    let count = frame.planes.len();
    if !(1..=MAX_PLANES).contains(&count) {
        return Err(invalid());
    }
    let mut bytes = vec![0; FRAME_HEADER + count * 8];
    bytes[0] = FRAME;
    bytes[1] = count as u8;
    bytes[3] = match frame.color {
        FrameColor::Unknown => 0,
        FrameColor::Srgb => 1,
        FrameColor::Bt2020Pq(metadata) => {
            bytes[40..FRAME_HEADER].copy_from_slice(&metadata);
            2
        }
    };
    bytes[4..8].copy_from_slice(&frame.width.to_le_bytes());
    bytes[8..12].copy_from_slice(&frame.height.to_le_bytes());
    bytes[12..16].copy_from_slice(&frame.fourcc.to_le_bytes());
    bytes[16..24].copy_from_slice(&frame.modifier.to_le_bytes());
    bytes[24..32].copy_from_slice(&frame.sequence.to_le_bytes());
    bytes[32..40].copy_from_slice(&frame.timestamp_ns.to_le_bytes());
    let mut fds = Vec::with_capacity(MAX_FDS);
    for (index, plane) in frame.planes.iter().enumerate() {
        let start = FRAME_HEADER + index * 8;
        bytes[start..start + 4].copy_from_slice(&plane.pitch.to_le_bytes());
        bytes[start + 4..start + 8].copy_from_slice(&plane.offset.to_le_bytes());
        fds.push(plane.dma_buf.as_fd());
        if let Some(fence) = &plane.acquire_fence {
            bytes[2] |= 1 << index;
            fds.push(fence.as_fd());
        }
    }
    let gamma = frame
        .gamma_lut
        .as_ref()
        .filter(|_| version.transfers_gamma())
        .map(GammaLut::to_le_bytes)
        .unwrap_or_default();
    if version.transfers_outcomes() {
        bytes.extend((gamma.len() as u32).to_le_bytes());
    }
    bytes.extend(gamma);
    if version.transfers_outcomes() {
        append_decision(&mut bytes, decision);
    }
    send(socket, &bytes, &fds, SendFlags::DONTWAIT)
}

fn append_decision(bytes: &mut Vec<u8>, decision: &Decision) {
    if decision.disposition() == Disposition::Fulfilled {
        bytes.push(FULFILLED);
    } else if let Some(warning) = decision.explanation()
        && let Ok(encoded) = encode_warning(warning)
    {
        bytes.extend(encoded);
    } else {
        bytes.push(PENDING);
    }
}

fn send(
    socket: BorrowedFd<'_>,
    bytes: &[u8],
    fds: &[BorrowedFd<'_>],
    flags: SendFlags,
) -> io::Result<()> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut ancillary = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() && !ancillary.push(SendAncillaryMessage::ScmRights(fds)) {
        return Err(invalid());
    }
    if sendmsg(
        socket,
        &[IoSlice::new(bytes)],
        &mut ancillary,
        SendFlags::NOSIGNAL | flags,
    )? != bytes.len()
    {
        return Err(io::Error::new(
            ErrorKind::WriteZero,
            "incomplete virtual capture broker packet",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::io::{FdFlags, fcntl_getfd};
    use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair, sockopt};
    use std::fs::File;
    use std::os::unix::fs::MetadataExt;
    use vibeshine_sdk::stream::dmabuf::GammaLutSource;

    fn pair() -> (OwnedFd, OwnedFd) {
        socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap()
    }

    #[test]
    fn frame_packet_preserves_metadata_and_transfers_cloexec_descriptors() {
        let (writer, reader) = pair();
        let dma_buf = File::open("/dev/null").unwrap();
        let dma_inode = dma_buf.metadata().unwrap().ino();
        let fence = File::open("/dev/zero").unwrap();
        let fence_inode = fence.metadata().unwrap().ino();
        let gamma = GammaLut::new(
            GammaLutSource {
                drm_card: 2,
                crtc_id: 31,
                blob_id: 52,
            },
            vec![[0; 3], [65_000, 60_000, 55_000]],
        )
        .unwrap();
        let original = VirtualFrame {
            width: 2560,
            height: 1440,
            fourcc: u32::from_le_bytes(*b"XR30"),
            modifier: u64::MAX,
            sequence: 72,
            timestamp_ns: 100_001,
            color: FrameColor::Bt2020Pq([9; 32]),
            gamma_lut: Some(gamma.clone()),
            planes: vec![FramePlane {
                dma_buf: dma_buf.into(),
                acquire_fence: Some(fence.into()),
                pitch: 10_240,
                offset: 4096,
            }],
        };
        let decision = Decision::with_explanation(
            Warning::new(
                "Snapshot unavailable",
                "The producer export did not match the leased presentation",
                "Capture supplies the protected lease for this frame.",
            )
            .for_operation("virtual_screen.snapshot", FailureAction::UseFallback)
            .with_audit_id(91),
        );
        frame(writer.as_fd(), &original, Version::Legacy, &decision).unwrap();
        let (legacy, reported) = recv(reader.as_fd())
            .unwrap()
            .frame(Version::Legacy)
            .unwrap();
        assert!(reported.is_none());
        assert!(legacy.gamma_lut.is_none());
        assert_eq!(legacy.sequence, original.sequence);
        assert_eq!(legacy.planes.len(), 1);
        for version in [Version::Gamma, Version::Diagnostics] {
            frame(writer.as_fd(), &original, version, &decision).unwrap();
            let packet = recv_frame(reader.as_fd(), version).unwrap();
            assert_eq!(packet.len, FRAME_HEADER + 8 + gamma.to_le_bytes().len());
            let (frame, reported) = packet.frame(version).unwrap();
            assert!(reported.is_none());
            assert_eq!(frame.gamma_lut.as_ref(), Some(&gamma));
        }
        frame(writer.as_fd(), &original, Version::Outcomes, &decision).unwrap();
        drop(writer);
        let (frame, reported) = recv_frame(reader.as_fd(), Version::Outcomes)
            .unwrap()
            .frame(Version::Outcomes)
            .unwrap();
        assert_eq!(reported.unwrap(), decision);
        assert_eq!((frame.width, frame.height), (2560, 1440));
        assert_eq!(frame.fourcc, u32::from_le_bytes(*b"XR30"));
        assert_eq!((frame.sequence, frame.timestamp_ns), (72, 100_001));
        assert_eq!(frame.modifier, u64::MAX);
        assert_eq!(frame.color, FrameColor::Bt2020Pq([9; 32]));
        assert_eq!(frame.gamma_lut, Some(gamma));
        let plane = frame.planes.into_iter().next().unwrap();
        let fence = plane.acquire_fence.unwrap();
        assert_eq!((plane.pitch, plane.offset), (10_240, 4096));
        for (fd, inode) in [(plane.dma_buf, dma_inode), (fence, fence_inode)] {
            assert!(fcntl_getfd(&fd).unwrap().contains(FdFlags::CLOEXEC));
            assert_eq!(File::from(fd).metadata().unwrap().ino(), inode);
        }
    }

    #[test]
    fn commands_require_connection_credentials_and_reject_client_descriptors() {
        let (client, server) = pair();
        let peer = sockopt::socket_peercred(&server).unwrap();
        sockopt::set_socket_passcred(&server, true).unwrap();
        let source = VirtualScreenSource {
            card: Some(2),
            connector: 19,
        };
        for version in Version::PREFERRED {
            open(client.as_fd(), source, version).unwrap();
            let packet = recv(server.as_fd()).unwrap();
            assert_eq!(packet.source(peer).unwrap(), (source, version));
            assert!(packet.command(None).is_err());
        }
        let unexpected = File::open("/dev/null").unwrap();
        send(
            client.as_fd(),
            &[CAPTURE],
            &[unexpected.as_fd()],
            SendFlags::empty(),
        )
        .unwrap();
        assert!(recv(server.as_fd()).unwrap().command(Some(peer)).is_err());
    }

    #[test]
    fn truncated_packets_and_frames_with_missing_descriptors_are_rejected() {
        let (writer, reader) = pair();
        send(
            writer.as_fd(),
            &[0; MAX_DIAGNOSTIC_PACKET + 1],
            &[],
            SendFlags::empty(),
        )
        .unwrap();
        assert_eq!(
            recv(reader.as_fd()).err().unwrap().kind(),
            ErrorKind::InvalidData
        );
        let mut bytes = [0; FRAME_HEADER + 8];
        bytes[0] = FRAME;
        bytes[1] = 1;
        bytes[4] = 1;
        bytes[8] = 1;
        send(writer.as_fd(), &bytes, &[], SendFlags::empty()).unwrap();
        assert_eq!(
            recv(reader.as_fd())
                .unwrap()
                .frame(Version::Legacy)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
    }
}
