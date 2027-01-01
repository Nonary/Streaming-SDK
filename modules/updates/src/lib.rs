//! Signed, per-module updates. The distribution supplies the allowed module
//! contracts. Only the distribution or local operator can pin sources.
pub mod cache;
mod channels;
pub mod components;
mod consent;
#[path = "../../../host/shared/github.rs"]
mod github;
pub mod updater;
use ed25519_dalek::{Signature, VerifyingKey};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub type Validator = fn(&[u8]) -> Result<()>;
/// Optional application check, borrowed only for the current operation.
/// Runs after signature, digest, and built-in format validation and before
/// installing, selecting, or returning bytes. Failure rejects the candidate.
pub type Validation<'a> = Option<&'a dyn Fn(&Module<'_>, &[u8]) -> Result<()>>;

pub struct Module<'a> {
    pub id: &'a str,
    pub contract: &'a str,
    pub bundled: &'a str,
    /// Use "any" only for portable data.
    pub target: &'a str,
    pub limit: usize,
    pub validate: Validator,
}

fn coordinate(value: &str) -> bool {
    value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
}

impl Module<'_> {
    /// Validate dynamically supplied application metadata before accepting it
    /// into an inventory. This grants no permissions and performs no I/O.
    pub fn check_descriptor(&self) -> Result<()> {
        if !coordinate(self.id)
            || !coordinate(self.target)
            || self.contract.trim().is_empty()
            || self.contract.chars().any(char::is_control)
            || self.limit == 0
            || self.limit > isize::MAX as usize
        {
            return Err("invalid application module descriptor".into());
        }
        Version::parse(self.bundled)?;
        Ok(())
    }
}
/// The result of an operator-pinned module command. `Selected` takes effect
/// on the next launch, leaving the running session alone.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Current,
    Available,
    AlreadyInstalled,
    Selected,
}

#[derive(Debug, Serialize)]
pub struct Outcome {
    pub id: String,
    pub version: String,
    pub status: Status,
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let suffix = match self.status {
            Status::Current => "",
            Status::Available => " available",
            Status::AlreadyInstalled => " already installed",
            Status::Selected => " selected for next launch",
        };
        write!(f, "{} {}{suffix}", self.id, self.version)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    #[serde(skip)]
    release: Option<std::sync::Arc<channels::Release>>,
    // A legacy map-only pin must never gain permission to supply executable code.
    #[serde(default)]
    native: bool,
    repository: String,
    key: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    id: String,
    contract: String,
    target: String,
    version: Version,
    sha256: String,
    size: usize,
}
#[derive(Clone, Deserialize, Serialize, PartialEq)]
struct Signed {
    manifest: String,
    signature: String,
}
#[derive(Default, Deserialize, Serialize)]
struct State {
    highest: Option<Version>,
    current: Option<Signed>,
    previous: Option<Signed>,
    // A second install can arrive before the first has ever been opened.
    // Keep the last ABI that initialized independently of manual undo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_good: Option<Signed>,
}
#[derive(Clone)]
pub struct Installed {
    pub version: Version,
    pub path: PathBuf,
    pub bytes: Vec<u8>,
}
#[derive(Debug)]
struct Replay;
impl std::fmt::Display for Replay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("replayed or conflicting module version")
    }
}
impl std::error::Error for Replay {}

struct Store<'a> {
    validation: Validation<'a>,
    root: PathBuf,
    source: Source,
}
fn read(reader: impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err("module exceeds size limit".into());
    }
    Ok(bytes)
}

