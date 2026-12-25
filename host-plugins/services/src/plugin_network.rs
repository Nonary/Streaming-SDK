mod rtsp_framing;
mod rtsp_service;
mod tcp_service;

pub use rtsp_service::{GovernedRtspServer, RtspExchangeCodec, RtspExchangeReply, RtspRefusal};

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use vibeshine_network_reporting::{Condition, ReasonCode};
use vibeshine_sdk::network::{
    Network, NetworkError, NetworkResult, Purpose, TcpConnection, UdpConnection,
};
use vibeshine_sdk::rtsp::RtspServer;

use crate::{
    Decision, DecisionReceipt, Enforcement, HostEvidence, ManagedTarget, NetworkHost, Origin,
};

const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Host configuration for a single plugin. All endpoint grants are exact.
#[derive(Default)]
pub struct PluginNetworkGrants {
    tcp: BTreeSet<SocketAddr>,
    udp: BTreeSet<SocketAddr>,
    tcp_listeners: BTreeMap<SocketAddr, BTreeSet<IpAddr>>,
    rtsp: BTreeMap<SocketAddr, BTreeSet<IpAddr>>,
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
            .extend(peers.into_iter().map(|peer| peer.to_canonical()));
    }

    pub fn allow_udp_connect(&mut self, peer: SocketAddr) {
        self.udp.insert(peer);
    }

    /// Allows this exact bind address and connections from the listed IPs.
    pub fn allow_rtsp(&mut self, bind: SocketAddr, peers: impl IntoIterator<Item = IpAddr>) {
        self.rtsp
            .entry(bind)
            .or_default()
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
        self.connect_udp_with(peer, purpose, || Ok(Box::new(ConnectedUdp::open(peer)?)))
    }

    fn serve_rtsp(
        &self,
        bind: SocketAddr,
        purpose: &Purpose,
    ) -> NetworkResult<Box<dyn RtspServer>> {
        Ok(Box::new(self.serve_governed_rtsp(bind, purpose)?))
    }
}

impl PluginNetwork {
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
    socket: UdpSocket,
    local: SocketAddr,
}

impl ConnectedUdp {
    fn open(peer: SocketAddr) -> io::Result<Self> {
        let local = match peer {
            SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
        };
        let socket = UdpSocket::bind(local)?;
        socket.connect(peer)?;
        socket.set_read_timeout(Some(IO_TIMEOUT))?;
        socket.set_write_timeout(Some(IO_TIMEOUT))?;
        let local = socket.local_addr()?;
        Ok(Self { socket, local })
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
        self.socket.recv(buffer)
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
