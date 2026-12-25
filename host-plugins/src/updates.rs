//! Signed plugin releases. Only the deployment configuration selects a publisher,
//! repository and local directory. Repository data never supplies paths or grants.
use crate::{
    Error, VerifiedModule,
    module::{MAX_ARTIFACT, MAX_PUBLIC_KEY},
    read_regular_file,
};
use data_encoding::HEXLOWER;
use ed25519_dalek::{Signature, VerifyingKey, pkcs8::DecodePublicKey};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};
use vibeshine_sdk::drivers::DriverDependency;

pub const BUNDLE_ID: &str = "vibeshine-core";
pub const MAX_RELEASE: usize = 4096;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    version: String,
    repository: String,
    directory: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    pinned_key: PathBuf,
    updates: Source,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Release {
    version: String,
    sha256: String,
    worker_signature: Option<String>,
    proof: String,
}

impl Release {
    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn filename(&self) -> String {
        format!("{}.bin", self.sha256)
    }
}

#[derive(Clone, PartialEq)]
pub struct Package {
    id: String,
    settings_id: Option<String>,
    key: String,
    repository: String,
    directory: PathBuf,
    base: Version,
    // A bundle has its own signing domain and can never be selected by a worker.
    drivers: Option<Vec<DriverDependency>>,
}

fn version(text: &str) -> Result<Version, Error> {
    let v = Version::parse(text)?;
    if text.len() > 64 || !v.build.is_empty() || !v.pre.is_empty() {
        return Err("expected a stable release version".into());
    }
    Ok(v)
}

impl Package {
    pub fn bundle(config: &Path) -> Result<Self, Error> {
        Self::bundle_named(BUNDLE_ID, config)
    }

