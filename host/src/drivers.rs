//! Driver dependencies are declarations checked by the host before plugin startup.

use std::collections::BTreeSet;

/// The Linux Vibeshine virtual display and capture driver.
pub const LINUX_VIBESHINE_DRM: &str = "linux.vibeshine-drm";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(
    feature = "json",
    derive(serde::Deserialize, serde::Serialize),
    serde(rename_all = "snake_case")
)]
pub enum Requirement {
    /// The plugin cannot start its operation without this driver.
    Required,
    /// The plugin can start with a safe fallback or the affected feature disabled.
    Optional,
}

/// The driver ID comes from the host's driver catalog. It carries no OS
/// command, device grant, installation authority, or stream enforcement.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(
    feature = "json",
    derive(serde::Deserialize, serde::Serialize),
    serde(deny_unknown_fields)
)]
pub struct DriverDependency {
    pub id: String,
    pub requirement: Requirement,
    /// An optional OS package name for the operator's setup notes.
    #[cfg_attr(
        feature = "json",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub install_package: Option<String>,
}

#[cfg(all(test, feature = "json"))]
mod tests {
    use super::*;

    #[test]
    fn declaration_is_data_only() {
        let declaration = DriverDependency::new(LINUX_VIBESHINE_DRM, Requirement::Required);
        assert!(declaration.valid_id());
        let json = serde_json::json!({"id": LINUX_VIBESHINE_DRM, "requirement": "required"});
        assert_eq!(serde_json::to_value(&declaration).unwrap(), json);
        assert_eq!(
            serde_json::from_value::<DriverDependency>(json).unwrap(),
            declaration
        );
        let with_command = serde_json::json!({
            "id": LINUX_VIBESHINE_DRM,
            "requirement": "optional",
            "command": "modprobe vkms",
        });
        assert!(serde_json::from_value::<DriverDependency>(with_command).is_err());
    }
}

impl DriverDependency {
    pub fn new(id: &str, requirement: Requirement) -> Self {
        Self {
            id: id.into(),
            requirement,
            install_package: None,
        }
    }

    /// Driver IDs are stable log-safe identifiers.
    pub fn valid_id(&self) -> bool {
        self.id.len() <= 128
            && self.id.starts_with(|ch: char| ch.is_ascii_lowercase())
            && self.id.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(&byte)
            })
    }

    /// Hosts may use this check when accepting or restoring a declaration list.
    pub fn valid_list(declarations: &[Self]) -> bool {
        let mut ids = BTreeSet::new();
        declarations.len() <= 32
            && declarations.iter().all(|dependency| {
                dependency.valid_id()
                    && ids.insert(&dependency.id)
                    && dependency.install_package.as_deref().is_none_or(|package| {
                        package.len() <= 128
                            && package.starts_with(|ch: char| ch.is_ascii_alphanumeric())
                            && package
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte))
                    })
            })
    }
}
