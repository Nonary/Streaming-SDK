//! Trusted, locally configured application catalog and owned process lifecycle.
use crate::client::SessionControls;
use crate::frame_limiter;
use aws_lc_rs::digest;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use streaming_host_sdk::client::SessionAction;
use streaming_host_sdk::{frame_limiter::AutomaticPolicy, state::StateError};

mod launch_plan;
mod viewer;
pub(super) use viewer::Viewer;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
// The Unix shell, prep claims, launch cancellation and rollback are shared.
// Only group inspection and Linux-specific launcher integrations differ.
#[cfg(target_os = "macos")]
#[path = "library/linux.rs"]
mod unix;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "linux")]
pub(super) use linux::Provider;
#[cfg(target_os = "macos")]
pub(super) use unix::Provider;
#[cfg(windows)]
pub(crate) use windows::verify_desktop_user;
#[cfg(target_os = "windows")]
pub(super) use windows::{Provider, WindowsPlacement};

#[derive(Clone, Debug)]
pub(super) struct Prep {
    command: String,
    undo: String,
    resource: Option<String>,
}
impl Prep {
    fn parse(value: &Value) -> Result<Self, &'static str> {
        let resource = match value.get("resource") {
            None => None,
            Some(Value::String(s))
                if !s.is_empty()
                    && s.len() <= 128
                    && s.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c)) =>
            {
                Some(s.clone())
            }
            Some(_) => return Err("Invalid preparation resource identity"),
        };
        Ok(Self {
            command: value["do"].as_str().unwrap_or("").to_owned(),
            undo: value["undo"].as_str().unwrap_or("").to_owned(),
            resource,
        })
    }
    fn active(&self) -> bool {
        !self.command.trim().is_empty() || !self.undo.trim().is_empty()
    }
    fn keys(&self, owner: &str) -> BTreeSet<String> {
        let mut keys = BTreeSet::from([owner.to_owned()]);
        if let Some(resource) = &self.resource {
            let hash = digest::digest(&digest::SHA256, resource.as_bytes());
            keys.insert(format!(
                "moonlight.preparation.shared.{}",
                data_encoding::HEXLOWER.encode(hash.as_ref())
            ));
        }
        keys
    }
}

#[derive(Clone, Debug)]
pub(super) struct App {
    pub id: u32,
    pub uuid: String,
    pub order: usize,
    // Pin only the selected local entry, including prep and detached commands.
    // A catalog edit during sign-in must not substitute a new command.
    pub(super) sign_in_record: Option<std::sync::Arc<Value>>,
    pub compatibility: crate::client::policy::AppPolicy,
    pub client_values: streaming_host_sdk::settings::Values,
    pub hosted_viewer: bool,
    pub(super) launcher_grant: Option<super::local_session::LauncherGrant>,
    pub(super) launcher_device: Option<super::local_session::LauncherDevice>,
    #[cfg(any(windows, target_os = "linux"))]
    pub local_video: Option<std::sync::Arc<super::local::Source>>,
    pub preset: bool,
    pub monitor_overrides: Option<serde_json::Map<String, Value>>,
    pub environment: crate::client::actions::Environment,
    pub state_commands: Option<Vec<crate::client::actions::StateCommand>>,
    pub cover: crate::artwork::CoverReference,
    pub name: String,
    pub exclude_global: bool,
    command: String,
    pub(super) directory: Option<String>,
    prep: Vec<Prep>,
    detached: Vec<String>,
    external_launcher: bool,
    steam_id: Option<String>,
    lutris_id: Option<i64>,
    exit_timeout: u64,
    auto_detach: bool,
    wait_all: bool,
    frame_generation: AutomaticPolicy,
    pub(super) limiter_overrides: Option<serde_json::Map<String, Value>>,
    #[cfg(any(windows, target_os = "macos"))]
    pub(super) display: super::display_request::AppDisplay,
    unsupported_options: bool,
    output_requested: bool,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    display_output_requested: bool,
}

