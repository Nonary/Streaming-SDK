//! Forward just the local user's selection for the lifetime of this stream.
use super::{Cancellation, Paired, Result, TIMEOUT, pinned_tls};
use std::{
    io::{Read, Write},
    net::{SocketAddr, SocketAddrV4, TcpStream},
    sync::Arc,
    thread::{self, JoinHandle},
    time::Duration,
};

const UPGRADE: &[u8] =
    b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: sdk-usbip/1\r\n\r\n";

struct Selection {
    endpoint: SocketAddrV4,
    port: u16,
    bus: String,
    vendor: u16,
    product: u16,
}

impl Selection {
    fn parse(value: &str) -> Option<Self> {
        fn id(s: &str) -> Option<u16> {
            if s.len() != 4 || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            u16::from_str_radix(s, 16).ok()
        }
        let mut fields = value.split(',');
        let endpoint = fields.next()?.parse::<SocketAddrV4>().ok()?;
        let port = fields.next()?;
        let bus = fields.next()?;
        let (vendor, product) = fields.next()?.split_once(':')?;
        if fields.next().is_some()
            || endpoint.port() == 0
            || !port.bytes().all(|c| c.is_ascii_digit())
            || !(1..=31).contains(&bus.len())
            || !bus
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
        {
            return None;
        }
        Some(Self {
            endpoint,
            port: port.parse().ok().filter(|&p| p != 0)?,
            bus: bus.to_owned(),
            vendor: id(vendor)?,
            product: id(product)?,
        })
    }

    fn request(&self, addr: SocketAddr) -> String {
        format!(
            "GET /usbip/v1?vid={:04x}&pid={:04x} HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: sdk-usbip/1\r\n\r\n",
            self.vendor, self.product,
        )
    }

    fn run(self, host: &Paired, stop: &Cancellation) -> Result<()> {
        if stop.stopped() {
            return Ok(());
        }
        println!(
            "[usbip] requesting forwarding for {:04x}:{:04x}",
            self.vendor, self.product
        );
        let addr = host.endpoint.https(host.https_port);
        let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
        let _tracked = stop.track(&tcp)?;
        tcp.set_read_timeout(Some(TIMEOUT))?;
        tcp.set_write_timeout(Some(TIMEOUT))?;
        tcp.set_nodelay(true)?;
        let mut wire = pinned_tls(tcp, addr, &host.identity, &host.host_cert)?;
        wire.write_all(self.request(addr).as_bytes())?;
        confirm_upgrade(&mut wire)?;
        if stop.stopped() {
            return Ok(());
        }
        println!("[usbip] paired host accepted forwarding");
        wire.get_ref()
            .set_read_timeout(Some(Duration::from_secs(15)))?;
        wire.get_ref()
            .set_write_timeout(Some(Duration::from_secs(2)))?;
        streaming_usbip::forward::export(
            &mut wire,
            self.port,
            &self.bus,
            self.vendor,
            self.product,
            || !stop.stopped(),
        )?;
        Ok(())
    }
}

fn confirm_upgrade(wire: &mut impl Read) -> Result<()> {
    // Read exactly the fixed reply. The first binary request can follow it
    // in the same TLS record and must reach the forwarder intact.
    let mut reply = [0; UPGRADE.len()];
    wire.read_exact(&mut reply)?;
    if reply != UPGRADE {
        return Err("host did not accept the USB/IP upgrade".into());
    }
    Ok(())
}

// Cancellation tracks one socket. Keep this independent of GameStream HTTP
// and stop it before releasing the live session, even on early returns.
pub(crate) struct Forwarding {
    stop: Arc<Cancellation>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for Forwarding {
    fn drop(&mut self) {
        self.stop.stop();
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            eprintln!("[usbip] forwarding worker panicked");
        }
    }
}

pub(crate) fn start(host: &Arc<Paired>, session: &Cancellation) -> Option<Forwarding> {
    let key = crate::application().usbip_env?;
    let value = std::env::var_os(key)?;
    let Some(device) = value.to_str().and_then(Selection::parse) else {
        eprintln!("[usbip] invalid device selection, forwarding disabled");
        return None;
    };
    if session.stopped() || host.endpoint.0 != SocketAddr::V4(device.endpoint) {
        return None;
    }
    let host = host.clone();
    let stop = Arc::new(Cancellation::default());
    let cancelled = stop.clone();
    let worker = thread::Builder::new()
        .name("usbip-export".into())
        .spawn(move || {
            if let Err(error) = device.run(&host, &cancelled)
                && !cancelled.stopped()
            {
                eprintln!("[usbip] forwarding failed: {error}");
            }
            println!("[usbip] forwarding ended");
        })
        .map_err(|error| eprintln!("[usbip] could not start forwarding: {error}"))
        .ok()?;
    Some(Forwarding {
        stop,
        worker: Some(worker),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_requires_one_local_device_and_explicit_host() {
        let device = Selection::parse("192.0.2.3:47989,3240,1-2.3,054C:0CE6").unwrap();
        assert_eq!(device.endpoint.to_string(), "192.0.2.3:47989");
        assert_eq!(device.port, 3240);
        assert_eq!(device.bus, "1-2.3");
        assert_eq!(
            device.request("192.0.2.3:47984".parse().unwrap()),
            "GET /usbip/v1?vid=054c&pid=0ce6 HTTP/1.1\r\nHost: 192.0.2.3:47984\r\nConnection: Upgrade\r\nUpgrade: sdk-usbip/1\r\n\r\n"
        );
        for input in [
            "192.0.2.3,3240,1-1,054c:0ce6",
            "192.0.2.3:0,3240,1-1,054c:0ce6",
            "192.0.2.3:47989,0,1-1,054c:0ce6",
            "192.0.2.3:47989,host:3240,1-1,054c:0ce6",
            "192.0.2.3:47989,3240,,054c:0ce6",
            "192.0.2.3:47989,3240,*,054c:0ce6",
            "192.0.2.3:47989,3240,1-1,54c:ce6",
            "192.0.2.3:47989,3240,1-1,054c:+ce6",
            "192.0.2.3:47989,3240,1-1,054c:0ce6,1-2",
        ] {
            assert!(Selection::parse(input).is_none(), "{input}");
        }
    }

    #[test]
    fn only_accept_exact_upgrade_and_leave_first_packet_intact() {
        let packet = b"\x01\x11\x80\x03";
        let response = [UPGRADE, packet].concat();
        let mut wire = response.as_slice();
        confirm_upgrade(&mut wire).unwrap();
        assert_eq!(wire, packet);
        assert!(confirm_upgrade(&mut &UPGRADE[..UPGRADE.len() - 1]).is_err());
        let mut invalid = UPGRADE.to_vec();
        invalid[9] = b'4';
        assert!(confirm_upgrade(&mut invalid.as_slice()).is_err());
    }
}
