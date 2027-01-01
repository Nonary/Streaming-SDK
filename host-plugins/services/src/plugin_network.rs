mod lan;
mod rtsp_framing;
mod rtsp_service;
mod tcp_service;

pub use rtsp_service::{GovernedRtspServer, RtspExchangeCodec, RtspExchangeReply, RtspRefusal};

use lan::ListenerPeers;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use streaming_host_network_reporting::{Condition, ReasonCode};
use streaming_host_sdk::network::{
    Network, NetworkError, NetworkResult, Purpose, TcpConnection, UdpConnection,
};
use streaming_host_sdk::rtsp::RtspServer;

use crate::{
    Decision, DecisionReceipt, Enforcement, HostEvidence, ManagedTarget, NetworkHost, Origin,
};

const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Host configuration for a single plugin. All bind grants are exact.
/// LAN admission is opt-in per listener and independent of outbound grants.
#[derive(Default)]
pub struct PluginNetworkGrants {
    tcp: BTreeSet<SocketAddr>,
    udp: BTreeSet<SocketAddr>,
    tcp_listeners: BTreeMap<SocketAddr, ListenerPeers>,
    rtsp: BTreeMap<SocketAddr, ListenerPeers>,
}

impl PluginNetworkGrants {
    pub fn allow_tcp_connect(&mut self, peer: SocketAddr) {
        self.tcp.insert(peer);
    }

    /// Allows a trusted byte-stream service to listen here and accept these source IPs.
    pub fn allow_tcp_listen(&mut self, bind: SocketAddr, peers: impl IntoIterator<Item = IpAddr>) {
        self.tcp_listeners
            .entry(bind)
            .or_default()
            .exact
            .extend(peers.into_iter().map(|peer| peer.to_canonical()));
    }

    /// Allow private IPv4 peers on the subnet of the accepted socket's
    /// destination. Restrict this to networks containing a listed client
    /// when the operator has selected individual streaming peers.
    pub fn allow_tcp_lan(
        &mut self,
        bind: SocketAddr,
        netmask: impl Fn(Ipv4Addr) -> Option<Ipv4Addr> + Send + Sync + 'static,
        clients: Option<&[IpAddr]>,
    ) {
        self.tcp_listeners.entry(bind).or_default().lan = Some(lan::Lan {
            netmask: Arc::new(netmask),
            scope: lan::Scope::new(clients),
        });
    }

    /// Only extend an existing, exact streaming listener grant. This does
    /// not grant a bind, change client authentication or affect other sockets.
    pub fn allow_remote_streaming(&mut self, bind: SocketAddr) {
        if let Some(peers) = self
            .tcp_listeners
            .get_mut(&bind)
            .or_else(|| self.rtsp.get_mut(&bind))
        {
            peers.remote_ipv4 = true;
        }
    }

    /// Separate grant for an explicitly enabled HTTPS management listener.
    pub fn allow_remote_management(&mut self, bind: SocketAddr) {
        if let Some(peers) = self.tcp_listeners.get_mut(&bind) {
            peers.remote_ipv4 = true;
        }
    }

    /// Independently opt a specific RTSP listener into local subnet admission.
    pub fn allow_rtsp_lan(
        &mut self,
        bind: SocketAddr,
        netmask: impl Fn(Ipv4Addr) -> Option<Ipv4Addr> + Send + Sync + 'static,
    ) {
        self.rtsp.entry(bind).or_default().lan = Some(lan::Lan {
            netmask: Arc::new(netmask),
            scope: lan::Scope::Any,
        });
    }

    pub fn allow_udp_connect(&mut self, peer: SocketAddr) {
        self.udp.insert(peer);
    }

