use super::Request;
use rustix::{
    net::{
        AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with,
        sockopt::socket_peercred,
    },
    process::geteuid,
};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
    },
    path::Path,
    time::Duration,
};

const CONTROL: &str = "/run/vibeshine/vkms-control.sock";
const SHARED_CONTROL: &str = "/run/vibeshine-virtual-screen/control.sock";
const DEVICE: &str = "/sys/devices/faux/vibeshine/drm";

fn trusted_directories(path: &Path) -> io::Result<()> {
    for directory in path.parent().into_iter().flat_map(Path::ancestors) {
        match fs::symlink_metadata(directory) {
            Ok(meta) if meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o022 == 0 => (),
            // An absent optional shared-pool directory is compatible with the
            // standalone layout; existing ancestors still need verification.
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Untrusted connector broker directory",
                ));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn select_control<'a>(
    shared: &'a Path,
    standalone: &'a Path,
    validate: impl Fn(&Path) -> io::Result<()>,
) -> io::Result<&'a Path> {
    validate(shared)?;
    match fs::symlink_metadata(shared) {
        Ok(_) => Ok(shared),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            validate(standalone)?;
            Ok(standalone)
        }
        Err(error) => Err(error),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Claim {
    Acquired,
    External,
    Unsupported,
    Busy,
}

pub(super) fn verify_source(request: Request) -> io::Result<()> {
    let name = format!("Virtual-{}", request.connector);
    let mut found = false;
    for entry in fs::read_dir(DEVICE)? {
        let entry = entry?;
        let basename = entry.file_name();
        let basename = basename.to_string_lossy();
        let Some(card) = basename
            .strip_prefix("card")
            .and_then(|card| card.parse::<u32>().ok())
        else {
            continue;
        };
        let connector = format!("card{card}-{name}");
        if fs::canonicalize(Path::new("/sys/class/drm").join(&connector)).ok()
            != Some(entry.path().join(connector))
        {
            continue;
        }
        if found || request.card.is_some_and(|selected| selected != card) {
            return Err(io::Error::other(
                "Ambiguous or mismatched managed connector",
            ));
        }
        found = true;
    }
    found
        .then_some(())
        .ok_or_else(|| io::Error::other("Managed connector is unavailable"))
}

pub(super) struct Connection(BufReader<UnixStream>);

impl Connection {
    pub(super) fn open() -> io::Result<Self> {
        let path = select_control(
            Path::new(SHARED_CONTROL),
            Path::new(CONTROL),
            trusted_directories,
        )?;
        Self::open_path(path)
    }

    fn open_path(path: &Path) -> io::Result<Self> {
        let uid = geteuid();
        let metadata = fs::symlink_metadata(path)?;
        if uid.is_root()
            || metadata.uid() != uid.as_raw()
            || metadata.mode() & 0o7777 != 0o600
            || !metadata.file_type().is_socket()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "The connector broker lacks a private control grant",
            ));
        }
        let socket = socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )?;
        connect(&socket, &SocketAddrUnix::new(path)?)?;
        if !socket_peercred(&socket)?.uid.is_root() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "The connector broker is not root-owned",
            ));
        }
        let socket = UnixStream::from(socket);
        socket.set_nonblocking(false)?;
        socket.set_read_timeout(Some(Duration::from_millis(1400)))?;
        socket.set_write_timeout(Some(Duration::from_millis(100)))?;
        Ok(Self(BufReader::new(socket)))
    }

    pub(super) fn claim(&mut self, connector: u32) -> io::Result<Claim> {
        let name = format!("Virtual-{connector}");
        self.0
            .get_mut()
            .write_all(format!("claim {name}\n").as_bytes())?;
        let reply = self.reply()?;
        if reply == format!("OK claimed {name}") {
            Ok(Claim::Acquired)
        } else if reply == format!("EXTERNAL {name}") {
            Ok(Claim::External)
        } else if reply == format!("BUSY {name}") {
            Ok(Claim::Busy)
        } else if reply == "ERROR malformed request" {
            // The original broker rejects this verb before entering the mutation path.
            Ok(Claim::Unsupported)
        } else {
            Err(io::Error::other(
                "The pool did not confirm the connector claim",
            ))
        }
    }

    pub(super) fn release(mut self, connector: u32) -> io::Result<()> {
        self.0
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(3400)))?;
        self.0.get_ref().shutdown(Shutdown::Write)?;
        let expected = format!("OK retired Virtual-{connector}");
        for _ in 0..2 {
            if self.reply()? == expected {
                return Ok(());
            }
        }
        Err(io::Error::other(
            "The pool did not confirm connector retirement",
        ))
    }

    fn reply(&mut self) -> io::Result<String> {
        let mut line = String::new();
        self.0.by_ref().take(128).read_line(&mut line)?;
        if !line.ends_with('\n') {
            return Err(io::Error::other("The broker reply was incomplete"));
        }
        line.pop();
        Ok(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};

    #[test]
    fn control_layout_selection_never_retries_an_unsafe_or_failed_shared_socket() {
        let root =
            std::env::temp_dir().join(format!("vibeshine-display-control-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let shared = root.join("shared.sock");
        let standalone = root.join("standalone.sock");
        let standalone_listener = UnixListener::bind(&standalone).unwrap();
        fs::set_permissions(&standalone, fs::Permissions::from_mode(0o600)).unwrap();
        let choose = || select_control(&shared, &standalone, |_| Ok(()));
        assert_eq!(choose().unwrap(), standalone);
        // The real adapter rejects a socket served by this unprivileged test process.
        assert_eq!(
            Connection::open_path(choose().unwrap())
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::PermissionDenied
        );

        let shared_listener = UnixListener::bind(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o660)).unwrap();
        assert_eq!(choose().unwrap(), shared);
        assert_eq!(
            Connection::open_path(choose().unwrap())
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            Connection::open_path(choose().unwrap())
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        drop(shared_listener);
        assert!(Connection::open_path(choose().unwrap()).is_err());
        assert_eq!(choose().unwrap(), shared);
        assert!(
            select_control(&shared, &standalone, |_| Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "untrusted directory"
            )))
            .is_err()
        );
        drop(standalone_listener);
    }
}
