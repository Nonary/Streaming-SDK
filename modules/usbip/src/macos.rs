//! Attach a userspace USB device through the signed MacUSBIP app. No helper
//! installation, discovery, physical device sharing or elevated privileges.
mod receiver;
use super::{Device, DeviceInfo, Request, Transfer, forward::Import, serve};
use receiver::{Receiver, Stop};
use std::{
    io::{self, ErrorKind},
    io::{Read, Write},
    net::{Ipv4Addr, Shutdown, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const REQUIREMENT: &str = r#"anchor apple generic and identifier "com.tarekwqasfy.usbip" and certificate leaf[subject.OU] = "9NND3237CS" and entitlement["com.apple.developer.usb.host-controller-interface"] exists"#;

/// Application-owned bundle location, never supplied by a remote client.
#[derive(Clone)]
pub struct MacUsbIp(PathBuf);
impl Default for MacUsbIp {
    fn default() -> Self {
        // Packaged hosts may include the original signed receiver alongside
        // other nested helper apps. Check the same signing requirement for both.
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
            && dir.ends_with("Contents/MacOS")
            && let Some(contents) = dir.parent()
        {
            let bundled = Self::new(contents.join("Helpers/USBIP Client.app"));
            if bundled.0.is_file() {
                return bundled;
            }
        }
        Self::new("/Applications/USBIP Client.app")
    }
}
impl MacUsbIp {
    pub fn new(bundle: impl AsRef<Path>) -> Self {
        Self(bundle.as_ref().join("Contents/MacOS/USBIPMac"))
    }
    pub fn available(&self) -> bool {
        self.0.is_absolute()
            && self.0.is_file()
            && Command::new("/usr/bin/codesign")
                .args(["--verify", "--strict", &format!("-R={REQUIREMENT}")])
                .arg(&self.0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
    }

    /// Start a private loopback export. Use a fresh, unpredictable bus id for
    /// each attachment. The process receives the bus id on its command line.
    /// Returns before OS enumeration. Check finished() and device I/O separately.
    pub fn attach(&self, mut device: impl Device + Send + 'static) -> io::Result<Attachment> {
        let id = device.info().bus_id;
        let route = Arc::new(Mutex::new(Route::default()));
        let worker = route.clone();
        let app = self.clone();
        let task = thread::Builder::new()
            .name("macusbip".into())
            .spawn(move || {
                app.run(
                    &id,
                    &worker,
                    || true,
                    |stream, _| {
                        serve(
                            stream,
                            &mut Export {
                                device: &mut device,
                                route: &worker,
                                draining: None,
                            },
                            false,
                        )
                    },
                )
                .and_then(|imported| {
                    if imported {
                        Err(ErrorKind::ConnectionAborted.into())
                    } else {
                        Ok(())
                    }
                })
            })?;
        Ok(Attachment {
            route,
            task: Some(task),
        })
    }

    /// Attach an authenticated client export until either the transport ends
    /// or the caller revokes the session lease. Blocks the calling thread.
    pub fn forward(
        &self,
        wire: impl Read + Write,
        vendor: u16,
        product: u16,
        live: impl Fn() -> bool,
    ) -> io::Result<()> {
        if !live() {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let mut random = [0u8; 12];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
        let id = format!(
            "1-{:024x}",
            u128::from_le_bytes({
                let mut bytes = [0; 16];
                bytes[..12].copy_from_slice(&random);
                bytes
            })
        );
        let mut import = Import::accept(wire, vendor, product, &id)?;
        self.run(&id, &Mutex::new(Route::default()), live, |stream, check| {
            import.serve(stream, check)
        })?;
        Ok(())
    }

    fn run(
        &self,
        id: &str,
        worker: &Mutex<Route>,
        live: impl Fn() -> bool,
        mut handle: impl FnMut(&mut TcpStream, &dyn Fn() -> bool) -> io::Result<Request>,
    ) -> io::Result<bool> {
        if id.is_empty()
            || id.len() > 31
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        if !self.available() {
            return Err(ErrorKind::PermissionDenied.into());
        }
        if !live() || worker.lock().unwrap().closed {
            return Ok(false);
        }
        let receiver = Receiver::spawn(Command::new(&self.0).args([
            "--usbip-cli",
            "attach",
            &addr.to_string(),
            id,
        ]))?;
        {
            let mut state = worker.lock().unwrap();
            if state.closed {
                drop(state);
                receiver.stop(Stop::BeforeImport)?;
                return Ok(false);
            }
            state.receiver = Some(receiver);
        }
        let result = Self::serve_receiver(worker, listener, live, &mut handle);
        Route::close(worker, Stop::TransportEnded)?;
        result
    }

    fn serve_receiver(
        worker: &Mutex<Route>,
        listener: TcpListener,
        live: impl Fn() -> bool,
        mut handle: impl FnMut(&mut TcpStream, &dyn Fn() -> bool) -> io::Result<Request>,
    ) -> io::Result<bool> {
        let start = Instant::now();
        loop {
            if !live() {
                return Ok(false);
            }
            if start.elapsed() > Duration::from_secs(8) {
                return Err(ErrorKind::TimedOut.into());
            }
            {
                let mut state = worker.lock().unwrap();
                let Some(receiver) = &mut state.receiver else {
                    return Ok(false);
                };
                if receiver.exited()? {
                    return Err(ErrorKind::ConnectionAborted.into());
                }
            }
            let (mut stream, _) = match listener.accept() {
                Ok(s) => s,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(e) => return Err(e),
            };
            // Darwin inherits O_NONBLOCK from the listening socket.
            stream.set_nonblocking(false)?;
            stream.set_nodelay(true)?;
            stream.set_read_timeout(Some(Duration::from_secs(3)))?;
            stream.set_write_timeout(Some(Duration::from_secs(1)))?;
            {
                let mut state = worker.lock().unwrap();
                if state.closed {
                    return Ok(false);
                }
                state.stream = Some(stream.try_clone()?);
            }
            let result = handle(&mut stream, &live);
            let mut state = worker.lock().unwrap();
            if state.closed {
                return Ok(false);
            }
            match result {
                Ok(Request::List) => state.stream = None,
                Err(e) if e.kind() == ErrorKind::NotFound => state.stream = None,
                Ok(Request::Import) => return Ok(true),
                Err(e) => return Err(e),
            }
        }
    }
}

// Keep servicing pending USB requests while MacUSBIP disconnects its port,
// allowing only isolated, neutral virtual devices to complete enumeration.
struct Export<'a, D> {
    device: &'a mut D,
    route: &'a Mutex<Route>,
    draining: Option<bool>,
}

impl<D: Device> Device for Export<'_, D> {
    fn info(&self) -> DeviceInfo {
        self.device.info()
    }

    fn transfer(&mut self, request: Transfer<'_>, input: &mut [u8]) -> Result<usize, i32> {
        if self.route.lock().unwrap().closed
            && !*self
                .draining
                .get_or_insert_with(|| self.device.begin_detach())
        {
            return Err(-108); // USB -ESHUTDOWN
        }
        self.device.transfer(request, input)
    }
}

#[derive(Default)]
struct Route {
    receiver: Option<Receiver>,
    stream: Option<TcpStream>,
    closed: bool,
}

impl Route {
    fn close(worker: &Mutex<Self>, reason: Stop) -> io::Result<()> {
        // Cancellation and transport failure can race. Only the first caller
        // owns teardown. Do not hold the route lock while the CLI drains.
        let (receiver, stream) = {
            let mut state = worker.lock().unwrap();
            state.closed = true;
            (state.receiver.take(), state.stream.take())
        };
        let reason = if stream.is_some() {
            reason
        } else {
            Stop::BeforeImport
        };
        let result = receiver.map_or(Ok(()), |r| r.stop(reason));
        if let Some(stream) = stream {
            let _ = stream.shutdown(Shutdown::Both);
        }
        result
    }
}
/// Owns one receiver. Close or drop requests native detach and joins the export.
pub struct Attachment {
    route: Arc<Mutex<Route>>,
    task: Option<JoinHandle<io::Result<()>>>,
}
impl Attachment {
    pub fn finished(&self) -> bool {
        self.task.as_ref().is_none_or(|t| t.is_finished())
    }
    pub fn close(&mut self) -> io::Result<()> {
        let result = Route::close(&self.route, Stop::Cancel);
        if let Some(t) = self.task.take() {
            t.join()
                .map_err(|_| io::Error::other("USB/IP worker failed"))??;
        }
        result
    }
}
impl Drop for Attachment {
    fn drop(&mut self) {
        let _ = self.close();
    }
}