    /// Allows this exact bind address and connections from the listed IPs.
    pub fn allow_rtsp(&mut self, bind: SocketAddr, peers: impl IntoIterator<Item = IpAddr>) {
        self.rtsp
            .entry(bind)
            .or_default()
            .exact
            .extend(peers.into_iter().map(|peer| peer.to_canonical()));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginNetworkOperation {
    ConnectTcp {
        peer: SocketAddr,
    },
    ConnectUdp {
        peer: SocketAddr,
    },
    ListenTcp {
        bind: SocketAddr,
    },
    AcceptTcp {
        local: SocketAddr,
        peer: Option<SocketAddr>,
    },
    ListenRtsp {
        bind: SocketAddr,
    },
    AcceptRtsp {
        local: SocketAddr,
        peer: Option<SocketAddr>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginNetworkFinding {
    GrantMatched,
    GrantMissing,
    InvalidRtspFrame,
    DeadlineExceeded,
    TransportError,
    PeerClosed,
}

impl PluginNetworkFinding {
    pub(crate) fn reason(self) -> ReasonCode {
        match self {
            Self::GrantMatched => ReasonCode::PluginNetworkAuthorized,
            Self::GrantMissing => ReasonCode::AuthorizationDenied,
            Self::InvalidRtspFrame => ReasonCode::RtspInvalidFrame,
            Self::DeadlineExceeded => ReasonCode::RtspDeadlineExceeded,
            Self::TransportError => ReasonCode::PluginNetworkIoFailed,
            Self::PeerClosed => ReasonCode::SessionEndedNormally,
        }
    }
}

/// A plugin-scoped network capability provisioned by the trusted host loader.
pub struct PluginNetwork {
    host: NetworkHost,
    origin: Origin,
    grants: PluginNetworkGrants,
}

impl NetworkHost {
    pub fn plugin_network(
        &self,
        plugin_id: impl Into<String>,
        grants: PluginNetworkGrants,
    ) -> PluginNetwork {
        PluginNetwork {
            host: self.clone(),
            origin: Origin::plugin("plugin network", plugin_id),
            grants,
        }
    }
}

impl Network for PluginNetwork {
    fn connect_tcp(
        &self,
        peer: SocketAddr,
        purpose: &Purpose,
    ) -> NetworkResult<Box<dyn TcpConnection>> {
        self.connect_tcp_with(peer, purpose, || {
            let stream = TcpStream::connect_timeout(&peer, IO_TIMEOUT)?;
            stream.set_read_timeout(Some(IO_TIMEOUT))?;
            stream.set_write_timeout(Some(IO_TIMEOUT))?;
            Ok(Box::new(stream))
        })
    }

    fn connect_udp(
        &self,
        peer: SocketAddr,
        purpose: &Purpose,
    ) -> NetworkResult<Box<dyn UdpConnection>> {
        self.connect_udp_with(peer, purpose, || {
            Ok(Box::new(ConnectedUdp::open(peer, false)?))
        })
    }

    fn serve_rtsp(
        &self,
        bind: SocketAddr,
        purpose: &Purpose,
    ) -> NetworkResult<Box<dyn RtspServer>> {
        Ok(Box::new(self.serve_governed_rtsp(bind, purpose)?))
    }
}

// A single worker channel multiplexes all senders. An idle receive must
// return WouldBlock without holding up another sender on that channel.
// Each socket belongs to one serialized worker loop. Restore blocking mode
// for writes, which still use the host's ordinary write timeout.
struct WorkerTransport<'a>(&'a PluginNetwork);
struct WorkerStream(TcpStream);

impl io::Read for WorkerStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.set_nonblocking(true)?;
        let result = self.0.read(buffer);
        self.0.set_nonblocking(false)?;
        result
    }
}

impl io::Write for WorkerStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0.write(buffer)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Network for WorkerTransport<'_> {
    fn connect_tcp(
        &self,
        peer: SocketAddr,
        purpose: &Purpose,
    ) -> NetworkResult<Box<dyn TcpConnection>> {
        self.0.connect_tcp_with(peer, purpose, || {
            let stream = TcpStream::connect_timeout(&peer, IO_TIMEOUT)?;
            stream.set_write_timeout(Some(IO_TIMEOUT))?;
            Ok(Box::new(WorkerStream(stream)))
        })
    }

