//! Outbound media for an isolated Linux worker. The host owns each Internet socket.
//! Each send is one UDP datagram or an entire chunk of the TCP byte stream.
use super::{Network, NetworkError, Purpose, TcpConnection, UdpConnection};
use crate::worker_frame::{receive, send};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;

const CONTROL_LIMIT: usize = 2048;
const MAX_CHUNK: usize = 65535;
const MAX_SENDERS: usize = 64;
static CHANNEL: Mutex<Option<UnixStream>> = Mutex::new(None);

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum Transport {
    Udp,
    Tcp,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Request {
    Open {
        transport: Transport,
        peer: SocketAddr,
        purpose: String,
    },
    Close {
        id: u64,
    },
}

// Only setup uses JSON. Packet data stays binary.
const CONTROL: u8 = 1;
const PACKET: u8 = 2;

#[derive(Debug, Serialize, Deserialize)]
pub enum OpenError {
    Denied { reason: String, audit_id: u64 },
    NetworkIo { message: String, audit_id: u64 },
    Unavailable(String),
}
impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied { reason, audit_id } => write!(f, "{reason} (audit {audit_id})"),
            Self::NetworkIo { message, audit_id } => write!(f, "{message} (audit {audit_id})"),
            Self::Unavailable(message) => f.write_str(message),
        }
    }
}
impl std::error::Error for OpenError {}
impl From<NetworkError> for OpenError {
    fn from(error: NetworkError) -> Self {
        match error {
            NetworkError::Denied { reason, audit_id } => Self::Denied {
                reason: reason.into(),
                audit_id,
            },
            NetworkError::Io { source, audit_id } => Self::NetworkIo {
                message: source.to_string(),
                audit_id,
            },
        }
    }
}

fn bootstrap() -> io::Result<UnixStream> {
    crate::worker_channels::take(b'N', "VIBESHINE_STREAMING_CHANNEL")
}

fn exchange<T>(call: impl FnOnce(&mut UnixStream) -> io::Result<T>) -> io::Result<T> {
    let mut channel = CHANNEL
        .lock()
        .map_err(|_| io::Error::other("worker network lock poisoned"))?;
    if channel.is_none() {
        *channel = Some(bootstrap()?);
    }
    let stream = channel.as_mut().unwrap();
    let result = call(stream);
    if result.is_err() {
        // A partial exchange cannot safely be resumed, including on another handle.
        let _ = stream.shutdown(Shutdown::Both);
    }
    result
}

pub struct StreamingSender {
    id: u64,
    transport: Transport,
}

impl StreamingSender {
    pub fn connect(
        transport: Transport,
        peer: SocketAddr,
        purpose: &Purpose,
    ) -> Result<Self, OpenError> {
        let id = exchange(|stream| {
            stream.write_all(&[CONTROL])?;
            send(
                stream,
                &Request::Open {
                    transport,
                    peer,
                    purpose: purpose.as_str().into(),
                },
                CONTROL_LIMIT,
            )?;
            receive::<Result<u64, OpenError>>(stream, CONTROL_LIMIT)?
                .ok_or(io::ErrorKind::UnexpectedEof.into())
        })
        .map_err(|e| OpenError::Unavailable(e.to_string()))??;
        Ok(Self { id, transport })
    }

    /// Returns after the host socket accepted the bytes. An empty UDP datagram is valid.
    pub fn send(&self, bytes: &[u8]) -> io::Result<()> {
        if matches!(self.transport, Transport::Udp) && bytes.len() > MAX_CHUNK {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "UDP datagram exceeds 65535 bytes",
            ));
        }
        exchange(|stream| {
            // Keep a single TCP write ordered across IPC chunks. Empty writes
            // also go through so a zero-length UDP datagram reaches its peer.
            let mut remaining = bytes;
            loop {
                let (chunk, rest) = remaining.split_at(remaining.len().min(MAX_CHUNK));
                let mut header = [0; 11];
                header[0] = PACKET;
                header[1..9].copy_from_slice(&self.id.to_be_bytes());
                header[9..].copy_from_slice(&(chunk.len() as u16).to_be_bytes());
                stream.write_all(&header)?;
                stream.write_all(chunk)?;
                let mut code = [0; 4];
                stream.read_exact(&mut code)?;
                let errno = i32::from_be_bytes(code);
                if errno != 0 {
                    return Ok(Err(io::Error::from_raw_os_error(errno)));
                }
                if rest.is_empty() {
                    return Ok(Ok(()));
                }
                remaining = rest;
            }
        })?
    }
}

