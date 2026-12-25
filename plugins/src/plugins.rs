//! Select trusted application providers and admit signed repository operations
//! before a session. Only the application package may supply executable code.
//! Managed v1 operations have no imports, native entry points or file references.
pub(crate) mod claims;
pub mod client_protocol;
pub mod manifest;
pub mod packaged;
pub mod protocol;
pub mod repository;
mod revision;
mod settings;
pub use revision::ActivePlugin;
pub mod store;

use crate::{Manager, Result};
use openssl::{
    pkey::{Id, PKey, Public},
    sign::Verifier,
};
use std::path::PathBuf;
use std::{fs::OpenOptions, io::Read, path::Path};

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct Descriptor<S = &'static str> {
    pub id: S,
    pub name: S,
    pub contract: S,
    /// Implementation release, independent of the contract/ABI revision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<S>,
    #[serde(skip_deserializing)]
    pub packaged: bool,
    #[serde(skip)]
    pub fields: Option<fn() -> Vec<manifest::Setting>>,
}
/// Each face button maps to exactly one face button; no system button,
/// disconnect chord, axis or trigger is writable through this contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaceMap([u8; 4]);
impl FaceMap {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let map: [u8; 4] = bytes.try_into().ok()?;
        let mut sorted = map;
        sorted.sort_unstable();
        (sorted == [0, 1, 2, 3]).then_some(Self(map))
    }
    pub fn apply(self, buttons: u32) -> u32 {
        let mut out = buttons & !0xf000;
        for (src, dst) in self.0.into_iter().enumerate() {
            out |= ((buttons >> (12 + src)) & 1) << (12 + dst);
        }
        out
    }
    pub const SWAP: Self = Self([1, 0, 3, 2]);
}
/// A built-in or publisher-signed video filter for one stream.
pub enum PostProcess {
    Grayscale,
    /// Use the same trusted key for a simultaneous signed face map.
    Signed {
        directory: PathBuf,
        publisher_key: PathBuf,
    },
}

/// A controller map and its independent publisher key.
pub struct SignedFaceMap {
    /// Directory containing module.m7 and module.sig.
    pub directory: PathBuf,
    /// Independently trusted Ed25519 publisher public key in PEM format.
    pub publisher_key: PathBuf,
}

pub fn core(manager: &Manager) -> impl Iterator<Item = Descriptor<String>> {
    packaged::inventory(manager)
        .into_iter()
        .map(|p| p.descriptor)
}

pub const GRAYSCALE_ID: &str = "core.grayscale";
const MAGIC: &str = "moonlight7-module/1";
const LUT_CONTRACT: &str = "post-process/luma-lut/1";
const PAD_CONTRACT: &str = "controller/face-map/1";
const TABLE_BYTES: usize = 256 + 1024 * 2;

// Keep manual selection, managed installs and stream startup on the same
// controller capability. A publisher may further restrict its signed manifest.
pub fn stream_supports_face_maps() -> bool {
    manifest::supports_face_maps(std::env::consts::OS)
}

pub struct Verified {
    pub id: String,
    pub operation: Operation,
}
pub enum Operation {
    Luma(Box<LumaLut>),
    Face(FaceMap),
}
impl Operation {
    pub fn contract(&self) -> &'static str {
        match self {
            Self::Luma(_) => LUT_CONTRACT,
            Self::Face(_) => PAD_CONTRACT,
        }
    }
}
pub struct LumaLut {
    eight: [u8; 256],
    ten: [u16; 1024],
}
impl LumaLut {
    pub fn video_table(&self, ten: bool) -> Box<[u32; 1024]> {
        Box::new(std::array::from_fn(|i| {
            if ten {
                u32::from(self.ten[i])
            } else {
                u32::from(self.eight[i.min(255)])
            }
        }))
    }

    /// Apply once to a freshly verified table when building a session snapshot.
    /// Mix in the identity at startup, not while processing each frame.
    pub fn set_strength(&mut self, strength: u8) {
        let strength = u32::from(strength.min(100));
        let mix = |input: usize, output: u32| {
            ((100 - strength) * input as u32 + strength * output + 50) / 100
        };
        for (input, output) in self.eight.iter_mut().enumerate() {
            *output = mix(input, u32::from(*output)) as u8;
        }
        for (input, output) in self.ten.iter_mut().enumerate() {
            *output = mix(input, u32::from(*output)) as u16;
        }
    }