/// Fetch bounded bytes from an operator-configured HTTPS module repository.
/// Transport does not authenticate a release. The caller must still verify its
/// signed metadata, scope, size and content before installation.
pub fn fetch_https(base: &str, name: &str, limit: usize) -> Result<Vec<u8>> {
    if !name.split('/').all(coordinate) || !(1..=536_870_912).contains(&limit) {
        return Err("invalid module resource or size".into());
    }
    if !base.starts_with("https://") || base.contains(['?', '#', '@']) {
        return Err("expected an HTTPS module repository".into());
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .into();
    let initial = if github::canonical(base).is_some() {
        format!(
            "{}/releases/latest/download/{name}",
            github::repository(base)
        )
    } else {
        format!("{}/{name}", base.trim_end_matches('/'))
    };
    let mut url = initial.clone();
    let mut response = agent.get(&url).call()?;
    for _ in 0..2 {
        if !response.status().is_redirection() {
            break;
        }
        let next = response
            .headers()
            .get("location")
            .ok_or("missing module release location")?
            .to_str()?;
        if !github::release_redirect(&initial, &url, next) {
            return Err("unexpected module release location".into());
        }
        url = next.to_string();
        response = agent.get(&url).call()?;
    }
    if response.status() != 200 {
        return Err("unexpected module response".into());
    }
    read(response.body_mut().as_reader(), limit)
}

#[test]
fn https_transport_requires_bounded_repository_resources() {
    for path in [
        "",
        "../release.json",
        "obj//digest",
        "objects/.",
        "/absolute",
        "x?a",
        "a%2fb",
    ] {
        assert!(fetch_https("https://localhost", path, 1).is_err());
    }
    for url in [
        "http://localhost",
        "/local",
        "https://x?a",
        "https://user@x",
        "https://x#ref",
    ] {
        assert!(fetch_https(url, "release.json", 1).is_err());
    }
    assert!(fetch_https("https://localhost", "release.json", usize::MAX).is_err());
}

fn atomic(file: &Path, bytes: &[u8]) -> Result<()> {
    // tempfile calls MoveFileExW with the supplied paths. Use the verbatim
    // directory for both names on Windows: the digest alone adds 72 characters
    // and the destination need not exist yet.
    #[cfg(windows)]
    let file = fs::canonicalize(file.parent().ok_or("no module directory")?)?
        .join(file.file_name().ok_or("no module file name")?);
    let mut temp = tempfile::NamedTempFile::new_in(file.parent().ok_or("no module directory")?)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(file)?;
    Ok(())
}
pub fn sources_enabled() -> bool {
    channels::registered().is_some() || std::env::var_os("STREAMING_MODULES").is_some()
}

fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(path)?;
    Ok(())
}

