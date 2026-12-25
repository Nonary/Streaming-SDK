//! The manager publishes one complete snapshot. Readers (including streams) never take
//! the writer lock, contact a repository, or reopen a package after admission.
use super::{
    Filter, Operation, Selected, Verified,
    manifest::{self, Config, Issue, Manifest},
    protocol::{Problem, progress},
    repository::{self, OFFICIAL, Source},
};
use crate::{Manager, Result};
use openssl::sha::sha256;
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Read, Write},
    path::Path,
    sync::OnceLock,
};

const SCHEMA: u32 = 1;
const STATE_FILE: &str = "state.json";
const LOCK_FILE: &str = "writer.lock";
const CORE_FILE: &str = "core-settings-v1.json";
const PICKS_FILE: &str = "plugin-picks-v1.json";
const MAX_PICKS: usize = 64 * 1024;
const MAX_CORE: usize = 512 * 1024;
const MAX_STATE: usize = 8 * 1024 * 1024;
const MAX_REPOS: usize = 16; // not counting the built-in collection
const MAX_PACKAGES: usize = 128;
const MAX_MODULE: usize = super::TABLE_BYTES + 256;

#[derive(Serialize, Deserialize)]
pub struct Installed {
    pub manifest: Manifest,
    pub repo: String,
    pub key: String,
    pub bytes: String,
    pub signature: String,
    pub enabled: bool,
    pub config: Config,
    // Address of an install-time signed catalog in the local receipt table.
    receipt: String,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    source: Source,
    // Immutable once inserted. Never serialize or deserialize a verification result.
    #[serde(skip)]
    valid: OnceLock<bool>,
}

#[derive(Serialize, Deserialize)]
pub struct State {
    // Compatibility is evaluated for the caller. Never persist the reader's
    // version or accept it from a previous installation's snapshot.
    #[serde(skip)]
    client_version: String,
    schema: u32,
    pub repositories: BTreeMap<String, Source>,
    pub installed: BTreeMap<String, Installed>,
    // Shared among all packages admitted from a given catalog revision. Keep this
    // evidence even when refresh removes/updates the package or rotates the key.
    receipts: BTreeMap<String, Receipt>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            client_version: env!("CARGO_PKG_VERSION").into(),
            schema: SCHEMA,
            repositories: BTreeMap::new(),
            installed: BTreeMap::new(),
            receipts: BTreeMap::new(),
        }
    }
}

impl State {
    fn validate_shape(&self) -> Result<()> {
        if self.schema != SCHEMA {
            return Err(Problem::CorruptState.into());
        }
        if self.installed.len() > MAX_PACKAGES
            || self.receipts.len() > MAX_PACKAGES
            || self
                .repositories
                .keys()
                .filter(|k| k.as_str() != OFFICIAL)
                .count()
                > MAX_REPOS
        {
            return Err(Problem::Limit.into());
        }
        for (address, source) in &self.repositories {
            if *address != source.address || source.validate().is_err() {
                return Err(Problem::CorruptState.into());
            }
        }
        for (id, pkg) in &self.installed {
            if *id != pkg.manifest.id
                || pkg.manifest.validate().is_err()
                || !self.repositories.contains_key(&pkg.repo)
            {
                return Err(Problem::CorruptState.into());
            }
        }
        Ok(())
    }

    fn checked(&self, id: &str, pkg: &Installed) -> Result<Verified> {
        let source = self
            .repositories
            .get(&pkg.repo)
            .ok_or(Problem::DamagedPackage)?;
        let receipt = self
            .receipts
            .get(&pkg.receipt)
            .ok_or(Problem::DamagedPackage)?;
        Self::verify_against(id, pkg, source, receipt)
    }