    pub fn map_luma(&self, luma: &mut [u8], ten_bit: bool) {
        if ten_bit {
            for p in luma.as_chunks_mut::<2>().0 {
                let i = u16::from_le_bytes([p[0], p[1]]).min(1023);
                p.copy_from_slice(&self.ten[usize::from(i)].to_le_bytes());
            }
        } else {
            for p in luma {
                *p = self.eight[usize::from(*p)];
            }
        }
    }
}

fn bounded_file(path: &Path, max: usize) -> Result<Vec<u8>> {
    let mut options = OpenOptions::new();
    options.read(true);
    // A FIFO substituted for a regular package file must not stall startup.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    if !file.metadata()?.is_file() {
        return Err(format!("expected a regular file: {}", path.display()).into());
    }
    let mut data = Vec::new();
    file.take((max + 1) as u64).read_to_end(&mut data)?;
    if data.len() > max {
        return Err("plugin file exceeds size limit".into());
    }
    Ok(data)
}

/// The caller supplies an independently trusted public key, never a key
/// discovered in the package. Never reopen the payload after verification.
pub fn verify(dir: &Path, public_key: &Path) -> Result<Verified> {
    verify_with(dir, &read_key(public_key)?)
}
fn read_key(public_key: &Path) -> Result<PKey<Public>> {
    let key = PKey::public_key_from_pem(&bounded_file(public_key, 4096)?)?;
    require_ed25519(&key)?;
    Ok(key)
}
fn require_ed25519(key: &PKey<Public>) -> Result<()> {
    if key.id() != Id::ED25519 {
        return Err("plugin key must be Ed25519".into());
    }
    Ok(())
}
fn verify_with(dir: &Path, key: &PKey<Public>) -> Result<Verified> {
    let bytes = bounded_file(&dir.join("module.m7"), TABLE_BYTES + 256)?;
    let signature = bounded_file(&dir.join("module.sig"), 64)?;
    verify_bytes(&bytes, &signature, key)
}

/// Admit exactly these bytes with an already trusted signer. Local packages
/// and repository snapshots share the same bounded parser and allowlist.
pub fn verify_bytes(bytes: &[u8], signature: &[u8], key: &PKey<Public>) -> Result<Verified> {
    require_ed25519(key)?;
    if bytes.len() > TABLE_BYTES + 256 {
        return Err("plugin file exceeds size limit".into());
    }
    if signature.len() != 64
        || !Verifier::new_without_digest(key)?.verify_oneshot(signature, bytes)?
    {
        return Err(protocol::Problem::BadSignature.into());
    }
    let mut parts = bytes.splitn(4, |&b| b == b'\n');
    if parts.next() != Some(MAGIC.as_bytes()) {
        return Err("unsupported plugin format or operation contract".into());
    }
    let contract = parts.next().ok_or("missing plugin contract")?;
    let id = std::str::from_utf8(parts.next().unwrap_or_default())?;
    if !(1..=64).contains(&id.len())
        || !id.as_bytes()[0].is_ascii_lowercase()
        || id == "core"
        || id.starts_with("core.")
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
    {
        return Err("invalid or reserved plugin ID".into());
    }
    let data = parts.next().ok_or("missing plugin table")?;
    let operation = if contract == LUT_CONTRACT.as_bytes() {
        Operation::Luma(Box::new(parse_lut(data)?))
    } else if contract == PAD_CONTRACT.as_bytes() {
        Operation::Face(FaceMap::parse(data).ok_or("invalid face-button permutation")?)
    } else {
        return Err("unsupported plugin operation contract".into());
    };
    Ok(Verified {
        id: id.into(),
        operation,
    })
}
fn parse_lut(data: &[u8]) -> Result<LumaLut> {
    if data.len() != TABLE_BYTES {
        return Err("invalid plugin table size".into());
    }
    let mut ten = [0; 1024];
    for (slot, word) in ten.iter_mut().zip(data[256..].as_chunks::<2>().0) {
        *slot = u16::from_le_bytes(*word);
        if *slot > 1023 {
            return Err("plugin table exceeds 10-bit range".into());
        }
    }
    Ok(LumaLut {
        eight: data[..256].try_into()?,
        ten,
    })
}

