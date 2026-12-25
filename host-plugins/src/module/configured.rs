use super::VerifiedModule;
use crate::Error;
use std::path::{Path, PathBuf};
use vibeshine_sdk::drivers::DriverDependency;

/// An operator-approved executable and its pinned publisher material.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfiguredPackage {
    pub id: String,
    pinned_key: PathBuf,
    signature: PathBuf,
    executable: PathBuf,
    #[serde(default)]
    pub drivers: Vec<DriverDependency>,
    pub updates: Option<crate::updates::Source>,
}

impl ConfiguredPackage {
    pub fn update_package(
        &self,
        directory: &Path,
    ) -> Result<Option<crate::updates::Package>, Error> {
        self.updates
            .as_ref()
            .map(|source| {
                crate::updates::Package::worker(
                    &self.id,
                    directory,
                    &self.pinned_key,
                    source,
                    self.drivers.clone(),
                )
            })
            .transpose()
    }

    pub fn verify(&self, directory: &Path) -> Result<VerifiedModule, Error> {
        match self
            .update_package(directory)
            .and_then(|package| package.map_or(Ok(None), |package| package.installed_worker()))
        {
            Ok(Some(module)) => return Ok(module),
            Ok(None) => (),
            Err(_) => {
                let _ = crate::diagnostic_logger("package-updates").log_warning(
                    "Could not load a managed worker",
                    "The update configuration or installed release failed verification",
                    "The host will verify the original configured worker instead.",
                );
            }
        }
        VerifiedModule::verify_files(
            &self.id,
            &directory.join(&self.pinned_key),
            &directory.join(&self.executable),
            &directory.join(&self.signature),
        )
    }
}
