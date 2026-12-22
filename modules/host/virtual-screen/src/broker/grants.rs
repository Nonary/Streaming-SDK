use super::pool::{denied, require_trusted_dir, verified_denial};
use rustix::fs::{Mode, OFlags, open};
use std::fs::{self, File, Metadata};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

pub(super) const CAPTURE: &str = "/run/vibeshine-virtual-screen/capture.sock";
const CONTROL: &str = "/run/vibeshine/vkms-control.sock";

fn verify_socket_directory(path: &Path, uid: u32) -> io::Result<()> {
    if uid == 0 || uid == u32::MAX {
        return Err(denied(
            "virtual capture requires an assigned non-root service UID",
        ));
    }
    for directory in path.parent().into_iter().flat_map(Path::ancestors) {
        require_trusted_dir(directory, 0)?;
    }
    Ok(())
}

fn verify_metadata(metadata: &Metadata, uid: u32) -> io::Result<()> {
    if !metadata.file_type().is_socket()
        || metadata.uid() != uid
        || metadata.mode() & 0o7777 != 0o600
    {
        return Err(denied(
            "socket must be owned exclusively by the assigned service UID with mode 0600",
        ));
    }
    Ok(())
}

pub(super) fn verify_socket_owner(path: &Path, uid: u32) -> io::Result<()> {
    verify_socket_directory(path, uid)?;
    verify_metadata(&fs::symlink_metadata(path)?, uid)
}

struct SocketGrant<'a> {
    path: &'a Path,
    uid: u32,
    // Pin the node without opening a new connection to either service. A
    // re-created socket cannot reuse its inode while this reference survives.
    _node: File,
    device: u64,
    inode: u64,
}

impl<'a> SocketGrant<'a> {
    fn pin(path: &'a Path, uid: u32) -> io::Result<Self> {
        let node = File::from(open(
            path,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let metadata = node.metadata()?;
        verify_metadata(&metadata, uid)?;
        Ok(Self {
            path,
            uid,
            _node: node,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    fn verify(&self) -> io::Result<()> {
        let current = fs::symlink_metadata(self.path)?;
        verify_metadata(&current, self.uid)?;
        if (current.dev(), current.ino()) != (self.device, self.inode) {
            return Err(denied("the authorized socket was replaced"));
        }
        Ok(())
    }
}

pub(super) struct SocketGrants {
    capture: SocketGrant<'static>,
    control: SocketGrant<'static>,
}

impl SocketGrants {
    pub(super) fn open(uid: u32) -> io::Result<Self> {
        let pin = |path: &'static str| {
            let result = verify_socket_directory(Path::new(path), uid)
                .and_then(|()| SocketGrant::pin(Path::new(path), uid));
            result.map_err(|error| socket_error(path, error))
        };
        Ok(Self {
            capture: pin(CAPTURE)?,
            control: pin(CONTROL)?,
        })
    }

    pub(super) fn verify(&self) -> io::Result<()> {
        self.capture
            .verify()
            .map_err(|error| socket_error(CAPTURE, error))?;
        self.control
            .verify()
            .map_err(|error| socket_error(CONTROL, error))
    }
}

fn socket_error(path: &str, error: io::Error) -> io::Error {
    let detail = format!("checking {path}: {error}");
    if verified_denial(&error) {
        denied(detail)
    } else {
        io::Error::new(error.kind(), detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::process::geteuid;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    #[test]
    fn socket_grant_is_revoked_by_permission_change_or_replacement() {
        let root =
            std::env::temp_dir().join(format!("vibeshine-capture-grant-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        struct Cleanup<'a>(&'a Path);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(self.0);
            }
        }
        let _cleanup = Cleanup(&root);
        let path = root.join("control.sock");
        let uid = geteuid().as_raw();
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
        assert!(matches!(SocketGrant::pin(&path, uid), Err(error) if verified_denial(&error)));

        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(SocketGrant::pin(&path, uid ^ 1).is_err());
        let grant = SocketGrant::pin(&path, uid).unwrap();
        assert!(grant.verify().is_ok());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
        let error = grant.verify().unwrap_err();
        assert!(verified_denial(&socket_error("fixture", error)));

        fs::remove_file(&path).unwrap();
        drop(listener);
        assert!(matches!(grant.verify(), Err(error) if !verified_denial(&error)));
        let _replacement = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(SocketGrant::pin(&path, uid).is_ok());
        assert!(matches!(grant.verify(), Err(error) if verified_denial(&error)));
    }
}