pub enum Filter {
    Grayscale,
    Signed(String, Box<LumaLut>),
}

/// Parse selection independently of flag order and fail closed before opening
/// a display, pairing profile or network connection.
#[derive(Default)]
pub struct Selection<'a> {
    managed: bool,
    module: Option<&'a Path>,
    key: Option<&'a Path>,
    pad: Option<&'a Path>,
}
impl<'a> Selection<'a> {
    pub fn for_request(
        managed: bool,
        map: Option<&'a crate::SignedFaceMap>,
        filter: Option<&'a crate::PostProcess>,
    ) -> Result<Self> {
        let mut selection = Self {
            managed,
            ..Self::default()
        };
        if let Some(map) = map {
            Self::set_path(&mut selection.pad, &map.directory)?;
            Self::set_path(&mut selection.key, &map.publisher_key)?;
        }
        match filter {
            Some(crate::PostProcess::Grayscale) => {
                selection.module = Some(Path::new(GRAYSCALE_ID));
            }
            Some(crate::PostProcess::Signed {
                directory,
                publisher_key,
            }) => {
                if directory.as_os_str() == GRAYSCALE_ID {
                    return Err("signed filters require an external module directory".into());
                }
                Self::set_path(&mut selection.module, directory)?;
                match selection.key {
                    Some(key) if key != publisher_key => {
                        return Err(
                            "signed filters and controller maps must use the same publisher key"
                                .into(),
                        );
                    }
                    Some(_) => {}
                    None => {
                        Self::set_path(&mut selection.key, publisher_key)?;
                    }
                }
            }
            None => {}
        }
        Ok(selection)
    }

    fn set_path(slot: &mut Option<&'a Path>, path: &'a Path) -> Result<bool> {
        if path.as_os_str().is_empty() || slot.replace(path).is_some() {
            return Err("empty or duplicate plugin option".into());
        }
        Ok(true)
    }

    pub fn accept(&mut self, flag: &'a str) -> Result<bool> {
        if flag == "--managed-plugins" {
            if self.managed {
                return Err("duplicate --managed-plugins option".into());
            }
            self.managed = true;
            return Ok(true);
        }
        let (slot, value) = if flag == "--grayscale" {
            (&mut self.module, GRAYSCALE_ID)
        } else if let Some(v) = flag.strip_prefix("--post-process=") {
            (&mut self.module, v)
        } else if let Some(v) = flag.strip_prefix("--pad-map=") {
            (&mut self.pad, v)
        } else if let Some(v) = flag.strip_prefix("--plugin-key=") {
            (&mut self.key, v)
        } else {
            return Ok(false);
        };
        Self::set_path(slot, Path::new(value))
    }
    /// Load one immutable, local snapshot. Manual-only CLI invocations never
    /// open managed storage, and no session path refreshes a repository.
    pub fn resolve(
        self,
        manager: &Manager,
        allow_pad: bool,
    ) -> Result<(Selected, Vec<ActivePlugin>)> {
        let managed = self.managed;
        let manual = self.resolve_manual(allow_pad)?;
        if !managed {
            return Ok((manual, Vec::new()));
        }
        manual.with_state(&store::read(manager)?, allow_pad)
    }

