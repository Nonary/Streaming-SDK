use crate::{Database, Error};
use data_encoding::HEXLOWER;
use ed25519_dalek::{Signature, VerifyingKey, pkcs8::DecodePublicKey};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use vibeshine_sdk::drivers::DriverDependency;
#[cfg(target_os = "linux")]
use vibeshine_sdk::logging::{Logger, Warning};

mod manifest;
pub use manifest::{MAX_MANIFEST_BYTES, package_worker};
#[cfg(target_os = "linux")]
mod configured;
#[cfg(target_os = "linux")]
pub use configured::ConfiguredPackage;

/// A signed one-shot worker completed with a reported failure.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct WorkerOperationFailure {
    /// A validated explanation of the failed operation, when supplied.
    pub explanation: Option<Warning>,
}

#[cfg(target_os = "linux")]
impl std::fmt::Display for WorkerOperationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The isolated worker reported a failed operation")?;
        if let Some(explanation) = &self.explanation {
            write!(f, ": {}", explanation.reason)?;
            if let Some(audit_id) = explanation.audit_id {
                write!(f, " (reported audit ID {audit_id})")?;
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl std::error::Error for WorkerOperationFailure {}

pub(crate) const MAX_ARTIFACT: usize = 128 * 1024 * 1024;
pub(crate) const MAX_PUBLIC_KEY: usize = 4 * 1024;

/// Read a trusted configuration or package file with a type and size limit.
/// Linux opens in nonblocking mode so a FIFO without a writer cannot stall startup.
pub fn read_regular_file(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    #[cfg(target_os = "linux")]
    let file = {
        use rustix::fs::{Mode, OFlags, open};
        File::from(open(
            path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY,
            Mode::empty(),
        )?)
    };
    #[cfg(not(target_os = "linux"))]
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular file",
        ));
    }
    let too_large = || io::Error::new(io::ErrorKind::InvalidData, "file exceeds its size limit");
    let limit = max_bytes as u64;
    if metadata.len() > limit {
        return Err(too_large());
    }
    let mut data = Vec::new();
    // Also enforce the limit while reading in case a file grows after fstat.
    file.take(limit.saturating_add(1)).read_to_end(&mut data)?;
    if data.len() > max_bytes {
        return Err(too_large());
    }
    Ok(data)
}

pub(crate) fn validate_id(id: &str) -> Result<(), Error> {
    if id.is_empty()
        || id.len() > 128
        || !id.as_bytes()[0].is_ascii_lowercase()
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-_".contains(&b))
    {
        return Err("invalid module ID".into());
    }
    Ok(())
}

/// Exact bytes signed by the publisher with its offline Ed25519 key.
pub fn signing_message(id: &str, artifact: &[u8]) -> Result<Vec<u8>, Error> {
    validate_id(id)?;
    if artifact.is_empty() || artifact.len() > MAX_ARTIFACT {
        return Err("invalid module size".into());
    }
    let mut message = b"vibeshine.native-state-worker.v1\n".to_vec();
    message.extend_from_slice(id.as_bytes());
    message.push(b'\n');
    message.extend_from_slice(&Sha256::digest(artifact));
    Ok(message)
}

pub(crate) fn publisher_owner(id: &str, key: &VerifyingKey) -> String {
    let fingerprint = HEXLOWER.encode(&Sha256::digest(key.as_bytes()));
    format!("publisher:{fingerprint}:{id}")
}

pub struct VerifiedModule {
    owner: String,
    artifact: Vec<u8>,
    drivers: Vec<DriverDependency>,
    #[cfg(target_os = "linux")]
    reuse: manifest::WorkerReuse,
}
impl VerifiedModule {
    /// The ID and public key come from trusted host configuration. Verification
    /// binds the worker ABI, executable, and any appended driver declarations.
    pub fn verify(
        id: &str,
        approved_public_key_pem: &str,
        mut artifact: Vec<u8>,
        signature: &[u8],
    ) -> Result<Self, Error> {
        let message = signing_message(id, &artifact)?;
        let key = VerifyingKey::from_public_key_pem(approved_public_key_pem)?;
        key.verify_strict(&message, &Signature::from_slice(signature)?)?;
        let (drivers, _reuse) = manifest::read(&mut artifact)?
            .map(|manifest| (manifest.drivers, manifest.reuse))
            .unwrap_or_default();
        Ok(Self {
            owner: publisher_owner(id, &key),
            artifact,
            drivers,
            #[cfg(target_os = "linux")]
            reuse: _reuse,
        })
    }

