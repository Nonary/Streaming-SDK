//! Identity of the exact admitted operation pinned by a stream. This is an
//! equality token for the launcher, not a signature, trust anchor or store key.
use super::{
    manifest::{self, Config},
    store::Installed,
};
use crate::control::Result;
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ActivePlugin {
    pub id: String,
    pub name: String,
    pub revision: String,
}

/// Only call after verifying the package and validating its config. Bind the
/// admitted signer/address, full signed manifest (including artifact digest),
/// and what the operation will actually use, not the raw override spelling.
/// Exclude enablement and repo refresh state: neither changes a running route.
pub(super) fn revision(item: &Installed, effective: &Config) -> Result<String> {
    let mut tuple = serde_json::to_value((
        "moonlight-7/managed-plugin-revision/1",
        &item.repo,
        &item.key,
        &item.manifest,
        effective,
    ))?;
    tuple.sort_all_objects();
    Ok(hex::encode(openssl::sha::sha256(&serde_json::to_vec(
        &tuple,
    )?)))
}

impl ActivePlugin {
    pub(super) fn from_verified(item: &Installed) -> Result<Self> {
        let config = manifest::effective_config(&item.manifest, &item.config);
        Ok(Self {
            id: item.manifest.id.clone(),
            name: item.manifest.name.clone(),
            revision: revision(item, &config)?,
        })
    }
}
