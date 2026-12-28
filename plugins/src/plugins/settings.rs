//! UI-neutral plugin preferences. Only an admitted owner can publish a page.
//! Being able to describe a form never grants a repository a new operation.
use super::{
    Descriptor,
    manifest::{Config, Setting},
    protocol::Problem,
    store::{CoreSettings, Installed},
};
use crate::Result;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeSet;

pub(super) const CONTRACT: &str = "plugin-settings/1";

pub(super) fn accepts(field: &Setting, value: &Value) -> bool {
    match field.kind.as_str() {
        "boolean" => value.is_boolean(),
        "choice" => value
            .as_str()
            .is_some_and(|v| field.choices.iter().any(|c| c == v)),
        "integer" => value.as_i64().is_some_and(|n| {
            field.min.is_some_and(|min| n >= min) && field.max.is_some_and(|max| n <= max)
        }),
        _ => false,
    }
}

/// The portable editor supports exactly these three types. A managed manifest
/// must also pass the narrower, operation-specific binding check in manifest.rs.
pub(super) fn supported(fields: &[Setting]) -> bool {
    let mut keys = BTreeSet::new();
    fields.len() <= 32
        && fields.iter().all(|s| {
            super::manifest::valid_setting(s)
                && keys.insert(&s.key)
                && accepts(s, &s.default)
                && match s.kind.as_str() {
                    "integer" => {
                        s.choices.is_empty()
                            && s.min.is_some_and(|n| i32::try_from(n).is_ok())
                            && s.max.is_some_and(|n| i32::try_from(n).is_ok())
                    }
                    "boolean" => s.choices.is_empty() && s.min.is_none() && s.max.is_none(),
                    "choice" => s.min.is_none() && s.max.is_none(),
                    _ => false,
                }
        })
}

pub(super) fn validate(fields: &[Setting], overrides: &Config) -> Result<()> {
    if !supported(fields)
        || overrides.iter().any(|(key, value)| {
            !fields
                .iter()
                .any(|field| &field.key == key && accepts(field, value))
        })
    {
        return Err(Problem::BadConfig.into());
    }
    Ok(())
}

pub(super) fn effective(fields: &[Setting], overrides: &Config) -> Config {
    fields
        .iter()
        .map(|s| {
            (
                s.key.clone(),
                overrides.get(&s.key).unwrap_or(&s.default).clone(),
            )
        })
        .collect()
}

#[derive(Serialize)]
pub(super) struct Catalog<'a> {
    pub contract: &'static str,
    pub pages: Vec<Page<'a>>,
}

#[derive(Serialize)]
pub(super) struct Page<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub contract: &'a str,
    pub settings: &'a [Setting],
    pub config: Config,
    pub overridden: Vec<String>,
    pub revision: String,
    /// A schema change can invalidate old overrides. Show defaults so the
    /// user can repair them, but never silently run or persist those defaults.
    pub invalid: bool,
}

impl<'a> Page<'a> {
    fn new(
        id: &'a str,
        name: &'a str,
        contract: &'a str,
        settings: &'a [Setting],
        saved: &Config,
        identity: impl Serialize,
    ) -> Result<Self> {
        let invalid = validate(settings, saved).is_err();
        let config = if invalid {
            effective(settings, &Config::new())
        } else {
            effective(settings, saved)
        };
        // Unlike a live operation revision, an edit token includes the saved
        // overrides (even a value explicitly pinned to today's default).
        let bytes = serde_json::to_vec(&(CONTRACT, identity, settings, saved))?;
        Ok(Self {
            id,
            name,
            contract,
            settings,
            config,
            overridden: if invalid {
                Vec::new()
            } else {
                saved.keys().cloned().collect()
            },
            invalid,
            revision: hex::encode(openssl::sha::sha256(&bytes)),
        })
    }

    pub fn managed(item: &'a Installed) -> Result<Self> {
        let m = &item.manifest;
        Self::new(
            &m.id,
            &m.name,
            &m.contract,
            &m.settings,
            &item.config,
            (&item.repo, &item.key, m),
        )
    }