    fn resolve_manual(self, allow_pad: bool) -> Result<Selected> {
        if self.pad.is_some() && !allow_pad {
            return Err("controller maps require a stream with controller input".into());
        }
        let external_filter = self.module.is_some_and(|id| id.as_os_str() != GRAYSCALE_ID);
        if self.key.is_some() != (self.pad.is_some() || external_filter) {
            return Err(
                "supply --plugin-key=TRUSTED-PUBLIC.pem only when selecting external modules"
                    .into(),
            );
        }
        let key = self.key.map(read_key).transpose()?;
        let load = |dir: &Path| -> Result<Verified> {
            if dir.as_os_str().as_encoded_bytes().starts_with(b"core.") {
                return Err("incompatible core plugin selection".into());
            }
            verify_with(dir, key.as_ref().ok_or("missing plugin key")?)
        };
        let filter = match self.module {
            None => None,
            Some(id) if id.as_os_str() == GRAYSCALE_ID => Some(Filter::Grayscale),
            Some(dir) => {
                let v = load(dir)?;
                let Operation::Luma(lut) = v.operation else {
                    return Err("selected plugin does not provide a luma filter".into());
                };
                Some(Filter::Signed(v.id, lut))
            }
        };
        let pad = if let Some(dir) = self.pad {
            let v = load(dir)?;
            let Operation::Face(map) = v.operation else {
                return Err("selected plugin does not provide a controller map".into());
            };
            if matches!(&filter, Some(Filter::Signed(id, _)) if *id == v.id) {
                return Err("duplicate plugin ID".into());
            }
            Some((v.id, map))
        } else {
            None
        };
        Ok(Selected { filter, pad })
    }
}
#[derive(Default)]
pub struct Selected {
    pub filter: Option<Filter>,
    pub pad: Option<(String, FaceMap)>,
}

impl Selected {
    /// External IDs carried by the actual verified operations, not the
    /// repository catalog or launcher preferences.
    fn ids(&self) -> impl Iterator<Item = &str> {
        let video = match &self.filter {
            Some(Filter::Signed(id, _)) => Some(id.as_str()),
            _ => None,
        };
        video
            .into_iter()
            .chain(self.pad.as_ref().map(|(id, _)| id.as_str()))
    }

    /// Build the report from the *same* snapshot whose verified operations are
    /// moved into the stream, never a subsequent read or a catalog display row.
    pub(crate) fn with_state(
        self,
        state: &store::State,
        allow_pad: bool,
    ) -> Result<(Selected, Vec<ActivePlugin>)> {
        let enabled = state.selected(allow_pad)?;
        for module in state.installed.values().filter(|module| module.enabled) {
            if let Some(id) = self
                .ids()
                .find(|id| module.manifest.conflicts.iter().any(|c| c.as_str() == *id))
            {
                return Err(format!(
                    "{} conflicts with the selected module {id}",
                    module.manifest.id
                )
                .into());
            }
        }
        let (selected, ids) = self.merge(enabled)?;
        let active = ids
            .iter()
            .map(|id| {
                ActivePlugin::from_verified(
                    state
                        .installed
                        .get(id)
                        .ok_or(protocol::Problem::CorruptState)?,
                )
            })
            .collect::<Result<_>>()?;
        Ok((selected, active))
    }