    fn verify_against(
        id: &str,
        pkg: &Installed,
        current: &Source,
        receipt: &Receipt,
    ) -> Result<Verified> {
        let signed = &receipt.source;
        // The module signature binds the operation bytes, NOT the manifest. Authenticate
        // the *entire* install-time declaration independently, including its settings,
        // version, dependencies and supported platforms. Never use an Installed.key as
        // a root of trust. A rotated-out publisher must still be in the source lineage.
        if !receipt
            .valid
            .get_or_init(|| signed.validate_receipt().is_ok())
            || current.address != pkg.repo
            || pkg.key != signed.key
            || !current.admits_receipt(signed)
            || pkg.manifest.id != id
            || signed.catalog.plugins.iter().find(|m| m.id == id) != Some(&pkg.manifest)
            || pkg.bytes.len() > 2 * MAX_MODULE
            || pkg.signature.len() != 128
        {
            return Err(Problem::DamagedPackage.into());
        }
        let bytes = hex::decode(&pkg.bytes).map_err(|_| Problem::DamagedPackage)?;
        let sig = hex::decode(&pkg.signature).map_err(|_| Problem::DamagedPackage)?;
        if hex::encode(sha256(&bytes)) != pkg.manifest.sha256 {
            return Err(Problem::DamagedPackage.into());
        }
        let verified =
            super::verify_bytes(&bytes, &sig, &signed.public_key()?).map_err(|error| {
                if error.downcast_ref::<Problem>() == Some(&Problem::BadSignature) {
                    Problem::BadSignature
                } else {
                    Problem::DamagedPackage
                }
            })?;
        if verified.id != id || verified.operation.contract() != pkg.manifest.contract {
            return Err(Problem::DamagedPackage.into());
        }
        Ok(verified)
    }

    pub fn verify_installed(&self, id: &str) -> Result<()> {
        self.checked(id, self.installed.get(id).ok_or(Problem::NotInstalled)?)?;
        Ok(())
    }

    pub(super) fn platform_detail(&self, m: &Manifest) -> Option<Issue> {
        m.platform_detail(&self.client_version)
    }

    pub fn issue_detail(&self, m: &Manifest) -> Option<Issue> {
        self.platform_detail(m).or_else(|| {
            let others = self
                .installed
                .iter()
                .filter(|(id, p)| id.as_str() != m.id && p.enabled)
                .map(|(_, p)| &p.manifest)
                .collect::<Vec<_>>();
            let mut issue = manifest::relationship_detail(m, &others)?;
            if issue.code == "dependency"
                && let Some(id) = m
                    .dependencies
                    .iter()
                    .find(|dep| !others.iter().any(|p| p.id == **dep))
            {
                let (verb, name) = if let Some(p) = self.installed.get(id) {
                    ("Enable", &p.manifest.name)
                } else {
                    let known = self
                        .repositories
                        .values()
                        .flat_map(|s| &s.catalog.plugins)
                        .find(|p| &p.id == id);
                    ("Install and enable", known.map(|p| &p.name).unwrap_or(id))
                };
                issue.message = format!("{verb} {name} first; {} requires it.", m.name);
            }
            Some(issue)
        })
    }

    fn prune_receipts(&mut self) {
        let used: BTreeSet<_> = self.installed.values().map(|p| &p.receipt).collect();
        self.receipts.retain(|k, _| used.contains(k));
    }

    pub fn install(&mut self, repo: &str, id: &str, update: bool) -> Result<()> {
        self.install_with(repo, id, update, repository::artifact)
    }

    fn install_with(
        &mut self,
        repo: &str,
        id: &str,
        update: bool,
        artifact: impl FnOnce(&Source, &Manifest) -> Result<(Vec<u8>, Vec<u8>)>,
    ) -> Result<()> {
        let source = self.repositories.get(repo).ok_or(Problem::UnknownRepo)?;
        let m = source
            .catalog
            .plugins
            .iter()
            .find(|m| m.id == id)
            .ok_or(Problem::NotAvailable)?;
        let (enabled, config) = match self.installed.get(id) {
            Some(old) if old.repo != repo => return Err(Problem::SourceConflict.into()),
            Some(_) if !update => return Err(Problem::AlreadyInstalled.into()),
            Some(old) => {
                self.checked(id, old)?;
                let version = Version::parse(&m.version)?;
                if !version
                    .cmp_precedence(&Version::parse(&old.manifest.version)?)
                    .is_gt()
                {
                    return Err(Problem::NoUpdate.into());
                }
                (old.enabled, old.config.clone())
            }
            None if update => return Err(Problem::NotInstalled.into()),
            None if self.installed.len() >= MAX_PACKAGES => return Err(Problem::Limit.into()),
            None => (false, Config::default()),
        };
        if self.platform_detail(m).is_some() {
            return Err(Problem::Incompatible.into());
        }
        m.validate_config(&config).map_err(|_| Problem::BadConfig)?;

        if repo != OFFICIAL {
            progress("downloading", -1);
        }
        let (bytes, sig) = artifact(source, m)?;
        progress("verifying", -1);
        if bytes.len() > MAX_MODULE || sig.len() != 64 {
            return Err(Problem::InvalidPackage.into());
        }
        let receipt_id = hex::encode(sha256(&serde_json::to_vec(source)?));
        let receipt = Receipt {
            source: source.clone(),
            valid: OnceLock::new(),
        };
        let pkg = Installed {
            manifest: m.clone(),
            repo: repo.into(),
            key: source.key.clone(),
            bytes: hex::encode(bytes),
            signature: hex::encode(sig),
            receipt: receipt_id.clone(),
            enabled,
            config,
        };
        Self::verify_against(id, &pkg, source, &receipt).map_err(|err| {
            if err.downcast_ref::<Problem>() == Some(&Problem::BadSignature) {
                Problem::BadSignature
            } else {
                Problem::InvalidPackage
            }
        })?;
        // Check the entire proposed enabled set (including reverse dependencies)
        // before changing the user's working installation or dropping its receipt.
        if enabled {
            self.resolve_enabled(
                Some((id, &pkg, &receipt)),
                super::stream_supports_face_maps(),
            )?;
        }
        progress("installing", -1);
        self.receipts.insert(receipt_id, receipt);
        self.installed.insert(id.into(), pkg);
        self.prune_receipts();
        Ok(())
    }

