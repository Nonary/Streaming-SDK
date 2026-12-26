//! Package identities are data, never filenames, library names or permission to
//! download code. Only the explicit repository commands perform network I/O.
use semver::{Version, VersionReq};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, MapAccess, Visitor},
};
use std::{collections::BTreeMap, fmt};

#[path = "github.rs"]
mod github;
pub use github::{canonical, release_redirect, repository};

/// Reject duplicate keys before a JSON map can silently discard one constraint.
pub fn unique<'de, D: Deserializer<'de>, V: Deserialize<'de>>(
    d: D,
) -> Result<BTreeMap<String, V>, D::Error> {
    struct Entries<V>(std::marker::PhantomData<V>);
    impl<'de, V: Deserialize<'de>> Visitor<'de> for Entries<V> {
        type Value = BTreeMap<String, V>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a map with unique keys")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            while let Some((k, v)) = map.next_entry()? {
                if out.insert(k, v).is_some() {
                    return Err(de::Error::custom("duplicate key"));
                }
            }
            Ok(out)
        }
    }
    d.deserialize_map(Entries(std::marker::PhantomData))
}

pub type Ranges = BTreeMap<String, String>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Required {
    Github(#[serde(deserialize_with = "unique")] Ranges),
    // Signed schema-1 receipts issued before URL dependencies.
    Legacy(Vec<String>),
}
impl Default for Required {
    fn default() -> Self {
        Self::Github(Ranges::new())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Links {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default)]
    pub dependencies: Required,
    #[serde(
        default,
        deserialize_with = "unique",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub optional_dependencies: Ranges,
}
impl Links {
    pub fn required(&self) -> impl Iterator<Item = (&str, &str)> {
        let (urls, ids) = match &self.dependencies {
            Required::Github(m) => (Some(m), None),
            Required::Legacy(v) => (None, Some(v)),
        };
        urls.into_iter()
            .flatten()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .chain(ids.into_iter().flatten().map(|k| (k.as_str(), "*")))
    }
    pub fn all(&self) -> impl Iterator<Item = (&str, &str, bool)> {
        self.required().map(|(s, r)| (s, r, false)).chain(
            self.optional_dependencies
                .iter()
                .map(|(s, r)| (s.as_str(), r.as_str(), true)),
        )
    }
    pub fn valid(&self, id: &str, managed: bool) -> bool {
        let mut seen = std::collections::BTreeSet::new();
        if let Some(src) = &self.source {
            let Some(key) = canonical(src) else {
                return false;
            };
            seen.insert(key);
        }
        if self.commit.as_ref().is_some_and(|s| {
            self.source.is_none() || s.len() != 40 || !s.bytes().all(|b| b.is_ascii_hexdigit())
        }) {
            return false;
        }
        if let Required::Legacy(ids) = &self.dependencies {
            if !managed || ids.iter().any(|i| i.is_empty() || i == id) {
                return false;
            }
        }
        self.all().count() <= 64
            && self.all().all(|(s, r, optional)| {
                let key = if !optional && matches!(self.dependencies, Required::Legacy(_)) {
                    s.to_string()
                } else if let Some(url) = canonical(s) {
                    url
                } else {
                    return false;
                };
                seen.insert(key) && r.len() <= 128 && VersionReq::parse(r).is_ok()
            })
    }
    pub fn identifies(&self, url: &str) -> bool {
        self.source
            .as_deref()
            .and_then(canonical)
            .is_some_and(|s| Some(s) == canonical(url))
    }
}
pub fn matches(range: &str, version: Option<&str>) -> bool {
    version
        .and_then(|v| Version::parse(v).ok())
        .is_some_and(|v| VersionReq::parse(range).is_ok_and(|r| r.matches(&v)))
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub source: String,
    pub requirement: String,
    pub optional: bool,
    pub status: &'static str,
    pub id: Option<String>,
    pub version: Option<String>,
    pub releases: String,
}
impl Status {
    pub fn new(
        source: &str,
        range: &str,
        optional: bool,
        status: &'static str,
        id: Option<&str>,
        version: Option<&str>,
    ) -> Self {
        Self {
            source: source.into(),
            requirement: range.into(),
            optional,
            status,
            id: id.map(Into::into),
            version: version.map(Into::into),
            releases: format!("{}/releases", repository(source)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repository_and_manifest_are_distinct_identities() {
        assert_eq!(
            canonical("https://github.com/A/B/blob/Main/FX/plugin.json").as_deref(),
            Some("https://github.com/a/b/blob/Main/FX/plugin.json")
        );
        for bad in [
            "http://github.com/a/b",
            "https://github.com@bad/a/b",
            "https://github.com/a/b?c",
            "https://github.com/a/b.git",
            "https://github.com/a/b/",
            "https://github.com/a/b/blob/main/../x.json",
            "https://github.com/a/b/blob/main/%2fx.json",
            "https://github.com/a/b/tree/x",
        ] {
            assert!(canonical(bad).is_none(), "{bad}");
        }
        let links:Links=serde_json::from_str(r#"{"dependencies":{"https://github.com/A/B":"^1"},"optionalDependencies":{"https://github.com/a/b":"*"}} "#).unwrap();
        assert!(!links.valid("test", false));
        assert!(
            serde_json::from_str::<Links>(
                r#"{"dependencies":{"https://github.com/a/b":"*","https://github.com/a/b":"^1"}}"#
            )
            .is_err()
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Exclusive,
    Stackable,
}

/// One signed plugin declaration. Each claim names a host-defined operation.
/// API versions are independent of the release version of their provider.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Plugin {
    pub source: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, deserialize_with = "unique")]
    pub dependencies: Ranges,
    #[serde(default, deserialize_with = "unique")]
    pub optional_dependencies: Ranges,
    #[serde(default, deserialize_with = "unique")]
    pub provides: Ranges,
    #[serde(default, deserialize_with = "unique")]
    pub claims: BTreeMap<String, Mode>,
    #[serde(default, deserialize_with = "unique")]
    pub yield_to: BTreeMap<String, String>,
}

impl Plugin {
    pub fn links(&self) -> Links {
        Links {
            source: Some(self.source.clone()),
            commit: self.commit.clone(),
            dependencies: Required::Github(self.dependencies.clone()),
            optional_dependencies: self.optional_dependencies.clone(),
        }
    }
    pub fn validate(&self) -> Result<(), String> {
        let name = |s: &str| {
            !s.is_empty()
                && s.len() <= 256
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c))
        };
        if self.version.len() > 128
            || Version::parse(&self.version).is_err()
            || !self.links().valid("", false)
            || self.claims.len() > 128
            || !self.claims.keys().all(|k| name(k))
            || self.provides.len() > 32
            || self
                .provides
                .iter()
                .any(|(k, v)| !name(k) || v.len() > 128 || Version::parse(v).is_err())
            || self.yield_to.iter().any(|(op, src)| {
                !self.claims.contains_key(op)
                    || !(self.dependencies.contains_key(src)
                        || self.optional_dependencies.contains_key(src))
            })
        {
            return Err("invalid plugin identity, dependency, API or claim".into());
        }
        Ok(())
    }
}

#[derive(Default, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    /// Provider IDs before consumers, independent of discovery order.
    pub order: Vec<String>,
    /// Direct dependencies only. No transitive visibility or implicit grants.
    pub imports: BTreeMap<String, BTreeMap<String, String>>,
    pub claims: BTreeMap<String, Vec<String>>,
    pub delegated: BTreeMap<String, BTreeMap<String, String>>,
    pub dependencies: BTreeMap<String, Vec<Status>>,
}

impl Plan {
    pub fn resolve(plugins: &BTreeMap<String, Plugin>) -> Result<Self, String> {
        if plugins.len() > 256 {
            return Err("too many plugins".into());
        }
        let mut by_source = BTreeMap::new();
        for (id, p) in plugins {
            p.validate()?;
            if by_source
                .insert(canonical(&p.source).unwrap(), id)
                .is_some()
            {
                return Err(format!("ambiguous plugin source {}", p.source));
            }
        }
        let mut plan = Self::default();
        for (id, p) in plugins {
            let imports = plan.imports.entry(id.clone()).or_default();
            for (url, req, optional) in p.links().all() {
                let target = by_source.get(&canonical(url).unwrap()).copied();
                let version = target.map(|key| plugins[key].version.as_str());
                let state = match target {
                    None => "missing",
                    Some(_) if !matches(req, version) => "incompatible",
                    Some(other) => {
                        imports.insert(url.into(), other.clone());
                        "ready"
                    }
                };
                if !optional && state != "ready" {
                    return Err(format!("{id} requires {url} {req} ({state})"));
                }
                plan.dependencies
                    .entry(id.clone())
                    .or_default()
                    .push(Status::new(
                        url,
                        req,
                        optional,
                        state,
                        target.map(String::as_str),
                        version,
                    ));
            }
        }
        let mut remaining = plan.imports.clone();
        let mut ready = std::collections::BTreeSet::new();
        while !remaining.is_empty() {
            let id = remaining
                .iter()
                .find(|(_, deps)| deps.values().all(|v| ready.contains(v)))
                .map(|(id, _)| id.clone())
                .ok_or_else(|| {
                    format!(
                        "plugin dependency cycle involving {}",
                        remaining.keys().next().unwrap()
                    )
                })?;
            let deps = remaining.remove(&id).unwrap();
            let p = &plugins[&id];
            for (op, mode) in &p.claims {
                if let Some(provider) = p.yield_to.get(op).and_then(|url| deps.get(url)) {
                    plan.delegated
                        .entry(id.clone())
                        .or_default()
                        .insert(op.clone(), provider.clone());
                    continue;
                }
                let owners = plan.claims.entry(op.clone()).or_default();
                if let Some(other) = owners.first()
                    && (*mode == Mode::Exclusive || plugins[other].claims[op] == Mode::Exclusive)
                {
                    return Err(format!(
                        "exclusive operation {op} requested by {other} and {id}"
                    ));
                }
                for other in owners.iter() {
                    let rejects = |a: &str, b: &str| {
                        plan.dependencies
                            .get(a)
                            .into_iter()
                            .flatten()
                            .any(|s| s.status == "incompatible" && s.id.as_deref() == Some(b))
                    };
                    if rejects(other, &id) || rejects(&id, other) {
                        return Err(format!(
                            "incompatible releases of {other} and {id} cannot stack on {op}"
                        ));
                    }
                }
                owners.push(id.clone());
            }
            ready.insert(id.clone());
            plan.order.push(id);
        }
        Ok(plan)
    }
    pub fn depends_on(&self, consumer: &str, provider: &str) -> bool {
        self.imports
            .get(consumer)
            .is_some_and(|m| m.values().any(|id| id == provider))
    }
}

/// The operator's receipt for already authenticated bytes. A lock never grants trust.
#[derive(Deserialize, Serialize, PartialEq, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    pub source: String,
    pub version: String,
    pub commit: String,
    pub sha256: String,
}
pub type Lock = BTreeMap<String, Pin>;

