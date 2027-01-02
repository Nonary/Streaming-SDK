//! Launch only in an existing, unprivileged desktop account. The trusted
//! launcher chooses the account before the host starts. Never select a UID
//! from configuration, the environment, an RPC or a client-supplied name.
use std::{fs, io, os::unix::fs::MetadataExt, process::Command};

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "No verified non-elevated desktop user is available",
    )
}

fn same_identity(uids: [u32; 3], gids: [u32; 3]) -> io::Result<u32> {
    let uid = uids[0];
    let gid = gids[0];
    if uid == 0 || gid == 0 || uids != [uid; 3] || gids != [gid; 3] {
        return Err(denied());
    }
    Ok(uid)
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn ids() -> io::Result<u32> {
    let (mut u, mut e, mut s, mut g, mut eg, mut sg) = (0, 0, 0, 0, 0, 0);
    // SAFETY: the kernel fills six independent, live scalar outputs.
    if unsafe {
        libc::getresuid(&mut u, &mut e, &mut s) != 0
            || libc::getresgid(&mut g, &mut eg, &mut sg) != 0
    } {
        return Err(io::Error::last_os_error());
    }
    same_identity([u, e, s], [g, eg, sg])
}

#[cfg(target_os = "linux")]
fn desktop(uid: u32) -> io::Result<()> {
    let runtime = fs::symlink_metadata(format!("/run/user/{uid}"))?;
    let parent = fs::symlink_metadata("/run/user")?;
    if !parent.is_dir()
        || parent.uid() != 0
        || parent.mode() & 0o022 != 0
        || !runtime.is_dir()
        || runtime.uid() != uid
        || runtime.mode() & 0o077 != 0
    {
        return Err(denied());
    }
    // A lingering user manager alone does not establish a signed-in user.
    fn record(path: String) -> io::Result<String> {
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_file() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err(denied());
        }
        fs::read_to_string(path)
    }
    let login = record(format!("/run/systemd/users/{uid}"))?;
    let display = login
        .lines()
        .find_map(|line| line.strip_prefix("DISPLAY="))
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .ok_or_else(denied)?;
    let session = record(format!("/run/systemd/sessions/{display}"))?;
    if !interactive(uid, &session) {
        return Err(denied());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn interactive(uid: u32, session: &str) -> bool {
    let has = |item: &str| session.lines().any(|line| line == item);
    has(&format!("UID={uid}"))
        && has("ACTIVE=1")
        && has("IS_DISPLAY=1")
        && (has("CLASS=user") || has("CLASS=user-early") || has("CLASS=user-light"))
        && (has("TYPE=wayland") || has("TYPE=x11"))
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn ids() -> io::Result<u32> {
    // SAFETY: Darwin reports prior set-id transitions even after a drop.
    if unsafe { libc::issetugid() } != 0 {
        return Err(denied());
    }
    use rustix::process::{getegid, geteuid, getgid, getuid};
    let u = getuid().as_raw();
    let g = getgid().as_raw();
    same_identity([u, geteuid().as_raw(), u], [g, getegid().as_raw(), g])
}

#[cfg(target_os = "macos")]
fn desktop(uid: u32) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    let console = fs::symlink_metadata("/dev/console")?;
    if !console.file_type().is_char_device() || console.uid() != uid {
        return Err(denied());
    }
    Ok(())
}

pub(crate) fn verify() -> io::Result<u32> {
    let uid = ids()?;
    desktop(uid)?;
    Ok(uid)
}

pub(crate) fn restrict(command: &mut Command) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    if let Some(channel) = broker::WORKER.get() {
        let uid = ids()?;
        let runtime = fs::symlink_metadata(format!("/run/user/{uid}"))?;
        if !runtime.is_dir() || runtime.uid() != uid || runtime.mode() & 0o077 != 0 {
            return Err(denied());
        }
        broker::check(channel)?;
        return confine(command, uid);
    }
    confine(command, verify()?)
}

#[cfg(target_os = "linux")]
pub(crate) fn restrict_console(command: &mut Command) -> io::Result<()> {
    // A user service can serve the console before a desktop is available.
    confine(command, ids()?)
}

#[allow(unsafe_code)]
fn confine(command: &mut Command, uid: u32) -> io::Result<()> {
    for key in [
        "STREAMING_ADMIN_RECOVERY_SHA256",
        "STREAMING_ADMIN_DNS",
        "STREAMING_ADMIN_KEY",
        "STREAMING_ADMIN_CERT",
    ] {
        command.env_remove(key);
    }
    #[cfg(target_os = "linux")]
    {
        use rustix::thread::{self, CapabilitySet, CapabilitySets};
        use std::os::unix::process::CommandExt;
        // SAFETY: only direct kernel calls and scalar comparisons run after
        // fork. Fail the spawn before any shell or user program can run.
        unsafe {
            command.pre_exec(move || {
                if libc::getuid() != uid || libc::geteuid() != uid {
                    return Err(io::Error::from_raw_os_error(libc::EPERM));
                }
                thread::set_no_new_privs(true)?;
                thread::clear_ambient_capability_set()?;
                let empty = CapabilitySet::empty();
                thread::set_capabilities(
                    None,
                    CapabilitySets {
                        effective: empty,
                        permitted: empty,
                        inheritable: empty,
                    },
                )?;
                if libc::syscall(
                    libc::SYS_close_range,
                    3u32,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(target_os = "macos")]
    let _ = uid;
    Ok(())
}

// The isolated Linux worker has a private /run and remapped ownership. Only
// the original console can check logind. No username or UID comes off the wire.
#[cfg(target_os = "linux")]
mod broker {
    use super::*;
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
        sync::{Mutex, OnceLock},
        time::Duration,
    };
    pub(super) static WORKER: OnceLock<Mutex<UnixStream>> = OnceLock::new();

    pub(super) fn check(channel: &Mutex<UnixStream>) -> io::Result<()> {
        let mut stream = channel.lock().map_err(|_| denied())?;
        let mut result = [0];
        if stream
            .write_all(b"?")
            .and_then(|_| stream.read_exact(&mut result))
            .is_err()
        {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return Err(denied());
        }
        if result != [1] {
            return Err(denied());
        }
        Ok(())
    }

    fn respond(mut stream: UnixStream, mut verified: impl FnMut() -> bool) {
        let mut request = [0];
        while stream.read_exact(&mut request).is_ok() && request == *b"?" {
            if stream.write_all(&[u8::from(verified())]).is_err() {
                break;
            }
        }
    }

    /// Run outside the seat. Recheck the original active login for every
    /// launch, preparation and cleanup command, never cache an approval.
    pub fn serve_desktop_verification(stream: UnixStream) -> io::Result<()> {
        let uid = verify()?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        std::thread::Builder::new()
            .name("desktop-identity".into())
            .spawn(move || respond(stream, || verify().ok() == Some(uid)))?;
        Ok(())
    }

    /// Called once by the verified private worker entry point, never by the
    /// normal host. Its peer must be the same account outside the PID namespace.
    #[allow(unsafe_code)]
    pub fn install_desktop_verification(stream: UnixStream) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        // SO_PEERCRED returns pid 0 for a peer outside our PID namespace.
        // Read it as libc::pid_t, not a nonzero Pid.
        let mut peer = libc::ucred {
            pid: -1,
            uid: 0,
            gid: 0,
        };
        let mut len = size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: the descriptor is live and both output buffers match SO_PEERCRED.
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut peer).cast(),
                &mut len,
            )
        };
        if result != 0
            || len as usize != size_of::<libc::ucred>()
            || std::process::id() != 2
            || peer.uid != ids()?
            || peer.pid != 0
        {
            return Err(denied());
        }
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        WORKER.set(Mutex::new(stream)).map_err(|_| denied())
    }
    #[test]
    fn approval_is_never_reused_after_logout_or_channel_loss() {
        let (parent, worker) = UnixStream::pair().unwrap();
        let channel = Mutex::new(worker);
        let thread = std::thread::spawn(move || {
            let mut first = true;
            respond(parent, || std::mem::take(&mut first))
        });
        check(&channel).unwrap();
        assert!(check(&channel).is_err());
        drop(channel);
        thread.join().unwrap();
        let (parent, worker) = UnixStream::pair().unwrap();
        drop(parent);
        assert!(check(&Mutex::new(worker)).is_err());
    }
}
#[cfg(target_os = "linux")]
pub use broker::{install_desktop_verification, serve_desktop_verification};

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_service_or_mixed_credentials() {
        for (uids, gids) in [
            ([0; 3], [0; 3]),
            ([501, 501, 0], [20; 3]),
            ([501; 3], [20, 0, 20]),
            ([501, 502, 501], [20; 3]),
        ] {
            assert!(same_identity(uids, gids).is_err());
        }
        assert!(desktop(u32::MAX).is_err());
        #[cfg(target_os = "linux")]
        {
            let fixture = "UID=501\nACTIVE=1\nIS_DISPLAY=1\nCLASS=user\nTYPE=wayland";
            assert!(interactive(501, fixture));
            assert!(!interactive(502, fixture));
            assert!(!interactive(501, ""));
            for field in ["ACTIVE=1", "IS_DISPLAY=1", "TYPE=wayland", "CLASS=user"] {
                assert!(!interactive(501, &fixture.replace(field, "")));
            }
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn ordinary_child_has_desktop_uid_no_capabilities_and_no_privilege_gain() {
        let uid = verify().unwrap();
        let mut child = Command::new("/bin/cat");
        child.arg("/proc/self/status");
        restrict(&mut child).unwrap();
        let out = child.output().unwrap();
        assert!(out.status.success());
        let report = String::from_utf8(out.stdout).unwrap();
        for field in ["CapInh", "CapPrm", "CapEff", "CapAmb"] {
            assert!(report.contains(&format!("{field}:\t0000000000000000")));
        }
        assert!(report.contains(&format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n")));
        assert!(report.contains("NoNewPrivs:\t1\n"));
    }
}