fn sources(path: &Path) -> Result<BTreeMap<String, Source>> {
    if !path.is_absolute() {
        return Err("expected an absolute module configuration path".into());
    }
    Ok(serde_json::from_slice(&read(File::open(path)?, 65536)?)?)
}
impl<'a> Store<'a> {
    fn open(m: &Module) -> Result<Option<Self>> {
        if let Some((pins, path)) = channels::registered() {
            let release = pins.release(&updater::channel(path)?)?;
            return Self::for_pin(m, path, pins.pin(m, &release));
        }
        let Some(path) = std::env::var_os("STREAMING_MODULES").map(PathBuf::from) else {
            return Ok(None);
        };
        let mut sources = sources(&path)?;
        Self::for_pin(m, &path, sources.remove(m.id))
    }
    fn for_pin(m: &Module, path: &Path, source: Option<Source>) -> Result<Option<Self>> {
        if !path.is_absolute() || !coordinate(m.target) || !coordinate(m.id) {
            return Err("expected absolute module configuration and safe module ID".into());
        }
        if m.id == "client.video.decoder"
            && m.contract == "ffmpeg-decoder/1"
            && std::env::var_os("STREAMING_MODULAR_CLIENT").is_some()
        {
            return Ok(None);
        }
        let Some(source) = source else {
            return Ok(None);
        };
        if matches!(m.contract, "client-worker/3" | "linux-seat-worker/1") && !source.native {
            return Ok(None);
        }
        if matches!(m.id, "host.input.devices" | "client.input.devices")
            && (m.target != "any") != source.native
        {
            return Ok(None);
        }
        if m.id == "host.video.encoder"
            && m.contract == "ffmpeg-encoder/1"
            && std::env::var_os("STREAMING_MODULAR_HOST").is_some()
        {
            return Ok(None);
        }
        let mut root = path.with_extension("installed").join(m.id).join(m.target);
        if let Some(release) = &source.release {
            // Preserve selected versions, replay protection and rollback history
            // when the daily channel is renamed from Nightly to Pre-Release.
            root.push(if release.channel == "pre-release" {
                "nightly"
            } else {
                &release.channel
            });
        }
        // Private ABI builds may reuse a logical ID previously used for a
        // portable bridge. Keep rollback and replay protection per baseline.
        if m.contract.starts_with("distribution/2/") {
            root.push(hex::encode(Sha256::digest(m.contract.as_bytes())));
        }
        Ok(Some(Self {
            root,
            source,
            validation: None,
        }))
    }
    fn fetch(&self, name: &str, limit: usize) -> Result<Vec<u8>> {
        let base = &self.source.repository;
        if Path::new(base).is_absolute() {
            return read(File::open(Path::new(base).join(name))?, limit);
        }
        fetch_https(base, name, limit)
    }
    fn state(&self) -> Result<State> {
        match File::open(self.root.join("state.json")) {
            Ok(f) => Ok(serde_json::from_slice(&read(f, 65536)?)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e.into()),
        }
    }
    fn authenticate(&self, s: &Signed) -> Result<()> {
        let mut raw = [0; 32];
        hex::decode_to_slice(&self.source.key, &mut raw)?;
        let key = VerifyingKey::from_bytes(&raw)?;
        key.verify_strict(
            s.manifest.as_bytes(),
            &Signature::from_slice(&hex::decode(&s.signature)?)?,
        )?;
        Ok(())
    }
    fn verified_manifest(&self, m: &Module, s: &Signed) -> Result<Manifest> {
        self.authenticate(s)?;
        let meta: Manifest = serde_json::from_str(&s.manifest)?;
        if meta.id != m.id
            || meta.contract != m.contract
            || meta.target != m.target
            || meta.size == 0
            || meta.size > m.limit
            || meta.sha256.len() != 64
            || !meta.sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || !meta.version.pre.is_empty()
            || !meta.version.build.is_empty()
        {
            return Err("incompatible module or version".into());
        }
        Ok(meta)
    }
    fn verify(&self, m: &Module, s: &Signed) -> Result<Manifest> {
        let meta = self.verified_manifest(m, s)?;
        if meta.version <= Version::parse(m.bundled)? {
            return Err("version at/below bundled version".into());
        }
        Ok(meta)
    }
    fn load(&self, m: &Module, s: &Signed, download: bool) -> Result<Installed> {
        let meta = self.verify(m, s)?;
        let path = self.root.join(format!(
            "{}.{}",
            meta.sha256,
            if m.contract == "client-worker/3" {
                "worker"
            } else if m.target == "any" {
                "json"
            } else {
                std::env::consts::DLL_EXTENSION
            }
        ));
        let bytes = if download {
            match cache::get(&meta.sha256, meta.size) {
                Some(bytes) => bytes,
                None => self.fetch(&meta.sha256, meta.size)?,
            }
        } else {
            read(File::open(&path)?, meta.size)?
        };
        if bytes.len() != meta.size || hex::encode(Sha256::digest(&bytes)) != meta.sha256 {
            return Err("module digest mismatch".into());
        }
        (m.validate)(&bytes)?;
        if let Some(check) = self.validation {
            check(m, &bytes)?;
        }
        if download {
            cache::put(&meta.sha256, &bytes);
        }
        if download
            && !File::open(&path)
                .ok()
                .and_then(|f| read(f, meta.size).ok())
                .is_some_and(|v| v == bytes)
        {
            atomic(&path, &bytes)?
        }
        Ok(Installed {
            version: meta.version,
            path,
            bytes,
        })
    }
    fn action(&self, m: &Module, action: &str) -> Result<Outcome> {
        self.reviewed_action(m, action, None)
    }
    fn reviewed_action(&self, m: &Module, action: &str, approval: Option<&str>) -> Result<Outcome> {
        self.commit(m, action, approval, None)
    }
    fn writer(&self) -> Result<File> {
        private_dir(&self.root)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root.join("lock"))?;
        lock.try_lock()?;
        Ok(lock)
    }

    fn confirm(&self, opened: &Signed) -> Result<()> {
        let _lock = self.writer()?;
        let mut state = self.state()?;
        if state.current.as_ref() == Some(opened) {
            state.last_good = Some(opened.clone());
            atomic(&self.root.join("state.json"), &serde_json::to_vec(&state)?)?;
        }
        Ok(())
    }

    fn commit(
        &self,
        m: &Module,
        action: &str,
        approval: Option<&str>,
        failed: Option<&Signed>,
    ) -> Result<Outcome> {
        let outcome = |version, status| {
            Ok(Outcome {
                id: m.id.into(),
                version,
                status,
            })
        };
        let _lock = self.writer()?;
        let mut state = self.state()?;
        let file = self.root.join("state.json");
        match action {
            "status" => {
                return outcome(
                    match &state.current {
                        Some(s) => self.load(m, s, false)?.version.to_string(),
                        None => m.bundled.into(),
                    },
                    Status::Current,
                );
            }
            "rollback" => {
                // A late loader failure must not roll back a newer selection.
                if failed.is_some() && state.current.as_ref() != failed {
                    return Err("selection changed during recovery".into());
                }
                if state.current.is_none() {
                    return Err("already using bundled module".into());
                }
                let good = state.last_good.take();
                let previous = state.previous.take();
                state.current = good
                    .filter(|s| failed.is_some() && Some(s) != failed)
                    .or(previous)
                    .filter(|prev| self.load(m, prev, false).is_ok());
            }
            "check" | "update" => {
                let offer: Signed = if let Some(release) = &self.source.release {
                    let Some(offer) = release.offer(self, m)? else {
                        let version = match &state.current {
                            Some(s) => self.load(m, s, false)?.version.to_string(),
                            None => m.bundled.into(),
                        };
                        return outcome(version, Status::Current);
                    };
                    if offer.manifest.len() > 8192 {
                        return Err("oversized release manifest".into());
                    }
                    offer
                } else {
                    serde_json::from_slice(&self.fetch("latest.json", 8192)?)?
                };
                let meta = self.verified_manifest(m, &offer)?;
                let baseline = Version::parse(m.bundled)?;
                if meta.version == baseline && state.highest.is_none() && state.current.is_none() {
                    // A feed may still advertise the version shipped in this build.
                    // Never install or activate a replacement at that same version.
                    return outcome(m.bundled.into(), Status::Current);
                }
                if meta.version <= baseline {
                    return Err(Replay.into());
                }
                if state.highest.as_ref().is_some_and(|v| meta.version <= *v) {
                    if state.highest.as_ref() == Some(&meta.version)
                        && state
                            .current
                            .as_ref()
                            .is_some_and(|s| s.manifest == offer.manifest)
                    {
                        self.load(m, &offer, false)?;
                        return outcome(meta.version.to_string(), Status::AlreadyInstalled);
                    }
                    return Err(Replay.into());
                }
                if action == "check" {
                    if let Some(previous) = approval
                        && previous == consent::token(self, m, &state, &offer)?
                    {
                        return Err(consent::Hold {
                            token: previous.to_owned(),
                            version: meta.version,
                        }
                        .into());
                    }
                    return outcome(meta.version.to_string(), Status::Available);
                }
                let candidate = self.load(m, &offer, true)?;
                consent::check(self, m, &state, &offer, &candidate, approval)?;
                state.highest = Some(meta.version);
                state.previous = state.current.replace(offer);
            }
            _ => return Err("expected status, check, update or rollback".into()),
        }
        let version = match &state.current {
            Some(s) => self.verify(m, s)?.version.to_string(),
            None => m.bundled.into(),
        };
        atomic(&file, &serde_json::to_vec(&state)?)?;
        outcome(version, Status::Selected)
    }
}
/// Recheck the signature, target and bytes before each new selection.
pub fn selected(m: &Module) -> Result<Option<Installed>> {
    selected_with(m, None)
}

