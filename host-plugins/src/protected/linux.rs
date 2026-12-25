//! A root broker exposes one preassigned scope to one service UID.
use super::{CORE, Error, ProtectedStateStore, vault};
use crate::{VerifiedModule, module::publisher_owner};
use rustix::{net::sockopt::socket_peercred, process::geteuid};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder, File, OpenOptions, Permissions},
    io::ErrorKind,
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt, chown},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use vibeshine_sdk::state::worker::{StateConnection, serve_granted};

const STORAGE: &str = "/var/lib/vibeshine-protected";
const RUNTIME: &str = "/run/vibeshine-protected";

fn socket_name(owner: &str) -> String {
    if owner == CORE {
        return "core.sock".into();
    }
    format!(
        "{}.sock",
        data_encoding::HEXLOWER.encode(&Sha256::digest(owner.as_bytes()))
    )
}

fn authenticated(socket: &Path) -> Result<StateConnection<UnixStream>, Error> {
    let stream = UnixStream::connect(socket).map_err(|e| {
        format!(
            "cannot connect to protected state at {}: {e}",
            socket.display()
        )
    })?;
    if !socket_peercred(&stream)?.uid.is_root() {
        return Err("protected state broker must be root".into());
    }
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(15)))?;
    Ok(StateConnection::new(stream))
}

struct Broker(PathBuf);

impl ProtectedStateStore for Broker {
    fn get_secret(&self, key: &str) -> vibeshine_sdk::state::StateResult<Option<Vec<u8>>> {
        authenticated(&self.0)
            .map_err(|_| vibeshine_sdk::state::StateError::Unavailable)?
            .get_secret(key)
    }
    fn compare_exchange_secret(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        value: Option<&[u8]>,
    ) -> vibeshine_sdk::state::StateResult<()> {
        authenticated(&self.0)
            .map_err(|_| vibeshine_sdk::state::StateError::Unavailable)?
            .compare_exchange_secret(key, expected, value)
    }
}

pub(super) fn connect(owner: &str) -> Result<Arc<dyn ProtectedStateStore>, Error> {
    let socket = Path::new(RUNTIME).join(socket_name(owner));
    authenticated(&socket)?;
    Ok(Arc::new(Broker(socket)))
}

pub(crate) fn worker_store(module: &VerifiedModule) -> Result<Arc<dyn ProtectedStateStore>, Error> {
    connect(module.owner())
}

fn checked_dir(path: &Path, mode: u32) -> Result<(), Error> {
    for ancestor in path.parent().ok_or("missing parent")?.ancestors() {
        let st = fs::symlink_metadata(ancestor)?;
        if !st.is_dir() || st.uid() != 0 || st.mode() & 0o022 != 0 {
            return Err(
                format!("untrusted protected state ancestor {}", ancestor.display()).into(),
            );
        }
    }
    match DirBuilder::new().mode(mode).create(path) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
        Ok(()) => fs::set_permissions(path, Permissions::from_mode(mode))?,
        Err(e) => return Err(e.into()),
    }
    let st = fs::symlink_metadata(path)?;
    if !st.is_dir() || st.uid() != 0 || st.mode() & 0o7777 != mode {
        return Err(format!("invalid owner or permissions on {}", path.display()).into());
    }
    Ok(())
}

fn check_file(st: &fs::Metadata) -> Result<(), Error> {
    if !st.is_file() || st.uid() != 0 || st.mode() & 0o7777 != 0o600 || st.nlink() != 1 {
        return Err("protected storage requires regular root-owned 0600 files".into());
    }
    Ok(())
}

fn private_file(path: &Path) -> Result<File, Error> {
    match fs::symlink_metadata(path) {
        Ok(st) => check_file(&st)?,
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)?;
    check_file(&file.metadata()?)?;
    Ok(file)
}

pub fn serve_core(uid: u32) -> Result<(), Error> {
    serve(uid, CORE)
}
pub fn serve_module(uid: u32, id: &str, pinned_public_key: &str) -> Result<(), Error> {
    use ed25519_dalek::{VerifyingKey, pkcs8::DecodePublicKey};
    crate::module::validate_id(id)?;
    serve(
        uid,
        &publisher_owner(id, &VerifyingKey::from_public_key_pem(pinned_public_key)?),
    )
}

fn serve(uid: u32, owner: &str) -> Result<(), Error> {
    if !geteuid().is_root() {
        return Err("protected state broker requires root".into());
    }
    let state = Path::new(STORAGE);
    let runtime = Path::new(RUNTIME);
    checked_dir(state, 0o700)?;
    checked_dir(runtime, 0o711)?;
    let socket = runtime.join(socket_name(owner));
    let lock = private_file(&socket.with_extension("lock"))?;
    lock.try_lock()?;
    // Every SQLite auxiliary file also lives in this root-only directory.
    let database = state.join("protected.sqlite");
    private_file(&database)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", database.display()));
        match fs::symlink_metadata(&sidecar) {
            Ok(st) => check_file(&st)?,
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    let store = vault(&database, owner)?;
    match fs::symlink_metadata(&socket) {
        Ok(st) if st.file_type().is_socket() => fs::remove_file(&socket)?,
        Ok(_) => return Err("unexpected protected state socket file".into()),
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, Permissions::from_mode(0o600))?;
    chown(&socket, Some(uid), None)?;
    for client in listener.incoming() {
        let stream = client?;
        if socket_peercred(&stream)?.uid.as_raw() != uid {
            continue;
        }
        // Each host call opens a fresh connection. Bound stalled exchanges.
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        stream.set_write_timeout(Some(Duration::from_secs(15)))?;
        let _ = serve_granted(None, Some(store.as_ref()), &stream, &stream);
    }
    Ok(())
}
