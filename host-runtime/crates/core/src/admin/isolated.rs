//! An immutable UI generation lives in a separate, non-dumpable process.
//! The only IPC capability is the socketpair created for this exact child.
//! It can send bytes for an existing slot, never select a host operation.
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    process::{Child, Command, Stdio},
    sync::Mutex,
    time::Duration,
};

struct FileInfo {
    slot: u32,
    size: usize,
    digest: [u8; 32],
}
pub(crate) struct Console {
    files: BTreeMap<String, FileInfo>,
    process: Process,
}
struct Process {
    pipe: Mutex<UnixStream>,
    child: Child,
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
#[allow(unsafe_code)]
pub(super) fn image(bytes: &[u8]) -> io::Result<File> {
    // SAFETY: a fixed NUL terminated name, and ownership transfers only
    // after a successful syscall. No file is written to an executable path.
    let fd = unsafe {
        libc::memfd_create(
            c"console-assets".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(bytes)?;
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW;
    // SAFETY: this fd stays owned by file through the entire operation.
    if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, seals) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

impl Console {
    pub(crate) fn from_verified(bytes: Vec<u8>) -> Result<Self, crate::Error> {
        let release = streaming_host_web_console::Console::from_verified(bytes)?;
        let binary = image(include_bytes!(concat!(env!("OUT_DIR"), "/console-worker")))?;
        let (host, worker) = UnixStream::pair()?;
        host.set_read_timeout(Some(Duration::from_secs(5)))?;
        host.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut command = Command::new(format!("/proc/self/fd/{}", binary.as_raw_fd()));
        command
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::from(OwnedFd::from(worker)))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::desktop_identity::restrict_console(&mut command)?;
        let mut process = Process {
            pipe: Mutex::new(host),
            child: command.spawn()?,
        };
        drop(command);
        let pipe = process.pipe.get_mut().map_err(|_| "console unavailable")?;
        let mut ack = [0; 4];
        pipe.read_exact(&mut ack)?;
        if u32::from_le_bytes(ack) != 1 {
            return Err("unconfined console".into());
        }
        let count = u32::try_from(release.files().len())?;
        pipe.write_all(&count.to_le_bytes())?;
        let mut files = BTreeMap::new();
        for (slot, (name, data)) in release.files().enumerate() {
            pipe.write_all(&u32::try_from(data.len())?.to_le_bytes())?;
            pipe.write_all(data)?;
            files.insert(
                name.to_owned(),
                FileInfo {
                    slot: slot as u32,
                    size: data.len(),
                    digest: crate::identity::hash(&[data]),
                },
            );
        }
        pipe.read_exact(&mut ack)?;
        if u32::from_le_bytes(ack) != count {
            return Err("incomplete console".into());
        }
        Ok(Self { files, process })
    }
    pub(crate) fn get(&self, name: &str) -> Option<Vec<u8>> {
        let file = self.files.get(name)?;
        let mut pipe = self.process.pipe.lock().ok()?;
        let mut bytes = vec![0; file.size];
        if pipe.write_all(&file.slot.to_le_bytes()).is_err()
            || pipe.read_exact(&mut bytes).is_err()
            || crate::identity::hash(&[&bytes]) != file.digest
        {
            let _ = pipe.shutdown(std::net::Shutdown::Both);
            return None;
        }
        Some(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_ui_is_confined_and_rejects_unknown_ipc() {
        let mut bundle = b"WEB01\n".to_vec();
        for (name, data) in [
            ("index.html", r#"<script src="/app.js"></script>"#),
            ("app.js", "fixture"),
        ] {
            bundle.extend_from_slice(&(name.len() as u16).to_le_bytes());
            bundle.extend_from_slice(&(data.len() as u32).to_le_bytes());
            bundle.extend_from_slice(name.as_bytes());
            bundle.extend_from_slice(data.as_bytes());
        }
        let mut ui = Console::from_verified(bundle).unwrap();
        let pid = ui.process.child.id();
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        let uid = rustix::process::getuid().as_raw();
        assert_ne!(uid, 0);
        assert!(status.contains(&format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n")));
        for entry in [
            "NoNewPrivs:\t1",
            "Seccomp:\t2",
            "CapEff:\t0000000000000000",
            "CapPrm:\t0000000000000000",
        ] {
            assert!(status.contains(entry));
        }
        assert_eq!(ui.get("app.js").as_deref(), Some(&b"fixture"[..]));
        assert!(ui.get("not-in-release").is_none());
        let pipe = ui.process.pipe.get_mut().unwrap();
        assert!(pipe.local_addr().unwrap().is_unnamed());
        assert!(pipe.peer_addr().unwrap().is_unnamed());
        pipe.write_all(&u32::MAX.to_le_bytes()).unwrap();
        assert_eq!(pipe.read(&mut [0]).unwrap(), 0);
        assert!(!ui.process.child.wait().unwrap().success());
        assert!(ui.get("app.js").is_none());
    }
}
