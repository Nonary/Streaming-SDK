//! Signed catalog *data*, not authority to add operations to the client. Keep
//! structural admission separate from compatibility: a well-formed entry for
//! a future client must not hide the usable plugins next to it in a catalog.
//! Unknown schema-1 fields are inert annotations. A new required semantic
//! must use a new schema, operation contract, setting binding, or version floor.
use super::{LUT_CONTRACT, PAD_CONTRACT, protocol::Problem};
use crate::Result;
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Catalog {
    pub schema: u32,
    pub serial: u64,
    pub name: String,
    pub description: String,
    pub plugins: Vec<Manifest>,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub details: String,
    pub publisher: String,
    pub version: String,
    #[serde(default = "default_icon")]
    pub icon: String,
    pub category: String,
    pub contract: String,
    pub sha256: String,
    #[serde(default)]
    pub platforms: Vec<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub conflicts: Vec<String>,
    #[serde(default)]
    pub min_version: String,
    #[serde(default)]
    pub settings: Vec<Setting>,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Setting {
    pub key: String,
    pub label: String,
    #[serde(default)]
    pub help: String,
    pub kind: String,
    pub default: Value,
    pub min: Option<i64>,
    pub max: Option<i64>,
    #[serde(default)]
    pub choices: Vec<String>,
}

fn default_icon() -> String {
    "extension".into()
}

/// Store only the user's overrides. A newly installed package needs none.
pub type Config = BTreeMap<String, Value>;

/// Plain, bounded metadata for presentation. Render as plain text; in
/// particular, an icon is a symbolic key for a host asset, never a URL.
pub(super) fn text(s: &str, max: usize, multiline: bool) -> bool {
    !s.trim().is_empty()
        && s.len() <= max
        && !s.chars().any(|c| {
            (c.is_control() && !(multiline && c == '\n'))
                || matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                || (!multiline && matches!(c, '\u{2028}' | '\u{2029}'))
        })
}

fn symbol(s: &str, max: usize) -> bool {
    (1..=max).contains(&s.len())
        && s.as_bytes()[0].is_ascii_lowercase()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

/// Managed IDs have one portable spelling. Windows treats e.g. `nul.table`
/// as a device, too. Never construct paths from IDs even after admission.
pub fn valid_id(id: &str) -> bool {
    let stem = id.split('.').next().unwrap_or_default();
    (1..=64).contains(&id.len())
        && id.as_bytes()[0].is_ascii_lowercase()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
        && id.split('.').all(|part| !part.is_empty())
        && !matches!(stem, "core" | "con" | "aux" | "nul" | "prn")
        && !(stem.len() == 4
            && (stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.as_bytes()[3].is_ascii_digit())
}

fn valid_contract(s: &str) -> bool {
    let Some((path, version)) = s.rsplit_once('/') else {
        return false;
    };
    s.len() <= 128
        && path.split('/').all(|p| symbol(p, 64))
        && !version.is_empty()
        && version.bytes().all(|b| b.is_ascii_digit())
}

fn valid_version(s: &str) -> bool {
    s.len() <= 128 && Version::parse(s).is_ok()
}

fn strings(values: &[String], max: usize, valid: impl Fn(&str) -> bool) -> bool {
    let mut seen = BTreeSet::new();
    values.len() <= max && values.iter().all(|v| valid(v) && seen.insert(v))
}

impl Catalog {
    pub fn validate(&self) -> Result<()> {
        let mut ids = BTreeSet::new();
        if self.schema != 1
            || !text(&self.name, 128, false)
            || !text(&self.description, 1024, false)
            || self.plugins.len() > 256
        {
            return Err(Problem::BadCatalog.into());
        }
        for plugin in &self.plugins {
            plugin.validate()?;
            if !ids.insert(&plugin.id) {
                return Err(Problem::BadCatalog.into());
            }
        }
        Ok(())
    }
}

impl Setting {
    pub(super) fn well_formed(&self) -> bool {
        symbol(&self.key, 64)
            && symbol(&self.kind, 32)
            && text(&self.label, 128, false)
            && (self.help.is_empty() || text(&self.help, 1024, true))
            && self.min.zip(self.max).is_none_or(|(lo, hi)| lo <= hi)
            && strings(&self.choices, 32, |s| text(s, 128, false))
            && serde_json::to_vec(&self.default).is_ok_and(|v| v.len() <= 4096)
            && (self.kind != "integer"
                || self.default.as_i64().is_some_and(|n| {
                    self.min.is_none_or(|lo| n >= lo) && self.max.is_none_or(|hi| n <= hi)
                }))
    }
}

/// Exclusivity comes from the stream's actual operation slots, not category
/// names, dependency declarations or a publisher's opinion of compatibility.
#[derive(Copy, Clone, PartialEq, Eq)]
enum Slot {
    PostProcess,
    FaceMap,
}

pub(super) fn supports_face_maps(os: &str) -> bool {
    matches!(os, "android" | "linux" | "macos" | "windows")
}

fn slot(contract: &str) -> Option<Slot> {
    match contract {
        LUT_CONTRACT => Some(Slot::PostProcess),
        PAD_CONTRACT => Some(Slot::FaceMap),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub code: &'static str,
    pub message: String,
}
impl Issue {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl Manifest {
    /// Syntactic validity of signed metadata, independent of this host. No
    /// dependency lookup here: a dependency may live in another repository.
    pub fn validate(&self) -> Result<()> {
        let mut keys = BTreeSet::new();
        if !valid_id(&self.id)
            || !text(&self.name, 128, false)
            || !text(&self.description, 1024, false)
            || !(self.details.is_empty() || text(&self.details, 8192, true))
            || !text(&self.publisher, 128, false)
            || !valid_version(&self.version)
            || !(self.icon.is_empty() || symbol(&self.icon, 64))
            || !text(&self.category, 64, false)
            || !valid_contract(&self.contract)
            || self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || !strings(&self.platforms, 16, |s| symbol(s, 32))
            || !(self.min_version.is_empty() || valid_version(&self.min_version))
            || !strings(&self.dependencies, 64, |id| id != self.id && valid_id(id))
            || !strings(&self.conflicts, 64, |id| {
                id != self.id && valid_id(id) && !self.dependencies.iter().any(|d| d == id)
            })
            || self.settings.len() > 32
            || !self
                .settings
                .iter()
                .all(|s| s.well_formed() && keys.insert(&s.key))
        {
            return Err(Problem::BadCatalog.into());
        }
        Ok(())
    }

    /// This is the binding allowlist, **not** a generic JSON form language.
    /// A signed declaration doesn't give an arbitrary field runtime meaning.
    fn setting_issue(&self) -> Option<Issue> {
        self.settings
            .iter()
            .find(|s| {
                !(self.contract == LUT_CONTRACT
                    && s.key == "strength"
                    && s.kind == "integer"
                    && s.min == Some(0)
                    && s.max == Some(100)
                    && s.choices.is_empty())
            })
            .map(|s| {
                Issue::new(
                    "unsupported_setting",
                    format!(
                        "This client does not support this plugin’s ‘{}’ setting.",
                        s.label
                    ),
                )
            })
    }

    /// Name of the built-in launcher preference occupying this operation slot.
    /// Endpoint preferences are not part of the local plugin store.
    pub fn conflicting_preference(&self) -> &'static str {
        match slot(&self.contract) {
            Some(Slot::PostProcess) => "grayscale",
            Some(Slot::FaceMap) => "faceSwap",
            None => "",
        }
    }

    /// Evaluate the declaration against the embedding application on this OS.
    pub fn platform_detail(&self, client_version: &str) -> Option<Issue> {
        self.compatibility(std::env::consts::OS, client_version)
    }

    fn compatibility(&self, os: &str, client: &str) -> Option<Issue> {
        if self.validate().is_err() {
            return Some(Issue::new(
                "invalid_metadata",
                "The plugin metadata is invalid.",
            ));
        }
        let Some(operation) = slot(&self.contract) else {
            return Some(Issue::new(
                "unsupported_contract",
                "This plugin requires a feature the client does not support.",
            ));
        };
        if operation == Slot::FaceMap && !supports_face_maps(os) {
            return Some(Issue::new(
                "platform",
                "Controller maps require a stream with controller input.",
            ));
        }
        if !self.platforms.is_empty() && !self.platforms.iter().any(|p| p == os) {
            return Some(Issue::new(
                "platform",
                format!(
                    "This plugin supports {}, not {os}.",
                    self.platforms.join(", ")
                ),
            ));
        }
        if let Ok(floor) = Version::parse(&self.min_version)
            && !Version::parse(client).is_ok_and(|current| current.cmp_precedence(&floor).is_ge())
        {
            return Some(Issue::new(
                "client_version",
                format!(
                    "Requires client version {} or newer. This client is {client}.",
                    self.min_version
                ),
            ));
        }
        self.setting_issue()
    }

    pub fn validate_config(&self, cfg: &Config) -> Result<()> {
        self.validate()?;
        if slot(&self.contract).is_none() || self.setting_issue().is_some() {
            return Err(Problem::Incompatible.into());
        }
        super::settings::validate(&self.settings, cfg)
    }
}

/// Select defaults for missing values; this projection also works for UI
/// snapshots of incompatible entries. Runtime must validate before binding.
pub fn effective_config(m: &Manifest, cfg: &Config) -> Config {
    super::settings::effective(&m.settings, cfg)
}

/// `enabled` excludes the candidate. Call for each member when validating
/// the final set, including on update and stream startup after re-reading it.
pub fn relationship_detail(candidate: &Manifest, enabled: &[&Manifest]) -> Option<Issue> {
    for dependency in &candidate.dependencies {
        if !enabled.iter().any(|other| other.id == *dependency) {
            return Some(Issue::new(
                "dependency",
                format!("Enable {dependency} first; {} requires it.", candidate.name),
            ));
        }
    }
    let own_slot = slot(&candidate.contract);
    for other in enabled {
        if candidate.id == other.id
            || candidate.conflicts.contains(&other.id)
            || other.conflicts.contains(&candidate.id)
        {
            return Some(Issue::new(
                "conflict",
                format!(
                    "Disable {} first; it conflicts with {}.",
                    other.name, candidate.name
                ),
            ));
        }
        if own_slot.is_some() && own_slot == slot(&other.contract) {
            return Some(Issue::new(
                "contract_conflict",
                format!(
                    "Disable {} first; only one {} can be enabled.",
                    other.name,
                    if own_slot == Some(Slot::FaceMap) {
                        "controller map"
                    } else {
                        "video filter"
                    }
                ),
            ));
        }
    }
    // Updating an enabled dependency can introduce a cycle even if the set
    // was enabled one-at-a-time in valid order. Don't create an unremovable pair.
    let mut work = candidate.dependencies.iter().collect::<Vec<_>>();
    let mut seen = BTreeSet::new();
    while let Some(id) = work.pop() {
        if id == &candidate.id {
            return Some(Issue::new(
                "dependency",
                "These plugins would form a dependency cycle.",
            ));
        }
        if seen.insert(id)
            && let Some(m) = enabled.iter().find(|m| &m.id == id)
        {
            work.extend(&m.dependencies);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lut(id: &str) -> Manifest {
        serde_json::from_value(json!({
            "id":id, "name":"Shadow Lift", "description":"Lift dim midtones.",
            "publisher":"Moonlight 7", "version":"1.2.0-rc.1", "icon":"brightness_5",
            "category":"Video", "contract":LUT_CONTRACT, "sha256":"ab".repeat(32)
        }))
        .unwrap()
    }
    fn strength() -> Setting {
        serde_json::from_value(
            json!({"key":"strength", "kind":"integer", "label":"Lift strength",
            "min":0,"max":100,"default":70}),
        )
        .unwrap()
    }
    fn catalog(plugins: Vec<Manifest>) -> Catalog {
        Catalog {
            schema: 1,
            serial: 1,
            name: "Collection".into(),
            description: "Signed plugins.".into(),
            plugins,
        }
    }

    #[test]
    fn ids_are_portable_and_cannot_claim_providers_or_windows_devices() {
        for id in [
            "a",
            "moonlight7.shadow-lift",
            "computer.pad",
            "lpt10",
            "corelike",
        ] {
            assert!(valid_id(id), "{id}");
        }
        for id in [
            "",
            "-pkg",
            "7tools",
            "../escape",
            "folder/pkg",
            r"folder\pkg",
            "c:stream",
            "pkg.exe:other",
            "a b",
            "a.",
            "a..b",
            "a.b ",
            "a\0b",
            "CON",
            "aux",
            "nul.dll",
            "con.table",
            "prn.ext.more",
            "com1.pad",
            "lpt9",
            "lpt0.pkg",
            "com¹",
            "conin$",
            "coRé",
            "core",
            "core.pad",
        ] {
            assert!(!valid_id(id), "{id:?}");
        }
        assert!(valid_id(&"a".repeat(64)));
        assert!(!valid_id(&"a".repeat(65)));
    }

    #[test]
    fn required_fields_and_types_are_not_implied_by_defaults() {
        let mut v = serde_json::to_value(lut("example.lift")).unwrap();
        v["dependencies"] = json!("one.plugin");
        assert!(serde_json::from_value::<Manifest>(v.clone()).is_err());
        v.as_object_mut().unwrap().remove("dependencies");
        v.as_object_mut().unwrap().remove("contract");
        assert!(serde_json::from_value::<Manifest>(v).is_err());
        assert!(
            serde_json::from_str::<Catalog>(
                r#"{"schema":1,"serial":1,"serial":2,"name":"X","description":"Y","plugins":[]}"#
            )
            .is_err()
        );
        let v = json!({"key":"strength", "kind":"integer", "label":"Lift", "min":0,"max":100});
        assert!(serde_json::from_value::<Setting>(v).is_err());
        assert!(catalog(vec![]).validate().is_ok());
    }

    #[test]
    fn icons_are_optional_and_additive_annotations_are_inert() {
        let mut plugin = serde_json::to_value(lut("example.lift")).unwrap();
        plugin.as_object_mut().unwrap().remove("icon");
        plugin["annotation"] = json!({"accent": "red"});
        let mut setting = serde_json::to_value(strength()).unwrap();
        setting["future-hint"] = json!(123);
        plugin["settings"] = json!([setting]);
        let mut m: Manifest = serde_json::from_value(plugin).unwrap();
        assert_eq!(m.icon, "extension");
        assert!(m.platform_detail("1.0.0").is_none());
        // The UI registry applies its extension fallback to empty/unknown keys.
        for icon in ["", "future_icon"] {
            m.icon = icon.into();
            assert!(m.platform_detail("1.0.0").is_none());
        }
    }

    #[test]
    fn malformed_metadata_does_not_enter_a_validated_catalog() {
        let m = lut("example.lift");
        let v = serde_json::to_value(&m).unwrap();
        for (key, bad) in [
            ("id", json!("core.audio")),
            ("version", json!("1.3")),
            ("min_version", json!(">=7.0.0")),
            ("name", json!(" ")),
            ("publisher", json!("deceptive\u{202e}text")),
            ("description", json!("a\u{1b}[1m")),
            ("details", json!("x".repeat(8193))),
            ("icon", json!("file:///some/path")),
            ("icon", json!("../../image")),
            ("contract", json!("post-process/../1")),
            ("sha256", json!("AB".repeat(32))),
            ("sha256", json!("ab".repeat(31))),
            ("sha256", json!("z".repeat(64))),
            ("platforms", json!(["windows", "windows"])),
            ("dependencies", json!(["com2.pad"])),
            ("dependencies", json!(["example.lift"])),
            ("conflicts", json!(["example.lift"])),
            ("conflicts", json!(["example.pad", "example.pad"])),
        ] {
            let mut broken = v.clone();
            broken[key] = bad;
            let manifest: Manifest = serde_json::from_value(broken).unwrap();
            assert!(
                catalog(vec![manifest]).validate().is_err(),
                "accepted invalid {key}"
            );
        }
        assert!(catalog(vec![m.clone(), m.clone()]).validate().is_err());
        let mut c = catalog(vec![m.clone()]);
        c.schema = 2;
        assert!(c.validate().is_err());
        let mut contradictory = m;
        contradictory.dependencies.push("example.pad".into());
        contradictory.conflicts = contradictory.dependencies.clone();
        assert!(contradictory.validate().is_err());
    }

    #[test]
    fn a_future_contract_or_binding_only_affects_its_own_compatibility() {
        let supported = lut("supported");
        let mut future = lut("future");
        future.contract = "post-process/new-operation/2".into();
        let mut unbound = lut("unbound");
        unbound.settings = vec![Setting {
            key: "color".into(),
            kind: "color-picker".into(),
            label: "Tint".into(),
            default: json!("blue"),
            min: None,
            max: None,
            choices: vec![],
            help: String::new(),
        }];
        catalog(vec![future.clone(), unbound.clone(), supported.clone()])
            .validate()
            .unwrap();
        assert_eq!(
            future.platform_detail("1.0.0").unwrap().code,
            "unsupported_contract"
        );
        assert_eq!(
            unbound.platform_detail("1.0.0").unwrap().code,
            "unsupported_setting"
        );
        assert!(unbound.validate_config(&Config::new()).is_err());
        assert!(supported.platform_detail("1.0.0").is_none());
    }

    #[test]
    fn platform_checks_host_capability_os_and_semver_precedence() {
        let mut m = lut("platform-test");
        assert!(m.compatibility("linux", "7.0.0-dev.3").is_none());
        m.contract = PAD_CONTRACT.into();
        for os in ["android", "linux", "macos", "windows"] {
            assert!(m.compatibility(os, "7.0.0").is_none());
        }
        assert_eq!(
            m.compatibility("freebsd", "7.0.0").unwrap().code,
            "platform"
        );
        m.platforms = vec!["windows".into()];
        for os in ["android", "linux", "macos"] {
            assert_eq!(m.compatibility(os, "7.0.0").unwrap().code, "platform");
        }
        m.contract = LUT_CONTRACT.into();
        m.platforms = vec!["linux".into(), "windows".into()];
        assert_eq!(m.compatibility("macos", "7.0.0").unwrap().code, "platform");
        m.min_version = "7.10.0".into();
        for old in ["7.9.9", "7.10.0-dev.50"] {
            assert_eq!(
                m.compatibility("linux", old).unwrap().code,
                "client_version"
            );
        }
        m.min_version = "7.10.0+zz".into();
        assert!(m.compatibility("linux", "7.10.0+aa").is_none());
        assert!(m.compatibility("linux", "8.0.0").is_none());
    }

    #[test]
    fn configuration_uses_signed_defaults_and_exact_bound_integer_overrides() {
        let mut m = lut("lift");
        let empty = Config::new();
        let cfg = |v| Config::from([("strength".into(), v)]);
        assert!(m.validate_config(&cfg(json!(40))).is_err()); // not declared
        assert!(effective_config(&m, &empty).is_empty());
        m.settings = vec![strength()];
        m.validate_config(&empty).unwrap();
        assert_eq!(effective_config(&m, &empty), cfg(json!(70)));
        for n in [0, 20, 100] {
            let explicit = cfg(json!(n));
            m.validate_config(&explicit).unwrap();
            assert_eq!(effective_config(&m, &explicit), explicit);
        }
        for bad in [
            json!(101),
            json!(-1),
            json!(u64::MAX),
            json!(0.0),
            json!("50"),
            json!(false),
            Value::Null,
            json!([1]),
        ] {
            assert!(
                m.validate_config(&cfg(bad.clone())).is_err(),
                "accepted {bad}"
            );
        }
        assert!(
            m.validate_config(&Config::from([("path".into(), json!(1))]))
                .is_err()
        );
        m.contract = PAD_CONTRACT.into();
        assert!(m.validate_config(&empty).is_err()); // no generic strength control
    }

    #[test]
    fn settings_cannot_duplicate_keys_or_redefine_the_bound_range() {
        let mut m = lut("schema");
        m.settings = vec![strength(), strength()];
        assert!(m.validate().is_err());
        m.settings.pop();
        m.settings[0].min = Some(101);
        assert!(m.validate().is_err());
        m.settings[0] = strength();
        for bad in [json!(101), json!("70"), json!(null)] {
            m.settings[0].default = bad;
            assert!(m.validate().is_err());
        }
        for (key, bad) in [
            ("min", json!(-1)),
            ("max", json!(101)),
            ("choices", json!(["auto"])),
            ("kind", json!("slider")),
            ("key", json!("unimplemented")),
        ] {
            let mut v = serde_json::to_value(strength()).unwrap();
            v[key] = bad;
            m.settings[0] = serde_json::from_value(v).unwrap();
            assert_eq!(
                m.platform_detail("1.0.0").unwrap().code,
                "unsupported_setting"
            );
            assert!(m.validate_config(&Config::new()).is_err());
        }
    }

    #[test]
    fn dependencies_need_enabled_ids_and_conflicts_work_in_both_directions() {
        let mut lift = lut("example.lift");
        let mut pad = lut("example.pad");
        pad.contract = PAD_CONTRACT.into();
        lift.dependencies = vec![pad.id.clone()];
        assert_eq!(relationship_detail(&lift, &[]).unwrap().code, "dependency");
        assert!(relationship_detail(&lift, &[&pad]).is_none());
        pad.dependencies.push(lift.id.clone());
        assert_eq!(
            relationship_detail(&lift, &[&pad]).unwrap().code,
            "dependency"
        ); // cyclic update
        lift.dependencies.clear();
        pad.dependencies.clear();
        pad.conflicts.push(lift.id.clone());
        assert_eq!(
            relationship_detail(&lift, &[&pad]).unwrap().code,
            "conflict"
        );
        assert_eq!(
            relationship_detail(&pad, &[&lift]).unwrap().code,
            "conflict"
        );
        pad.conflicts.clear();
        assert!(relationship_detail(&lift, &[&pad]).is_none()); // category is not a slot
        pad.category = "Tools".into();
        pad.contract = LUT_CONTRACT.into();
        assert_eq!(
            relationship_detail(&lift, &[&pad]).unwrap().code,
            "contract_conflict"
        );
        assert_eq!(
            relationship_detail(&pad, &[&lift]).unwrap().code,
            "contract_conflict"
        );
    }
}