    /// Load and verify the operator's pinned key, raw Ed25519 signature and image.
    pub fn verify_files(
        id: &str,
        approved_public_key: &Path,
        artifact: &Path,
        signature: &Path,
    ) -> Result<Self, Error> {
        validate_id(id)?;
        let key = String::from_utf8(read_regular_file(approved_public_key, MAX_PUBLIC_KEY)?)?;
        let signature = read_regular_file(signature, Signature::BYTE_SIZE)?;
        if signature.len() != Signature::BYTE_SIZE {
            return Err("expected a raw Ed25519 signature".into());
        }
        Self::verify(id, &key, Self::read_artifact(artifact)?, &signature)
    }

    pub fn read_artifact(path: &Path) -> Result<Vec<u8>, Error> {
        Ok(read_regular_file(path, MAX_ARTIFACT)?)
    }
    pub(crate) fn owner(&self) -> &str {
        &self.owner
    }

    /// Merge trusted deployment requirements into the signed package's declarations.
    pub fn with_configured_drivers(
        mut self,
        drivers: Vec<DriverDependency>,
    ) -> Result<Self, Error> {
        self.drivers = manifest::merge(self.drivers, drivers)?;
        Ok(self)
    }

    /// Persist this deployment's declarations and check readiness for one launch.
    /// A missing required driver leaves the plugin unavailable for this attempt.
    #[cfg(target_os = "linux")]
    pub fn prepare_launch(
        &self,
        db: Option<&Database>,
        logger: &Logger,
    ) -> Result<Option<WorkerLaunch<'_>>, Error> {
        if let Some(db) = db {
            self.record_drivers(db, logger)?;
        }
        Ok(
            vibeshine::drivers::dependencies_available(&self.drivers, logger).then_some(
                WorkerLaunch {
                    module: self,
                    checked: true,
                    recorded_in: db.cloned(),
                },
            ),
        )
    }

    #[cfg(target_os = "linux")]
    fn record_drivers(&self, db: &Database, logger: &Logger) -> Result<(), Error> {
        db.record_driver_dependencies(self, &self.drivers)
            .inspect_err(|_| {
                let _ = logger.log_warning(
                    "Could not record the plugin driver declaration",
                    "The host could not save the verified requirements to the driver catalog",
                    "The host will skip the plugin.",
                );
            })
    }

    /// Launch with an additional operator-provisioned protected-state grant.
    #[cfg(all(feature = "amaterasu-protected-state", target_os = "linux"))]
    pub fn run_with_protected_state(&self, db: &Database) -> Result<(), Error> {
        WorkerLaunch::from(self).resolve(Some(db))?;
        let grant = crate::protected::linux::worker_store(self)?;
        linux::run(
            self,
            db,
            Some(grant.as_ref()),
            None,
            crate::interfaces::WorkerAccount::select(None)?,
            linux::Resources::default(),
        )
    }

    /// Runs the native worker until it exits, serving only its private state channel.
    pub fn run(&self, db: &Database) -> Result<(), Error> {
        #[cfg(target_os = "linux")]
        {
            WorkerLaunch::from(self).resolve(Some(db))?;
            linux::run(
                self,
                db,
                None,
                None,
                crate::interfaces::WorkerAccount::select(None)?,
                linux::Resources::default(),
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (db, &self.artifact);
            Err("no isolated native worker backend on this platform".into())
        }
    }
}

