use crate::Error;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use vibeshine_sdk::drivers::{DriverDependency, Requirement};

use super::MAX_ARTIFACT;

const MAGIC: &[u8] = b"\x1fVIBESHINE-WORKER-MANIFEST\x1e";
const LENGTH_BYTES: usize = size_of::<u32>();
pub const MAX_MANIFEST_BYTES: usize = 16 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Manifest {
    version: u8,
    pub(super) drivers: Vec<DriverDependency>,
    #[serde(default)]
    pub(super) reuse: WorkerReuse,
}

/// Only a verified publisher can request serialization of its own package.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum WorkerReuse {
    #[default]
    Independent,
    AfterProcessExit,
}

fn parse(data: &[u8]) -> Result<Manifest, Error> {
    if data.len() > MAX_MANIFEST_BYTES {
        return Err("worker driver manifest exceeds 16 KiB".into());
    }
    let manifest: Manifest =
        serde_json::from_slice(data).map_err(|_| "invalid worker driver manifest JSON")?;
    if manifest.version != 1 {
        return Err("unsupported worker driver manifest version".into());
    }
    if !DriverDependency::valid_list(&manifest.drivers) {
        return Err("invalid or duplicate signed driver declaration".into());
    }
    Ok(manifest)
}

/// Build an unsigned worker package. Sign the complete returned bytes with the
/// existing signing message before passing the package to any host loader.
pub fn package_worker(mut executable: Vec<u8>, data: &[u8]) -> Result<Vec<u8>, Error> {
    if executable.is_empty() || executable.ends_with(MAGIC) {
        return Err("expected a plain nonempty worker executable".into());
    }
    let data = serde_json::to_vec(&parse(data)?)?;
    if executable.len() > MAX_ARTIFACT - data.len() - LENGTH_BYTES - MAGIC.len() {
        return Err("worker package exceeds the artifact size limit".into());
    }
    executable.extend_from_slice(&data);
    executable.extend_from_slice(&(data.len() as u32).to_le_bytes());
    executable.extend_from_slice(MAGIC);
    Ok(executable)
}

/// Call only after the complete artifact has passed signature verification.
pub(super) fn read(artifact: &mut Vec<u8>) -> Result<Option<Manifest>, Error> {
    let Some(body) = artifact.strip_suffix(MAGIC) else {
        return Ok(None);
    };
    let invalid = || "invalid worker driver manifest footer";
    let length_at = body.len().checked_sub(LENGTH_BYTES).ok_or_else(invalid)?;
    let (body, length) = body.split_at(length_at);
    let length = u32::from_le_bytes(length.try_into()?) as usize;
    let manifest_at = body.len().checked_sub(length).ok_or_else(invalid)?;
    let (executable, data) = body.split_at(manifest_at);
    if executable.is_empty() || executable.ends_with(MAGIC) {
        return Err(invalid().into());
    }
    let manifest = parse(data)?;
    artifact.truncate(manifest_at);
    Ok(Some(manifest))
}

pub(super) fn merge(
    authenticated: Vec<DriverDependency>,
    configured: Vec<DriverDependency>,
) -> Result<Vec<DriverDependency>, Error> {
    if !DriverDependency::valid_list(&configured) {
        return Err("invalid or duplicate configured driver declaration".into());
    }
    let mut merged: BTreeMap<_, _> = authenticated
        .into_iter()
        .map(|driver| (driver.id.clone(), driver))
        .collect();
    for driver in configured {
        match merged.entry(driver.id.clone()) {
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let merged = entry.get_mut();
                if let (Some(signed), Some(configured)) =
                    (&merged.install_package, &driver.install_package)
                    && signed != configured
                {
                    return Err("conflicting installation package names for a driver".into());
                }
                if driver.requirement == Requirement::Required {
                    merged.requirement = Requirement::Required;
                }
                if merged.install_package.is_none() {
                    merged.install_package = driver.install_package;
                }
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(driver);
            }
        }
    }
    let merged: Vec<_> = merged.into_values().collect();
    if !DriverDependency::valid_list(&merged) {
        return Err("merged worker driver declarations exceed the package limit".into());
    }
    Ok(merged)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_version_and_footer_reject_ambiguous_packages() -> Result<(), Error> {
        for invalid in [
            br#"{"version":2,"drivers":[]}"#.as_slice(),
            br#"{"version":1,"drivers":[],"extra":true}"#,
            br#"{"version":1,"version":1,"drivers":[]}"#,
            br#"{"version":1,"drivers":[{"id":"example","requirement":"optional","command":"test"}]}"#,
            br#"{"version":1,"drivers":[{"id":"example","requirement":"optional"},{"id":"example","requirement":"required"}]}"#,
        ] {
            assert!(package_worker(b"worker".to_vec(), invalid).is_err());
        }
        let data = br#"{"version":1,"drivers":[]}"#;
        let mut packaged = package_worker(b"worker".to_vec(), data)?;
        assert!(package_worker(packaged.clone(), data).is_err());
        let length_at = packaged.len() - MAGIC.len() - LENGTH_BYTES;
        packaged[length_at..length_at + LENGTH_BYTES].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(read(&mut packaged).is_err());
        let mut plain = b"worker with an ordinary executable tail".to_vec();
        assert!(read(&mut plain)?.is_none());
        assert_eq!(plain, b"worker with an ordinary executable tail");
        Ok(())
    }
}
