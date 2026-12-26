use super::{AuditScope, IO_TIMEOUT, PluginNetwork, PluginNetworkOperation};
use crate::NetworkHost;
use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vibeshine_sdk::network::{
    AcceptedTcp, NetworkResult, PollingTcpServer, Purpose, TcpConnection, TcpServer,
    TcpServiceNetwork,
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
                deadline: Some(Instant::now() + IO_TIMEOUT),
            }),
        ))
    }
}

// A single request may wait for operator input after reading its headers. Bound the
// time spent reading the request independently of the time spent waiting for approval.
struct RequestStream {
    stream: Arc<TcpStream>,
    deadline: Option<Instant>,
}

const STREAM_IDLE: Duration = Duration::from_secs(10);

impl PluginNetwork {
    /// Promote a connection from this SDK's TCP listener after the host has
    /// authenticated and authorized a long-lived protocol. Handshake reads
    /// keep their absolute deadline until this explicit transition. Subsequent
    /// reads and writes each time out after ten seconds without progress.
    pub fn upgrade_tcp(connection: &mut (dyn TcpConnection + 'static)) -> io::Result<()> {
        let request = connection
            .tcp_transport_mut()
            .downcast_mut::<RequestStream>()
            .ok_or(io::ErrorKind::Unsupported)?;
        if request.deadline.is_none() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        request.stream.set_nodelay(true)?;
        request.stream.set_read_timeout(Some(STREAM_IDLE))?;
        request.stream.set_write_timeout(Some(STREAM_IDLE))?;
        request.deadline = None;
        Ok(())
    }
}

impl Read for RequestStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(deadline) = self.deadline {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or(io::ErrorKind::TimedOut)?;
            self.stream.set_read_timeout(Some(remaining))?;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_tcp_switches_only_the_accepted_stream_to_idle_timeouts() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let stream = Arc::new(listener.accept().unwrap().0);
        let mut connection: Box<dyn TcpConnection> = Box::new(RequestStream {
            stream: stream.clone(),
            deadline: Some(Instant::now()),
        });
        client.write_all(b"x").unwrap();
        let mut byte = [0u8];
        assert_eq!(
            connection.read_exact(&mut byte).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(
            PluginNetwork::upgrade_tcp(&mut client).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        PluginNetwork::upgrade_tcp(connection.as_mut()).unwrap();
        assert_eq!(stream.read_timeout().unwrap(), Some(STREAM_IDLE));
        assert_eq!(stream.write_timeout().unwrap(), Some(STREAM_IDLE));
        connection.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"x");
        assert!(PluginNetwork::upgrade_tcp(connection.as_mut()).is_err());
    }
}
