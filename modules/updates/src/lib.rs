//! Opt-in, per-module updates. The distribution supplies the allowed module
//! contracts. Only a local operator can pin a repository and signing key.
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

pub struct Module<'a> {
    pub id: &'a str,
    pub contract: &'a str,
    pub bundled: &'a str,
    /// Use "any" only for portable data.
    pub target: &'a str,
    pub limit: usize,
    pub validate: Validator,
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
#[derive(Clone, Deserialize, Serialize)]
struct Signed {
    manifest: String,
    signature: String,
}
#[derive(Default, Deserialize, Serialize)]
struct State {
    highest: Option<Version>,
    current: Option<Signed>,
    previous: Option<Signed>,
}
#[derive(Clone)]
pub struct Installed {
    pub version: Version,
    pub path: PathBuf,
    pub bytes: Vec<u8>,
}
struct Store {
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
fn atomic(file: &Path, bytes: &[u8]) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(file.parent().ok_or("no module directory")?)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(file)?;
    Ok(())
}
impl Store {
    fn open(m: &Module) -> Result<Option<Self>> {
        let Some(path) = std::env::var_os("STREAMING_MODULES").map(PathBuf::from) else {
            return Ok(None);
        };
        if !path.is_absolute()
            || !m.target.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !m
                .target
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
            || !m.id.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !m
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        {
            return Err("expected absolute module configuration and safe module ID".into());
        }
        let mut sources: BTreeMap<String, Source> =
            serde_json::from_slice(&read(File::open(&path)?, 65536)?)?;
        if m.id == "client.decode"
            && m.contract == "ml-ffmpeg/1"
            && std::env::var_os("STREAMING_MODULAR_CLIENT").is_some()
        {
            return Ok(None);
        }
        let Some(source) = sources.remove(m.id) else {
            return Ok(None);
        };
        if matches!(m.id, "host.input" | "client.input") && (m.target != "any") != source.native {
            return Ok(None);
        }
        if m.id == "host.encode"
            && m.contract == "vibe-ffmpeg/1"
            && std::env::var_os("STREAMING_MODULAR_HOST").is_some()
        {
            return Ok(None);
        }
        let mut root = path.with_extension("installed").join(m.id).join(m.target);
        // Private ABI builds may reuse a logical ID previously used for a
        // portable bridge. Keep rollback and replay protection per baseline.
        if m.contract.starts_with("distribution/2/") {
            root.push(hex::encode(Sha256::digest(m.contract.as_bytes())));
        }
        Ok(Some(Self { root, source }))
    }
    fn fetch(&self, name: &str, limit: usize) -> Result<Vec<u8>> {
        let base = &self.source.repository;
        if Path::new(base).is_absolute() {
            return read(File::open(Path::new(base).join(name))?, limit);
        }
        if !base.starts_with("https://") || base.contains(['?', '#', '@']) {
            return Err("use HTTPS or an absolute repository path".into());
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(120)))
            .build()
            .into();
        let mut response = agent
            .get(format!("{}/{name}", base.trim_end_matches('/')))
            .call()?;
        if response.status() != 200 {
            return Err("unexpected module response".into());
        }
        read(response.body_mut().as_reader(), limit)
    }
    fn state(&self) -> Result<State> {
        match File::open(self.root.join("state.json")) {
            Ok(f) => Ok(serde_json::from_slice(&read(f, 65536)?)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e.into()),
        }
    }
    fn verify(&self, m: &Module, s: &Signed) -> Result<Manifest> {
        let mut raw = [0; 32];
        hex::decode_to_slice(&self.source.key, &mut raw)?;
        let key = VerifyingKey::from_bytes(&raw)?;
        key.verify_strict(
            s.manifest.as_bytes(),
            &Signature::from_slice(&hex::decode(&s.signature)?)?,
        )?;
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
            || meta.version <= Version::parse(m.bundled)?
        {
            return Err("incompatible module or version at/below bundled version".into());
        }
        Ok(meta)
    }
    fn load(&self, m: &Module, s: &Signed, download: bool) -> Result<Installed> {
        let meta = self.verify(m, s)?;
        let path = self.root.join(format!(
            "{}.{}",
            meta.sha256,
            if m.target == "any" {
                "json"
            } else {
                std::env::consts::DLL_EXTENSION
            }
        ));
        let bytes = if download {
            self.fetch(&meta.sha256, meta.size)?
        } else {
            read(File::open(&path)?, meta.size)?
        };
        if bytes.len() != meta.size || hex::encode(Sha256::digest(&bytes)) != meta.sha256 {
            return Err("module digest mismatch".into());
        }
        (m.validate)(&bytes)?;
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
        let outcome = |version, status| {
            Ok(Outcome {
                id: m.id.into(),
                version,
                status,
            })
        };
        fs::create_dir_all(&self.root)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root.join("lock"))?;
        lock.try_lock()?;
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
                if state.current.is_none() {
                    return Err("already using bundled module".into());
                }
                state.current = state
                    .previous
                    .take()
                    .filter(|prev| self.load(m, prev, false).is_ok());
            }
            "check" | "update" => {
                let offer: Signed = serde_json::from_slice(&self.fetch("latest.json", 8192)?)?;
                let meta = self.verify(m, &offer)?;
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
                    return Err("replayed or conflicting module version".into());
                }
                if action == "check" {
                    return outcome(meta.version.to_string(), Status::Available);
                }
                self.load(m, &offer, true)?;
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
    let Some(store) = Store::open(m)? else {
        return Ok(None);
    };
    store
        .state()?
        .current
        .map(|s| store.load(m, &s, false))
        .transpose()
}
/// Tab-separated release coordinates for distributors and CLI users.
pub fn describe(m: &Module) {
    println!("{}\t{}\t{}\t{}", m.id, m.contract, m.target, m.bundled);
}

/// Perform status, check, update or rollback without writing to stdout.
/// Use only a descriptor supplied by the application or its trusted package.
pub fn execute(m: &Module, action: &str) -> Result<Outcome> {
    let store = Store::open(m)?.ok_or("no pinned source for this module in STREAMING_MODULES")?;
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
