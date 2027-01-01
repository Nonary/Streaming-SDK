use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use streaming_host_module_state::DriverClaim;
use streaming_host_sdk::drivers::{DriverDependency, LINUX_VIBESHINE_DRM, Requirement};
use streaming_host_services::drivers;

#[cfg(any(test, all(windows, target_arch = "x86_64")))]
mod probe;
#[cfg(all(windows, target_arch = "x86_64"))]
pub use probe::Probe;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) mod windows;

pub(crate) fn display_metadata(settings: &crate::config::Settings) -> serde_json::Value {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        windows::metadata(settings)
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        let _ = settings;
        serde_json::Value::Null
    }
}

// Do not cache early RDP startup failures. The render devnode is assigned
// asynchronously, after Windows has already marked the desktop active.
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) fn remote_audio_ready() -> bool {
    matches!(
        streaming_host_audio::WindowsDesktopAudioProvider::inspect_desktop_endpoint(),
        Ok(true)
    )
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) fn wait_for_remote_audio() -> Result<(), crate::Error> {
    use std::time::{Duration, Instant};
    let until = Instant::now() + Duration::from_secs(10);
    while !remote_audio_ready() {
        if Instant::now() >= until {
            return Err(
                "Windows did not assign a render endpoint to the active remote desktop".into(),
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// Read-only endpoint check for desktop diagnostics.
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn desktop_audio_readiness() -> String {
    static AUDIO: probe::Probe<Result<bool, String>> = probe::Probe::new();
    let audio = AUDIO.get("desktop-audio", || {
        streaming_host_audio::WindowsDesktopAudioProvider::inspect_desktop_endpoint()
            .map_err(|e| e.to_string())
    });
    let audio = match audio {
        Some(Ok(true)) => "A session-assigned render endpoint is available",
        Some(Ok(false)) => "The console default render endpoint is available",
        Some(Err(ref reason)) => reason.as_str(),
        None => "Audio endpoint verification timed out",
    };
    audio.to_owned()
}

#[derive(Serialize)]
pub struct Status {
    pub id: String,
    pub name: String,
    pub requirement: &'static str,
    pub state: &'static str,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<Install>,
    #[serde(rename = "requestedBy", skip_serializing_if = "Vec::is_empty")]
    pub requested_by: Vec<RequestedBy>,
}

#[derive(Serialize)]
pub struct Install {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub documentation: Option<&'static str>,
    pub instructions: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<&'static str>,
}

#[derive(Serialize)]
pub struct RequestedBy {
    pub module: String,
    pub publisher: String,
    pub requirement: &'static str,
}

#[derive(Default)]
struct Entry {
    required: bool,
    packages: BTreeSet<String>,
    requested_by: Vec<RequestedBy>,
}

impl Entry {
    fn include(&mut self, dependency: DriverDependency) {
        self.required |= dependency.requirement == Requirement::Required;
        if let Some(package) = dependency.install_package {
            self.packages.insert(package);
        }
    }
}

pub fn inventory() -> Vec<Status> {
    inventory_with_claims(Vec::new())
}

/// Additional metadata comes from the host's configured plugin inventory.
/// Unavailable optional declarations and unknown IDs remain visible without
/// lowering the built-in requirement or granting an installation procedure.
pub fn inventory_with(declarations: &[DriverDependency]) -> Vec<Status> {
    make_inventory(declarations, Vec::new())
}

pub(crate) fn inventory_with_claims(claims: Vec<DriverClaim>) -> Vec<Status> {
    #[cfg(target_os = "linux")]
    let builtins = [streaming_host_display_engine::capture::settings::driver_dependency()];
    #[cfg(all(windows, target_arch = "x86_64"))]
    let builtins = windows::DEPENDENCIES.map(|id| DriverDependency::new(id, Requirement::Optional));
    #[cfg(not(any(target_os = "linux", all(windows, target_arch = "x86_64"))))]
    let builtins = [];
    make_inventory(&builtins, claims)
}

fn make_inventory(declarations: &[DriverDependency], claims: Vec<DriverClaim>) -> Vec<Status> {
    let mut catalog = BTreeMap::<String, Entry>::new();
    for dependency in drivers::core_dependencies().chain(declarations.iter().cloned()) {
        if DriverDependency::valid_list(std::slice::from_ref(&dependency)) {
            catalog
                .entry(dependency.id.clone())
                .or_default()
                .include(dependency);
        }
    }
    for claim in claims {
        let dependency = claim.dependency;
        let entry = catalog.entry(dependency.id.clone()).or_default();
        entry.requested_by.push(RequestedBy {
            module: claim.module,
            publisher: claim.publisher,
            requirement: requirement(dependency.requirement == Requirement::Required),
        });
        entry.include(dependency);
    }
    catalog
        .into_iter()
        .map(|(id, entry)| {
            #[cfg(all(windows, target_arch = "x86_64"))]
            if windows::DEPENDENCIES.contains(&id.as_str()) {
                return windows::inspect(id, entry);
            }
            let observed = drivers::inspect(&id);
            Status {
                name: drivers::name(&id)
                    .or_else(|| drivers::linux_module_name(&id))
                    .unwrap_or(&id)
                    .to_owned(),
                install: install(&id, observed.state, entry.packages),
                id,
                requirement: requirement(entry.required),
                state: observed.state.as_str(),
                detail: observed.detail.into(),
                version: observed.version,
                requested_by: entry.requested_by,
            }
        })
        .collect()
}

fn requirement(required: bool) -> &'static str {
    if required { "required" } else { "optional" }
}

fn install(id: &str, state: drivers::State, packages: BTreeSet<String>) -> Option<Install> {
    if id == LINUX_VIBESHINE_DRM {
        return match state {
            drivers::State::Missing => Some(Install {
                documentation: Some("docs/linux-vkms.md"),
                instructions: "On the Linux host, install the pinned driver through the local administrator setup.".into(),
                command: Some("sudo bash packaging/linux/install-vkms"),
            }),
            drivers::State::Inactive | drivers::State::Unavailable => Some(Install {
                documentation: Some("docs/linux-vkms.md"),
                instructions: "On the Linux host, check the driver installation and start the managed display pool using the setup instructions.".into(),
                command: None,
            }),
            _ => None,
        };
    }
    drivers::linux_module_name(id)?;
    let instructions = match state {
        drivers::State::Missing if !packages.is_empty() => {
            let names = packages.into_iter().take(4).collect::<Vec<_>>().join(", ");
            format!(
                "Check your Linux distribution’s trusted package sources. The approved plugin configuration lists these package names: {names}."
            )
        }
        drivers::State::Missing => {
            "Check your Linux distribution’s trusted package sources for this kernel module.".into()
        }
        drivers::State::Inactive => {
            "Ask the system administrator to activate the installed module for the running kernel."
                .into()
        }
        _ => return None,
    };
    Some(Install {
        documentation: None,
        instructions,
        command: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_claims_cannot_override_core_or_supply_installers() {
        let dependencies = [
            DriverDependency::new(LINUX_VIBESHINE_DRM, Requirement::Optional),
            DriverDependency::new("example.other-driver", Requirement::Optional),
            DriverDependency::new("example.other-driver", Requirement::Required),
            DriverDependency::new("path\ntry", Requirement::Required),
        ];
        let inventory = inventory_with(&dependencies);
        assert_eq!(inventory.len(), 2);
        let other = &inventory[0];
        assert_eq!(other.id, "example.other-driver");
        assert_eq!(other.requirement, "required");
        assert_eq!(other.state, "unregistered");
        assert!(other.install.is_none());
        #[cfg(target_os = "linux")]
        assert_eq!(inventory[1].requirement, "required");
    }

    #[test]
    fn recognized_module_setup_uses_a_package_name_as_text() {
        let setup = install(
            "linux.module.example",
            drivers::State::Missing,
            BTreeSet::from(["example-dkms".into()]),
        )
        .unwrap();
        assert!(setup.instructions.contains("example-dkms"));
        assert!(setup.command.is_none());
        assert!(setup.documentation.is_none());
    }
}