impl Pin {
    pub fn new(source: &str, version: &str, commit: &str, sha256: &str) -> Result<Self, String> {
        if commit.len() != 40
            || sha256.len() != 64
            || !commit
                .bytes()
                .chain(sha256.bytes())
                .all(|c| c.is_ascii_hexdigit())
            || Version::parse(version).is_err()
        {
            return Err("expected version, full commit and artifact SHA-256".into());
        }
        Ok(Self {
            source: canonical(source).ok_or("invalid GitHub source")?,
            version: version.into(),
            commit: commit.to_ascii_lowercase(),
            sha256: sha256.to_ascii_lowercase(),
        })
    }
}

#[cfg(test)]
mod integration {
    use super::*;
    use serde_json::json;
    fn plugin(name: &str) -> Plugin {
        serde_json::from_value(
            json!({"source":format!("https://github.com/acme/{name}"),"version":"1.2.0"}),
        )
        .unwrap()
    }
    #[test]
    fn optional_owner_relinquishes_only_one_claim() {
        let mut a = plugin("a");
        let mut b = plugin("b");
        a.claims
            .insert("presentation.schedule".into(), Mode::Exclusive);
        b.claims = a.claims.clone();
        b.claims.insert("frame.repair".into(), Mode::Exclusive);
        b.optional_dependencies
            .insert(a.source.clone(), "^1".into());
        let mut all = BTreeMap::from([("b".into(), b), ("a".into(), a)]);
        assert!(
            Plan::resolve(&all)
                .unwrap_err()
                .contains("presentation.schedule")
        );
        all.get_mut("b").unwrap().yield_to.insert(
            "presentation.schedule".into(),
            "https://github.com/acme/a".into(),
        );
        let plan = Plan::resolve(&all).unwrap();
        assert_eq!(plan.claims["presentation.schedule"], ["a"]);
        assert_eq!(plan.claims["frame.repair"], ["b"]);
        assert!(plan.depends_on("b", "a") && !plan.depends_on("a", "b"));
        all.get_mut("a").unwrap().version = "2.0.0".into();
        assert!(Plan::resolve(&all).is_err());
        all.remove("a");
        assert_eq!(
            Plan::resolve(&all).unwrap().claims["presentation.schedule"],
            ["b"]
        );
    }
    #[test]
    fn a_failed_optional_version_check_only_blocks_an_overlapping_stack() {
        let mut a = plugin("a");
        let mut b = plugin("b");
        a.optional_dependencies
            .insert(b.source.clone(), "^2".into());
        a.claims.insert("picture.effect".into(), Mode::Stackable);
        b.claims = a.claims.clone();
        let mut all = BTreeMap::from([("a".into(), a), ("b".into(), b)]);
        assert!(
            Plan::resolve(&all)
                .unwrap_err()
                .contains("incompatible releases")
        );
        all.get_mut("b").unwrap().claims.clear();
        assert!(Plan::resolve(&all).is_ok());
    }

    #[test]
    fn stacks_cycles_and_missing_dependencies() {
        let mut a = plugin("a");
        let mut b = plugin("b");
        a.claims.insert("frame.filter".into(), Mode::Stackable);
        b.claims = a.claims.clone();
        a.dependencies.insert(b.source.clone(), "^1".into());
        let mut all = BTreeMap::from([("a".into(), a)]);
        assert!(Plan::resolve(&all).unwrap_err().contains("missing"));
        all.insert("b".into(), b);
        assert_eq!(
            Plan::resolve(&all).unwrap().claims["frame.filter"],
            ["b", "a"]
        );
        all.get_mut("b")
            .unwrap()
            .optional_dependencies
            .insert("https://github.com/acme/a".into(), "*".into());
        assert!(Plan::resolve(&all).unwrap_err().contains("cycle"));
        for key in ["supports", "conflicts"] {
            assert!(
                serde_json::from_value::<Plugin>(
                    json!({"source":"https://github.com/a/b","version":"1.0.0",key:{}})
                )
                .is_err()
            );
        }
    }
}
