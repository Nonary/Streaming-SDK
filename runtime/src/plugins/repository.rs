//! Trust is established by a user's explicit address + fingerprint comparison, not by the
//! package. The bundled collection has an independent, compile-time trust anchor. All
//! network access is explicit; validation of saved catalogs and receipts is offline.
use super::{
    manifest::{Catalog, Manifest},
    protocol::Problem,
};
use crate::control::Result;
use openssl::{
    pkey::{Id, PKey, Public},
    sha::sha256,
    sign::Verifier,
};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
mod releases;
mod transport;
use releases::{LEDGER, Release};
use transport::{canonical, get};

include!("../../assets/plugin-collection/embedded.rs");

pub const OFFICIAL: &str = "moonlight:collection";
const INDEX_LIMIT: usize = 512 * 1024;
const CATALOG_LIMIT: usize = 256 * 1024;
const MODULE_LIMIT: usize = 2560; // v1 operation tables + header
const ROTATION_DOMAIN: &[u8] = b"moonlight7-repository-key-rotation/v1\0";
const MAX_ROTATIONS: usize = 16;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    key: String,
    catalog: String, // Exact signed bytes; do not reserialize the object for verification.
    signature: String,
    rotation: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Rotation {
    key: String,
    signature: String, // previous key signs ROTATION_DOMAIN || new raw key
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub address: String,
    pub key: String,
    pub fingerprint: String,
    pub catalog: Catalog,
    signed_catalog: String,
    signature: String,
    initial_key: String,
    rotations: Vec<Rotation>,
}

fn raw_key(key: &str) -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(key, &mut bytes).map_err(|_| Problem::BadCatalog)?;
    if key != hex::encode(bytes) {
        return Err(Problem::BadCatalog.into());
    }
    Ok(bytes)
}
fn public_key(key: &str) -> Result<PKey<Public>> {
    Ok(PKey::public_key_from_raw_bytes(&raw_key(key)?, Id::ED25519)
        .map_err(|_| Problem::BadCatalog)?)
}
fn check_signature(key: &str, message: &[u8], signature: &str) -> Result<()> {
    let mut sig = [0; 64];
    hex::decode_to_slice(signature, &mut sig).map_err(|_| Problem::BadSignature)?;
    let key = public_key(key)?;
    if !Verifier::new_without_digest(&key)
        .map_err(|_| Problem::BadSignature)?
        .verify_oneshot(&sig, message)
        .map_err(|_| Problem::BadSignature)?
    {
        return Err(Problem::BadSignature.into());
    }
    Ok(())
}
fn decode_catalog(key: &str, signed_catalog: &str, signature: &str) -> Result<Catalog> {
    if signed_catalog.len() > CATALOG_LIMIT {
        return Err(Problem::Limit.into());
    }
    check_signature(key, signed_catalog.as_bytes(), signature)?;
    let catalog: Catalog = serde_json::from_str(signed_catalog).map_err(|_| Problem::BadCatalog)?;
    catalog.validate().map_err(|_| Problem::BadCatalog)?;
    Ok(catalog)
}
fn check_rotation(old: &str, new: &str, proof: &str) -> Result<()> {
    let message = [ROTATION_DOMAIN, &raw_key(new)?].concat();
    check_signature(old, &message, proof).map_err(|_| Problem::KeyChanged.into())
}

#[derive(Clone, Copy)]
enum Use {
    CurrentSource,
    InstalledReceipt,
}

