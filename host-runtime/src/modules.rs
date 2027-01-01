//! Application-owned inventory. No repository can introduce a new module.
extern crate streaming_abi as _;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use streaming_sdk::{Endpoint, catalog};
use streaming_updates::Module;

type Result<T> = std::result::Result<T, streaming_host_core::Error>;

// The service and CLI use the same account's state directory, independent
// of the database path or current working directory. The JSON is compiled
// into the host. Only the SDK's adjacent .installed store lives on disk.
pub(super) fn register_channels(app: &super::Application) -> Result<()> {
    use std::env;

    let Some(source) = app.channels else {
        return Ok(());
    };
    if env::var_os("STREAMING_MODULES").is_some() {
        return Ok(());
    }
    let absolute = |name| {
        env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    #[cfg(windows)]
    let root = absolute("LOCALAPPDATA").map(|p| p.join(app.state_folder));
    #[cfg(target_os = "macos")]
    let root =
        absolute("HOME").map(|p| p.join("Library/Application Support").join(app.state_folder));
    #[cfg(not(any(windows, target_os = "macos")))]
    let root = absolute("XDG_STATE_HOME")
        .or_else(|| absolute("HOME").map(|p| p.join(".local/state")))
        .map(|p| p.join(app.state_folder));
    let root = root.ok_or("missing per-account state directory")?;
    let channels: Value = serde_json::from_str(source)?;
    let mut updates = Endpoint::open("updates", b"{}")?;
    let path = root.join("module-channels.json");
    let path = path.to_str().ok_or("invalid module channel path")?;
    updates.call_json::<bool>(
        "register_channels",
        &json!({"path": path, "channels": channels}),
    )?;
    Ok(())
}

/// Resolve the operator's pinned distribution. The original executable owns
/// process startup and keeps running when there is no selected release.
pub(super) fn installed_bundle(config: &Path) -> Result<Option<PathBuf>> {
    let path = std::path::absolute(config)?;
    let path = path
        .to_str()
        .ok_or("expected a UTF-8 bundle configuration path")?;
    let options = serde_json::to_vec(&json!({"bundle":{"config":path}}))?;
    let mut packages = Endpoint::open(catalog::DOMAIN_PACKAGES, &options)?;
    packages.call_json_empty::<Value>(catalog::METHOD_PACKAGES_UPDATE_BUNDLE)?;
    Ok(packages.call_json_empty(catalog::METHOD_PACKAGES_UPDATE_INSTALLED_BUNDLE)?)
}

fn inventory() -> Vec<Module<'static>> {
    inventory_for(streaming_host_core::has_verified_host_data())
}

fn inventory_for(verified: bool) -> Vec<Module<'static>> {
    let mut modules: Vec<Module<'static>> = vec![
        #[cfg(any(windows, target_os = "linux"))]
        streaming_host_device_output::POINTER,
        #[cfg(windows)]
        streaming_host_device_output::VHF,
        #[cfg(windows)]
        streaming_host_device_output::DESKTOP,
        #[cfg(all(windows, target_arch = "x86_64"))]
        streaming_host_windows_capture::MODULE,
        #[cfg(all(windows, feature = "multiuser"))]
        streaming_host_seat_helpers::MODULE,
        #[cfg(all(target_os = "linux", target_arch = "x86_64", feature = "multiuser"))]
        streaming_host_linux_seat::MODULE,
    ];
    // A verified console can only be replaced by the distribution. This
    // also applies to custom sources supplied outside the built-in channels.
    if !verified {
        modules.insert(0, streaming_host_web_console::MODULE);
    }
    // The distribution bootstrap handles the combined libraries, including
    // their rollback path. Do not expose a second contract under the same ID.
    if std::env::var_os("STREAMING_MODULAR_HOST").is_none() {
        modules.push(streaming_host_input::HOST);
        if let Some(encoder) = streaming_host_core::encoder_module() {
            modules.push(encoder);
        }
    }
    modules
}

#[test]
fn only_a_linked_host_accepts_a_separate_console_update() {
    let has_console = |verified| {
        inventory_for(verified)
            .iter()
            .any(|m| m.id == streaming_host_web_console::MODULE.id)
    };
    assert!(has_console(false));
    assert!(!has_console(true));
}

#[test]
fn embedded_abi_exposes_only_host_services() {
    let mut bridge = Endpoint::open("bridge", b"{}").unwrap();
    let domains: Vec<String> = bridge.call_json_empty("domains").unwrap();
    let linked = |name| domains.iter().any(|domain| domain == name);
    assert!(linked("capture") && linked("network") && linked("packages"));
    assert!(!linked("client") && !linked("viewer") && !linked("players"));
    let table = String::from_utf8(bridge.call("catalog", b"managers").unwrap()).unwrap();
    assert!(table.lines().any(|row| row.starts_with("@share.manager\t")));
    assert!(!table.lines().any(|row| row.starts_with("@share.viewer\t")));
    assert!(
        inventory()
            .iter()
            .all(|module| module.id.starts_with("host."))
    );
}

