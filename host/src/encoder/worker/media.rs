//! Framed private channel. Only the record marker may carry ancillary data.
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    net::{
        RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
        SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
    },
};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    io::{self, IoSlice, IoSliceMut, Read, Write},
    mem::MaybeUninit,
    os::{
        fd::{BorrowedFd, OwnedFd},
        unix::net::UnixStream,
    },
    time::Instant,
};

const MAX_METADATA: usize = 16 * 1024;
const MAX_FDS: usize = 8;
const MARKER: [u8; 1] = *b"M";
pub(super) const MAX_CPU_BYTES: usize = 128 * 1024 * 1024;
pub(super) const MAX_ACCESS_UNIT_BYTES: usize = 64 * 1024 * 1024;

pub(crate) struct Packet<T> {
    pub metadata: T,
    pub bytes: Vec<u8>,
    pub fds: Vec<OwnedFd>,
}

pub(crate) struct Media(UnixStream);
impl Media {
    pub fn new(socket: UnixStream) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        Ok(Self(socket))
    }

    pub fn shutdown(&self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }

    fn transfer<T>(
        &self,
        deadline: Instant,
        interest: PollFlags,
        mut operation: impl FnMut(&UnixStream) -> io::Result<T>,
    ) -> io::Result<T> {
        loop {
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match operation(&self.0) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                result => return result,
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let timeout = Timespec::try_from(remaining).map_err(io::Error::other)?;
            match poll(&mut [PollFd::new(&self.0, interest)], Some(&timeout)) {
                Ok(0) => return Err(io::ErrorKind::TimedOut.into()),
                Ok(_) | Err(rustix::io::Errno::INTR) => (),
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub fn send<T: Serialize>(
        &self,
        metadata: &T,
        bytes: &[u8],
        fds: &[BorrowedFd<'_>],
        limit: usize,
        deadline: Instant,
    ) -> io::Result<()> {
        let header = serde_json::to_vec(metadata)?;
        if header.len() > MAX_METADATA || bytes.len() > limit || fds.len() > MAX_FDS {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // Keep the existing byte stream, including the one-byte SCM_RIGHTS
        // marker. A small record now enters the socket with a single sendmsg.
        // On a partial write the descriptors have already transferred. Only
        // the trailing bytes may be retried, under the original deadline.
        let header_len = (header.len() as u32).to_be_bytes();
        let bytes_len = (bytes.len() as u32).to_be_bytes();
        let mut record = [
            IoSlice::new(&MARKER),
            IoSlice::new(&header_len),
            IoSlice::new(&bytes_len),
            IoSlice::new(&header),
            IoSlice::new(bytes),
        ];
        let size = self.transfer(deadline, PollFlags::OUT, |socket| {
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
            let mut control = SendAncillaryBuffer::new(&mut space);
            if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            Ok(sendmsg(socket, &record, &mut control, SendFlags::NOSIGNAL)?)
        })?;
        let mut pending = &mut record[..];
        let mut written = size;
        loop {
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            IoSlice::advance_slices(&mut pending, written);
            if pending.is_empty() {
                return Ok(());
            }
            written = self.transfer(deadline, PollFlags::OUT, |mut socket| {
                socket.write_vectored(pending)
            })?;
        }
    }

    pub fn receive<T: DeserializeOwned>(
        &self,
        limit: usize,
        max_fds: usize,
        deadline: Instant,
    ) -> io::Result<Packet<T>> {
        self.receive_with_limit(limit, max_fds, deadline, |_| limit)
    }

    pub fn receive_with_limit<T: DeserializeOwned>(
        &self,
        limit: usize,
        max_fds: usize,
        deadline: Instant,
        payload_limit: impl FnOnce(&T) -> usize,
    ) -> io::Result<Packet<T>> {
        let fds = self.transfer(deadline, PollFlags::IN, |socket| {
            let mut byte = [0];
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let result = recvmsg(
                socket,
                &mut [IoSliceMut::new(&mut byte)],
                &mut control,
                RecvFlags::CMSG_CLOEXEC,
            )?;
            let mut fds = Vec::new();
            for ancillary in control.drain() {
                match ancillary {
                    RecvAncillaryMessage::ScmRights(received) => fds.extend(received),
                    _ => return Err(io::ErrorKind::InvalidData.into()),
                }
            }
            if result.bytes == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            if byte != MARKER || result.flags.contains(ReturnFlags::CTRUNC) || fds.len() > max_fds {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(fds)
        })?;
        let mut lengths = [0; 8];
        self.read_exact(&mut lengths, deadline)?;
        let (header_len, bytes_len) = lengths.split_at(4);
        let header_len = u32::from_be_bytes(header_len.try_into().unwrap()) as usize;
        let bytes_len = u32::from_be_bytes(bytes_len.try_into().unwrap()) as usize;
        if !(1..=MAX_METADATA).contains(&header_len) || bytes_len > limit {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut header = vec![0; header_len];
        self.read_exact(&mut header, deadline)?;
        let metadata = serde_json::from_slice(&header)?;
        if bytes_len > payload_limit(&metadata) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = vec![0; bytes_len];
        self.read_exact(&mut bytes, deadline)?;
        Ok(Packet {
            metadata,
            bytes,
            fds,
        })
    }

    fn read_exact(&self, mut bytes: &mut [u8], deadline: Instant) -> io::Result<()> {
        while !bytes.is_empty() {
            let count = self.transfer(deadline, PollFlags::IN, |mut socket| socket.read(bytes))?;
            if count == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            bytes = &mut bytes[count..];
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::File, os::fd::AsFd, thread, time::Duration};

    #[test]
    fn vectored_records_keep_the_old_wire_format() {
        let (sender, mut reader) = UnixStream::pair().unwrap();
        let media = Media::new(sender).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        media.send(&42, b"abc", &[], 3, deadline).unwrap();
        media.send(&7, &[], &[], 0, deadline).unwrap();
        let mut wire = [0; 24];
        reader.read_exact(&mut wire).unwrap();
        assert_eq!(&wire, b"M\0\0\0\x02\0\0\0\x0342abcM\0\0\0\x01\0\0\0\x007");
    }

    #[test]
    fn partial_writes_preserve_payload_descriptor_and_next_record() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        // Force many short writes even when the receiver drains promptly.
        rustix::net::sockopt::set_socket_send_buffer_size(&sender, 4096).unwrap();
        let receiver = Media::new(receiver).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let payload = (0u8..=255).cycle().take(512 * 1024).collect::<Vec<_>>();
        thread::scope(|scope| {
            scope.spawn(|| {
                let sender = Media::new(sender).unwrap();
                let file = File::open("/dev/null").unwrap();
                sender
                    .send(&9, &payload, &[file.as_fd()], payload.len(), deadline)
                    .unwrap();
                sender.send(&10, b"done", &[], 4, deadline).unwrap();
            });
            let packet = receiver.receive::<u8>(payload.len(), 1, deadline).unwrap();
            assert_eq!(packet.metadata, 9);
            assert_eq!(packet.fds.len(), 1);
            assert_eq!(packet.bytes, payload);
            let next = receiver.receive::<u8>(4, 0, deadline).unwrap();
            assert_eq!(next.metadata, 10);
            assert!(next.fds.is_empty());
            assert_eq!(next.bytes, b"done");
        });
    }
}