impl Source {
    // A past official signing key does not confer trust by itself. The binary
    // allows exactly the reviewed catalogs, not any catalog signed by a retired key.
    fn official_release(&self, ledger: &[Release<'_>], usage: Use) -> bool {
        if self.address != OFFICIAL
            || self.initial_key != self.key
            || !self.rotations.is_empty()
            || self.signed_catalog.len() > CATALOG_LIMIT
        {
            return false;
        }
        let release = match usage {
            Use::CurrentSource => ledger.last(),
            Use::InstalledReceipt => ledger.iter().find(|r| r.serial == self.catalog.serial),
        };
        release.is_some_and(|r| {
            r.serial == self.catalog.serial
                && r.signer == self.key
                && r.catalog_sha256 == hex::encode(sha256(self.signed_catalog.as_bytes()))
        })
    }
    /// Authenticate a deserialized source before using it for preview, install or update.
    pub fn validate(&self) -> Result<()> {
        self.validate_for(LEDGER, Use::CurrentSource)
    }
    /// Also admit historical official releases, strictly for checking installed packages.
    pub fn validate_receipt(&self) -> Result<()> {
        self.validate_for(LEDGER, Use::InstalledReceipt)
    }
    fn validate_for(&self, ledger: &[Release<'_>], usage: Use) -> Result<()> {
        if self.address == OFFICIAL {
            if !self.official_release(ledger, usage) {
                return Err(Problem::KeyChanged.into());
            }
        } else if canonical(&self.address)? != self.address {
            return Err(Problem::BadAddress.into());
        }
        if self.rotations.len() > MAX_ROTATIONS {
            return Err(Problem::Limit.into());
        }
        let mut signer = &self.initial_key;
        let mut seen = std::collections::HashSet::from([signer]);
        for next in &self.rotations {
            if !seen.insert(&next.key) {
                return Err(Problem::KeyChanged.into());
            }
            check_rotation(signer, &next.key, &next.signature)?;
            signer = &next.key;
        }
        if signer != &self.key || self.fingerprint != hex::encode(sha256(&raw_key(&self.key)?)) {
            return Err(Problem::KeyChanged.into());
        }
        if decode_catalog(&self.key, &self.signed_catalog, &self.signature)? != self.catalog {
            return Err(Problem::BadCatalog.into());
        }
        Ok(())
    }
    /// The stored package must be vouched for by an admitted catalog in this same
    /// trust lineage, not by any repository that happens to use the same key.
    /// The current source and receipt must already have passed validate() and
    /// validate_receipt() respectively (signature + manifest checks).
    pub fn admits_receipt(&self, receipt: &Self) -> bool {
        self.admits_from(LEDGER, receipt)
    }
    fn admits_from(&self, ledger: &[Release<'_>], receipt: &Self) -> bool {
        if self.address != receipt.address
            || receipt.catalog.serial > self.catalog.serial
            || (receipt.catalog.serial == self.catalog.serial
                && (receipt.key != self.key || self.signed_catalog != receipt.signed_catalog))
        {
            return false;
        }
        if self.address == OFFICIAL {
            self.official_release(ledger, Use::CurrentSource)
                && receipt.official_release(ledger, Use::InstalledReceipt)
        } else {
            self.initial_key == receipt.initial_key
                && self.rotations.starts_with(&receipt.rotations)
                && self.trusts_key(&receipt.key)
        }
    }
    pub fn public_key(&self) -> Result<PKey<Public>> {
        public_key(&self.key)
    }
    /// For immutable installed receipts only, after validate(). A retired key cannot
    /// authorize a refresh or new installation.
    pub fn trusts_key(&self, key: &str) -> bool {
        self.initial_key == key || self.rotations.iter().any(|r| r.key == key)
    }
}

fn source(address: String, bytes: &[u8]) -> Result<(Source, Option<String>)> {
    if bytes.len() > INDEX_LIMIT {
        return Err(Problem::Limit.into());
    }
    let envelope: Envelope = serde_json::from_slice(bytes).map_err(|_| Problem::BadCatalog)?;
    if address == OFFICIAL && envelope.key != OFFICIAL_KEY {
        return Err(Problem::KeyChanged.into());
    }
    let catalog = decode_catalog(&envelope.key, &envelope.catalog, &envelope.signature)?;
    let fingerprint = hex::encode(sha256(&raw_key(&envelope.key)?));
    let src = Source {
        address,
        initial_key: envelope.key.clone(),
        key: envelope.key,
        fingerprint,
        catalog,
        signed_catalog: envelope.catalog,
        signature: envelope.signature,
        rotations: Vec::new(),
    };
    if src.address == OFFICIAL && !src.official_release(LEDGER, Use::CurrentSource) {
        return Err(Problem::KeyChanged.into());
    }
    Ok((src, envelope.rotation))
}

// Only call from explicit repository commands. Supplying a transport is private to this
// module's tests, not a way for unsigned configuration to change production trust.
type Fetch<'a> = dyn Fn(&str, usize) -> Result<Vec<u8>> + 'a;

fn load(address: &str, fetch: &Fetch<'_>) -> Result<(Source, Option<String>)> {
    if address == OFFICIAL {
        return source(OFFICIAL.into(), OFFICIAL_INDEX);
    }
    let base = canonical(address)?;
    let bytes = fetch(&format!("{base}index.json"), INDEX_LIMIT)?;
    source(base, &bytes)
}
pub fn official() -> Result<Source> {
    Ok(source(OFFICIAL.into(), OFFICIAL_INDEX)?.0)
}
pub fn preview(address: &str) -> Result<Source> {
    Ok(load(address, &get)?.0)
}
pub fn trust(address: &str, fingerprint: &str) -> Result<Source> {
    trust_with(address, fingerprint, &get)
}
fn trust_with(address: &str, fingerprint: &str, fetch: &Fetch<'_>) -> Result<Source> {
    let (source, _) = load(address, fetch)?;
    if source.fingerprint != fingerprint {
        return Err(Problem::KeyChanged.into());
    }
    Ok(source)
}
pub fn refresh(old: &Source) -> Result<Source> {
    refresh_with(old, &get)
}
fn refresh_with(old: &Source, fetch: &Fetch<'_>) -> Result<Source> {
    old.validate()?;
    let (mut next, proof) = load(&old.address, fetch)?;
    next.initial_key.clone_from(&old.initial_key);
    next.rotations.clone_from(&old.rotations);
    if old.key != next.key {
        if old.trusts_key(&next.key) {
            return Err(Problem::KeyChanged.into());
        }
        if next.rotations.len() >= MAX_ROTATIONS {
            return Err(Problem::Limit.into());
        }
        let proof = proof.ok_or(Problem::KeyChanged)?;
        check_rotation(&old.key, &next.key, &proof)?;
        next.rotations.push(Rotation {
            key: next.key.clone(),
            signature: proof,
        });
    }
    if next.catalog.serial < old.catalog.serial
        || (next.catalog.serial == old.catalog.serial
            && (old.key != next.key || old.signed_catalog != next.signed_catalog))
    {
        return Err(Problem::StaleCatalog.into());
    }
    for m in &next.catalog.plugins {
        if let Some(old_m) = old.catalog.plugins.iter().find(|p| p.id == m.id) {
            let version = |s: &str| semver::Version::parse(s).map_err(|_| Problem::BadCatalog);
            match version(&m.version)?.cmp_precedence(&version(&old_m.version)?) {
                Ordering::Less => return Err(Problem::StaleCatalog.into()),
                Ordering::Equal if old_m.sha256 != m.sha256 => {
                    return Err(Problem::StaleCatalog.into());
                }
                _ => (),
            }
        }
    }
    Ok(next)
}

pub fn artifact(source: &Source, m: &Manifest) -> Result<(Vec<u8>, Vec<u8>)> {
    artifact_with(source, m, &get)
}
fn artifact_with(source: &Source, m: &Manifest, fetch: &Fetch<'_>) -> Result<(Vec<u8>, Vec<u8>)> {
    source.validate()?;
    if !source.catalog.plugins.contains(m) {
        return Err(Problem::NotAvailable.into());
    }
    let hash = &m.sha256;
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Problem::BadCatalog.into());
    }
    let (bytes, sig) = if source.address == OFFICIAL {
        let (b, s) = embedded_artifact(hash).ok_or(Problem::NotAvailable)?;
        (b.to_vec(), s.to_vec())
    } else {
        let prefix = format!("{}artifacts/{hash}", source.address);
        let bytes = fetch(&format!("{prefix}.m7"), MODULE_LIMIT)?;
        if bytes.len() > MODULE_LIMIT {
            return Err(Problem::Limit.into());
        }
        (bytes, fetch(&format!("{prefix}.sig"), 64)?)
    };
    if sig.len() != 64 || hex::encode(sha256(&bytes)) != *hash {
        return Err(Problem::InvalidPackage.into());
    }
    // Caller verifies the detached Ed25519 signature and parses the operation from
    // these exact bytes using the repository pin. No file paths from the package.
    Ok((bytes, sig))
}

#[cfg(test)]
mod tests;
