//! Pairing keeps the current application's private identity. The plugin manager
//! owns path resolution for portable installations and custom app directories.
use crate::control::Result;
use std::path::PathBuf;

pub(crate) fn pairing_root() -> Result<PathBuf> {
    streaming_plugins::storage::pairing_root(crate::application::paths(), crate::application().id)
}
