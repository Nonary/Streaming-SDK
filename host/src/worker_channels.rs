//! Claim the host's optional worker capabilities in either order. The launcher
//! consumes the image descriptor before the worker sees these queued channels.
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
use std::{
    collections::BTreeMap,
    io::{self, IoSliceMut},
    mem::MaybeUninit,
    os::unix::net::UnixStream,
    sync::{LazyLock, Mutex},
};

static PENDING: LazyLock<Mutex<BTreeMap<u8, UnixStream>>> = LazyLock::new(Mutex::default);

pub(crate) fn take(tag: u8, grant: &str) -> io::Result<UnixStream> {
    if std::env::var_os(grant).as_deref() != Some("1".as_ref()) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let mut pending = PENDING.lock().map_err(|_| io::ErrorKind::BrokenPipe)?;
    if let Some(channel) = pending.remove(&tag) {
        return Ok(channel);
    }
    for _ in 0..3 {
        let (received, channel) = receive()?;
        if received == tag {
            return Ok(channel);
        }
        if !matches!(received, b'N' | b'S' | b'E') || pending.insert(received, channel).is_some() {
            break;
        }
    }
    Err(io::ErrorKind::BrokenPipe.into())
}

fn receive() -> io::Result<(u8, UnixStream)> {
    let mut tag = [0];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let msg = recvmsg(
        io::stderr(),
        &mut [IoSliceMut::new(&mut tag)],
        &mut control,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    if msg.bytes == 1 {
        for entry in control.drain() {
            if let RecvAncillaryMessage::ScmRights(mut fds) = entry
                && let Some(fd) = fds.next()
            {
                return Ok((tag[0], UnixStream::from(fd)));
            }
        }
    }
    Err(io::ErrorKind::BrokenPipe.into())
}
