use super::{AuditScope, IO_TIMEOUT, PluginNetwork, PluginNetworkOperation};
use crate::NetworkHost;
use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Instant;
use vibeshine_sdk::network::{
    AcceptedTcp, NetworkResult, PollingTcpServer, Purpose, TcpServer, TcpServiceNetwork,
};

impl TcpServiceNetwork for PluginNetwork {
    fn listen_tcp(&self, bind: SocketAddr, purpose: &Purpose) -> NetworkResult<Box<dyn TcpServer>> {
        let scope = self.scope(PluginNetworkOperation::ListenTcp { bind }, purpose);
        let peers = self.grants.tcp_listeners.get(&bind);
        let mut request = scope.authorize(&self.host, peers.is_some(), None)?;
        let listener =
            TcpListener::bind(bind).map_err(|e| scope.transport_error(&mut request, e))?;
        let local = listener
            .local_addr()
            .map_err(|e| scope.transport_error(&mut request, e))?;
        Ok(Box::new(Server {
            listener,
            local,
            peers: peers.cloned().unwrap_or_default(),
            host: self.host.clone(),
            scope,
        }))
    }
}

struct Server {
    listener: TcpListener,
    local: SocketAddr,
    peers: BTreeSet<IpAddr>,
    host: NetworkHost,
    scope: AuditScope,
}

impl TcpServer for Server {
    fn local_addr(&self) -> SocketAddr {
        self.local
    }

    fn accept(&self) -> NetworkResult<AcceptedTcp> {
        let scope = self.accept_scope();
        let (stream, peer) = self
            .listener
            .accept()
            .map_err(|e| scope.transport_error(&mut self.host.manage_request(|_| {}), e))?;
        self.admit(scope, stream, peer)
    }

    fn into_polling(self: Box<Self>) -> io::Result<Box<dyn PollingTcpServer>> {
        self.listener.set_nonblocking(true)?;
        Ok(self)
    }
}

impl PollingTcpServer for Server {
    fn try_accept(&mut self) -> NetworkResult<Option<AcceptedTcp>> {
        match self.listener.accept() {
            Ok((stream, peer)) => self.admit(self.accept_scope(), stream, peer).map(Some),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(self
                .accept_scope()
                .transport_error(&mut self.host.manage_request(|_| {}), e)),
        }
    }
}

impl Server {
    fn accept_scope(&self) -> AuditScope {
        AuditScope {
            operation: PluginNetworkOperation::AcceptTcp {
                local: self.local,
                peer: None,
            },
            ..self.scope.clone()
        }
    }

    fn admit(
        &self,
        mut scope: AuditScope,
        stream: TcpStream,
        peer: SocketAddr,
    ) -> NetworkResult<AcceptedTcp> {
        scope.operation = PluginNetworkOperation::AcceptTcp {
            local: self.local,
            peer: Some(peer),
        };
        let stream = Arc::new(stream);
        let mut request = scope.authorize(
            &self.host,
            self.peers.contains(&peer.ip().to_canonical()),
            Some(stream.clone()),
        )?;
        stream
            .set_nonblocking(false)
            .and_then(|()| stream.set_write_timeout(Some(IO_TIMEOUT)))
            .map_err(|e| scope.transport_error(&mut request, e))?;
        Ok((
            peer,
            Box::new(RequestStream {
                stream,
                deadline: Instant::now() + IO_TIMEOUT,
            }),
        ))
    }
}

// A single request may wait for operator input after reading its headers. Bound the
// time spent reading the request independently of the time spent waiting for approval.
struct RequestStream {
    stream: Arc<TcpStream>,
    deadline: Instant,
}

impl Read for RequestStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self
            .deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or(io::ErrorKind::TimedOut)?;
        self.stream.set_read_timeout(Some(remaining))?;
        (&*self.stream).read(buf)
    }
}

impl Write for RequestStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.stream).write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        (&*self.stream).flush()
    }
}