/// Like [selected], with an additional scoped application validator.
pub fn selected_with(m: &Module, validation: Validation<'_>) -> Result<Option<Installed>> {
    let Some(mut store) = Store::open(m)? else {
        return Ok(None);
    };
    store.validation = validation;
    store
        .state()?
        .current
        .map(|s| store.load(m, &s, false))
        .transpose()
}
/// Resolve a signed host module and its required ABI before creating any
/// resources. Only permanent image/contract failures belong in `open`. A busy
/// device, unsupported stream or failed session is never grounds for rollback.
pub fn open_recovering<T>(m: &Module, open: impl Fn(Installed) -> Result<T>) -> Result<Option<T>> {
    let Some(store) = Store::open(m)? else {
        return Ok(None);
    };
    let state = store.state()?;
    let Some(current) = state.current.as_ref() else {
        return Ok(None);
    };
    let load = |s| store.load(m, s, false).and_then(&open);
    match load(current) {
        Ok(value) => {
            if state.last_good.as_ref() != Some(current) && store.confirm(current).is_err() {
                // A concurrent writer cannot invalidate an already-open handle.
                eprintln!("{} could not record successful initialization", m.id);
            }
            Ok(Some(value))
        }
        Err(error) => {
            let outcome = store.commit(m, "rollback", None, Some(current))?;
            eprintln!(
                "{} failed verification or initialization. Restored {}.",
                m.id, outcome.version
            );
            if outcome.version == m.bundled {
                return Err(error);
            }
            let restored = store.state()?.current.ok_or("missing previous release")?;
            let value = load(&restored)?;
            let _ = store.confirm(&restored);
            Ok(Some(value))
        }
    }
}