// Only the host chooses module contracts and validators. The C runtime verifies
// each signed payload before dispatching its application-specific check.
fn endpoint(modules: &[Module<'static>]) -> Result<Endpoint> {
    let descriptors: Vec<_> = modules
        .iter()
        .map(|module| {
            json!({
                "id": module.id,
                "contract": module.contract,
                "bundled": module.bundled,
                "target": module.target,
                "limit": module.limit,
                "validate": "peer"
            })
        })
        .collect();
    let config = serde_json::to_vec(&json!({"modules":descriptors}))?;
    let validators: Vec<_> = modules.iter().map(|m| (m.id, m.validate)).collect();
    Ok(Endpoint::open_with(
        "updates",
        &config,
        move |method, bytes| {
            if let Some(id) = method.strip_prefix("updates.validate.")
                && let Some((_, validator)) = validators.iter().find(|(name, _)| *name == id)
                && validator(bytes).is_ok()
            {
                return Ok(b"true".to_vec());
            }
            Err(streaming_sdk::Error::new(
                streaming_sdk::sys::STREAMING_FAILED as i32,
                "host module validation failed",
            ))
        },
    )?)
}

pub(super) fn updater(action: &str, argument: Option<&str>) -> Result<Value> {
    let modules = inventory();
    #[cfg(all(windows, feature = "multiuser"))]
    let modules: Vec<_> = modules
        .into_iter()
        .filter_map(|module| {
            if module.id != streaming_host_seat_helpers::MODULE.id {
                return Some(module);
            }
            // The privileged seat package needs the machine pin and a staging
            // validator. An ineligible seat must not block the other modules.
            streaming_host_seat_helpers::updater_module(action).ok()
        })
        .collect();
    Ok(endpoint(&modules)?.call_json(
        "run",
        &json!({"app": "host", "action": action, "argument": argument}),
    )?)
}

pub(super) fn run_updates(
    provider: Option<super::DistributionUpdates>,
    action: &str,
    argument: Option<&str>,
) -> Result<Value> {
    match provider {
        Some(run) => run(updater, action, argument),
        None => updater(action, argument),
    }
}

#[test]
fn distribution_updates_are_opt_in() {
    let provider =
        |_: super::ModuleUpdates, action: &str, id: Option<&str>| Ok(json!([action, id]));
    assert_eq!(
        run_updates(Some(provider), "check", Some("example")).unwrap(),
        json!(["check", "example"])
    );
    assert!(run_updates(None, "unknown", None).is_err());
}

pub(super) fn command(args: &[String], provider: Option<super::DistributionUpdates>) -> Result<()> {
    if let [verb, action, rest @ ..] = args
        && verb == "updater"
        && rest.len() <= 1
    {
        let report = run_updates(provider, action, rest.first().map(String::as_str))?;
        println!("{report}");
        return Ok(());
    }
    let modules = inventory();
    match args {
        [action] if action == "list" => {
            let mut updates = endpoint(&modules)?;
            for module in modules {
                updates.call_json::<()>("describe", &module.id)?;
            }
            Ok(())
        }
        [action, id] => {
            let module = modules
                .into_iter()
                .find(|m| m.id == id)
                .ok_or("unknown host module")?;
            #[cfg(all(windows, feature = "multiuser"))]
            let module = if module.id == streaming_host_seat_helpers::MODULE.id {
                // Preserve the machine pin and staging gate on individual CLI commands.
                streaming_host_seat_helpers::updater_module(action)?
            } else {
                module
            };
            endpoint(&[module])?.call_json::<()>("command", &json!({"id": id, "action": action}))?;
            Ok(())
        }
        _ => Err("usage: modules list | modules status|check|update|rollback ID | modules updater status|check|update|rollback|policy|tick [ID_OR_MODE] | modules updater channel stable|pre-release".into()),
    }
}

/// Prepared off the listener thread. A key release must use the same mapping
/// as its press. The native encoder has process-global cached C entry points.
#[derive(Default)]
pub(super) struct Activation {
    keys: Option<streaming_host_input::Mapping>,
    #[cfg(all(windows, feature = "multiuser"))]
    seats: Option<Option<streaming_host_seat_helpers::Selection>>,
    observed: std::collections::BTreeMap<String, (String, String)>,
    pub(super) restart: bool,
}

impl Activation {
    pub(super) fn prepare(&mut self, report: &mut Value) {
        let channel = report["channel"].as_str().unwrap_or_default().to_owned();
        for row in report["modules"].as_array_mut().into_iter().flatten() {
            let (Some(id), Some(version)) = (row["id"].as_str(), row["selected"].as_str()) else {
                continue;
            };
            if !row["error"].is_null() {
                continue;
            }
            if streaming_host_core::encoder_module().is_some_and(|m| m.id == id) {
                self.restart = streaming_host_core::pinned_encoder().is_some_and(|p| p != version);
                continue;
            }
            // Also notice an external CLI update, channel change or rollback.
            let selection = (channel.clone(), version.to_owned());
            if self.observed.get(id) == Some(&selection) && row["changed"] != true {
                continue;
            }
            let key = id.to_owned();
            match row["id"].as_str() {
                Some(id) if id == streaming_host_input::HOST.id => {
                    self.keys = streaming_host_input::Mapping::selected().ok();
                    if self.keys.is_none() {
                        row["error"] =
                            json!("Keyboard mapping unavailable. Keeping the current mapping.");
                    }
                }
                #[cfg(all(windows, feature = "multiuser"))]
                Some(id) if id == streaming_host_seat_helpers::MODULE.id => {
                    self.seats = streaming_host_seat_helpers::selected().ok();
                    if self.seats.is_none() {
                        row["error"] =
                            json!("Seat helpers unavailable. Keeping the current helpers.");
                    }
                }
                _ => continue,
            }
            if row["error"].is_null() {
                self.observed.insert(key, selection);
            } else {
                self.observed.remove(&key);
            }
        }
    }

    pub(super) fn publish(&mut self) {
        if let Some(keys) = self.keys.take() {
            keys.activate();
        }
        #[cfg(all(windows, feature = "multiuser"))]
        if let Some(seats) = self.seats.take() {
            streaming_host_multiuser::activate_seat_release(seats);
        }
    }
}
