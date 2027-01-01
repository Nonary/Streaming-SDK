//! Durable settings owned by core. Every consumer reads the committed SDK record
//! at its operation boundary. An existing PIN exchange retains its own timeout.
use crate::pairing_policy as policy;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};
use streaming_host_sdk::state::{
    StateError, StateResult, StateStore,
    config::{ConfigRecord, ConfigSnapshot},
};

pub(crate) const DEFAULT_PORT: u16 = 47989;
const KEY: &str = "config/v1";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Settings {
    #[serde(deserialize_with = "deserialize_name")]
    pub sunshine_name: String,
    pub pairing_timeout_seconds: u64,
    pub port: u16,
    #[serde(flatten)]
    pub options: BTreeMap<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            sunshine_name: crate::product().name.into(),
            pairing_timeout_seconds: 120,
            port: DEFAULT_PORT,
            options: BTreeMap::new(),
        }
    }
}

fn deserialize_name<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    String::deserialize(deserializer).map(|name| crate::product().configured_name(name))
}

fn catalog() -> &'static BTreeMap<String, Value> {
    static CATALOG: OnceLock<BTreeMap<String, Value>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let mut catalog: BTreeMap<String, Value> =
            serde_json::from_str(include_str!("settings-catalog.json"))
                .expect("valid bundled settings catalog");
        if cfg!(target_os = "macos") {
            // A round trip through the console must not turn the physical
            // desktop into a request for an unavailable private monitor.
            catalog.get_mut("virtual_display_mode").unwrap()["default"] = "disabled".into();
        }
        // Verified policy controls may appear or disappear during a live
        // update. Only cache the immutable, linked settings here.
        catalog
    })
}

pub(crate) fn default_setting(key: &str) -> Option<&'static Value> {
    catalog().get(key)?.get("default")
}

pub(crate) fn integer_tuning(value: &serde_json::Number) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|n| n.fract() == 0.0 && *n >= i64::MIN as f64 && *n < -(i64::MIN as f64))
            .map(|n| n as i64)
    })
}

fn is_encoder_option(key: &str) -> bool {
    !matches!(
        key,
        "nvenc_latency_over_power" | "nvenc_opengl_vulkan_on_dxgi" | "nvenc_realtime_hags"
    ) && ([
        "amd_", "nvenc_", "qsv_", "rtx_hdr_", "sw_", "vaapi_", "vk_", "vt_",
    ]
    .iter()
    .any(|prefix| key.starts_with(prefix))
        || matches!(
            key,
            "force_video_header_replace" | "min_threads" | "qp" | "rtx_hdr"
        ))
}

pub(crate) fn numeric_encoder_select(key: &str) -> bool {
    is_encoder_option(key)
        && catalog()
            .get(key)
            .is_some_and(|field| field["kind"] == "select" && field["default"].is_number())
}

// Existing records remain readable: enforce integer tuning on changed fields at
// the save boundary, not when loading settings written by older versions.
fn valid_new_encoder_value(key: &str, value: &Value) -> bool {
    if !is_encoder_option(key) {
        return true;
    }
    if let Value::Number(number) = value
        && (catalog()
            .get(key)
            .is_some_and(|field| field["kind"] == "number")
            || numeric_encoder_select(key))
    {
        return integer_tuning(number).is_some();
    }
    if numeric_encoder_select(key) {
        return value.as_str().is_some_and(|s| s.parse::<i64>().is_ok());
    }
    true
}

fn validate_option(key: &str, value: &Value) -> bool {
    let Some(field) = catalog().get(key) else {
        return false;
    };
    match key {
        "dd_snapshot_exclude_devices" | "keybindings" | "global_prep_cmd" => {
            return value.is_array();
        }
        "dd_virtual_display_rotation" => {
            return matches!(
                value.as_i64().or_else(|| value.as_str()?.parse().ok()),
                Some(-1 | 0 | 90 | 180 | 270)
            );
        }
        "web_ui_access" => return matches!(value.as_str(), Some("pc" | "network" | "internet")),
        "dd_mode_remapping" => return value.is_object(),
        "session_token_ttl_seconds" | "remember_me_refresh_token_ttl_seconds" => {
            let minimum = field["min"].as_u64().unwrap_or(1);
            return value
                .as_u64()
                .is_some_and(|n| (minimum..=31536000).contains(&n));
        }
        _ => (),
    }
    match field["kind"].as_str() {
        Some("boolean") => value.is_boolean(),
        Some("number" | "duration") => value.as_f64().is_some_and(|n| {
            field["min"].as_f64().is_none_or(|min| n >= min)
                && field["max"].as_f64().is_none_or(|max| n <= max)
        }),
        Some("list") => value.is_array(),
        Some("select") => value.is_string() || value.is_number() || value.is_boolean(),
        _ => value.is_string(),
    }
}