    fn dependent_on(&self, id: &str) -> bool {
        self.installed.iter().any(|(other, p)| {
            p.enabled
                && p.manifest.dependencies.iter().any(|dep| dep == id)
                && self.checked(other, p).is_ok()
        })
    }

    pub fn enable(&mut self, id: &str, on: bool) -> Result<()> {
        let pkg = self.installed.get(id).ok_or(Problem::NotInstalled)?;
        if on {
            let receipt = self
                .receipts
                .get(&pkg.receipt)
                .ok_or(Problem::DamagedPackage)?;
            self.resolve_enabled(Some((id, pkg, receipt)), super::stream_supports_face_maps())?;
        } else if pkg.enabled && self.dependent_on(id) {
            return Err(Problem::InUse.into());
        }
        self.installed.get_mut(id).unwrap().enabled = on;
        Ok(())
    }

    pub fn uninstall(&mut self, id: &str) -> Result<()> {
        if self.dependent_on(id) {
            return Err(Problem::InUse.into());
        }
        self.installed.remove(id).ok_or(Problem::NotInstalled)?;
        self.prune_receipts();
        Ok(())
    }

    pub fn configure(&mut self, id: &str, cfg: Config) -> Result<()> {
        let pkg = self.installed.get(id).ok_or(Problem::NotInstalled)?;
        self.checked(id, pkg)?;
        if self.platform_detail(&pkg.manifest).is_some() {
            return Err(Problem::Incompatible.into());
        }
        pkg.manifest
            .validate_config(&cfg)
            .map_err(|_| Problem::BadConfig)?;
        self.installed.get_mut(id).unwrap().config = cfg;
        Ok(())
    }

    pub fn selected(&self, allow_pad: bool) -> Result<Selected> {
        self.resolve_enabled(None, allow_pad)
    }

    fn resolve_enabled(
        &self,
        replacement: Option<(&str, &Installed, &Receipt)>,
        allow_pad: bool,
    ) -> Result<Selected> {
        let mut candidates = Vec::new();
        for (id, p) in &self.installed {
            if p.enabled && !replacement.is_some_and(|(k, _, _)| id == k) {
                let receipt = self
                    .receipts
                    .get(&p.receipt)
                    .ok_or(Problem::DamagedPackage)?;
                candidates.push((id.as_str(), p, receipt));
            }
        }
        candidates.extend(replacement);
        let mut selected = Selected::default();
        for &(id, p, receipt) in &candidates {
            let source = self
                .repositories
                .get(&p.repo)
                .ok_or(Problem::DamagedPackage)?;
            let v = Self::verify_against(id, p, source, receipt)?;
            if self.platform_detail(&p.manifest).is_some() {
                return Err(Problem::Incompatible.into());
            }
            let others = candidates
                .iter()
                .filter(|(k, _, _)| *k != id)
                .map(|(_, other, _)| &other.manifest)
                .collect::<Vec<_>>();
            if let Some(issue) = manifest::relationship_detail(&p.manifest, &others) {
                return Err(match issue.code {
                    "dependency" => Problem::Dependency,
                    _ => Problem::Conflict,
                }
                .into());
            }
            p.manifest
                .validate_config(&p.config)
                .map_err(|_| Problem::BadConfig)?;
            match v.operation {
                Operation::Luma(mut lut) => {
                    if selected.filter.is_some() {
                        return Err(Problem::Conflict.into());
                    }
                    let config = manifest::effective_config(&p.manifest, &p.config);
                    if let Some(setting) = config.get("strength") {
                        let n = setting
                            .as_u64()
                            .filter(|&n| n <= 100)
                            .ok_or(Problem::BadConfig)?;
                        lut.set_strength(n as u8);
                    }
                    selected.filter = Some(Filter::Signed(v.id, lut));
                }
                Operation::Face(map) => {
                    if !allow_pad {
                        return Err(Problem::Incompatible.into());
                    }
                    if selected.pad.is_some() {
                        return Err(Problem::Conflict.into());
                    }
                    selected.pad = Some((v.id, map));
                }
            }
        }
        Ok(selected)
    }
}

