//! Network-free, signed process generations. Only the distribution selects the
//! trust anchor and entry points. No plugin discovery, library loading or IPC.
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub const MAX_METADATA: u64 = 4 << 20;
pub const MAX_IMAGE: u64 = 512 << 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: String,
    size: u64,
    sha256: String,
    executable: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    scope: String,
    sequence: u64,
    version: String,
    expires: u64,
    files: Vec<Entry>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Release {
    pub id: String,
    pub sequence: u64,
    pub version: String,
}
impl Release {
    // Windows application DLLs and the sandbox have strict path budgets.
    // A sequence is unique within a store. Always verify the full signed
    // manifest digest before use, regardless of the directory name.
    fn directory(&self) -> String {
        if cfg!(windows) {
            format!("{:016x}", self.sequence)
        } else {
            self.id.clone()
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct State {
    pub active: Release,
    previous: Option<Release>,
    pending: Option<Release>,
    pub floor: u64,
    trial: bool,
}
pub struct Trust<'a> {
    pub scope: &'a str,
    pub key: &'a str,
    pub required: &'a [&'a str],
}
pub struct Store<'a> {
    trust: Trust<'a>,
    root: PathBuf,
    _lock: File,
    state: State,
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
fn valid(path: &str) -> bool {
    path.len() <= 512
        && path.split('/').all(|s| {
            let stem = s
                .split('.')
                .next()
                .unwrap_or("")
                .trim_end()
                .to_ascii_uppercase();
            !s.is_empty()
                && !s.ends_with(['.', ' '])
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-+@. ()".contains(&b))
                && !matches!(stem.as_str(), "AUX" | "PRN" | "NUL" | "CON")
                && !(stem.len() == 4
                    && (stem.starts_with("COM") || stem.starts_with("LPT"))
                    && stem.as_bytes()[3].is_ascii_digit())
        })
}
pub fn plain(path: &Path) -> Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err("unexpected reparse point".into());
        }
    }
    if !meta.is_file() && !meta.is_dir() {
        return Err("unexpected link or special file".into());
    }
    Ok(meta)
}
pub fn directory(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        fs::create_dir_all(path)?;
    }
    if !plain(path)?.is_dir() {
        return Err("expected directory".into());
    }
    Ok(())
}
pub fn read(path: &Path) -> Result<Vec<u8>> {
    if !plain(path)?.is_file() {
        return Err("expected metadata file".into());
    }
    let mut buf = Vec::new();
    File::open(path)?
        .take(MAX_METADATA + 1)
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_METADATA {
        return Err("oversized metadata".into());
    }
    Ok(buf)
}
fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    let _ = path;
    Ok(())
}
fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().ok_or("no parent")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    sync_dir(dir)
}
impl Trust<'_> {
    fn parse(&self, raw: &[u8], fresh: bool) -> Result<(Manifest, Release)> {
        if raw.len() as u64 > MAX_METADATA || raw.get(128) != Some(&b'\n') {
            return Err("bad envelope".into());
        }
        let key = VerifyingKey::from_bytes(
            &hex::decode(self.key)?
                .try_into()
                .map_err(|_| "bad anchor")?,
        )?;
        let body = &raw[129..];
        key.verify_strict(body, &Signature::from_slice(&hex::decode(&raw[..128])?)?)?;
        let m: Manifest = serde_json::from_slice(body)?;
        if m.scope != self.scope
            || m.sequence == 0
            || m.version.is_empty()
            || m.files.is_empty()
            || m.files.len() > 16000
        {
            return Err("wrong distribution or incomplete generation".into());
        }
        if fresh && m.expires <= SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() {
            return Err("expired offer".into());
        }
        let mut names = BTreeSet::new();
        let mut left = MAX_IMAGE;
        for f in &m.files {
            if !valid(&f.path)
                || !names.insert(if cfg!(windows) {
                    f.path.to_ascii_lowercase()
                } else {
                    f.path.clone()
                })
                || f.sha256.len() != 64
            {
                return Err(format!("invalid or duplicate path: {}", f.path).into());
            }
            left = left.checked_sub(f.size).ok_or("image too large")?;
        }
        for path in self.required {
            if !m
                .files
                .iter()
                .any(|f| f.path == *path && f.executable && f.size > 0)
            {
                return Err(format!("missing executable {path}").into());
            }
        }
        let r = Release {
            id: digest(raw),
            sequence: m.sequence,
            version: m.version.clone(),
        };
        Ok((m, r))
    }
    pub fn inspect(&self, raw: &[u8]) -> Result<Release> {
        Ok(self.parse(raw, true)?.1)
    }
}

