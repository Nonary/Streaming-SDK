//! Attach a userspace USB device through the signed MacUSBIP app. No helper
//! installation, discovery, physical device sharing or elevated privileges.
use super::{Device, Request, forward::Import, serve};
use std::{
    io::{self, ErrorKind},
    io::{Read, Write},
    net::{Ipv4Addr, Shutdown, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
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
        let route = Arc::new(Mutex::new(Route::Waiting));
        let worker = route.clone();
        let app = self.clone();
        let task = thread::Builder::new()
            .name("macusbip".into())
            .spawn(move || {
                app.run(
                    &id,
                    &worker,
                    || true,
                    |stream, _| serve(stream, &mut device, false),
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
        self.run(&id, &Mutex::new(Route::Waiting), live, |stream, check| {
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
        if !live() || matches!(*worker.lock().unwrap(), Route::Closed) {
            return Ok(false);
        }
        let mut child = Receiver(
            Command::new(&self.0)
                .args(["--usbip-cli", "attach", &addr.to_string(), id])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?,
        );
        let start = Instant::now();
        loop {
            if !live() || matches!(*worker.lock().unwrap(), Route::Closed) {
                return Ok(false);
            }
            if start.elapsed() > Duration::from_secs(8) {
                return Err(ErrorKind::TimedOut.into());
            }
            if child.0.try_wait()?.is_some() {
                return Err(ErrorKind::ConnectionAborted.into());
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
                if matches!(*state, Route::Closed) {
                    return Ok(false);
                }
                *state = Route::Serving(stream.try_clone()?);
            }
            let result = handle(&mut stream, &live);
            let _ = stream.shutdown(Shutdown::Both);
            let mut state = worker.lock().unwrap();
            if matches!(*state, Route::Closed) {
                return Ok(false);
            }
            *state = Route::Waiting;
            match result {
                Ok(super::Request::List) => continue,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Ok(super::Request::Import) => return Ok(true),
                Err(e) => return Err(e),
            }
        }
    }
}

struct Receiver(Child);
impl Drop for Receiver {
    fn drop(&mut self) {
        // Closing the transport gives the CLI a chance to detach normally.
        for _ in 0..20 {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

enum Route {
    Waiting,
    Serving(TcpStream),
    Closed,
}
/// Owns exactly one receiver process. Drop closes its connection and joins it.
pub struct Attachment {
    route: Arc<Mutex<Route>>,
    task: Option<JoinHandle<io::Result<()>>>,
}
impl Attachment {
    pub fn finished(&self) -> bool {
        self.task.as_ref().is_none_or(|t| t.is_finished())
    }
    pub fn close(&mut self) -> io::Result<()> {
        if let Route::Serving(s) =
            std::mem::replace(&mut *self.route.lock().unwrap(), Route::Closed)
        {
            let _ = s.shutdown(Shutdown::Both);
        }
        if let Some(t) = self.task.take() {
            t.join()
                .map_err(|_| io::Error::other("USB/IP worker failed"))??;
        }
        Ok(())
    }
}
impl Drop for Attachment {
    fn drop(&mut self) {
        let _ = self.close();
    }
}
