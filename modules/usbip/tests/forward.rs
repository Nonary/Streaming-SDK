//! Drive both sides of the bridge on private loopback ports, without an OS driver.
use std::{
    io::{self, Cursor, ErrorKind},
    net::{Ipv4Addr, TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};
use streaming_usbip::{
    Client, Device, DeviceInfo, Request, Transfer,
    forward::{Import, export},
    serve,
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn socket(s: TcpStream) -> io::Result<TcpStream> {
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(TIMEOUT))?;
    s.set_write_timeout(Some(TIMEOUT))?;
    Ok(s)
}

fn pair() -> io::Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let client = socket(TcpStream::connect(listener.local_addr()?)?)?;
    Ok((client, socket(listener.accept()?.0)?))
}

#[derive(Default)]
struct Echo {
    product: u16,
    last: Vec<u8>,
}

impl Device for Echo {
    fn info(&self) -> DeviceInfo {
        DeviceInfo {
            path: "/private/device-name".into(),
            bus_id: "2-7".into(),
            bus: 2,
            number: 7,
            speed: 2,
            vendor: 0x1209,
            product: self.product,
            revision: 1,
            class: [0; 3],
            configuration: 1,
            configurations: 1,
            interfaces: vec![[3, 0, 0]],
        }
    }

    fn transfer(&mut self, t: Transfer<'_>, input: &mut [u8]) -> Result<usize, i32> {
        assert_eq!(t.endpoint, 1);
        if t.input {
            input.copy_from_slice(&self.last);
        } else {
            self.last = t.data.to_vec();
        }
        Ok(self.last.len())
    }
}

// The second identity can change between listing and import, as on a hotplug.
fn daemon(products: &'static [u16]) -> io::Result<(u16, thread::JoinHandle<io::Result<()>>)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let task = thread::spawn(move || {
        let start = Instant::now();
        let mut device = Echo::default();
        for (&product, request) in products.iter().zip([Request::List, Request::Import]) {
            device.product = product;
            let mut stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break socket(s)?,
                    Err(e) if e.kind() == ErrorKind::WouldBlock && start.elapsed() < TIMEOUT => {
                        thread::sleep(Duration::from_millis(1))
                    }
                    Err(e) => return Err(e),
                }
            };
            stream.set_nonblocking(false)?;
            assert_eq!(serve(&mut stream, &mut device, true)?, request);
        }
        Ok(())
    });
    Ok((port, task))
}

#[test]
fn remapped_import_forwards_both_directions_across_frame_boundaries() -> io::Result<()> {
    let (port, daemon) = daemon(&[1, 1])?;
    let (mut client, host) = pair()?;
    let start = Instant::now();
    let live = move || start.elapsed() < TIMEOUT;
    let sender = thread::spawn(move || export(&mut client, port, "2-7", 0x1209, 1, live));
    let mut import = Import::accept(host, 0x1209, 1, "99-1")?;
    let (driver, mut receiver) = pair()?;
    let bridge = thread::spawn(move || import.serve(&mut receiver, live));
    let mut device = Client::import(driver, "99-1")?;
    assert_eq!(device.device().path, "/usb/1-1");
    assert_eq!((device.device().bus, device.device().number), (2, 7));
    let payload = (0..40_000).map(|i| i as u8).collect::<Vec<_>>();
    let out = Transfer {
        endpoint: 1,
        input: false,
        setup: [0; 8],
        length: payload.len(),
        data: &payload,
        interval: 0,
    };
    let sent = device.submit(out)?;
    assert_eq!((sent.status, sent.actual), (0, payload.len()));
    let received = device.submit(Transfer {
        input: true,
        data: &[],
        ..out
    })?;
    assert_eq!(received.status, 0);
    assert_eq!(received.data, payload);
    drop(device);
    assert_eq!(bridge.join().unwrap()?, Request::Import);
    sender.join().unwrap()?;
    daemon.join().unwrap()?;
    Ok(())
}

#[test]
fn wrong_product_at_listing_or_import_never_reaches_peer() -> io::Result<()> {
    for products in [&[2][..], &[1, 2][..]] {
        let (port, daemon) = daemon(products)?;
        let mut wire = Cursor::new(Vec::new());
        let error = export(&mut wire, port, "2-7", 0x1209, 1, || true).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert!(wire.into_inner().is_empty());
        daemon.join().unwrap()?;
    }
    Ok(())
}

#[test]
fn revocation_closes_an_idle_export_without_a_new_transfer() -> io::Result<()> {
    use std::io::Read;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let (port, daemon) = daemon(&[1, 1])?;
    let (mut client, host) = pair()?;
    let sender = thread::spawn(move || export(&mut client, port, "2-7", 0x1209, 1, || true));
    let mut import = Import::accept(host, 0x1209, 1, "99-1")?;
    let (mut driver, mut receiver) = pair()?;
    let grant = Arc::new(AtomicBool::new(true));
    let live = grant.clone();
    let bridge =
        thread::spawn(move || import.serve(&mut receiver, || live.load(Ordering::Acquire)));
    let _device = Client::import(&mut driver, "99-1")?;
    grant.store(false, Ordering::Release);
    assert_eq!(driver.read(&mut [0])?, 0);
    assert_eq!(bridge.join().unwrap()?, Request::Import);
    sender.join().unwrap()?;
    daemon.join().unwrap()?;
    Ok(())
}