// Open only fixed names under the application-owned directory validated
// by storage. No truncate, writes, or chmod on an existing inode. In particular,
// a hard link cannot turn atomic replacement into a write through to another file.
fn regular(meta: &fs::Metadata) -> bool {
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1
            || meta.uid() != rustix::process::geteuid().as_raw()
            || meta.mode() & 0o022 != 0
        {
            return false;
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return false;
        } // FILE_ATTRIBUTE_REPARSE_POINT
    }
    true
}

fn open_regular(path: &Path, lock: bool) -> Result<Option<File>> {
    match fs::symlink_metadata(path) {
        Ok(m) if !regular(&m) => return Err(Problem::Storage.into()),
        Ok(_) => (),
        Err(e) if e.kind() == io::ErrorKind::NotFound && !lock => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(_) => return Err(Problem::Storage.into()),
    }
    let mut o = OpenOptions::new();
    o.read(true).write(lock).create(lock);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        o.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let f = o.open(path).map_err(|_| Problem::Storage)?;
    if !regular(&f.metadata().map_err(|_| Problem::Storage)?) {
        return Err(Problem::Storage.into());
    }
    Ok(Some(f))
}

fn read_json<T: serde::de::DeserializeOwned + Default>(
    root: &Path,
    name: &str,
    limit: usize,
) -> Result<T> {
    if let Some(file) = open_regular(&root.join(name), false)? {
        let len = file.metadata().map_err(|_| Problem::Storage)?.len();
        if len > limit as u64 {
            return Err(Problem::Limit.into());
        }
        let mut buf = Vec::with_capacity(len as usize);
        file.take(limit as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|_| Problem::Storage)?;
        if buf.len() > limit {
            return Err(Problem::Limit.into());
        }
        serde_json::from_slice(&buf).map_err(|_| Problem::CorruptState.into())
    } else {
        Ok(T::default())
    }
}

fn read_at(root: &Path, version: &str) -> Result<State> {
    hydrate(read_json(root, STATE_FILE, MAX_STATE)?, version)
}

/// Keep package preferences independent of signed receipts. A viewer using
/// only package providers never has to open or validate repository state.
pub(super) type CoreSettings = BTreeMap<String, Config>;

pub(super) fn read_core(manager: &Manager) -> Result<CoreSettings> {
    match crate::storage::existing_plugin_root(&manager.paths, &manager.id)
        .map_err(|_| Problem::Storage)?
    {
        Some(root) => read_json(&root, CORE_FILE, MAX_CORE),
        None => Ok(CoreSettings::new()),
    }
}

pub(super) fn change_core<T>(
    manager: &Manager,
    f: impl FnOnce(&mut CoreSettings) -> Result<T>,
) -> Result<T> {
    let root = crate::storage::ensure_plugin_root(&manager.paths, &manager.id)
        .map_err(|_| Problem::Storage)?;
    let _lock = writer(&root)?;
    let mut prefs = read_json(&root, CORE_FILE, MAX_CORE)?;
    let result = f(&mut prefs)?;
    save(&root, CORE_FILE, MAX_CORE, &prefs)?;
    Ok(result)
}