/// Tab-separated release coordinates for distributors and CLI users.
pub fn describe(m: &Module) {
    println!("{}\t{}\t{}\t{}", m.id, m.contract, m.target, m.bundled);
}

/// Perform status, check, update or rollback without writing to stdout.
/// Use only a descriptor supplied by the application or its trusted package.
pub fn execute(m: &Module, action: &str) -> Result<Outcome> {
    execute_with(m, action, None)
}

/// Like [execute], with an additional scoped application validator.
pub fn execute_with(m: &Module, action: &str, validation: Validation<'_>) -> Result<Outcome> {
    let mut store =
        Store::open(m)?.ok_or("no pinned source for this module in STREAMING_MODULES")?;
    store.validation = validation;
    store.action(m, action)
}

pub fn command(m: &Module, action: &str) -> Result<()> {
    println!("{}", execute(m, action)?);
    Ok(())
}

pub const TARGET: &str = env!("MODULE_TARGET");

fn has_library_header(os: &str, bytes: &[u8]) -> bool {
    match os {
        "windows" => bytes.starts_with(b"MZ"),
        // Intel and Apple Silicon both use little-endian Mach-O 64.
        // Universal files use a big-endian table with 32- or 64-bit offsets.
        "macos" => matches!(
            bytes.first_chunk::<4>(),
            Some(b"\xcf\xfa\xed\xfe") | Some(b"\xca\xfe\xba\xbe") | Some(b"\xca\xfe\xba\xbf")
        ),
        _ => bytes.starts_with(b"\x7fELF"),
    }
}

/// Reject obvious format mismatches before passing signed bytes to the platform loader.
pub fn library_format(bytes: &[u8]) -> Result<()> {
    if has_library_header(std::env::consts::OS, bytes) {
        Ok(())
    } else {
        Err("invalid library format".into())
    }
}

/// Resolve a pin without contacting its repository.
pub fn configured(module: &Module) -> Result<bool> {
    Ok(Store::open(module)?.is_some())
}

impl Installed {
    /// Extract a verified package member to an immutable, digest-named path.
    pub fn member(&self, bytes: &[u8]) -> Result<Installed> {
        library_format(bytes)?;
        let path = self.path.with_file_name(format!(
            "member-{}.{}",
            hex::encode(Sha256::digest(bytes)),
            std::env::consts::DLL_EXTENSION
        ));
        if !File::open(&path)
            .ok()
            .and_then(|f| read(f, bytes.len()).ok())
            .is_some_and(|v| v == bytes)
        {
            atomic(&path, bytes)?;
        }
        Ok(Installed {
            version: self.version.clone(),
            path,
            bytes: bytes.to_vec(),
        })
    }
}

#[test]
fn native_modules_use_the_target_library_format() {
    let platforms = ["windows", "macos", "linux", "android"];
    for (magic, expected) in [
        (&b"MZ"[..], &["windows"][..]),
        (&b"\xcf\xfa\xed\xfe"[..], &["macos"][..]),
        (&b"\xca\xfe\xba\xbe"[..], &["macos"][..]),
        (&b"\xca\xfe\xba\xbf"[..], &["macos"][..]),
        (&b"\x7fELF"[..], &["linux", "android"][..]),
    ] {
        for os in platforms {
            assert_eq!(has_library_header(os, magic), expected.contains(&os));
            assert!(!has_library_header(os, &magic[..magic.len() - 1]));
        }
    }
}

#[test]
fn replace_module_beyond_windows_max_path() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir
        .path()
        .join("nested-profile".repeat(9))
        .join("deep-module".repeat(10));
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join(format!("{}.worker", "a".repeat(64)));
    assert!(path.as_os_str().len() > 260);
    atomic(&path, b"previous").unwrap();
    atomic(&path, b"replacement").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
}