    /// Use the distribution identity pinned by the embedding host.
    pub fn bundle_named(id: &str, config: &Path) -> Result<Self, Error> {
        crate::module::validate_id(id)?;
        let bundle: Bundle = serde_json::from_slice(&read_regular_file(config, 16384)?)?;
        Self::open(
            id,
            config.parent().unwrap_or(Path::new(".")),
            &bundle.pinned_key,
            &bundle.updates,
            None,
        )
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn worker(
        id: &str,
        root: &Path,
        pin: &Path,
        source: &Source,
        drivers: Vec<DriverDependency>,
    ) -> Result<Self, Error> {
        crate::module::validate_id(id)?;
        if id == BUNDLE_ID {
            return Err("reserved bundle ID".into());
        }
        Self::open(id, root, pin, source, Some(drivers))
    }

    fn open(
        id: &str,
        root: &Path,
        pin: &Path,
        source: &Source,
        drivers: Option<Vec<DriverDependency>>,
    ) -> Result<Self, Error> {
        let key = String::from_utf8(read_regular_file(&root.join(pin), MAX_PUBLIC_KEY)?)?;
        let pin = VerifyingKey::from_public_key_pem(&key)?;
        let fingerprint = HEXLOWER.encode(&Sha256::digest(pin.as_bytes()));
        if source.directory.as_os_str().is_empty() || source.repository.is_empty() {
            return Err("missing package repository or storage directory".into());
        }
        Ok(Self {
            id: id.to_string(),
            settings_id: drivers
                .as_ref()
                .map(|_| crate::settings::worker_settings_id(&fingerprint, id)),
            key,
            directory: root
                .join(&source.directory)
                .join(format!("{id}-{fingerprint}")),
            base: version(&source.version)?,
            repository: source.repository.clone(),
            drivers,
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }
    /// Only a matching publisher and module can provide this worker's settings.
    pub fn settings_id(&self) -> Option<&str> {
        self.settings_id.as_deref()
    }
    pub fn repository(&self) -> &str {
        &self.repository
    }
    pub fn target(&self) -> String {
        format!(
            "{}/{}-{}",
            self.id,
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    }
    pub fn limit(&self) -> usize {
        if self.drivers.is_some() {
            MAX_ARTIFACT
        } else {
            256 * 1024 * 1024
        }
    }

    pub fn verify_release(&self, bytes: &[u8]) -> Result<Release, Error> {
        let release: Release = serde_json::from_slice(bytes)?;
        self.authenticate(&release)?;
        Ok(release)
    }

    fn authenticate(&self, release: &Release) -> Result<Version, Error> {
        let v = version(&release.version)?;
        if HEXLOWER.decode(release.sha256.as_bytes())?.len() != 32
            || self.drivers.is_some() != release.worker_signature.is_some()
        {
            return Err("invalid release type or digest".into());
        }
        let signature = release.worker_signature.as_deref().unwrap_or("");
        if self.drivers.is_some()
            && HEXLOWER.decode(signature.as_bytes())?.len() != Signature::BYTE_SIZE
        {
            return Err("invalid worker signature".into());
        }
        let message = format!(
            "vibeshine.package.v1\n{}\n{v}\n{}\n{signature}\n",
            self.target(),
            release.sha256
        );
        let proof = Signature::from_slice(&HEXLOWER.decode(release.proof.as_bytes())?)?;
        VerifyingKey::from_public_key_pem(&self.key)?.verify_strict(message.as_bytes(), &proof)?;
        Ok(v)
    }

    fn read(&self, slot: &str) -> Result<Option<Release>, Error> {
        match read_regular_file(&self.directory.join(slot), MAX_RELEASE) {
            Ok(data) => Ok(Some(self.verify_release(&data)?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn image(&self, release: &Release) -> PathBuf {
        self.directory.join(format!(
            "{}{}",
            release.sha256,
            std::env::consts::EXE_SUFFIX
        ))
    }

    fn check_digest(&self, release: &Release, image: &[u8]) -> Result<(), Error> {
        if image.is_empty()
            || image.len() > self.limit()
            || HEXLOWER.encode(&Sha256::digest(image)) != release.sha256
        {
            return Err("package digest mismatch".into());
        }
        Ok(())
    }

    fn verify_image(
        &self,
        release: &Release,
        image: Vec<u8>,
    ) -> Result<Option<VerifiedModule>, Error> {
        self.check_digest(release, &image)?;
        match &self.drivers {
            Some(drivers) => {
                let signature = HEXLOWER.decode(
                    release
                        .worker_signature
                        .as_ref()
                        .ok_or("missing signature")?
                        .as_bytes(),
                )?;
                Ok(Some(
                    VerifiedModule::verify(&self.id, &self.key, image, &signature)?
                        .with_configured_drivers(drivers.clone())?,
                ))
            }
            None => Ok(None),
        }
    }

    fn selected(&self) -> Result<Option<Release>, Error> {
        match self.read("installed.json")? {
            Some(release) if version(&release.version)? > self.base => Ok(Some(release)),
            _ => Ok(None),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn installed_worker(&self) -> Result<Option<VerifiedModule>, Error> {
        let Some(release) = self.selected()? else {
            return Ok(None);
        };
        self.verify_image(
            &release,
            read_regular_file(&self.image(&release), self.limit())?,
        )
    }

    /// Only the explicitly pinned distribution bundle can start outside a sandbox.
    pub fn installed_bundle(&self) -> Result<Option<PathBuf>, Error> {
        if self.drivers.is_some() {
            return Err("expected a host bundle".into());
        }
        let Some(release) = self.selected()? else {
            return Ok(None);
        };
        let path = self.image(&release);
        self.verify_image(&release, read_regular_file(&path, self.limit())?)?;
        Ok(Some(path.canonicalize()?))
    }

    pub fn verified_version(&self) -> Result<String, Error> {
        let Some(release) = self.selected()? else {
            return Ok(self.base.to_string());
        };
        self.verify_image(
            &release,
            read_regular_file(&self.image(&release), self.limit())?,
        )?;
        Ok(release.version)
    }

    pub fn newer(&self, release: &Release) -> Result<bool, Error> {
        let installed = match self.selected()? {
            Some(current) => version(&current.version)?,
            None => self.base.clone(),
        };
        Ok(self.authenticate(release)? > installed)
    }

    pub fn downloaded(&self) -> Result<Option<Release>, Error> {
        let Some(release) = self.read("downloaded.json")? else {
            return Ok(None);
        };
        if !self.newer(&release)? {
            return Ok(None);
        }
        self.verify_image(
            &release,
            read_regular_file(&self.image(&release), self.limit())?,
        )?;
        Ok(Some(release))
    }

    fn lock(&self) -> Result<File, Error> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&self.directory)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.directory.join("update.lock"))?;
        lock.try_lock()?;
        Ok(lock)
    }

    /// A crash before the final rename leaves the previous selection intact.
    /// Re-read the file before publishing the pointer, even for a cached download.
    pub fn stage(&self, release: &Release, image: Vec<u8>) -> Result<(), Error> {
        let _lock = self.lock()?;
        if !self.newer(release)? {
            return Err("release is not newer".into());
        }
        self.check_digest(release, &image)?;
        let path = self.image(release);
        if !read_regular_file(&path, self.limit()).is_ok_and(|bytes| bytes == image) {
            atomic_write(&path, &image, self.drivers.is_none())?;
        }
        drop(image);
        self.verify_image(release, read_regular_file(&path, self.limit())?)?;
        let old = self.read("downloaded.json").ok().flatten();
        atomic_write(
            &self.directory.join("downloaded.json"),
            &serde_json::to_vec(release)?,
            false,
        )?;
        self.retire(old, release);
        Ok(())
    }

    pub fn install(&self, release: &Release) -> Result<(), Error> {
        let _lock = self.lock()?;
        let old = self.read("installed.json")?;
        if self.downloaded()?.as_ref() != Some(release) {
            return Err("download changed before install".into());
        }
        fs::rename(
            self.directory.join("downloaded.json"),
            self.directory.join("installed.json"),
        )?;
        self.retire(old, release);
        Ok(())
    }

    fn retire(&self, old: Option<Release>, current: &Release) {
        if let Some(old) = old
            && old.sha256 != current.sha256
            && let Ok(installed) = self.read("installed.json")
            && installed.is_none_or(|v| v.sha256 != old.sha256)
            && let Err(e) = fs::remove_file(self.image(&old))
            && e.kind() != io::ErrorKind::NotFound
        {
            let _ = crate::diagnostic_logger("package-updates").log_warning(
                "Could not remove an old package",
                "The operating system did not release the file",
                "The selected release is unchanged. The old file remains on disk.",
            );
        }
    }
}

fn atomic_write(path: &Path, bytes: &[u8], executable: bool) -> io::Result<()> {
    // The caller holds the directory lock. Never open an existing temporary file.
    let temp = path.with_extension("part");
    match fs::remove_file(&temp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => (),
    }
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if executable { 0o700 } else { 0o600 });
    }
    #[cfg(not(unix))]
    let _ = executable;
    let mut file = options.open(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temp, path)
}
