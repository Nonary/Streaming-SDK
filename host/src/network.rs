//! Network operations on a capability supplied to the plugin by Vibeshine.

#[cfg(all(target_os = "linux", feature = "worker"))]
pub mod streaming;

use std::error::Error;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::SocketAddr;

use crate::rtsp::RtspServer;

/// A short, log-safe explanation of why the plugin needs this operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Purpose(String);

impl Purpose {
    pub fn new(text: &str) -> Result<Self, InvalidPurpose> {
        let purpose = text.trim();
        if purpose.is_empty()
            || purpose.len() > 256
            || text
                .chars()
                .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
        {
            return Err(InvalidPurpose);
        }
        Ok(Self(purpose.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidPurpose;

impl fmt::Display for InvalidPurpose {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("supply a one-line network purpose of 1 to 256 bytes")
    }
}

impl Error for InvalidPurpose {}

pub type NetworkResult<T> = Result<T, NetworkError>;

#[derive(Debug)]
pub enum NetworkError {
    Denied { reason: &'static str, audit_id: u64 },
    Io { source: io::Error, audit_id: u64 },
}

impl fmt::Display for NetworkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Denied { reason, audit_id } => {
                write!(
                    formatter,
                    "network operation denied with {reason} (audit {audit_id})"
                )
            }
            Self::Io { source, audit_id } => {
                write!(formatter, "network I/O failed (audit {audit_id}): {source}")
            }
        }
    }
}

impl Error for NetworkError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Denied { .. } => None,
            Self::Io { source, .. } => Some(source),
        }
    }
}

/// Byte I/O for a single connection to the authorized peer.
pub trait TcpConnection: Read + Write + Send {
    /// Lets the accepting host adapter recognize its own concrete connection
    /// after a protocol upgrade. Borrowed byte streams still implement this trait.
    fn tcp_transport_mut(&mut self) -> &mut dyn std::any::Any
    where
        Self: 'static;
}

impl<T: Read + Write + Send> TcpConnection for T {
    fn tcp_transport_mut(&mut self) -> &mut dyn std::any::Any
    where
        Self: 'static,
    {
        self
    }
}

/// Datagram I/O to and from a single authorized peer.
pub trait UdpConnection: Send {
    fn local_addr(&self) -> SocketAddr;
    fn send(&self, datagram: &[u8]) -> io::Result<usize>;
    fn recv(&self, buffer: &mut [u8]) -> io::Result<usize>;
}

/// The host binds this capability to the plugin it provisions. Each operation
/// takes a literal endpoint and a purpose for the host's decision record.
pub trait Network: Send + Sync {
    fn connect_tcp(
        &self,
        peer: SocketAddr,
        purpose: &Purpose,
    ) -> NetworkResult<Box<dyn TcpConnection>>;

    fn connect_udp(
        &self,
        peer: SocketAddr,
        purpose: &Purpose,
    ) -> NetworkResult<Box<dyn UdpConnection>>;

    fn serve_rtsp(&self, bind: SocketAddr, purpose: &Purpose)
    -> NetworkResult<Box<dyn RtspServer>>;
}

/// Inbound byte streams for host-owned services that implement their own protocol.
pub trait TcpServiceNetwork: Network {
    fn listen_tcp(&self, bind: SocketAddr, purpose: &Purpose) -> NetworkResult<Box<dyn TcpServer>>;
}

pub trait TcpServer: Send + Sync {
    fn local_addr(&self) -> SocketAddr;

    /// Waits for a peer. The host checks the source IP before returning its stream.
    fn accept(&self) -> NetworkResult<(SocketAddr, Box<dyn TcpConnection>)>;

    /// Transfer an already granted listener to a managed service loop. Older
    /// adapters continue to support blocking service through `accept`.
    fn into_polling(self: Box<Self>) -> io::Result<Box<dyn PollingTcpServer>> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

pub type AcceptedTcp = (SocketAddr, Box<dyn TcpConnection>);

pub trait PollingTcpServer: Send {
    /// None means the listener is idle. A returned peer passed the same host
    /// admission checks as on the blocking API and provides blocking byte I/O.
    fn try_accept(&mut self) -> NetworkResult<Option<AcceptedTcp>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purpose_requires_bounded_log_safe_text() {
        assert_eq!(
            Purpose::new(" Fetch metadata ").unwrap().as_str(),
            "Fetch metadata"
        );
        for invalid in [
            "",
            "\u{a0}",
            "read\nmetadata",
            "metadata\n",
            "read\u{2028}metadata",
            "nul\0",
            &"x".repeat(257),
        ] {
            assert_eq!(Purpose::new(invalid), Err(InvalidPurpose));
        }
    }
}
