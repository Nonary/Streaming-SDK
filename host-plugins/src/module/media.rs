//! Worker-scoped outbound sockets. Retirement revokes only this worker's handles.
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    net::{self, AddressFamily, SocketFlags, SocketType, sockopt},
};
use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use vibeshine::PluginNetwork;
use vibeshine_sdk::{
    network::{Network, NetworkResult, Purpose, TcpConnection, UdpConnection},
    rtsp::RtspServer,
};

const TIMEOUT: Duration = Duration::from_secs(5);
const SLICE: Duration = Duration::from_millis(20);

#[derive(Default)]
struct State {
    stopped: AtomicBool,
    sockets: Mutex<Vec<Socket>>,
}
enum Socket {
    Tcp(Weak<TcpStream>),
    Udp(Weak<UdpSocket>),
}
pub(super) struct Revocation(Arc<State>);
impl Revocation {
    pub(super) fn revoke(&self) -> Option<io::ErrorKind> {
        let sockets = {
            let mut sockets = self.0.sockets.lock().unwrap_or_else(|e| e.into_inner());
            self.0.stopped.store(true, Ordering::Release);
            std::mem::take(&mut *sockets)
        };
        let mut failure = None;
        for socket in sockets {
            let result = match socket {
                Socket::Tcp(socket) => socket
                    .upgrade()
                    .map(|socket| net::shutdown(&*socket, net::Shutdown::Both)),
                Socket::Udp(socket) => socket
                    .upgrade()
                    .map(|socket| net::shutdown(&*socket, net::Shutdown::Both)),
            };
            if let Some(Err(error)) = result
                && error != rustix::io::Errno::NOTCONN
            {
                failure.get_or_insert(io::Error::from(error).kind());
            }
        }
        failure
    }
}
impl State {
    fn check(&self) -> io::Result<()> {
        if self.stopped.load(Ordering::Acquire) {
            Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "worker media retired",
            ))
        } else {
            Ok(())
        }
    }
    fn register(&self, socket: Socket) -> io::Result<()> {
        let mut sockets = self.sockets.lock().unwrap_or_else(|e| e.into_inner());
        self.check()?;
        sockets.retain(|socket| match socket {
            Socket::Tcp(s) => s.strong_count() != 0,
            Socket::Udp(s) => s.strong_count() != 0,
        });
        sockets.push(socket);
        Ok(())
    }
}