/// An authenticated package selected for one worker launch. Trusted loaders may
/// pass a checked value after preflighting each member of a provider chain.
#[cfg(target_os = "linux")]
pub struct WorkerLaunch<'a> {
    module: &'a VerifiedModule,
    checked: bool,
    recorded_in: Option<Database>,
}

#[cfg(target_os = "linux")]
impl<'a> From<&'a VerifiedModule> for WorkerLaunch<'a> {
    fn from(module: &'a VerifiedModule) -> Self {
        Self {
            module,
            checked: false,
            recorded_in: None,
        }
    }
}

#[cfg(target_os = "linux")]
impl<'a> WorkerLaunch<'a> {
    pub(crate) fn module(&self) -> &'a VerifiedModule {
        self.module
    }

    pub(crate) fn resolve(self, db: Option<&Database>) -> Result<&'a VerifiedModule, Error> {
        let logger = crate::diagnostic_logger(self.module.owner());
        self.resolve_with_logger(db, &logger)
    }

    pub(crate) fn resolve_with_logger(
        self,
        db: Option<&Database>,
        logger: &Logger,
    ) -> Result<&'a VerifiedModule, Error> {
        if self.checked {
            // A caller can preflight before selecting the session's database.
            if let Some(db) = db
                && !self
                    .recorded_in
                    .as_ref()
                    .is_some_and(|old| old.shares_connection(db))
            {
                self.module.record_drivers(db, logger)?;
            }
        } else if self.module.prepare_launch(db, logger)?.is_none() {
            return Err("worker has an unavailable required driver".into());
        }
        Ok(self.module)
    }
}

#[cfg(target_os = "linux")]
pub(crate) mod linux;

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey, pkcs8::EncodePublicKey};
    use vibeshine_sdk::drivers::Requirement;
    #[test]
    fn signature_binds_bytes_id_and_approved_publisher() {
        let a = SigningKey::from_bytes(&[21; 32]);
        let b = SigningKey::from_bytes(&[42; 32]);
        let sig = a
            .sign(&signing_message("display", b"module").unwrap())
            .to_bytes();
        let verify = |id, pem: &SigningKey, data: &[u8]| {
            VerifiedModule::verify(
                id,
                &pem.verifying_key()
                    .to_public_key_pem(Default::default())
                    .unwrap(),
                data.into(),
                &sig,
            )
        };
        assert!(verify("display", &a, b"module").is_ok());
        assert!(verify("audio", &a, b"module").is_err());
        assert!(verify("display", &a, b"different").is_err());
        assert!(verify("display", &b, b"module").is_err());
        assert!(verify("display\n", &a, b"module").is_err());
    }

    #[test]
    fn signed_manifest_binds_requirements_and_launch_uses_the_original_image() -> Result<(), Error>
    {
        let key = SigningKey::from_bytes(&[33; 32]);
        let public_key = key.verifying_key().to_public_key_pem(Default::default())?;
        let executable = b"original worker image";
        let package = package_worker(
            executable.to_vec(),
            br#"{"version":1,"drivers":[{"id":"linux.module.example","requirement":"required","install_package":"example-dkms"}]}"#,
        )?;
        let signature = key.sign(&signing_message("display", &package)?).to_bytes();
        let verify =
            |artifact| VerifiedModule::verify("display", &public_key, artifact, &signature);

        let mut tampered = package.clone();
        tampered[executable.len()] ^= 1;
        assert!(verify(tampered).is_err());
        assert!(verify(executable.to_vec()).is_err());

        let module = verify(package.clone())?;
        assert_eq!(module.artifact, executable);
        let mut configured = DriverDependency::new("linux.module.example", Requirement::Optional);
        let merged = module.with_configured_drivers(vec![configured.clone()])?;
        let drivers = &merged.drivers;
        assert_eq!(drivers[0].requirement, Requirement::Required);
        assert_eq!(drivers[0].install_package.as_deref(), Some("example-dkms"));
        configured.install_package = Some("other-dkms".into());
        assert!(
            verify(package)?
                .with_configured_drivers(vec![configured])
                .is_err()
        );
        Ok(())
    }
}