    pub fn core(
        d: &'a Descriptor<String>,
        fields: &'a [Setting],
        prefs: &CoreSettings,
    ) -> Result<Self> {
        let empty = Config::default();
        let saved = prefs.get(&d.id).unwrap_or(&empty);
        // Versions through 0.3.0 stored a separate correction threshold.
        // Ignore only this retired pin, in the editor and at playback.
        // The next save of this page will drop it from the store.
        if d.id == "core.video-repair.fsr3"
            && d.contract == "video-repair/2"
            && saved.contains_key("threshold_us")
            && !fields.iter().any(|field| field.key == "threshold_us")
        {
            let mut current = saved.clone();
            current.remove("threshold_us");
            return Self::new(&d.id, &d.name, &d.contract, fields, &current, d);
        }
        Self::new(&d.id, &d.name, &d.contract, fields, saved, d)
    }

    /// Check while holding the writer lock. Another launcher, package upgrade
    /// or reinstall cannot redirect an open editor onto a different schema.
    pub fn check(&self, expected: &str, config: &Config) -> Result<()> {
        if self.revision != expected {
            return Err(Problem::StaleSettings.into());
        }
        validate(self.settings, config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fields() -> Vec<Setting> {
        serde_json::from_value(json!([
            {"key":"on","kind":"boolean","label":"Enabled","default":true},
            {"key":"bias","kind":"integer","label":"Bias","min":-4,"max":4,"default":0},
            {"key":"mode","kind":"choice","label":"Mode","choices":["Warm","Cool"],"default":"Warm"}
        ]))
        .unwrap()
    }

    #[test]
    fn exact_types_bounds_and_defaults_are_shared_by_all_consumers() {
        let fields = fields();
        let config = |v| serde_json::from_value(v).unwrap();
        for overrides in [
            json!({}),
            json!({"on":false,"bias":4,"mode":"Cool"}),
            json!({"bias":-4}),
        ] {
            validate(&fields, &config(overrides)).unwrap();
        }
        assert_eq!(
            effective(&fields, &config(json!({"on":false}))),
            config(json!({"on":false,"bias":0,"mode":"Warm"}))
        );
        for invalid in [
            json!({"on":"false"}),
            json!({"on":1}),
            json!({"bias":5}),
            json!({"bias":-5}),
            json!({"bias":1.0}),
            json!({"mode":"cool"}),
            json!({"mode":0}),
            json!({"bias":null}),
            json!({"on":[]}),
            json!({"mode":{}}),
            json!({"unknown":true}),
        ] {
            assert!(validate(&fields, &config(invalid)).is_err());
        }
    }

    #[test]
    fn inadmissible_schemas_never_reach_an_editor_or_provider() {
        let change = |i: usize, key: &str, value| {
            let mut schema = serde_json::to_value(fields()).unwrap();
            schema[i][key] = value;
            let parsed: Vec<Setting> = serde_json::from_value(schema).unwrap();
            assert!(!supported(&parsed), "accepted {i} {key}");
        };
        change(0, "kind", json!("executable"));
        change(0, "default", json!("true"));
        change(0, "choices", json!(["x"]));
        change(0, "min", json!(0));
        change(1, "key", json!("on"));
        change(1, "key", json!("__proto__"));
        change(1, "min", Value::Null);
        change(1, "max", json!(2147483648_u64));
        change(1, "default", json!(19));
        change(2, "label", json!("\u{202e}bad"));
        change(2, "help", json!("x".repeat(1025)));
        change(2, "default", json!("Cold"));
        change(2, "choices", json!(["Warm", "Warm"]));
        change(2, "max", json!(1));
        let mut many = Vec::new();
        for i in 0..33 {
            let mut spec = fields().remove(0);
            spec.key = format!("k{i}");
            many.push(spec);
        }
        assert!(supported(&many[..32]));
        assert!(!supported(&many));
    }
}