    fn connect_udp(
        &self,
        peer: SocketAddr,
        purpose: &Purpose,
    ) -> NetworkResult<Box<dyn UdpConnection>> {
        self.0.connect_udp_with(peer, purpose, || {
            Ok(Box::new(ConnectedUdp::open(peer, true)?))
        })
    }

    fn serve_rtsp(
        &self,
        bind: SocketAddr,
        purpose: &Purpose,
    ) -> NetworkResult<Box<dyn RtspServer>> {
        self.0.serve_rtsp(bind, purpose)
    }
}

impl PluginNetwork {
    /// Use these same grants and audit authority with a worker streaming
    /// channel. Reads poll once, leaving retry policy to StreamingSender.
    pub fn worker_transport(&self) -> impl Network + '_ {
        WorkerTransport(self)
    }

    /// The trusted integration may supply an authenticated envelope and verify
    /// application-level admission. Cooperative plugins use the SDK trait.
    pub fn serve_governed_rtsp(
        &self,
        bind: SocketAddr,
        purpose: &Purpose,
    ) -> NetworkResult<GovernedRtspServer> {
        let peers = self.grants.rtsp.get(&bind);
        let scope = self.scope(PluginNetworkOperation::ListenRtsp { bind }, purpose);
        let mut request = scope.authorize(&self.host, peers.is_some(), None)?;
        let server = GovernedRtspServer::bind(
            bind,
            peers.cloned().unwrap_or_default(),
            self.host.clone(),
            scope.clone(),
        )
        .map_err(|error| scope.transport_error(&mut request, error))?;
        Ok(server)
    }

    /// Authorize and audit a host-owned connection made by a scoped transport.
    /// The supplied operation runs only after the exact endpoint grant is verified.
    pub fn connect_tcp_with(
        &self,
        peer: SocketAddr,
        purpose: &Purpose,
        connect: impl FnOnce() -> io::Result<Box<dyn TcpConnection>>,
    ) -> NetworkResult<Box<dyn TcpConnection>> {
        let scope = self.scope(PluginNetworkOperation::ConnectTcp { peer }, purpose);
        let mut request = scope.authorize(&self.host, self.grants.tcp.contains(&peer), None)?;
        connect().map_err(|error| scope.transport_error(&mut request, error))
    }

    /// UDP counterpart to `connect_tcp_with`, with the same grant and audit boundary.
    pub fn connect_udp_with(
        &self,
        peer: SocketAddr,
        purpose: &Purpose,
        connect: impl FnOnce() -> io::Result<Box<dyn UdpConnection>>,
    ) -> NetworkResult<Box<dyn UdpConnection>> {
        let scope = self.scope(PluginNetworkOperation::ConnectUdp { peer }, purpose);
        let mut request = scope.authorize(&self.host, self.grants.udp.contains(&peer), None)?;
        connect().map_err(|error| scope.transport_error(&mut request, error))
    }

    fn scope(&self, operation: PluginNetworkOperation, purpose: &Purpose) -> AuditScope {
        AuditScope {
            origin: self.origin.clone(),
            operation,
            purpose: purpose.clone(),
        }
    }
}

struct ConnectedUdp {
    poll_reads: bool,
    socket: UdpSocket,
    local: SocketAddr,
}

impl ConnectedUdp {
    fn open(peer: SocketAddr, poll_reads: bool) -> io::Result<Self> {
        let local = match peer {
            SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
        };
        let socket = UdpSocket::bind(local)?;
        socket.connect(peer)?;
        socket.set_read_timeout(Some(IO_TIMEOUT))?;
        socket.set_write_timeout(Some(IO_TIMEOUT))?;
        let local = socket.local_addr()?;
        Ok(Self {
            socket,
            local,
            poll_reads,
        })
    }
}