// The stream has no paths, offsets, compression or executable flags of its
// own. All framing comes from the authenticated inventory.
fn copy(file: &Entry, mut src: impl Read, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest.parent().ok_or("bad destination")?)?;
    let mut out = File::create_new(dest)?;
    let mut hash = Sha256::new();
    let mut left = file.size;
    let mut buf = [0; 65536];
    while left > 0 {
        let len = left.min(buf.len() as u64) as usize;
        src.read_exact(&mut buf[..len])?;
        hash.update(&buf[..len]);
        out.write_all(&buf[..len])?;
        left -= len as u64;
    }
    if hex::encode(hash.finalize()) != file.sha256 {
        return Err(format!("corrupt {}", file.path).into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        out.set_permissions(fs::Permissions::from_mode(if file.executable {
            0o700
        } else {
            0o600
        }))?;
    }
    out.sync_all()?;
    Ok(())
}
fn inventory(dir: &Path, depth: usize) -> Result<usize> {
    if depth > 64 || !plain(dir)?.is_dir() {
        return Err("invalid generation tree".into());
    }
    let mut n = 0;
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        n += if plain(&path)?.is_dir() {
            inventory(&path, depth + 1)?
        } else {
            1
        };
    }
    Ok(n)
}

impl<'a> Store<'a> {
    fn lock(root: &Path) -> Result<File> {
        directory(root)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("store.lock"))?;
        lock.lock()?;
        Ok(lock)
    }
    /// An updater can only stage for the generation which launched it.
    /// Call again after network I/O so a concurrent rollback wins.
    pub fn running(image: &Path, trust: Trust<'a>) -> Result<Self> {
        let root = image
            .parent()
            .and_then(Path::parent)
            .ok_or("missing store")?;
        let lock = Self::lock(root)?;
        let state: State = serde_json::from_slice(&read(&root.join("selection.json"))?)?;
        if !state.active.id.bytes().all(|b| b.is_ascii_hexdigit())
            || state.active.id.len() != 64
            || root.join(state.active.directory()).join("image") != image
        {
            return Err("not the active generation".into());
        }
        let (_, r) = trust.parse(
            &read(&root.join(state.active.directory()).join("generation.v1"))?,
            false,
        )?;
        if r != state.active || state.floor < r.sequence {
            return Err("invalid active release".into());
        }
        Ok(Self {
            root: root.to_owned(),
            trust,
            state,
            _lock: lock,
        })
    }
    /// Seed names that would shadow a public bootstrap have a fixed suffix.
    pub fn open(root: &Path, seed: &Path, trust: Trust<'a>, shadow: &[&str]) -> Result<Self> {
        let lock = Self::lock(root)?;
        let raw = read(&seed.join("generation.v1"))?;
        let (manifest, base) = trust.parse(&raw, false)?;
        let path = root.join("selection.json");
        let state: State = if path.try_exists()? {
            serde_json::from_slice(&read(&path)?)?
        } else {
            State {
                active: base.clone(),
                floor: base.sequence,
                previous: None,
                pending: None,
                trial: false,
            }
        };
        let mut s = Self {
            trust,
            root: root.to_owned(),
            _lock: lock,
            state,
        };
        if !path.try_exists()?
            || base.sequence > s.state.floor
            || (s.state.active == base && !root.join(base.directory()).try_exists()?)
        {
            s.install(&base, &raw, &manifest, |f, dest| {
                let name = if shadow.contains(&f.path.as_str()) {
                    format!("{}.image", f.path)
                } else {
                    f.path.clone()
                };
                let src = seed.join(name);
                if !plain(&src)?.is_file() {
                    return Err("invalid seed".into());
                }
                copy(f, File::open(src)?, dest)
            })?;
            s.state = State {
                active: base.clone(),
                floor: s.state.floor.max(base.sequence),
                previous: None,
                pending: None,
                trial: false,
            };
            s.save()?;
        }
        if s.state.floor < base.sequence || s.state.active.sequence < base.sequence {
            return Err("invalid selection floor".into());
        }
        Ok(s)
    }
    pub fn state(&self) -> &State {
        &self.state
    }
    fn save(&self) -> Result<()> {
        atomic(
            &self.root.join("selection.json"),
            &serde_json::to_vec(&self.state)?,
        )
    }
    fn install(
        &self,
        r: &Release,
        raw: &[u8],
        manifest: &Manifest,
        mut write: impl FnMut(&Entry, &Path) -> Result<()>,
    ) -> Result<()> {
        let dir = self.root.join(r.directory());

        let tmp = tempfile::tempdir_in(&self.root)?;
        for f in &manifest.files {
            write(f, &tmp.path().join("image").join(&f.path))?;
        }
        atomic(&tmp.path().join("generation.v1"), raw)?;
        if dir.try_exists()? {
            // Never merge into a damaged directory or follow its contents.
            let quarantine = tempfile::tempdir_in(&self.root)?;
            fs::rename(&dir, quarantine.path().join("damaged"))?;
        }
        fs::rename(tmp.path(), dir)?;
        sync_dir(&self.root)
    }
    pub fn verify(&self, r: &Release) -> Result<PathBuf> {
        if r.id.len() != 64 || !r.id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid selection".into());
        }
        let dir = self.root.join(r.directory());
        plain(&dir)?;
        let (m, release) = self
            .trust
            .parse(&read(&dir.join("generation.v1"))?, false)?;
        if release != *r {
            return Err("wrong selected generation".into());
        }
        let image = dir.join("image");
        if inventory(&image, 0)? != m.files.len() {
            return Err("unexpected file in generation".into());
        }
        for f in m.files {
            let path = image.join(&f.path);
            let meta = plain(&path)?;
            if !meta.is_file() || meta.len() != f.size {
                return Err("wrong file size".into());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if (meta.permissions().mode() & 0o111 != 0) != f.executable {
                    return Err("wrong execute bit".into());
                }
            }
            let mut hash = Sha256::new();
            io::copy(&mut File::open(&path)?, &mut hash)?;
            if hex::encode(hash.finalize()) != f.sha256 {
                return Err(format!("corrupt {}", f.path).into());
            }
        }
        Ok(image)
    }
    pub fn stage(&mut self, raw: &[u8], mut bytes: impl Read) -> Result<()> {
        let (m, r) = self.trust.parse(raw, true)?;
        if r.sequence <= self.state.floor {
            return Err("generation replay".into());
        }
        let mut remaining = m.files.len();
        self.install(&r, raw, &m, |f, path| {
            remaining -= 1;
            copy(f, &mut bytes, path)?;
            if remaining == 0 && bytes.read(&mut [0])? != 0 {
                return Err("trailing generation bytes".into());
            }
            Ok(())
        })?;
        self.verify(&r)?;
        self.state.floor = r.sequence;
        self.state.pending = Some(r);
        self.state.trial = false;
        self.save()
    }
    pub fn rollback(&mut self) -> Result<()> {
        if self.state.pending.take().is_none() {
            let previous = self.state.previous.take().ok_or("no previous generation")?;
            self.verify(&previous)?;
            self.state.active = previous;
        }
        self.state.trial = false;
        self.save()
    }
    /// Exclusive launch lease required for promotion. An interrupted probe
    /// leaves a durable trial bit, so the next launch skips the broken offer.
    pub fn select(
        &mut self,
        idle: bool,
        probe: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<PathBuf> {
        if idle && let Some(next) = self.state.pending.clone() {
            if self.state.trial {
                self.rollback()?;
            } else {
                self.state.trial = true;
                self.save()?;
                let result = self.verify(&next).and_then(|path| probe(&path));
                match result {
                    Ok(()) => {
                        self.state.previous = Some(std::mem::replace(&mut self.state.active, next))
                    }
                    Err(e) => eprintln!("Generation rejected: {e}"),
                }
                self.state.pending = None;
                self.state.trial = false;
                self.save()?;
            }
        }
        match self.verify(&self.state.active) {
            Ok(path) => Ok(path),
            Err(e) if idle && self.state.previous.is_some() => {
                eprintln!("Active generation failed verification: {e}");
                self.rollback()?;
                self.verify(&self.state.active)
            }
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;
    fn offer(seq: u64, path: &str, scope: &str, expires: u64) -> Vec<u8> {
        let body = serde_json::to_vec(
            &json!({"scope":scope,"version":seq.to_string(),"sequence":seq,"expires":expires,
            "files":[{"path":path,"size":1,"sha256":digest(&[seq as u8]),"executable":true}]}),
        )
        .unwrap();
        let key = SigningKey::from_bytes(&[7; 32]);
        [
            hex::encode(key.sign(&body).to_bytes()).as_bytes(),
            b"\n",
            &body,
        ]
        .concat()
    }
    fn signed(seq: u64) -> Vec<u8> {
        offer(seq, "app", "product/linux", u64::MAX)
    }
    fn trust() -> Trust<'static> {
        Trust {
            scope: "product/linux",
            key: "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c",
            required: &["app"],
        }
    }
    fn fixture() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("app.image"), [1]).unwrap();
        fs::write(tmp.path().join("generation.v1"), signed(1)).unwrap();
        tmp
    }
    fn open(tmp: &tempfile::TempDir) -> Store<'static> {
        Store::open(&tmp.path().join("store"), tmp.path(), trust(), &["app"]).unwrap()
    }
    #[test]
    fn reject_unauthorized_content_and_ambiguous_paths() {
        let tmp = fixture();
        let mut store = open(&tmp);
        let mut tampered = signed(2);
        tampered[0] ^= 1;
        for raw in [
            tampered,
            offer(2, "app", "product/windows", u64::MAX),
            offer(2, "app", "product/linux", 1),
            offer(2, "other", "product/linux", u64::MAX),
        ] {
            assert!(store.stage(&raw, &[2][..]).is_err());
        }
        for bad in [
            "../file",
            "/app",
            "a\\b",
            "COM1.txt",
            "a/./file",
            "file:stream",
            "dir//name",
            "trailing.",
        ] {
            assert!(!valid(bad));
        }
        for bytes in [&[][..], &[3], &[2, 1]] {
            assert!(store.stage(&signed(2), bytes).is_err());
        }
        assert_eq!(store.state.floor, 1);
    }
    #[test]
    fn lease_trial_failure_and_replay() {
        let tmp = fixture();
        let mut s = open(&tmp);
        s.stage(&signed(2), &[2][..]).unwrap();
        s.select(false, |_| panic!()).unwrap();
        assert_eq!(s.state.active.sequence, 1);
        s.select(true, |_| Err("bad launch".into())).unwrap();
        assert_eq!(s.state.active.sequence, 1);
        assert!(s.stage(&signed(2), &[2][..]).is_err());
        s.stage(&signed(3), &[3][..]).unwrap();
        s.state.trial = true;
        s.save().unwrap();
        drop(s);
        let mut s = open(&tmp);
        s.select(true, |_| panic!()).unwrap();
        assert!(s.state.pending.is_none());
        assert_eq!(s.state.floor, 3);
        assert_eq!(s.state.active.sequence, 1);
    }
    #[test]
    fn active_integrity_and_rollback() {
        let tmp = fixture();
        let mut s = open(&tmp);
        s.stage(&signed(2), &[2][..]).unwrap();
        let image = s.select(true, |_| Ok(())).unwrap();
        assert_eq!(s.state.active.sequence, 2);
        drop(s);
        drop(Store::running(&image, trust()).unwrap());
        fs::write(image.join("extra.dll"), b"extra").unwrap();
        let mut s = open(&tmp);
        s.select(true, |_| panic!()).unwrap();
        assert_eq!(s.state.active.sequence, 1);
        assert_eq!(s.state.floor, 2);
        drop(s);
        assert!(Store::running(&image, trust()).is_err());
    }
}
