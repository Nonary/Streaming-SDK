//! Local forwarding to the process holding the log writer lock.
use super::{Command, MAX_RECORD_BYTES, QUEUE_RECORDS, StoredLog, accepts};
use std::fs;
#[cfg(not(target_os = "macos"))]
use std::fs::File;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const SOCKET_NAME: &str = ".writer.sock";

// A short procfs path avoids Unix socket pathname limits for deep data directories.
// Keep the directory descriptor open until the bind, send or reply completes.
#[cfg(not(target_os = "macos"))]
fn socket_path(directory: &Path, name: &str) -> io::Result<(File, PathBuf)> {
    let file = File::open(directory)?;
    #[cfg(target_os = "linux")]
    let path = {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!(
            "/proc/{}/fd/{}/{}",
            std::process::id(),
            file.as_raw_fd(),
            name
        ))
    };
    #[cfg(not(target_os = "linux"))]
    let path = directory.join(name);
    Ok((file, path))
}

// Darwin has a 104-byte sun_path and no procfs. Keep the actual socket
// in the private log directory. A temporary, short alias is needed only
// while a bind, send, or flush reply uses an overlong name.
#[cfg(target_os = "macos")]
struct Alias(PathBuf);

#[cfg(target_os = "macos")]
impl Drop for Alias {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("d"));
        let _ = fs::remove_dir(&self.0);
    }
}

#[cfg(target_os = "macos")]
fn socket_path(directory: &Path, name: &str) -> io::Result<(Option<Alias>, PathBuf)> {
    use std::os::unix::fs::{DirBuilderExt, symlink};

    let path = directory.join(name);
    if path.as_os_str().len() < 104 {
        return Ok((None, path));
    }
    let canonical = directory.canonicalize()?;
    let mut nonce = [0; 12];
    getrandom::fill(&mut nonce).map_err(io::Error::other)?;
    let root =
        Path::new("/private/tmp").join(format!("shp-{}", data_encoding::HEXLOWER.encode(&nonce)));
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let alias = Alias(root);
    let link = alias.0.join("d");
    symlink(canonical, &link)?;
    Ok((Some(alias), link.join(name)))
}

/// The caller holds the writer lock until this owner has been dropped.
pub(super) struct Owner {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    path: PathBuf,
}

impl Owner {
    pub(super) fn bind(
        directory: &Path,
        dropped: Arc<AtomicU64>,
        policy: Arc<Mutex<(u64, u8)>>,
    ) -> io::Result<(Self, mpsc::Receiver<Command>)> {
        let path = directory.join(SOCKET_NAME);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(&path)?,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "log socket path is occupied",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        let (_directory, bind_path) = socket_path(directory, SOCKET_NAME)?;
        let socket = UnixDatagram::bind(&bind_path)?;
        if let Err(error) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        socket.set_write_timeout(Some(Duration::from_millis(100)))?;
        if let Err(error) = socket.set_read_timeout(Some(Duration::from_millis(100))) {
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let (sender, receiver) = mpsc::sync_channel(QUEUE_RECORDS);
        let worker = thread::Builder::new()
            .name("plugin-log-forward".into())
            .spawn(move || {
                let mut buffer = vec![0; MAX_RECORD_BYTES + 2];
                while !worker_stop.load(Ordering::Relaxed) {
                    match socket.recv_from(&mut buffer) {
                        Ok((size, _))
                            if size > 1
                                && size <= MAX_RECORD_BYTES + 1
                                && buffer[0] == b'R'
                                && buffer[size - 1] == b'\n' =>
                        {
                            let record = &buffer[1..size];
                            if serde_json::from_slice::<StoredLog>(record).is_ok_and(|event| {
                                accepts(
                                    &event,
                                    policy.lock().unwrap_or_else(|error| error.into_inner()).1,
                                )
                            }) && sender.try_send(Command::Record(record.to_vec())).is_err()
                            {
                                dropped.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Ok((10, _)) if buffer[0] == b'P' && buffer[9] <= 6 => {
                            let revision = u64::from_le_bytes(buffer[1..9].try_into().unwrap());
                            let mut current =
                                policy.lock().unwrap_or_else(|error| error.into_inner());
                            if revision >= current.0 {
                                *current = (revision, buffer[9]);
                            }
                        }
                        Ok((1, peer)) if buffer[0] == b'F' => {
                            if let Some(path) = peer.as_pathname() {
                                let (reply, done) = mpsc::sync_channel(1);
                                if sender.try_send(Command::Flush(reply)).is_ok()
                                    && matches!(
                                        done.recv_timeout(Duration::from_millis(2400)),
                                        Ok(true)
                                    )
                                {
                                    let _ = socket.send_to(b"F", path);
                                }
                            }
                        }
                        Ok(_) => (),
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::WouldBlock
                                    | io::ErrorKind::TimedOut
                                    | io::ErrorKind::Interrupted
                            ) => {}
                        Err(_) => break,
                    }
                }
            });
        match worker {
            Ok(thread) => Ok((
                Self {
                    stop,
                    thread: Some(thread),
                    path,
                },
                receiver,
            )),
            Err(error) => {
                let _ = fs::remove_file(&path);
                Err(error)
            }
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

pub(super) fn probe(directory: &Path) -> io::Result<()> {
    let socket = UnixDatagram::unbound()?;
    socket.set_nonblocking(true)?;
    let (_directory, path) = socket_path(directory, SOCKET_NAME)?;
    socket.send_to(b"H", path)?;
    Ok(())
}

pub(super) fn send_policy(directory: &Path, policy: (u64, u8)) -> io::Result<()> {
    let socket = UnixDatagram::unbound()?;
    socket.set_nonblocking(true)?;
    let mut message = [0u8; 10];
    message[0] = b'P';
    message[1..9].copy_from_slice(&policy.0.to_le_bytes());
    message[9] = policy.1;
    let (_directory, path) = socket_path(directory, SOCKET_NAME)?;
    socket.send_to(&message, path)?;
    Ok(())
}

pub(super) fn send(directory: &Path, record: &[u8]) -> io::Result<()> {
    let socket = UnixDatagram::unbound()?;
    socket.set_nonblocking(true)?;
    let mut message = Vec::with_capacity(record.len() + 1);
    message.push(b'R');
    message.extend_from_slice(record);
    let (_directory, path) = socket_path(directory, SOCKET_NAME)?;
    socket.send_to(&message, path)?;
    Ok(())
}

/// Acknowledged after the owner has processed earlier datagrams and synced its batch.
pub(super) fn flush(directory: &Path) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        ".log-flush-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let path = directory.join(&name);
    let (_directory, bind_path) = socket_path(directory, &name)?;
    let socket = UnixDatagram::bind(&bind_path)?;
    let result = (|| {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        socket.set_read_timeout(Some(Duration::from_millis(2600)))?;
        socket.set_write_timeout(Some(Duration::from_millis(100)))?;
        let (_server_directory, server_path) = socket_path(directory, SOCKET_NAME)?;
        socket.send_to(b"F", server_path)?;
        let mut response = [0u8; 1];
        if socket.recv(&mut response)? != 1 || response != *b"F" {
            return Err(io::Error::other("invalid log flush response"));
        }
        Ok(())
    })();
    let _ = fs::remove_file(path);
    result
}
