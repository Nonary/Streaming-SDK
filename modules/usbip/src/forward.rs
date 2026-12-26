//! Bidirectional bridge between an explicitly selected local usbipd export
//! and a local importing driver. Call over a dedicated authenticated stream
//! with bounded I/O timeouts. Never publishes the daemon or its device list.
use super::{Client, DeviceInfo, InvalidData, Read, Request, Write, handshake, io, list, read};
use std::{
    io::ErrorKind,
    net::{Ipv4Addr, TcpStream},
    thread,
    time::Duration,
};

const VERSION: &[u8; 8] = b"USBFWD01";
const CHUNK: usize = 32 * 1024;
const CLOSE: u32 = u32::MAX;

fn verify(info: &DeviceInfo, vendor: u16, product: u16) -> io::Result<()> {
    if (info.vendor, info.product) != (vendor, product) {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn local(port: u16) -> io::Result<TcpStream> {
    let stream =
        TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), Duration::from_secs(2))?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    Ok(stream)
}

/// Client side. Select exactly one already shared device on the local daemon.
/// Check before claiming it and again on import in case of a hotplug. No
/// bind/unbind, driver installation or administrator operations are performed.
pub fn export(
    wire: &mut (impl Read + Write),
    port: u16,
    bus_id: &str,
    vendor: u16,
    product: u16,
    live: impl Fn() -> bool,
) -> io::Result<()> {
    super::field::<32>(bus_id)?;
    if !live() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let mut selected = list(local(port)?)?
        .into_iter()
        .filter(|d| d.bus_id == bus_id);
    let device = selected.next().ok_or(ErrorKind::NotFound)?;
    verify(&device, vendor, product)?;
    if selected.next().is_some() || !live() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let Client {
        mut stream,
        device: mut imported,
        ..
    } = Client::import(local(port)?, bus_id)?;
    verify(&imported, vendor, product)?;
    if !live() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    // Keep the daemon's device number for the URB headers, but never expose
    // a local path, serial in the path, or physical bus identifier.
    imported.path = "/usb/1-1".into();
    imported.bus_id = "1-1".into();
    imported.interfaces = device.interfaces;
    let mut intro = VERSION.to_vec();
    imported.write(&mut intro, true)?;
    wire.write_all(&intro)?;
    wire.flush()?;
    relay(wire, &mut stream, false, live)
}

/// Host side of a session. Use an application-generated private bus ID for
/// attachment to the local receiver, never a value supplied by the peer.
pub struct Import<W> {
    wire: W,
    device: DeviceInfo,
}

impl<W: Read + Write> Import<W> {
    pub fn accept(mut wire: W, vendor: u16, product: u16, bus_id: &str) -> io::Result<Self> {
        super::field::<32>(bus_id)?;
        if &read::<8>(&mut wire)? != VERSION {
            return Err(InvalidData.into());
        }
        let mut device = DeviceInfo::read(&mut wire, true)?;
        verify(&device, vendor, product)?;
        device.path = "/usb/1-1".into();
        device.bus_id = bus_id.into();
        Ok(Self { wire, device })
    }

    /// Accept a single local management connection. Discard the Import after
    /// a successful import or any transport error. Device listing stays private.
    pub fn serve(
        &mut self,
        receiver: &mut TcpStream,
        live: impl Fn() -> bool,
    ) -> io::Result<Request> {
        if !receiver.peer_addr()?.ip().is_loopback() || !live() {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let request = handshake(receiver, &self.device, false)?;
        if request == Request::Import {
            relay(&mut self.wire, receiver, true, live)?;
        }
        Ok(request)
    }
}

// Both local USB/IP endpoints can have multiple IN, OUT and UNLINK requests
// in flight. Exchange chunks, never wait for an URB to complete. A zero-sized
// frame polls the other direction. One owner drives the TLS stream throughout.
fn relay(
    wire: &mut (impl Read + Write),
    local: &mut TcpStream,
    host: bool,
    live: impl Fn() -> bool,
) -> io::Result<()> {
    let mut buf = vec![0; CHUNK + 4];
    let mut sending = host;
    let mut idle = false;
    loop {
        if !live() {
            wire.write_all(&CLOSE.to_be_bytes())?;
            return wire.flush();
        }
        if sending {
            // Nonblocking reads only. Writes retain the caller's timeout and
            // apply backpressure instead of growing an unbounded URB queue.
            local.set_nonblocking(true)?;
            let result = local.read(&mut buf[4..]);
            local.set_nonblocking(false)?;
            let n = match result {
                Ok(0) => {
                    wire.write_all(&CLOSE.to_be_bytes())?;
                    return wire.flush();
                }
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => 0,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if host && idle && n == 0 {
                thread::sleep(Duration::from_millis(1));
            }
            buf[..4].copy_from_slice(&(n as u32).to_be_bytes());
            wire.write_all(&buf[..4 + n])?;
            wire.flush()?;
        } else {
            let n = u32::from_be_bytes(read(wire)?);
            if n == CLOSE {
                return Ok(());
            }
            if n as usize > CHUNK {
                return Err(InvalidData.into());
            }
            idle = n == 0;
            let data = &mut buf[..n as usize];
            wire.read_exact(data)?;
            if live() {
                local.write_all(data)?;
            }
        }
        sending = !sending;
    }
}