impl UdpConnection for ConnectedUdp {
    fn local_addr(&self) -> SocketAddr {
        self.local
    }

    fn send(&self, datagram: &[u8]) -> io::Result<usize> {
        self.socket.send(datagram)
    }

    fn recv(&self, buffer: &mut [u8]) -> io::Result<usize> {
        if !self.poll_reads {
            return self.socket.recv(buffer);
        }
        self.socket.set_nonblocking(true)?;
        let result = self.socket.recv(buffer);
        self.socket.set_nonblocking(false)?;
        result
    }
}

#[derive(Clone)]
struct AuditScope {
    origin: Origin,
    operation: PluginNetworkOperation,
    purpose: Purpose,
}

impl AuditScope {
    fn authorize(
        &self,
        host: &NetworkHost,
        granted: bool,
        accepted_socket: Option<Arc<TcpStream>>,
    ) -> NetworkResult<ManagedTarget> {
        let (enforced, on_reject) = enforcement_callback(accepted_socket);
        let mut request = host.manage_request(on_reject);
        let finding = if granted {
            PluginNetworkFinding::GrantMatched
        } else {
            PluginNetworkFinding::GrantMissing
        };
        match self.assess(&mut request, finding, None).decision {
            Decision::Continue if granted => Ok(request),
            Decision::Reject => Err(enforced_error(&enforced)),
            _ => unreachable!("plugin network grant evaluation must continue or reject"),
        }
    }

    #[track_caller]
    fn assess(
        &self,
        target: &mut ManagedTarget,
        finding: PluginNetworkFinding,
        error: Option<String>,
    ) -> DecisionReceipt {
        target.assess(
            self.origin.clone(),
            Condition {
                reason: finding.reason(),
                error,
            },
            HostEvidence::PluginNetwork {
                operation: self.operation,
                purpose: self.purpose.clone(),
                finding,
            },
        )
    }

    #[track_caller]
    fn transport_error(&self, target: &mut ManagedTarget, source: io::Error) -> NetworkError {
        let receipt = self.assess(
            target,
            PluginNetworkFinding::TransportError,
            Some(format!("Network transport I/O failed ({})", source.kind())),
        );
        NetworkError::Io {
            source,
            audit_id: receipt.audit_id.get(),
        }
    }
}

fn enforcement_callback(
    socket: Option<Arc<TcpStream>>,
) -> (
    Receiver<Enforcement>,
    impl FnOnce(Enforcement) + Send + 'static,
) {
    let (sender, receiver) = mpsc::channel();
    let callback = move |enforcement| {
        if let Some(socket) = socket {
            let _ = socket.shutdown(Shutdown::Both);
        }
        let _ = sender.send(enforcement);
    };
    (receiver, callback)
}

fn enforced_error(enforced: &Receiver<Enforcement>) -> NetworkError {
    let enforcement = enforced
        .try_recv()
        .expect("the decision executor dispatched the denial");
    NetworkError::Denied {
        reason: enforcement.reason().as_str(),
        audit_id: enforcement.audit_id().get(),
    }
}

#[cfg(test)]
mod remote_tests {
    use super::*;
    #[test]
    fn remote_grant_is_bound_to_one_existing_listener() {
        let mut grants = PluginNetworkGrants::default();
        let address = |p| SocketAddr::from(([0, 0, 0, 0], p));
        grants.allow_remote_streaming(address(1));
        assert!(grants.tcp_listeners.is_empty());
        grants.allow_tcp_listen(address(2), []);
        grants.allow_tcp_listen(address(3), []);
        grants.allow_rtsp(address(4), []);
        grants.allow_remote_streaming(address(2));
        grants.allow_remote_streaming(address(4));
        assert!(!grants.tcp_listeners[&address(3)].remote_ipv4);
        assert!(grants.tcp_listeners[&address(2)].remote_ipv4);
        assert!(grants.rtsp[&address(4)].remote_ipv4);
    }
}