    /// Keep the origins distinct: the launcher may report only managed
    /// modules actually used by this child. A matching manual ID isn't one.
    fn merge(self, managed: Selected) -> Result<(Selected, Vec<String>)> {
        if self.filter.is_some() && managed.filter.is_some() {
            if matches!(self.filter, Some(Filter::Grayscale)) {
                return Err("Turn off Grayscale in Video settings, or disable the enabled video filter in Plugins.".into());
            }
            return Err(
                "choose either the enabled video filter or the selected post-process, not both"
                    .into(),
            );
        }
        if self.pad.is_some() && managed.pad.is_some() {
            return Err("choose either the enabled controller map or --pad-map, not both".into());
        }
        if self.ids().any(|id| managed.ids().any(|other| id == other)) {
            return Err("duplicate plugin ID in manual and managed selections".into());
        }
        let ids = managed.ids().map(str::to_owned).collect();
        Ok((
            Selected {
                filter: self.filter.or(managed.filter),
                pad: self.pad.or(managed.pad),
            },
            ids,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager() -> Manager {
        Manager::new("check", "1.0.0", Default::default()).unwrap()
    }

    use openssl::{pkey::Private, sign::Signer};
    use std::fs;

    fn payload(magic: &str, contract: &str, id: &str) -> Vec<u8> {
        let mut bytes = format!("{magic}\n{contract}\n{id}\n").into_bytes();
        bytes.extend((0..=255).rev());
        bytes.extend((0u16..1024).rev().flat_map(u16::to_le_bytes));
        bytes
    }

    fn sign(dir: &Path, key: &PKey<Private>, bytes: &[u8]) {
        let sig = Signer::new_without_digest(key)
            .unwrap()
            .sign_oneshot_to_vec(bytes)
            .unwrap();
        fs::write(dir.join("module.sig"), sig).unwrap();
        fs::write(dir.join("module.m7"), bytes).unwrap();
    }

    #[test]
    fn only_verified_tables_are_used_and_the_session_pins_them() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("package");
        fs::create_dir(&dir).unwrap();
        let trusted = root.path().join("public.pem");
        let key = PKey::generate_ed25519().unwrap();
        fs::write(&trusted, key.public_key_to_pem().unwrap()).unwrap();
        let mut bytes = payload(MAGIC, LUT_CONTRACT, "example.invert");
        sign(&dir, &key, &bytes);
        let module = verify(&dir, &trusted).unwrap();
        assert_eq!(module.id, "example.invert");
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(dir.join("module.m7"), &bytes).unwrap();
        assert!(verify(&dir, &trusted).is_err());
        sign(&dir, &PKey::generate_ed25519().unwrap(), &bytes);
        assert!(verify(&dir, &trusted).is_err());
        fs::remove_file(dir.join("module.sig")).unwrap();
        assert!(verify(&dir, &trusted).is_err());
        let Operation::Luma(module) = module.operation else {
            panic!()
        };
        let mut eight = [0, 11, 255];
        module.map_luma(&mut eight, false);
        assert_eq!(eight, [255, 244, 0]);
        let mut ten = [0, 0, 0, 2, 255, 3];
        module.map_luma(&mut ten, true);
        assert_eq!(ten, [255, 3, 255, 1, 0, 0]);
    }

    fn invert_lut() -> Box<LumaLut> {
        let table = payload(MAGIC, LUT_CONTRACT, "example.invert");
        Box::new(parse_lut(&table[table.len() - TABLE_BYTES..]).unwrap())
    }

    #[test]
    fn strength_blends_verified_tables_with_identity_at_both_depths() {
        for (strength, expected8, expected10) in [
            (0, [0, 1, 255], [0u16, 1, 1023]),
            (25, [64, 64, 191], [256, 256, 767]),
            (50, [128, 128, 128], [512, 512, 512]),
            (100, [255, 254, 0], [1023, 1022, 0]),
        ] {
            let mut lut = invert_lut();
            lut.set_strength(strength);
            let mut eight = [0, 1, 255];
            let mut ten = [0, 0, 1, 0, 255, 3];
            lut.map_luma(&mut eight, false);
            lut.map_luma(&mut ten, true);
            assert_eq!(eight, expected8);
            assert_eq!(
                ten.as_slice(),
                expected10.map(u16::to_le_bytes).as_flattened()
            );
        }
    }

    #[test]
    fn mixed_origin_snapshot_reports_only_loaded_managed_ops_and_rejects_collisions() {
        let video = |id: &str| Selected {
            filter: Some(Filter::Signed(id.into(), invert_lut())),
            pad: None,
        };
        let pad = |id: &str| Selected {
            filter: None,
            pad: Some((id.into(), FaceMap::parse(&[1, 0, 3, 2]).unwrap())),
        };
        let (snapshot, managed) = video("manual.lut").merge(pad("managed.pad")).unwrap();
        assert_eq!(
            snapshot.ids().collect::<Vec<_>>(),
            ["manual.lut", "managed.pad"]
        );
        assert_eq!(managed, ["managed.pad"]);
        assert!(video("example.lut").merge(pad("example.lut")).is_err());
        assert!(video("manual.lut").merge(video("managed.lut")).is_err());
        assert!(pad("manual.pad").merge(pad("managed.pad")).is_err());
        let baseline = Selected {
            filter: Some(Filter::Grayscale),
            pad: None,
        };
        assert!(baseline.merge(video("managed.lut")).is_err());
        let (_, stock) = Selected::default().merge(Selected::default()).unwrap();
        assert!(stock.is_empty());
        let mut flags = Selection::default();
        assert!(flags.accept("--managed-plugins").unwrap());
        assert!(flags.accept("--managed-plugins").is_err());
    }

    #[test]
    fn signatures_cannot_grant_an_unknown_contract_or_claim_core_ids() {
        let dir = tempfile::tempdir().unwrap();
        let trusted = dir.path().join("test-key.pem");
        let key = PKey::generate_ed25519().unwrap();
        fs::write(&trusted, key.public_key_to_pem().unwrap()).unwrap();
        let good = payload(MAGIC, LUT_CONTRACT, "example.test");
        let mut bad_range = good.clone();
        *bad_range.last_mut().unwrap() = 4;
        for bytes in [
            payload("moonlight7-module/2", LUT_CONTRACT, "x"),
            payload(MAGIC, "video-decode/1", "x"),
            payload(MAGIC, LUT_CONTRACT, "core.grayscale"),
            payload(MAGIC, LUT_CONTRACT, "x\tbroken"),
            good[..good.len() - 1].to_vec(),
            bad_range,
            vec![0; TABLE_BYTES + 257],
        ] {
            sign(dir.path(), &key, &bytes);
            assert!(verify(dir.path(), &trusted).is_err());
        }
    }

    #[test]
    fn signed_controller_map_requires_the_matching_slot() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pad");
        fs::create_dir(&dir).unwrap();
        let key = PKey::generate_ed25519().unwrap();
        let trusted = root.path().join("publisher.pem");
        fs::write(&trusted, key.public_key_to_pem().unwrap()).unwrap();
        let make = |map: &[u8]| {
            let mut b = format!("{MAGIC}\n{PAD_CONTRACT}\nexample.pad\n").into_bytes();
            b.extend_from_slice(map);
            sign(&dir, &key, &b);
        };
        let pad = || Selection {
            managed: false,
            module: None,
            pad: Some(&dir),
            key: Some(&trusted),
        };
        make(&[1, 0, 3, 2]);
        let map_arg = format!("--pad-map={}", dir.display());
        let key_arg = format!("--plugin-key={}", trusted.display());
        let mut selected = Selection::default();
        assert!(selected.accept(&map_arg).unwrap());
        assert!(selected.accept(&key_arg).unwrap());
        if stream_supports_face_maps() {
            let (modules, managed) = selected
                .resolve(&manager(), stream_supports_face_maps())
                .unwrap();
            assert!(managed.is_empty());
            let map = crate::SignedFaceMap {
                directory: dir.clone(),
                publisher_key: trusted.clone(),
            };
            let filter = root.path().join("filter");
            fs::create_dir(&filter).unwrap();
            sign(
                &filter,
                &key,
                &payload(MAGIC, LUT_CONTRACT, "example.filter"),
            );
            let filter = crate::PostProcess::Signed {
                directory: filter,
                publisher_key: trusted.clone(),
            };
            let (options, _) = Selection::for_request(false, Some(&map), Some(&filter))
                .unwrap()
                .resolve(&manager(), true)
                .unwrap();
            assert!(
                matches!(options.filter, Some(Filter::Signed(id, _)) if id == "example.filter")
            );
            let expected = FaceMap::parse(&[1, 0, 3, 2]).unwrap();
            assert_eq!(modules.pad.unwrap().1, expected);
            assert_eq!(options.pad.unwrap().1, expected);
        }

        assert!(pad().resolve(&manager(), false).is_err());
        let video = Selection {
            module: Some(&dir),
            pad: None,
            ..pad()
        };
        assert!(video.resolve(&manager(), true).is_err());
        for bad in [&[1, 1, 2, 3][..], &[0, 1, 2, 4], &[0, 1, 2]] {
            make(bad);
            assert!(pad().resolve(&manager(), true).is_err());
        }
    }

    #[test]
    fn selection_is_explicit_and_core_remains_the_default() {
        let mut selection = Selection::default();
        assert!(
            selection
                .resolve(&manager(), false)
                .unwrap()
                .0
                .filter
                .is_none()
        );
        for flag in ["--grayscale", "--post-process=core.grayscale"] {
            selection = Selection::default();
            selection.accept(flag).unwrap();
            assert!(matches!(
                selection.resolve(&manager(), false).unwrap().0.filter,
                Some(Filter::Grayscale)
            ));
        }
        for flag in [
            "--post-process=core.opus-sdl",
            "--post-process=unsigned-dir",
            "--plugin-key=key",
        ] {
            let mut s = Selection::default();
            s.accept(flag).unwrap();
            assert!(s.resolve(&manager(), false).is_err());
        }
        let mut s = Selection::default();
        s.accept("--grayscale").unwrap();
        assert!(s.accept("--post-process=other").is_err());
    }
}