impl Drop for StreamingSender {
    fn drop(&mut self) {
        if let Err(e) = exchange(|stream| {
            stream.write_all(&[CONTROL])?;
            send(stream, &Request::Close { id: self.id }, CONTROL_LIMIT)
        }) && !matches!(
            e.kind(),
            io::ErrorKind::BrokenPipe
                | io::ErrorKind::NotConnected
                | io::ErrorKind::ConnectionReset
        ) {
            // Closing the private channel also releases all of its host sockets.
            crate::lifecycle::CleanupFailure::new(format!(
                "Closing the sender channel failed ({})",
                e.kind()
            ))
            .warn(
                &crate::logging::worker::logger(),
                "Could not confirm streaming sender release",
                "The host releases remaining sockets when this worker disconnects.",
            );
        }
    }
}

enum Socket {
    Udp(Box<dyn UdpConnection>),
    Tcp(Box<dyn TcpConnection>),
}

fn open_sender(
    network: &dyn Network,
    sockets: &mut BTreeMap<u64, Socket>,
    next_id: &mut u64,
    transport: Transport,
    peer: SocketAddr,
    purpose: &str,
) -> Result<u64, OpenError> {
    let purpose = Purpose::new(purpose).map_err(|e| OpenError::Unavailable(e.to_string()))?;
    if sockets.len() >= MAX_SENDERS {
        return Err(OpenError::Unavailable(
            "too many open streaming senders".into(),
        ));
    }
    let id = next_id
        .checked_add(1)
        .ok_or_else(|| OpenError::Unavailable("sender IDs exhausted".into()))?;
    let socket = match transport {
        Transport::Udp => Socket::Udp(network.connect_udp(peer, &purpose)?),
        Transport::Tcp => Socket::Tcp(network.connect_tcp(peer, &purpose)?),
    };
    sockets.insert(id, socket);
    *next_id = id;
    Ok(id)
}

/// Host side of a private, worker-bound channel. Never transfer Internet socket
/// descriptors into a sandbox, since a native worker could redirect one.
pub fn serve(mut stream: UnixStream, network: &dyn Network) -> io::Result<()> {
    let mut sockets = BTreeMap::new();
    let mut next_id = 0u64;
    let mut data = vec![0; MAX_CHUNK];
    let mut kind = [0];
    while stream.read(&mut kind)? != 0 {
        match kind[0] {
            CONTROL => {
                match receive(&mut stream, CONTROL_LIMIT)?.ok_or(io::ErrorKind::UnexpectedEof)? {
                    Request::Open {
                        transport,
                        peer,
                        purpose,
                    } => {
                        let result = open_sender(
                            network,
                            &mut sockets,
                            &mut next_id,
                            transport,
                            peer,
                            &purpose,
                        );
                        send(&mut stream, &result, CONTROL_LIMIT)?;
                    }
                    Request::Close { id } => {
                        sockets.remove(&id);
                    }
                }
            }
            PACKET => {
                let mut id = [0; 8];
                let mut size = [0; 2];
                stream.read_exact(&mut id)?;
                stream.read_exact(&mut size)?;
                let bytes = &mut data[..u16::from_be_bytes(size) as usize];
                stream.read_exact(bytes)?;
                let id = u64::from_be_bytes(id);
                let status = match sockets.get_mut(&id) {
                    Some(Socket::Udp(socket)) => socket.send(bytes).map(|_| ()),
                    Some(Socket::Tcp(socket)) => socket.write_all(bytes),
                    None => Err(io::Error::from_raw_os_error(
                        rustix::io::Errno::BADF.raw_os_error(),
                    )),
                };
                if status.is_err() && matches!(sockets.get(&id), Some(Socket::Tcp(_))) {
                    // write_all may have partially sent a chunk.
                    sockets.remove(&id);
                }
                let errno = status.err().map_or(0, |e| {
                    e.raw_os_error()
                        .unwrap_or(rustix::io::Errno::IO.raw_os_error())
                });
                stream.write_all(&errno.to_be_bytes())?;
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
    }
    Ok(())
}
