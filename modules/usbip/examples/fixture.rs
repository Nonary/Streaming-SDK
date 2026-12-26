//! A one-shot local USB/IP source for testing forwarding without physical hardware.
//! Run `cargo run -p streaming-usbip --example fixture` before starting the client.
//! The only generated input is a small alternating X-axis displacement.
use std::{
    io::{self, Write},
    net::{Ipv4Addr, Shutdown, TcpListener},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use streaming_usbip::{Device, DeviceInfo, Request, Transfer, serve};

const STALL: i32 = -32;
const LIMIT: Duration = Duration::from_secs(60);
const DEVICE: [u8; 18] = [18, 1, 0, 2, 0, 0, 0, 64, 0x09, 0x12, 1, 0, 0, 1, 1, 2, 0, 1];

#[rustfmt::skip]
const REPORT: &[u8] = &[
    0x05, 1, 0x09, 5, 0xa1, 1, // Generic Desktop, Game Pad
    0x09, 0x30, 0x09, 0x31,    // X, Y
    0x15, 0x81, 0x25, 0x7f, 0x75, 8, 0x95, 2, 0x81, 2,
    0x05, 9, 0x19, 1, 0x29, 8, // Eight buttons
    0x15, 0, 0x25, 1, 0x75, 1, 0x95, 8, 0x81, 2, 0xc0,
];
#[rustfmt::skip]
const CONFIG: [u8; 34] = [
    9, 2, 34, 0, 1, 1, 0, 0x80, 50,
    9, 4, 0, 0, 1, 3, 0, 0, 0,
    9, 0x21, 0x11, 1, 0, 1, 0x22, REPORT.len() as u8, 0,
    7, 5, 0x81, 3, 3, 0, 8,
];

#[derive(Default)]
struct Gamepad {
    controls: usize,
    reports: usize,
    idle: u8,
}

impl Device for Gamepad {
    fn info(&self) -> DeviceInfo {
        DeviceInfo {
            path: "/usb/1-1".into(),
            bus_id: "1-1".into(),
            bus: 1,
            number: 1,
            speed: 2,
            vendor: 0x1209,
            product: 0x0001,
            revision: 0x0100,
            class: [0; 3],
            configuration: 1,
            configurations: 1,
            interfaces: vec![[3, 0, 0]],
        }
    }

    fn transfer(&mut self, t: Transfer<'_>, buf: &mut [u8]) -> Result<usize, i32> {
        if t.endpoint == 1 && t.input && buf.len() >= 3 {
            thread::sleep(Duration::from_millis(8));
            let x = if self.reports & 8 == 0 { 4 } else { -4i8 as u8 };
            buf[..3].copy_from_slice(&[x, 0, 0]);
            self.reports += 1;
            return Ok(3);
        }
        let [kind, req, lo, hi, _, _, a, b] = t.setup;
        if t.endpoint != 0 || t.input != (kind & 128 != 0) || !t.data.is_empty() {
            return Err(STALL);
        }
        self.controls += 1;
        let mut reply = |bytes: &[u8]| {
            let n = usize::from(u16::from_le_bytes([a, b]))
                .min(buf.len())
                .min(bytes.len());
            buf[..n].copy_from_slice(&bytes[..n]);
            Ok(n)
        };
        match (kind, req, hi, lo) {
            (0x80, 6, 1, 0) => reply(&DEVICE),
            (0x80, 6, 2, 0) => reply(&CONFIG),
            (0x80, 6, 3, 0) => reply(&[4, 3, 9, 4]),
            (0x80, 6, 3, n @ 1..=2) => {
                let s = if n == 1 {
                    "Streaming SDK"
                } else {
                    "USB/IP Test Gamepad"
                };
                let mut bytes = vec![2 + 2 * s.len() as u8, 3];
                bytes.extend(s.encode_utf16().flat_map(u16::to_le_bytes));
                reply(&bytes)
            }
            (0x81, 6, 0x21, 0) => reply(&CONFIG[18..27]),
            (0x81, 6, 0x22, 0) => reply(REPORT),
            (0x80..=0x82, 0, 0, 0) => reply(&[0; 2]),
            (0x80, 8, 0, 0) => reply(&[1]),
            (0x81, 10, 0, 0) => reply(&[0]),
            (0, 5, 0, _) | (0, 9, 0, 1) | (2, 1, 0, 0) | (1, 11, 0, 0) => Ok(0),
            (0xa1, 1, 1, 0) => reply(&[0; 3]),
            (0xa1, 2, 0, 0) => reply(&[self.idle]),
            (0x21, 10, rate, 0) => {
                self.idle = rate;
                Ok(0)
            }
            _ => Err(STALL),
        }
    }
}

fn connection(listener: &TcpListener, device: &mut Gamepad, start: Instant) -> io::Result<Request> {
    let mut stream = loop {
        if start.elapsed() >= LIMIT {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10))
            }
            Err(e) => return Err(e),
        }
    };
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    let stop = stream.try_clone()?;
    let (done, wait) = mpsc::channel();
    thread::spawn(move || {
        if matches!(
            wait.recv_timeout(LIMIT.saturating_sub(start.elapsed())),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            let _ = stop.shutdown(Shutdown::Both);
        }
    });
    let result = serve(&mut stream, device, true);
    let _ = done.send(());
    result
}

fn main() -> io::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 3240))?;
    listener.set_nonblocking(true)?;
    println!("USBIP READY 127.0.0.1:3240 1-1 1209:0001");
    io::stdout().flush()?;
    let start = Instant::now();
    let mut device = Gamepad::default();
    let mut result = connection(&listener, &mut device, start);
    if matches!(result, Ok(Request::List)) {
        result = connection(&listener, &mut device, start);
    }
    println!(
        "USBIP COMPLETE controls={} reports={} report_bytes={}",
        device.controls,
        device.reports,
        device.reports * 3
    );
    match result? {
        Request::Import => Ok(()),
        Request::List => Err(io::ErrorKind::InvalidData.into()),
    }
}
