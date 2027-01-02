//! Send a separate, close-on-exec socket over the authenticated worker pipe.
//! The normal worker protocol stays synchronous even during application launch.
use super::*;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use std::{
    io::{IoSlice, IoSliceMut},
    mem::MaybeUninit,
};

pub(super) fn offer(pipe: &UnixStream) -> io::Result<UnixStream> {
    let (parent, child) = UnixStream::pair()?;
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = SendAncillaryBuffer::new(&mut space);
    let rights = [child.as_fd()];
    if !ancillary.push(SendAncillaryMessage::ScmRights(&rights))
        || sendmsg(
            pipe,
            &[IoSlice::new(b"V")],
            &mut ancillary,
            SendFlags::NOSIGNAL,
        )? != 1
    {
        return Err(io::ErrorKind::WriteZero.into());
    }
    Ok(parent)
}

pub(super) fn receive(pipe: &UnixStream) -> io::Result<UnixStream> {
    let mut byte = [0];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut space);
    let msg = recvmsg(
        pipe,
        &mut [IoSliceMut::new(&mut byte)],
        &mut ancillary,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    if msg.bytes != 1
        || byte != *b"V"
        || msg
            .flags
            .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut sockets = Vec::new();
    for item in ancillary.drain() {
        match item {
            RecvAncillaryMessage::ScmRights(fds) => sockets.extend(fds),
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
    }
    if sockets.len() != 1 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let channel = UnixStream::from(sockets.remove(0));
    channel.peer_addr()?;
    Ok(channel)
}

#[test]
fn passes_only_a_private_socket_and_rejects_a_bare_ack() {
    let (mut host, worker) = UnixStream::pair().unwrap();
    let mut local = offer(&host).unwrap();
    let mut remote = receive(&worker).unwrap();
    remote.write_all(b"?").unwrap();
    let mut byte = [0];
    local.read_exact(&mut byte).unwrap();
    assert_eq!(byte, *b"?");
    host.write_all(b"V").unwrap();
    assert!(receive(&worker).is_err());
}