/// Its own file, so a damaged one cannot take settings with it.
pub(super) fn read_picks(manager: &Manager) -> Result<super::packaged::Picks> {
    match crate::storage::existing_plugin_root(&manager.paths, &manager.id)
        .map_err(|_| Problem::Storage)?
    {
        Some(root) => read_json(&root, PICKS_FILE, MAX_PICKS),
        None => Ok(Default::default()),
    }
}

pub(super) fn change_picks<T>(
    manager: &Manager,
    f: impl FnOnce(&mut super::packaged::Picks) -> Result<T>,
) -> Result<T> {
    let root = crate::storage::ensure_plugin_root(&manager.paths, &manager.id)
        .map_err(|_| Problem::Storage)?;
    let _lock = writer(&root)?;
    let mut picks = read_json(&root, PICKS_FILE, MAX_PICKS)?;
    let result = f(&mut picks)?;
    save(&root, PICKS_FILE, MAX_PICKS, &picks)?;
    Ok(result)
}

fn hydrate(mut state: State, version: &str) -> Result<State> {
    state.client_version = version.to_owned();
    // Never let a saved record substitute a key or payload for the pinned collection.
    if state.repositories.contains_key(OFFICIAL) {
        return Err(Problem::CorruptState.into());
    }
    state
        .repositories
        .insert(OFFICIAL.into(), repository::official()?);
    state.validate_shape()?;
    Ok(state)
}

pub fn read(manager: &Manager) -> Result<State> {
    match crate::storage::existing_plugin_root(&manager.paths, &manager.id)
        .map_err(|_| Problem::Storage)?
    {
        Some(root) => read_at(&root, &manager.version),
        None => hydrate(State::default(), &manager.version),
    }
}

// Bound the *actual encoded bytes* before writing them, including JSON escaping.
struct Limited<'a> {
    out: &'a mut File,
    left: usize,
    over: bool,
}
impl Write for Limited<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if b.len() > self.left {
            self.over = true;
            return Err(io::Error::other("library exceeds size limit"));
        }
        let n = self.out.write(b)?;
        self.left -= n;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

pub fn change<T>(manager: &Manager, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
    change_at(
        &crate::storage::ensure_plugin_root(&manager.paths, &manager.id)
            .map_err(|_| Problem::Storage)?,
        &manager.version,
        f,
    )
}

struct Writer(File);

impl Drop for Writer {
    fn drop(&mut self) {
        // Closing the file alone can leave the lock held until a concurrently
        // launched helper execs and closes its copy of the descriptor.
        let _ = self.0.unlock();
    }
}

fn writer(root: &Path) -> Result<Writer> {
    let lock = open_regular(&root.join(LOCK_FILE), true)?.ok_or(Problem::Storage)?;
    lock.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => Problem::Busy,
        _ => Problem::Storage,
    })?;
    Ok(Writer(lock))
}

fn change_at<T>(root: &Path, version: &str, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
    let _lock = writer(root)?;
    let mut state = read_at(root, version)?;
    let result = f(&mut state)?;
    state.prune_receipts();
    state.validate_shape()?;
    // The built-in source is always reconstructed locally. Old signed receipts are not.
    state.repositories.remove(OFFICIAL);
    save(root, STATE_FILE, MAX_STATE, &state)?;
    Ok(result)
}

fn save(root: &Path, name: &str, limit: usize, state: &impl Serialize) -> Result<()> {
    progress("saving", -1);
    let mut temp = tempfile::NamedTempFile::new_in(root).map_err(|_| Problem::Storage)?;
    let mut out = Limited {
        out: temp.as_file_mut(),
        left: limit,
        over: false,
    };
    let written = {
        let mut buffered = BufWriter::new(&mut out);
        serde_json::to_writer(&mut buffered, &state).is_ok() && buffered.flush().is_ok()
    };
    if !written {
        return Err(if out.over {
            Problem::Limit
        } else {
            Problem::Storage
        }
        .into());
    }
    temp.as_file().sync_all().map_err(|_| Problem::Storage)?;
    temp.persist(root.join(name))
        .map_err(|_| Problem::Storage)?;
    // The rename has committed. Some local filesystems cannot fsync a directory;
    // do not report the already-visible transaction as a failed change in that case.
    #[cfg(unix)]
    let _ = File::open(root).and_then(|dir| dir.sync_all());
    Ok(())
}

#[cfg(test)]
mod tests;