use crate::logging::parse_log_level;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WebUiAccess {
    Local,
    #[default]
    Network,
    Internet,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NetworkOptions {
    pub remote_streaming: bool,
    pub upnp: bool,
    pub phone_pairing: bool,
    pub web_ui: WebUiAccess,
}

impl Settings {
    pub(crate) fn pairing_limit(&self) -> usize {
        policy::current().limit(self.options.get(policy::FIELD))
    }

    pub(crate) fn network_options(&self) -> NetworkOptions {
        let enabled = |key| self.option(key).and_then(Value::as_bool).unwrap_or(false);
        NetworkOptions {
            remote_streaming: enabled("remote_streaming"),
            upnp: enabled("upnp"),
            phone_pairing: enabled("phone_pairing"),
            // Legacy origin settings never grant administrative access.
            web_ui: match self.option("web_ui_access").and_then(Value::as_str) {
                Some("network") => WebUiAccess::Network,
                Some("internet") => WebUiAccess::Internet,
                _ => WebUiAccess::Local,
            },
        }
    }

    pub fn option(&self, key: &str) -> Option<&Value> {
        // Preserve a previously saved PC-only restriction. A legacy WAN
        // value never grants Internet administration or a router mapping.
        if key == "web_ui_access"
            && !self.options.contains_key(key)
            && self
                .options
                .get("origin_web_ui_allowed")
                .and_then(Value::as_str)
                == Some("pc")
        {
            return self.options.get("origin_web_ui_allowed");
        }
        let default = default_setting(key)?;
        Some(self.options.get(key).unwrap_or(default))
    }

    pub(crate) fn encoder_options(&self) -> impl Iterator<Item = (&str, &Value)> {
        catalog()
            .keys()
            // These NVIDIA settings belong to the Windows capture and startup
            // owners. The saved values remain available to those owners.
            .filter(|key| is_encoder_option(key))
            .filter_map(|key| self.option(key).map(|value| (key.as_str(), value)))
    }

    pub fn minimum_log_level(&self) -> u8 {
        self.option("min_log_level")
            .and_then(|value| parse_log_level(value).ok())
            .unwrap_or(2)
    }

    pub fn wire(&self) -> Value {
        let mut result: serde_json::Map<_, _> = catalog()
            .iter()
            .map(|(key, f)| (key.clone(), f["default"].clone()))
            .collect();
        result.extend(
            serde_json::to_value(self)
                .expect("serializable settings")
                .as_object()
                .unwrap()
                .clone(),
        );
        if let Some(access) = self.option("web_ui_access") {
            result.insert("web_ui_access".into(), access.clone());
        }
        // Preserve retired options for imports even when their owner is disabled.
        // They are never rendered or accepted as new core settings.
        result.retain(|key, _| catalog().contains_key(key));
        let policy = policy::current();
        if policy.control().is_some() {
            result.insert(
                policy::FIELD.to_owned(),
                Value::from(policy.limit(self.options.get(policy::FIELD))),
            );
        }
        Value::Object(result)
    }
    fn validate(&self) -> StateResult<()> {
        if self.sunshine_name.trim().is_empty()
            || self.sunshine_name.len() > 128
            || self
                .sunshine_name
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}'))
            || !(15..=600).contains(&self.pairing_timeout_seconds)
            || !(1029..=65534).contains(&self.port)
            || self.options.iter().any(|(k, v)| {
                k != policy::FIELD && catalog().contains_key(k) && !validate_option(k, v)
            })
        {
            return Err(StateError::InvalidValue);
        }
        Ok(())
    }
}

pub(crate) struct CoreConfig(ConfigRecord<Settings>);

impl CoreConfig {
    pub fn new(store: Arc<dyn StateStore>) -> StateResult<Self> {
        Ok(Self(ConfigRecord::new(store, KEY)?))
    }

    pub fn snapshot(&self) -> StateResult<ConfigSnapshot<Settings>> {
        let current = self.0.snapshot()?;
        current.value.validate()?;
        Ok(current)
    }

    pub fn snapshot_with_check(
        &self,
    ) -> StateResult<(ConfigSnapshot<Settings>, streaming_host_sdk::state::Check)> {
        let (current, check) = self.0.snapshot_with_check()?;
        current.value.validate()?;
        Ok((current, check))
    }