// Poll in short slices so even an unresponsive route is cancelled promptly.
fn wait_connect(fd: &impl std::os::fd::AsFd, state: &State, deadline: Instant) -> io::Result<()> {
    loop {
        state.check()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let wait = remaining.min(SLICE);
        let timeout = Timespec {
            tv_sec: wait.as_secs() as _,
            tv_nsec: wait.subsec_nanos() as _,
        };
        let mut fds = [PollFd::new(fd, PollFlags::OUT)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => continue,
            Ok(_) => return state.check(),
            Err(e) if e == rustix::io::Errno::INTR => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

pub(super) struct WorkerNetwork {
    network: PluginNetwork,
    state: Arc<State>,
}
impl WorkerNetwork {
    pub(super) fn new(network: PluginNetwork) -> (Self, Revocation) {
        let state = Arc::new(State::default());
        (
            Self {
                network,
                state: state.clone(),
            },
            Revocation(state),
        )
    }

    pub(super) fn is_retired(&self) -> bool {
        self.state.stopped.load(Ordering::Acquire)
    }

    fn tcp(&self, peer: SocketAddr) -> io::Result<Box<dyn TcpConnection>> {
        self.state.check()?;
        let domain = if peer.is_ipv4() {
            AddressFamily::INET
        } else {
            AddressFamily::INET6
        };
        let fd = net::socket_with(
            domain,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )?;
        match net::connect(&fd, &peer) {
            Ok(()) => (),
            Err(e) if e == rustix::io::Errno::INPROGRESS => {
                wait_connect(&fd, &self.state, Instant::now() + TIMEOUT)?;
                self.state.check()?;
                sockopt::socket_error(&fd)??;
            }
            Err(e) => return Err(e.into()),
        }
        let socket = TcpStream::from(fd);
        socket.set_nonblocking(false)?;
        socket.set_read_timeout(Some(TIMEOUT))?;
        socket.set_write_timeout(Some(TIMEOUT))?;
        let socket = Arc::new(socket);
        self.state.register(Socket::Tcp(Arc::downgrade(&socket)))?;
        Ok(Box::new(Tcp(socket)))
    }
    fn udp(&self, peer: SocketAddr) -> io::Result<Box<dyn UdpConnection>> {
        self.state.check()?;
        let local = if peer.is_ipv4() {
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
        } else {
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
        };
        let socket = UdpSocket::bind(local)?;
        socket.connect(peer)?;
        socket.set_read_timeout(Some(TIMEOUT))?;
        socket.set_write_timeout(Some(TIMEOUT))?;
        let local = socket.local_addr()?;
        let socket = Arc::new(socket);
        self.state.register(Socket::Udp(Arc::downgrade(&socket)))?;
        Ok(Box::new(Udp { socket, local }))
    }
}
impl Network for WorkerNetwork {
    fn connect_tcp(
        &self,
        peer: SocketAddr,
        purpose: &Purpose,
    ) -> NetworkResult<Box<dyn TcpConnection>> {
        self.network
            .connect_tcp_with(peer, purpose, || self.tcp(peer))
    }
    fn connect_udp(
        &self,
        peer: SocketAddr,
        purpose: &Purpose,
    ) -> NetworkResult<Box<dyn UdpConnection>> {
        self.network
            .connect_udp_with(peer, purpose, || self.udp(peer))
    }
    fn serve_rtsp(
        &self,
        bind: SocketAddr,
        purpose: &Purpose,
    ) -> NetworkResult<Box<dyn RtspServer>> {
        self.network.serve_rtsp(bind, purpose)
    }
}
struct Tcp(Arc<TcpStream>);
impl Read for Tcp {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        (&*self.0).read(b)
    }
}
impl Write for Tcp {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        (&*self.0).write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
}
struct Udp {
    socket: Arc<UdpSocket>,
    local: SocketAddr,
}
impl UdpConnection for Udp {
    fn local_addr(&self) -> SocketAddr {
        self.local
    }
    fn send(&self, bytes: &[u8]) -> io::Result<usize> {
        self.socket.send(bytes)
    }
    fn recv(&self, bytes: &mut [u8]) -> io::Result<usize> {
        self.socket.recv(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        net::TcpListener, num::NonZeroUsize, os::unix::net::UnixStream, process::Command,
        sync::mpsc, thread,
    };
    use vibeshine::{MemoryAuditRecorder, NetworkHost, PluginNetworkGrants, StderrEmergencyLog};
    use vibeshine_sdk::network::NetworkError;

    fn harness(peer: SocketAddr, grant: bool) -> (WorkerNetwork, Revocation) {
        let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(32).unwrap()));
        let host = NetworkHost::new(audit, Arc::new(StderrEmergencyLog));
        let mut grants = PluginNetworkGrants::default();
        if grant {
            grants.allow_tcp_connect(peer);
        }
        WorkerNetwork::new(host.plugin_network("worker", grants))
    }

    #[test]
    fn retirement_unblocks_tcp_write_without_affecting_another_worker() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = listener.local_addr().unwrap();
        let (network, revoke) = harness(peer, true);
        let (other, _other_revoke) = harness(peer, true);
        let purpose = Purpose::new("stream video").unwrap();
        let mut socket = network.connect_tcp(peer, &purpose).unwrap();
        let (_blocked_peer, _) = listener.accept().unwrap();
        let mut other_socket = other.connect_tcp(peer, &purpose).unwrap();
        let (mut other_peer, _) = listener.accept().unwrap();
        let (done, result) = mpsc::channel();
        let writer = thread::spawn(move || {
            let _ = done.send(socket.write_all(&vec![7; 32 * 1024 * 1024]));
        });
        let mut worker =
            super::super::WorkerProcess::test_child(Command::new("/bin/true").spawn().unwrap());
        let (ipc, _worker_ipc) = UnixStream::pair().unwrap();
        worker.media_revocation = Some(revoke);
        worker.channels.push(("media", ipc, writer));
        assert!(
            result.recv_timeout(Duration::from_millis(150)).is_err(),
            "write must be blocked before retirement"
        );
        let started = Instant::now();
        assert!(worker.retire(false).unwrap().success());
        assert!(
            result
                .recv_timeout(Duration::from_millis(250))
                .unwrap()
                .is_err()
        );
        assert!(started.elapsed() < Duration::from_millis(350));
        other_socket.write_all(b"ok").unwrap();
        let mut bytes = [0; 2];
        other_peer.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"ok");
    }

    #[test]
    fn pending_connect_wait_observes_retirement() {
        let (mut full, _unread) = UnixStream::pair().unwrap();
        full.set_nonblocking(true).unwrap();
        while full.write(&[0; 8192]).is_ok() {}
        let state = Arc::new(State::default());
        let revoke = Revocation(state.clone());
        let (done, result) = mpsc::channel();
        thread::spawn(move || {
            let _ = done.send(wait_connect(&full, &state, Instant::now() + TIMEOUT));
        });
        assert!(result.recv_timeout(Duration::from_millis(50)).is_err());
        assert_eq!(revoke.revoke(), None);
        assert_eq!(
            result
                .recv_timeout(Duration::from_millis(250))
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionAborted
        );
    }

    #[test]
    fn failed_connect_returns_audited_io_error() {
        let fd = net::socket(AddressFamily::INET, SocketType::STREAM, None).unwrap();
        net::bind(&fd, &SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let peer = SocketAddr::try_from(net::getsockname(&fd).unwrap()).unwrap();
        let (network, _) = harness(peer, true);
        match network.connect_tcp(peer, &Purpose::new("stream video").unwrap()) {
            Err(NetworkError::Io { source, audit_id }) => {
                assert_eq!(source.kind(), io::ErrorKind::ConnectionRefused);
                assert_ne!(audit_id, 0);
            }
            _ => panic!("connection failure must retain its I/O audit ID"),
        }
    }

    #[test]
    fn retirement_preserves_accepted_bytes_and_grant_denial() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = listener.local_addr().unwrap();
        let purpose = Purpose::new("stream video").unwrap();
        let (denied, _) = harness(peer, false);
        match denied.connect_tcp(peer, &purpose) {
            Err(NetworkError::Denied { reason, audit_id }) => {
                assert_eq!(reason, "AUTHORIZATION_DENIED");
                assert_ne!(audit_id, 0);
            }
            _ => panic!("grant denial must preserve its reason and audit ID"),
        }
        let (network, revoke) = harness(peer, true);
        let mut socket = network.connect_tcp(peer, &purpose).unwrap();
        let (mut receiver, _) = listener.accept().unwrap();
        socket.write_all(b"acknowledged").unwrap();
        assert_eq!(revoke.revoke(), None);
        let mut bytes = [0; 12];
        receiver.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"acknowledged");
    }
}
