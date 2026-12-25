//! Protected backing storage. The host assigns namespaces before serving
//! requests. Only this module selects the platform credential store.
use crate::Error;
use std::sync::Arc;
use vibeshine_sdk::state::ProtectedStateStore;
#[cfg(any(target_os = "linux", windows))]
use {
    crate::{Database, database::Store},
    std::path::Path,
    vibeshine_sdk::state::{StateResult, StateStore},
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