    pub fn save(
        &self,
        body: &Value,
        replace: bool,
        revision: Option<u64>,
    ) -> StateResult<(ConfigSnapshot<Settings>, bool, bool)> {
        let mut live_changed = false;
        let mut deferred = false;
        let patch = body.as_object().ok_or(StateError::InvalidValue)?;
        let policy = policy::current();
        let editable = |key: &str| {
            catalog().contains_key(key) || (key == policy::FIELD && policy.control().is_some())
        };
        let saved = self.0.update(revision, |current| {
            let mut fields = if replace {
                Value::Object(
                    current
                        .options
                        .iter()
                        .filter(|(k, _)| !editable(k))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect(),
                )
            } else {
                serde_json::to_value(current).map_err(|_| StateError::InvalidValue)?
            };
            for (key, value) in patch {
                if !editable(key) {
                    return Err(StateError::InvalidValue);
                }
                if key == "min_log_level"
                    && !value.is_null()
                    && value.as_str() != Some("")
                    && parse_log_level(value).is_err()
                {
                    return Err(StateError::InvalidValue);
                }
                if value.is_null() || value.as_str() == Some("") {
                    fields.as_object_mut().unwrap().remove(key);
                } else {
                    if key == policy::FIELD && !policy.accepts(value) {
                        return Err(StateError::InvalidValue);
                    }
                    if !valid_new_encoder_value(key, value) {
                        return Err(StateError::InvalidValue);
                    }
                    fields[key] = value.clone();
                }
            }
            let settings: Settings =
                serde_json::from_value(fields).map_err(|_| StateError::InvalidValue)?;
            settings.validate()?;
            live_changed = current.sunshine_name != settings.sunshine_name
                || current.pairing_timeout_seconds != settings.pairing_timeout_seconds
                || current.options.get(policy::FIELD) != settings.options.get(policy::FIELD);
            for key in catalog().keys() {
                if current.option(key) == settings.option(key) {
                    continue;
                }
                if key.starts_with("steam_")
                    || key.starts_with("lutris_")
                    || key.starts_with("realtime_stats_")
                    || matches!(
                        key.as_str(),
                        "min_log_level"
                            | "notify_pre_releases"
                            | "update_check_interval"
                            | "locale"
                            | "session_token_ttl_seconds"
                            | "remember_me_refresh_token_ttl_seconds"
                    )
                {
                    live_changed = true;
                } else {
                    deferred = true;
                }
            }
            Ok(settings)
        })?;
        Ok((saved, live_changed, deferred))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internet_web_ui_requires_separate_explicit_consent() {
        let mut settings: Settings = serde_json::from_value(serde_json::json!({
            "origin_web_ui_allowed":"wan","remote_streaming":true,"upnp":true
        }))
        .unwrap();
        assert_eq!(
            Settings::default().network_options().web_ui,
            WebUiAccess::Network
        );
        assert_eq!(settings.network_options().web_ui, WebUiAccess::Network);
        settings
            .options
            .insert("origin_web_ui_allowed".into(), Value::from("pc"));
        assert_eq!(settings.wire()["web_ui_access"], "pc");
        assert_eq!(settings.network_options().web_ui, WebUiAccess::Local);
        for (value, expected) in [
            ("network", WebUiAccess::Network),
            ("internet", WebUiAccess::Internet),
            ("pc", WebUiAccess::Local),
        ] {
            settings
                .options
                .insert("web_ui_access".into(), Value::from(value));
            assert_eq!(settings.network_options().web_ui, expected);
            assert!(settings.network_options().phone_pairing);
        }
        settings
            .options
            .insert("web_ui_access".into(), Value::Bool(true));
        assert!(settings.validate().is_err());
        assert_eq!(settings.network_options().web_ui, WebUiAccess::Local);
    }

    #[test]
    fn advertised_name_defaults_to_product_and_preserves_custom_values() {
        assert_eq!(
            Settings::default().wire()["sunshine_name"],
            "Streaming Host"
        );
        let settings: Settings =
            serde_json::from_value(serde_json::json!({"sunshine_name":"Studio"})).unwrap();
        assert_eq!(settings.wire()["sunshine_name"], "Studio");
    }

    #[test]
    fn windows_nvidia_host_options_stay_saved_without_entering_encoder_tuning() {
        let mut settings = Settings::default();
        let host_options = [
            "nvenc_latency_over_power",
            "nvenc_opengl_vulkan_on_dxgi",
            "nvenc_realtime_hags",
        ];
        for option in host_options {
            assert_eq!(settings.option(option), Some(&Value::Bool(true)));
            settings.options.insert(option.into(), Value::Bool(false));
        }
        let wire = settings.wire();
        let encoder: BTreeMap<_, _> = settings.encoder_options().collect();
        for option in host_options {
            assert_eq!(wire[option], Value::Bool(false));
            assert!(!encoder.contains_key(option));
        }
        assert!(encoder.contains_key("nvenc_preset"));
        assert!(encoder.contains_key("nvenc_twopass"));
    }

    #[test]
    fn minimum_log_level_supports_saved_string_and_numeric_values() {
        let mut settings = Settings::default();
        assert_eq!(settings.minimum_log_level(), 2);
        settings
            .options
            .insert("min_log_level".into(), serde_json::json!("0"));
        assert_eq!(settings.minimum_log_level(), 0);
        settings
            .options
            .insert("min_log_level".into(), serde_json::json!(6));
        assert_eq!(settings.minimum_log_level(), 6);
        for (name, expected) in [
            ("verbose", 0),
            ("debug", 1),
            ("info", 2),
            ("warning", 3),
            ("error", 4),
            ("fatal", 5),
            ("none", 6),
        ] {
            settings
                .options
                .insert("min_log_level".into(), serde_json::json!(name));
            assert_eq!(settings.minimum_log_level(), expected);
        }
        settings
            .options
            .insert("min_log_level".into(), serde_json::json!("invalid"));
        assert_eq!(settings.minimum_log_level(), 2);
    }
}
