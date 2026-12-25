//! Session-owned Virtual Screen management. Capture consumes the verified
//! output separately. The engine has no stream enforcement capability.

#[cfg(all(feature = "capture", target_os = "macos"))]
pub mod macos;

#[cfg(all(feature = "capture", target_os = "linux"))]
pub use vibeshine_virtual_screen as capture;

use serde::Deserialize;
use vibeshine_sdk::settings::{Component, Field, FieldKind, Schema};

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(any(target_os = "windows", test))]
pub mod windows;

pub const MODULE_ID: &str = "vibeshine.display-engine";

pub fn schema() -> Schema {
    Schema {
        title: "Virtual Screen management".into(),
        fields: vec![
            Field {
                key: "manage".into(),
                label: "Prepare and release the Virtual Screen automatically".into(),
                description: Some("Lease the connector selected under Virtual Screen capture and activate the stream mode. Turn off to capture an existing display.".into()),
                kind: FieldKind::Boolean { default: true },
            },
            Field {
                key: "exclusive".into(),
                label: "Virtual display only".into(),
                description: Some("During automatic preparation, turn off the other monitors and restore them when the stream ends.".into()),
                kind: FieldKind::Boolean { default: true },
            },
        ],
        components: ["manage", "exclusive"]
            .map(|key| Component::Field { key: key.into() })
            .into(),
    }
}

#[derive(Deserialize)]
pub struct Settings {
    pub manage: bool,
    pub exclusive: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub refresh_millihz: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_settings_enable_exclusive_automatic_preparation() {
        let defaults: serde_json::Map<_, _> = schema()
            .fields
            .into_iter()
            .map(|field| (field.key, field.kind.default_value()))
            .collect();
        let settings: Settings = serde_json::from_value(defaults.into()).unwrap();
        assert!(settings.manage);
        assert!(settings.exclusive);
    }
}
