//! Protected backing storage. The host assigns namespaces before serving
//! requests. Only this module selects the platform credential store.
use crate::Error;
use std::sync::Arc;
use streaming_host_sdk::state::ProtectedStateStore;
#[cfg(all(test, target_os = "linux"))]
mod worker_test;

#[cfg(any(target_os = "linux", windows))]
use {
    crate::{Database, database::Store},
    std::path::Path,
    streaming_host_sdk::state::{StateResult, StateStore},
};

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) const CORE: &str = "builtin:vibeshine-core";

#[cfg(any(target_os = "linux", windows))]
struct Vault(Store);
#[cfg(any(target_os = "linux", windows))]
impl ProtectedStateStore for Vault {
    fn get_secret(&self, key: &str) -> StateResult<Option<Vec<u8>>> {
        self.0.get(key)
    }
    fn compare_exchange_secret(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        value: Option<&[u8]>,
    ) -> StateResult<()> {
        self.0.compare_exchange(key, expected, value)
    }
}

#[cfg(any(target_os = "linux", windows))]
fn vault(path: &Path, owner: &str) -> Result<Arc<dyn ProtectedStateStore>, Error> {
    Ok(Arc::new(Vault(
        Database::open(path)?.scoped(owner.to_owned()),
    )))
}

/// The trusted distribution grants each built-in its own vault.
#[cfg(windows)]
pub fn builtin_store(module: &str) -> Result<Arc<dyn ProtectedStateStore>, Error> {
    if !(1..=64).contains(&module.len())
        || !module
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b))
    {
        return Err("Invalid built-in protected state namespace".into());
    }
    windows::open(&format!("plugin:{module}"))
}

pub fn core_store() -> Result<Arc<dyn ProtectedStateStore>, Error> {
    #[cfg(target_os = "linux")]
    {
        linux::connect(CORE)
    }
    #[cfg(windows)]
    {
        windows::open(CORE)
    }
    #[cfg(target_os = "macos")]
    {
        crate::keychain::core_store()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Err("no administrator-protected state backend on this operating system".into())
    }
}

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(windows)]
mod windows;

/// Explicit per-user alternative for a standalone Linux host. This never
/// opens or falls back from the machine broker. Keep the profile outside
/// directories visible to sandbox workers or served by the web console.
#[cfg(target_os = "linux")]
pub fn portable_core_store(directory: &Path) -> Result<Arc<dyn ProtectedStateStore>, Error> {
    use std::fs::{self, DirBuilder};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let uid = rustix::process::geteuid().as_raw();
    if !directory.is_absolute()
        || directory
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err("portable state needs an absolute directory without parent traversal".into());
    }
    match DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    let stat = directory.symlink_metadata()?;
    if !stat.is_dir()
        || stat.uid() != uid
        || stat.mode() & 0o7777 != 0o700
        || directory.canonicalize()? != directory
    {
        return Err(
            "portable state needs a private, owner-only directory (0700) without symlinks".into(),
        );
    }
    for name in ["protected.sqlite", "core.sqlite"] {
        match fs::symlink_metadata(directory.join(name)) {
            Ok(m)
                if m.is_file()
                    && m.uid() == uid
                    && m.nlink() == 1
                    && m.mode() & 0o7777 == 0o600 => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            _ => return Err("portable state needs private regular files (0600)".into()),
        }
    }
    vault(&directory.join("protected.sqlite"), CORE)
}