impl App {
    pub(super) fn sign_in_eligible(&self, pairing: &crate::Pairing) -> bool {
        !self.hosted_viewer
            && pairing.deferred_library()
            && self.id > 1
            && !self.preset
            && self.monitor_overrides.is_none()
            && self.visible_in_catalog(&pairing.protocol.buttons)
    }

    pub(super) fn visible_in_catalog(&self, controls: &SessionControls) -> bool {
        self.monitor_overrides.is_some() || !controls.reserved_title(&self.name)
    }

    fn environment_at(&self, status: &str) -> crate::client::actions::Environment {
        let mut env = self.environment.clone();
        crate::client::actions::set_status(&mut env, status);
        env
    }

    pub(super) fn entry(&self) -> streaming_host_sdk::client::Entry {
        streaming_host_sdk::client::Entry {
            id: self.id,
            uuid: self.uuid.clone(),
            name: self.name.clone(),
        }
    }

    pub(super) fn limiter_context(&self, fps: u32) -> AutomaticPolicy {
        AutomaticPolicy {
            virtual_display_active: cfg!(target_os = "linux"),
            stream_rate: frame_limiter::rate(f64::from(fps)),
            ..self.frame_generation
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn foreground_identity(&self) -> Option<(&'static str, String)> {
        if let Some(id) = &self.steam_id {
            return Some(("steam", id.clone()));
        }
        if let Some(id) = self.lutris_id {
            return Some(("lutris", id.to_string()));
        }
        let cmd = self.command.trim_start();
        let executable = match cmd.chars().next()? {
            quote @ ('"' | '\'') => cmd[1..].split_once(quote)?.0,
            _ => cmd.split_whitespace().next()?,
        };
        Some(("executable", executable.to_owned()))
    }

    pub(super) fn has_command(&self) -> bool {
        !self.command.trim().is_empty()
    }
}

/// Multiple catalog entries can point to the same externally managed title.
pub(super) fn resource(app: &App) -> streaming_host_sdk::lifecycle::ResourceReuse {
    if app.id == 1 {
        streaming_host_sdk::lifecycle::ResourceReuse::Independent
    } else {
        let key = if let Some(id) = &app.steam_id {
            format!("moonlight.application.steam.{id}")
        } else if let Some(id) = app.lutris_id {
            format!("moonlight.application.lutris.{id}")
        } else {
            format!("moonlight.application.{}", app.id)
        };
        streaming_host_sdk::lifecycle::ResourceReuse::AfterRelease(key)
    }
}

// A command without a declared resource can conflict with any other prep.
// Named commands share this gate and reserve their own resource exclusively.
const PREP_GATE: &str = "moonlight.preparation.in-flight";
const GLOBAL_PREP: &str = "moonlight.preparation.global";

// Console launches, PLAY and the Unix lifecycle fixtures all use the real
// process-wide preparation gate. A fixture can drop its session before the
// cleanup worker releases that gate. Observe release instead of sleeping.
#[cfg(all(test, unix))]
pub(crate) fn lock_test_preparation() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    wait_for_test_preparation_cleanup();
    guard
}

#[cfg(all(test, unix))]
pub(crate) fn wait_for_test_preparation_cleanup() {
    use std::time::{Duration, Instant};
    use streaming_host_sdk::{
        lifecycle::{ResourceReuse, ReuseBlocked},
        logging::Logger,
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let logger = Logger::new(|_| Ok(()));
    loop {
        match ResourceReuse::AfterRelease(PREP_GATE.into()).claim(&logger) {
            Ok(claim) => {
                claim.confirm_release();
                return;
            }
            Err(ReuseBlocked::Owned) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("preparation fixture failed to retire: {error}"),
        }
    }
}

fn local_prep(app: &App) -> String {
    format!("moonlight.preparation.application.{}", app.id)
}

pub(super) fn desktop() -> App {
    App {
        id: 1,
        uuid: String::new(),
        order: 0,
        sign_in_record: None,
        hosted_viewer: false,
        launcher_grant: None,
        launcher_device: None,
        #[cfg(any(windows, target_os = "linux"))]
        local_video: None,
        compatibility: Default::default(),
        client_values: Default::default(),
        preset: false,
        monitor_overrides: None,
        environment: Default::default(),
        state_commands: Some(Vec::new()),
        cover: crate::artwork::CoverReference::None,
        name: "Desktop".into(),
        exclude_global: false,
        command: String::new(),
        directory: None,
        prep: Vec::new(),
        detached: Vec::new(),
        external_launcher: false,
        steam_id: None,
        lutris_id: None,
        exit_timeout: 10,
        auto_detach: true,
        wait_all: true,
        frame_generation: AutomaticPolicy::default(),
        limiter_overrides: None,
        #[cfg(any(windows, target_os = "macos"))]
        display: Default::default(),
        unsupported_options: false,
        output_requested: false,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        display_output_requested: false,
    }
}

pub(super) fn catalog(pairing: &crate::Pairing) -> Result<Vec<App>, StateError> {
    let records = crate::catalog_store::CatalogStore::new(pairing.host.database.clone())
        .snapshot()?
        .value;
    let mut apps = available_apps(&records, &pairing.protocol.buttons);
    if let Some(viewer) = &pairing.extensions.viewer {
        viewer.append(pairing, &records, &mut apps);
    }
    Ok(apps)
}

pub(super) fn find_app(pairing: &crate::Pairing, id: u32) -> Result<Option<App>, StateError> {
    if pairing
        .extensions
        .viewer
        .as_ref()
        .is_some_and(|v| v.id() == id)
    {
        return Ok(catalog(pairing)?.into_iter().find(|a| a.id == id));
    }
    let store = crate::catalog_store::CatalogStore::new(pairing.host.database.clone());
    let mut records = store.for_moonlight_id(id)?;
    // UUIDs differing only by case can hash to different Moonlight IDs.
    // Selection must apply the same uniqueness check as the full catalog.
    if records.iter().any(|r| r["remote-monitor-profile"] == true) {
        records = store.snapshot()?.value;
    }
    let mut selected = available_apps(&records, &pairing.protocol.buttons)
        .into_iter()
        .find(|app| app.id == id);
    if let Some(app) = &mut selected
        && app.sign_in_eligible(pairing)
    {
        app.sign_in_record = records
            .into_iter()
            .find(|r| r["uuid"] == app.uuid)
            .map(std::sync::Arc::new);
    }
    Ok(selected)
}

fn available_apps(records: &[Value], controls: &SessionControls) -> Vec<App> {
    let apps = controls_catalog(records, controls);
    if apps.len() != records.len() {
        let logger = streaming_host_module_state::diagnostic_logger("moonlight-library");
        let _ = logger.log_warning("Some Library entries are unavailable to Moonlight", "Empty or invalid entries, entries requiring elevation, or entries with conflicting identifiers cannot be launched safely", "Those entries are omitted; the remaining applications and Desktop stay available");
    }
    apps
}
#[cfg(test)]
pub(super) fn catalog_records(records: &[Value]) -> Vec<App> {
    use streaming_host_sdk::client::Protocol;
    controls_catalog(
        records,
        &streaming_host_remote_sessions::RemoteSessions
            .manifest()
            .sessions
            .unwrap()
            .into(),
    )
}

fn controls_catalog(records: &[Value], controls: &SessionControls) -> Vec<App> {
    let mut apps = Vec::new();
    let mut counts = BTreeMap::<String, usize>::new();
    if records
        .iter()
        .any(|app| app["remote-monitor-profile"] == true)
    {
        for uuid in records.iter().filter_map(|r| r["uuid"].as_str()) {
            *counts.entry(uuid.to_ascii_lowercase()).or_default() += 1;
        }
    }
    for (order, r) in records.iter().enumerate() {
        let Some(uuid) = r["uuid"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(name) = r["name"].as_str().filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        // Legacy builtin records are represented by the plugin's fixed
        // identities, never by commands left in a migrated catalog.
        if controls.reserved_uuid(uuid) {
            continue;
        }
        // A marked v2 profile is never an executable app, even if it still
        // contains old command, elevation, prep or display-routing fields.
        if r["remote-monitor-profile"] == true {
            if !crate::catalog_store::valid_monitor_uuid(uuid, controls)
                || counts.get(&uuid.to_ascii_lowercase()) != Some(&1)
            {
                continue;
            }
            let mut app = desktop();
            app.id = crate::catalog_store::moonlight_app_id(uuid);
            app.name = name.into();
            app.uuid = uuid.into();
            app.exclude_global = true;
            app.order = order;
            if !controls
                .button(SessionAction::Monitor)
                .and_then(|b| b.cover_reference.as_ref())
                .is_some_and(|cover| r["image-path"] == *cover)
            {
                app.cover = crate::artwork::CoverReference::from_record(r);
            }
            app.monitor_overrides = Some(
                r["config-overrides"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
            apps.push(app);
            continue;
        }
        let command = match &r["cmd"] {
            Value::Null => String::new(),
            Value::String(s) => s.clone(),
            Value::Array(a) if a.iter().all(Value::is_string) => {
                a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(
                    if cfg!(target_os = "windows") {
                        " & "
                    } else {
                        "\n"
                    },
                )
            }
            _ => continue,
        };
        if r["elevated"] == true {
            continue;
        }
        let mut prep = Vec::new();
        if let Some(commands) = r["prep-cmd"].as_array() {
            let mut valid = true;
            for p in commands {
                if p["elevated"] == true {
                    valid = false;
                    break;
                }
                match Prep::parse(p) {
                    Ok(command) => prep.push(command),
                    Err(_) => {
                        valid = false;
                        break;
                    }
                }
            }
            if !valid {
                continue;
            }
        }
        let detached: Vec<String> = r["detached"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let preset =
            command.trim().is_empty() && !prep.iter().any(Prep::active) && detached.is_empty();
        let compatibility = crate::client::policy::AppPolicy::from_record(r);
        if preset && !compatibility.desktop_profile(r) {
            continue;
        }
        let id = crate::catalog_store::moonlight_app_id(uuid);
        if id <= 1 {
            continue;
        }
        let external_launcher = r["steam-id"]
            .as_str()
            .is_some_and(|id| !id.trim().is_empty())
            || r["lutris-id"]
                .as_str()
                .is_some_and(|id| !id.trim().is_empty())
            || command.trim_start().starts_with("steam ")
            || command.trim_start().starts_with("lutris ");
        let mode = r["frame-generation-mode"]
            .as_str()
            .filter(|mode| !mode.is_empty());
        let legacy_lossless = r["lossless-scaling-framegen"] == true;
        let selected = mode.or_else(|| r["frame-generation-provider"].as_str());
        let lossless = match selected {
            Some("lossless-scaling") => mode.is_some() || legacy_lossless,
            None => legacy_lossless,
            _ => false,
        };
        let frame_generation = AutomaticPolicy {
            frame_generation_active: lossless
                || matches!(selected, Some("game-provided" | "nvidia-smooth-motion")),
            lossless_scaling_limit: if lossless {
                r["lossless-scaling-target-fps"]
                    .as_f64()
                    .and_then(frame_limiter::rate)
            } else {
                None
            },
            ..Default::default()
        };
        let overrides = r["config-overrides"].as_object();
        apps.push(App {
            id,
            uuid: uuid.to_owned(),
            order,
            compatibility,
            sign_in_record: None,
            hosted_viewer: false,
            launcher_grant: None,
            launcher_device: None,
            #[cfg(any(windows, target_os = "linux"))]
            local_video: None,
            client_values: r
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(key, _)| key.starts_with("plugins."))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            preset,
            monitor_overrides: None,
            environment: Default::default(),
            state_commands: r
                .get("state-cmd")
                .map_or_else(|| Some(Vec::new()), crate::client::actions::state_commands),
            cover: crate::artwork::CoverReference::from_record(r),
            name: name.to_owned(),
            exclude_global: r["exclude-global-prep-cmd"] == true,
            command,
            directory: r["working-dir"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            prep,
            detached,
            external_launcher,
            steam_id: r["steam-id"]
                .as_str()
                .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                .map(str::to_owned),
            lutris_id: r["lutris-id"]
                .as_str()
                .and_then(|id| id.parse::<i64>().ok())
                .filter(|id| *id > 0),
            exit_timeout: r["exit-timeout"].as_u64().unwrap_or(10).min(3600),
            auto_detach: r["auto-detach"].as_bool().unwrap_or(true),
            wait_all: r["wait-all"].as_bool().unwrap_or(true),
            output_requested: r["output"].as_str().is_some_and(|s| !s.trim().is_empty()),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            display_output_requested: cfg!(target_os = "linux")
                && r["display-output"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty()),
            frame_generation,
            limiter_overrides: overrides.cloned(),
            #[cfg(any(windows, target_os = "macos"))]
            display: super::display_request::AppDisplay::from_record(r, overrides),
            unsupported_options: overrides.is_some_and(|values| {
                values.keys().any(|key| {
                    if super::hdr_request::application_option(key)
                        || cfg!(target_os = "macos")
                            && matches!(key.as_str(), "output_name" | "virtual_display_mode")
                    {
                        return false;
                    }
                    !frame_limiter::is_application_option(key)
                })
            }) || [
                "gen1-framegen-fix",
                "gen2-framegen-fix",
                "frame-gen-limiter-fix",
                "lossless-scaling-enabled",
                "lossless-scaling-framegen",
            ]
            .iter()
            .any(|key| r[key] == true)
                || [
                    "virtual-display-mode",
                    "virtual-display-layout",
                    "frame-generation-provider",
                    "frame-generation-mode",
                ]
                .iter()
                .any(|key| {
                    r[key]
                        .as_str()
                        .is_some_and(|v| !v.is_empty() && v != "default" && v != "none")
                }),
        });
    }
    let mut ids = BTreeSet::new();
    let mut duplicates = BTreeSet::new();
    for app in &apps {
        if !ids.insert(app.id) {
            duplicates.insert(app.id);
        }
    }
    apps.retain(|app| !duplicates.contains(&app.id));
    apps.sort_by_key(|app| app.id);
    apps
}
pub(super) fn xml(apps: &[App], hdr_supported: bool) -> String {
    let hdr = u8::from(hdr_supported);
    let mut output = format!(
        "<App><AppTitle>Desktop</AppTitle><ID>1</ID><IsHdrSupported>{hdr}</IsHdrSupported></App>",
    );
    for app in apps {
        let name: String = app
            .name
            .chars()
            .filter_map(|c| match c {
                '&' => Some("&amp;".to_string()),
                '<' => Some("&lt;".to_string()),
                '>' => Some("&gt;".to_string()),
                '\"' => Some("&quot;".to_string()),
                '\'' => Some("&apos;".to_string()),
                c if c == '\n'
                    || c == '\r'
                    || c == '\t'
                    || (c >= ' ' && c != '\u{fffe}' && c != '\u{ffff}') =>
                {
                    Some(c.to_string())
                }
                _ => None,
            })
            .collect();
        let profile = if app.monitor_overrides.is_some() {
            // Marked profiles have already passed literal UUID validation.
            format!("<UUID>{}</UUID>", app.uuid)
        } else {
            String::new()
        };
        output.push_str(&format!(
            "<App><AppTitle>{name}</AppTitle>{profile}<ID>{}</ID><IsHdrSupported>{hdr}</IsHdrSupported></App>",
            app.id
        ));
    }
    output
}
pub(super) fn launch_prep(
    settings: &crate::config::Settings,
    app: Option<&App>,
) -> Result<Vec<Prep>, super::Failure> {
    if app.is_some_and(|app| app.exclude_global) {
        return Ok(Vec::new());
    }
    global_prep(settings.options.get("global_prep_cmd")).map_err(|cause| {
        super::Failure::StreamPrerequisite {
            route: "Required global application preparation",
            cause,
            source: std::io::Error::other(cause).into(),
        }
    })
}

pub(super) fn global_prep(value: Option<&Value>) -> Result<Vec<Prep>, &'static str> {
    let Some(commands) = value.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    if commands.iter().any(|x| x["elevated"] == true) {
        return Err("Elevated global preparation commands are unsupported");
    }
    commands.iter().map(Prep::parse).collect()
}
