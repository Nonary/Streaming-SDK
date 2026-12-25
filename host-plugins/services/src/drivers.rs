//! The host owns the driver catalog and its read-only checks. A plugin may
//! declare a dependency by ID but cannot supply a probe or an installer.

use vibeshine_sdk::{
    drivers::{DriverDependency, LINUX_VIBESHINE_DRM, Requirement},
    logging::{FailureAction, Logger, Warning},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Ready,
    Inactive,
    Missing,
    Unavailable,
    Unsupported,
    Unregistered,
}

impl State {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Inactive => "inactive",
            Self::Missing => "missing",
            Self::Unavailable => "unavailable",
            Self::Unsupported => "unsupported",
            Self::Unregistered => "unregistered",
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct Finding {
    pub state: State,
    pub detail: &'static str,
    pub version: Option<String>,
}

impl Finding {
    fn new(state: State, detail: &'static str, version: Option<String>) -> Self {
        Self {
            state,
            detail,
            version,
        }
    }
}

pub fn core_dependencies() -> impl Iterator<Item = DriverDependency> {
    cfg!(target_os = "linux")
        .then(|| DriverDependency::new(LINUX_VIBESHINE_DRM, Requirement::Required))
        .into_iter()
}

pub fn name(id: &str) -> Option<&'static str> {
    (id == LINUX_VIBESHINE_DRM).then_some("Vibeshine VKMS")
}

/// A declaration may use the host's read-only Linux module probe by naming
/// the exact module. Paths and modprobe aliases are outside this catalog.
pub fn linux_module_name(id: &str) -> Option<&str> {
    let module = id.strip_prefix("linux.module.")?;
    (module.len() <= 64
        && module.starts_with(|ch: char| ch.is_ascii_alphanumeric())
        && module
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        && module != "vibeshine_drm")
        .then_some(module)
}

pub fn inspect(id: &str) -> Finding {
    let vkms = id == LINUX_VIBESHINE_DRM;
    let module = linux_module_name(id);
    if !vkms && module.is_none() {
        return Finding::new(
            State::Unregistered,
            "The host has no trusted probe or setup procedure for this driver.",
            None,
        );
    }
    #[cfg(target_os = "linux")]
    {
        linux::inspect(module)
    }
    #[cfg(not(target_os = "linux"))]
    Finding::new(State::Unsupported, "This driver runs only on Linux.", None)
}

/// Whether the configured plugin can start with the drivers this host verified.
/// Availability here applies to the plugin's operation.
pub fn dependencies_available(declarations: &[DriverDependency], logger: &Logger) -> bool {
    if !DriverDependency::valid_list(declarations) {
        let _ = logger.record_warning(
            Warning::new(
                "Invalid plugin driver dependencies",
                "The driver list contains an invalid or duplicate entry, or exceeds 32 entries",
                "The host will skip the plugin.",
            )
            .for_operation("driver.dependencies", FailureAction::FailOperation),
        );
        return false;
    }
    let mut available = true;
    for driver in declarations {
        let finding = inspect(&driver.id);
        if finding.state == State::Ready {
            continue;
        }
        let (requirement, outcome, action) = match driver.requirement {
            Requirement::Required => {
                available = false;
                (
                    "Required",
                    "The host will skip the plugin.",
                    FailureAction::FailOperation,
                )
            }
            Requirement::Optional => (
                "Optional",
                "The host can start the plugin with its fallback or affected feature disabled.",
                FailureAction::Degrade,
            ),
        };
        let _ = logger.record_warning(
            Warning::new(
                &format!("{requirement} driver {} is unavailable", driver.id),
                finding.detail,
                outcome,
            )
            .for_operation("driver.dependencies", action),
        );
    }
    available
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::logging::Diagnostic;

    #[test]
    fn unavailable_declarations_have_local_outcomes() {
        let (send, recorded) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            send.send(event.clone()).unwrap();
            Ok(())
        });
        for (requirement, expected, action) in [
            (Requirement::Optional, true, FailureAction::Degrade),
            (Requirement::Required, false, FailureAction::FailOperation),
        ] {
            let dependency = DriverDependency::new("linux.unregistered", requirement);
            assert_eq!(dependencies_available(&[dependency], &logger), expected);
            let Diagnostic::Warning(warning) = recorded.try_recv().unwrap() else {
                panic!("expected a structured warning");
            };
            assert_eq!(warning.action, action);
            assert!(warning.reason.contains("no trusted probe"));
            assert_eq!(warning.outcome.contains("will skip"), !expected);
        }
        let dependency = DriverDependency::new("../evil\ncommand", Requirement::Optional);
        assert!(!dependencies_available(&[dependency], &logger));
        let Diagnostic::Warning(warning) = recorded.try_recv().unwrap() else {
            panic!("expected a structured warning");
        };
        assert!(!warning.warning.contains("evil"));
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{Finding, State};
    use std::{
        fs,
        io::{self, ErrorKind},
        path::Path,
        process::{Command, Stdio},
    };

    const MODULE: &str = "vibeshine_drm";

    enum Installed {
        BuiltIn,
        Module(Option<String>),
        Missing,
    }

    pub(super) fn inspect(module: Option<&str>) -> Finding {
        inspect_at(Path::new("/sys"), module, installed)
    }

    fn inspect_at(
        sys: &Path,
        module_name: Option<&str>,
        check_installed: impl FnOnce(&str) -> io::Result<Installed>,
    ) -> Finding {
        if !sys.join("module").is_dir() {
            return Finding::new(
                State::Unavailable,
                "Linux module information is inaccessible.",
                None,
            );
        }
        let name = module_name.unwrap_or(MODULE);
        let module = sys.join("module").join(name);
        if module.is_dir() {
            let version = version(fs::read_to_string(module.join("version")).ok().as_deref());
            if module_name.is_some() {
                return Finding::new(
                    State::Ready,
                    "The requested kernel module is loaded.",
                    version,
                );
            }
            let pool = sys.join("kernel/config/vibeshine-drm/vibeshine/enabled");
            let ready = fs::read_to_string(pool).is_ok_and(|value| value.trim() == "1")
                && sys.join("devices/faux/vibeshine/drm").is_dir();
            return if ready {
                Finding::new(
                    State::Ready,
                    "The kernel module is loaded and the managed virtual display pool is enabled.",
                    version,
                )
            } else {
                Finding::new(
                    State::Inactive,
                    "The kernel module is loaded. The managed virtual display pool is unavailable.",
                    version,
                )
            };
        }
        match check_installed(name) {
            Ok(Installed::BuiltIn) if module_name.is_some() => Finding::new(
                State::Ready,
                "The requested module is built into the running kernel.",
                None,
            ),
            Ok(Installed::BuiltIn) => Finding::new(
                State::Inactive,
                "The driver is built into the running kernel. The managed virtual display pool is unavailable.",
                None,
            ),
            Ok(Installed::Module(version)) => Finding::new(
                State::Inactive,
                if module_name.is_some() {
                    "The module is installed for the running kernel and is inactive."
                } else {
                    "The driver is installed for the running kernel and needs the managed display service."
                },
                version,
            ),
            Ok(Installed::Missing) => Finding::new(
                State::Missing,
                if module_name.is_some() {
                    "The requested module is missing for the running kernel."
                } else {
                    "The Vibeshine VKMS module is missing for the running kernel."
                },
                None,
            ),
            Err(_) => Finding::new(
                State::Unavailable,
                "The host could not check the driver for the running kernel.",
                None,
            ),
        }
    }

    fn version(value: Option<&str>) -> Option<String> {
        let value = value?.trim();
        (!value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte)))
        .then(|| value.to_owned())
    }

    fn installed(module: &str) -> io::Result<Installed> {
        for program in ["/usr/sbin/modinfo", "/sbin/modinfo", "/usr/bin/modinfo"] {
            let result = Command::new(program)
                .arg(module)
                .env_clear()
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output();
            match result {
                Ok(output) if output.status.success() => {
                    let info = String::from_utf8_lossy(&output.stdout);
                    let field = |prefix| {
                        info.lines()
                            .find_map(|line| line.strip_prefix(prefix).map(str::trim))
                    };
                    return Ok(if field("name:") != Some(module) {
                        Installed::Missing
                    } else if field("filename:") == Some("(builtin)") {
                        Installed::BuiltIn
                    } else {
                        Installed::Module(version(field("version:")))
                    });
                }
                Ok(output) if output.status.code() == Some(1) => return Ok(Installed::Missing),
                Ok(_) => return Err(io::Error::other("modinfo failed")),
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(ErrorKind::NotFound, "modinfo unavailable"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn installed_driver_and_managed_pool_are_distinct() {
            let root =
                std::env::temp_dir().join(format!("vibeshine-drivers-{}", std::process::id()));
            struct Remove(std::path::PathBuf);
            impl Drop for Remove {
                fn drop(&mut self) {
                    let _ = fs::remove_dir_all(&self.0);
                }
            }
            fs::create_dir(&root).unwrap();
            let _cleanup = Remove(root.clone());
            fs::create_dir_all(root.join("module/vkms")).unwrap();
            assert_eq!(
                inspect_at(&root, None, |_| Ok(Installed::Missing)).state,
                State::Missing,
            );
            assert_eq!(
                inspect_at(&root, Some("vkms"), |_| panic!("module loaded")).state,
                State::Ready,
            );
            assert_eq!(
                inspect_at(&root, Some("another_module"), |name| {
                    assert_eq!(name, "another_module");
                    Ok(Installed::Missing)
                })
                .state,
                State::Missing,
            );
            assert_eq!(
                inspect_at(&root, Some("another_module"), |_| Ok(Installed::BuiltIn)).state,
                State::Ready,
            );
            assert_eq!(
                inspect_at(&root, None, |_| Ok(Installed::Module(Some("2.0".into())))),
                Finding::new(
                    State::Inactive,
                    "The driver is installed for the running kernel and needs the managed display service.",
                    Some("2.0".into()),
                )
            );
            let module = root.join("module").join(MODULE);
            fs::create_dir(&module).unwrap();
            fs::write(module.join("version"), "2.0-custom\n").unwrap();
            assert_eq!(
                inspect_at(&root, None, |_| panic!("module loaded")).state,
                State::Inactive
            );
            let pool = root.join("kernel/config/vibeshine-drm/vibeshine");
            fs::create_dir_all(&pool).unwrap();
            fs::write(pool.join("enabled"), b"1\n").unwrap();
            fs::create_dir_all(root.join("devices/faux/vibeshine/drm")).unwrap();
            let active = inspect_at(&root, None, |_| panic!("module loaded"));
            assert_eq!(active.state, State::Ready);
            assert_eq!(active.version.as_deref(), Some("2.0-custom"));
        }
    }
}
