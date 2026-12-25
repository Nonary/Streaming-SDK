//! Run one operation in-process. Only the launcher adapter enables progress on stdout.
//! Never forward repository text, paths or library errors as operation messages.
use super::{
    manifest::{Config, Manifest, effective_config, valid_id},
    packaged,
    repository::{self, Source},
    settings,
    store::{self, State},
};
use crate::{Manager, Result};
use serde::Serialize;
use serde_json::json;
use std::{
    cell::Cell,
    fmt,
    io::{self, Write},
};

/// Errors at admission / persistence boundaries. UI codes are stable even if
/// the underlying transport, verifier, or storage implementation changes.
macro_rules! problems {
    ($($variant:ident => ($code:literal, $message:literal)),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum Problem { $($variant),+ }
        impl Problem {
            pub fn code(self) -> &'static str { match self { $(Self::$variant => $code),+ } }
            pub fn message(self) -> &'static str { match self { $(Self::$variant => $message),+ } }
        }
    }
}
problems! {
    InvalidRequest => ("invalid_request", "That plugin action is not available. Reopen the plugin manager and try again."),
    BadAddress => ("bad_address", "Enter a secure HTTPS repository address without a password, query, or fragment."),
    Offline => ("offline", "The repository could not be reached. Check the address and your connection, then try again."),
    BadCatalog => ("bad_catalog", "The repository index could not be read. Check with the publisher for a supported index."),
    BadSignature => ("bad_signature", "This plugin or repository could not be verified. Your library has not changed. Check with the publisher before trying again."),
    KeyChanged => ("key_changed", "The signing key does not match the expected publisher. Confirm the fingerprint independently before continuing."),
    StaleCatalog => ("stale_catalog", "The repository returned an older or inconsistent index. The trusted copy was kept."),
    Limit => ("limit", "This request exceeds the plugin manager’s size or item limit. Use a smaller repository or selection."),
    Busy => ("busy", "Another change is in progress. Refresh the plugin list and try again."),
    Storage => ("storage", "Plugin data could not be opened or saved. Check your storage and permissions, then try again."),
    CorruptState => ("corrupt_state", "The saved plugin library could not be validated. Restore a trusted backup before continuing."),
    InvalidPackage => ("invalid_package", "This package could not be used as listed. No plugin was installed or replaced. Check with the publisher for a corrected package."),
    DamagedPackage => ("damaged_package", "This installed package could not be verified. Remove it and reinstall it from a trusted repository."),
    UnknownRepo => ("unknown_repo", "That repository is not in your library. Refresh the list or add it first."),
    AlreadyTrusted => ("already_trusted", "This repository is already in your library. Use Refresh to check for changes."),
    BuiltIn => ("built_in", "The built-in collection is part of this client and cannot be removed or replaced."),
    NotInstalled => ("not_installed", "This plugin is no longer installed. Refresh the plugin list."),
    NotAvailable => ("not_available", "This plugin or its package is no longer available from the repository. Refresh its index."),
    AlreadyInstalled => ("already_installed", "This plugin is already installed. Use Update to get a newer version."),
    SourceConflict => ("source_conflict", "A plugin with this ID is installed from a different repository. It has not been replaced."),
    Incompatible => ("incompatible", "This plugin is not compatible with this client or platform. Check its requirements."),
    Dependency => ("dependency", "A required plugin is missing or disabled. Enable the listed requirements first."),
    Conflict => ("conflict", "This choice conflicts with another enabled plugin. Review the requirements and disable the conflicting plugin first."),
    InUse => ("in_use", "Other plugins still need this item. Review installed plugins and remove or disable dependents first."),
    RepoInUse => ("repo_in_use", "This repository still has installed plugins. Uninstall them before removing their repository."),
    NoUpdate => ("no_update", "There is no newer version in the trusted index. Your installed version was kept."),
    StaleSettings => ("stale_settings", "These settings changed in another window or package. Reload the plugin list and try again."),
    BadConfig => ("bad_config", "These settings are not supported by this plugin. Check the allowed values and try again."),
    Failed => ("failed", "The plugin action could not be completed. Refresh the plugin list and try again."),
}
impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}
impl std::error::Error for Problem {}

type Report = Box<dyn std::error::Error + Send + Sync>;
fn classify(error: &Report) -> Problem {
    if let Some(problem) = error.downcast_ref::<Problem>() {
        return *problem;
    }
    // No substring matching or untrusted text in the primary message.
    if error.is::<io::Error>() {
        return Problem::Storage;
    }
    Problem::Failed
}

// Exactly one compact terminal line (limit includes LF), plus at most 32 small
// progress records. Refuse an oversized snapshot BEFORE persisting its mutation.
const LINE_LIMIT: usize = 4 * 1024 * 1024;
struct Line(Vec<u8>);
impl Write for Line {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > LINE_LIMIT - 1 - self.0.len() {
            return Err(io::Error::other("response size limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn line(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut line = Line(Vec::new());
    serde_json::to_writer(&mut line, value).map_err(|_| Problem::Limit)?;
    line.0.push(b'\n');
    Ok(line.0)
}
thread_local! { static EVENTS_LEFT: Cell<u8> = const {Cell::new(0)}; }
pub fn progress(phase: &str, percent: i32) {
    if !matches!(
        phase,
        "downloading" | "verifying" | "installing" | "synchronizing" | "saving"
    ) {
        return;
    }
    EVENTS_LEFT.with(|left| {
        if left.get() == 0 {
            return;
        } // no stdout from store/runtime outside manage
        left.set(left.get() - 1);
        let event = if percent < 0 {
            json!({"phase":phase})
        } else {
            json!({"phase":phase,"percent":percent.min(100)})
        };
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{event}").and_then(|()| out.flush());
    });
}

enum Command<'a> {
    State,
    Preview(&'a str),
    Trust(&'a str, &'a str),
    Refresh(&'a str),
    RemoveRepo(&'a str),
    Install(&'a str, &'a str),
    Update(&'a str),
    Enable(&'a str, bool),
    Configure(&'a str, Config),
    SaveSettings(&'a str, &'a str, Config),
    Choose(&'a str, &'a str),
    Uninstall(&'a str),
}
fn address(text: &str) -> Result<&str> {
    if text.is_empty() || text.len() > 2048 || text.chars().any(char::is_control) {
        return Err(Problem::BadAddress.into());
    }
    Ok(text)
}
fn id(text: &str) -> Result<&str> {
    if !valid_id(text) {
        return Err(Problem::InvalidRequest.into());
    }
    Ok(text)
}
fn parse_config(text: &str) -> Result<Config> {
    // A duplicate setting name is ambiguous. Never silently let the last one win.
    struct Unique;
    impl<'de> serde::de::Visitor<'de> for Unique {
        type Value = Config;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("settings object")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Config, A::Error> {
            let mut cfg = Config::new();
            while let Some((key, value)) = map.next_entry()? {
                if cfg.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate setting"));
                }
            }
            Ok(cfg)
        }
    }
    let mut d = serde_json::Deserializer::from_str(text);
    let cfg =
        serde::de::Deserializer::deserialize_map(&mut d, Unique).map_err(|_| Problem::BadConfig)?;
    d.end().map_err(|_| Problem::BadConfig)?;
    Ok(cfg)
}
fn parse<'a>(args: &[&'a str]) -> Result<Command<'a>> {
    use Command::*;
    Ok(match args {
        ["state"] => State,
        ["preview", a] => Preview(address(a)?),
        ["trust", a, fp] => {
            if fp.len() != 64
                || !fp
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(Problem::KeyChanged.into());
            }
            Trust(address(a)?, fp)
        }
        ["refresh", a] => Refresh(address(a)?),
        ["remove-repo", a] => RemoveRepo(address(a)?),
        ["install", a, i] => Install(address(a)?, id(i)?),
        ["update", i] => Update(id(i)?),
        ["enable", i] => Enable(id(i)?, true),
        ["disable", i] => Enable(id(i)?, false),
        ["configure", i, text] => {
            if text.len() > 16 * 1024 {
                return Err(Problem::Limit.into());
            }
            Configure(id(i)?, parse_config(text)?)
        }
        ["save-settings", owner, revision, text] => {
            if text.len() > 16 * 1024 {
                return Err(Problem::Limit.into());
            }
            if !(valid_id(owner) || packaged::valid_core_id(owner))
                || revision.len() != 64
                || !revision
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(Problem::InvalidRequest.into());
            }
            SaveSettings(owner, revision, parse_config(text)?)
        }
        ["choose", claim, pick] => {
            if !super::manifest::text(claim, 256, false) || !packaged::valid_core_id(pick) {
                return Err(Problem::InvalidRequest.into());
            }
            Choose(claim, pick)
        }
        ["uninstall", i] => Uninstall(id(i)?),
        _ => return Err(Problem::InvalidRequest.into()),
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryRow<'a> {
    address: &'a str,
    name: &'a str,
    description: &'a str,
    fingerprint: &'a str,
    official: bool,
    status: &'static str,
    serial: u64,
    plugin_count: usize,
}
fn repository_row(source: &Source, preview: bool) -> RepositoryRow<'_> {
    let official = source.address == repository::OFFICIAL;
    RepositoryRow {
        address: &source.address,
        name: &source.catalog.name,
        description: &source.catalog.description,
        fingerprint: &source.fingerprint,
        official,
        status: if official {
            "Built in"
        } else if preview {
            "Not trusted"
        } else {
            "Trusted"
        },
        serial: source.catalog.serial,
        plugin_count: source.catalog.plugins.len(),
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginRow<'a> {
    #[serde(flatten)]
    manifest: &'a Manifest,
    repo: &'a str,
    repo_name: &'a str,
    enabled: bool,
    compatible: bool,
    installable: bool,
    configurable: bool,
    conflicting_preference: &'static str,
    reason_code: &'static str,
    reason: String,
    status: &'static str,
    package_status: &'static str,
    update_available: bool,
    latest_version: &'a str,
    update_compatible: bool,
    update_reason: String,
    config: Config,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<String>,
}
#[derive(Serialize)]
struct Snapshot<'a> {
    installed: Vec<PluginRow<'a>>,
    available: Vec<PluginRow<'a>>,
    repositories: Vec<RepositoryRow<'a>>,
    providers: Vec<&'a super::Descriptor<String>>,
    /// Plugins that want the same thing. Answer with `choose`.
    choices: Vec<super::claims::Choice>,
    settings: settings::Catalog<'a>,
}
fn newer(candidate: &str, installed: &str) -> bool {
    matches!((semver::Version::parse(candidate),semver::Version::parse(installed)),
        (Ok(c),Ok(i)) if c.cmp_precedence(&i).is_gt())
}
fn snapshot<'a>(
    s: &'a State,
    providers: &'a [packaged::Provider],
    prefs: &store::CoreSettings,
    picks: &packaged::Picks,
) -> Result<Snapshot<'a>> {
    let mut pages = Vec::new();
    for provider in providers.iter().filter(|p| !p.settings.is_empty()) {
        pages.push(provider.page(prefs)?);
    }
    let mut installed = Vec::new();
    let mut available = Vec::new();
    let mut repositories = Vec::new();
    let empty = Config::new();
    for (key, item) in &s.installed {
        let m = &item.manifest;
        let source = s
            .repositories
            .get(&item.repo)
            .ok_or(Problem::CorruptState)?;
        let latest = source
            .catalog
            .plugins
            .iter()
            .find(|candidate| candidate.id == *key && newer(&candidate.version, &m.version));
        let verified = s.verify_installed(key).is_ok();
        let config_valid = m.validate_config(&item.config).is_ok();
        let (reason_code, reason) = if !verified {
            (
                Problem::DamagedPackage.code(),
                Problem::DamagedPackage.to_string(),
            )
        } else if let Some(issue) = s.issue_detail(m) {
            (issue.code, issue.message)
        } else if !config_valid {
            (Problem::BadConfig.code(), Problem::BadConfig.to_string())
        } else {
            ("", String::new())
        };
        let compatible = reason_code.is_empty();
        let update_reason = latest
            .and_then(|candidate| {
                if !verified {
                    return Some(Problem::DamagedPackage.to_string());
                }
                let issue = if item.enabled {
                    s.issue_detail(candidate)
                } else {
                    s.platform_detail(candidate)
                };
                issue.map(|i| i.message).or_else(|| {
                    candidate
                        .validate_config(&item.config)
                        .err()
                        .map(|_| Problem::BadConfig.to_string())
                })
            })
            .unwrap_or_default();
        let config = effective_config(m, if config_valid { &item.config } else { &empty });
        let revision = (verified && config_valid)
            .then(|| super::revision::revision(item, &config))
            .transpose()?;
        let configurable = verified && !m.settings.is_empty() && s.platform_detail(m).is_none();
        if configurable {
            pages.push(settings::Page::managed(item)?);
        }
        installed.push(PluginRow {
            manifest: m,
            repo: &source.address,
            repo_name: &source.catalog.name,
            enabled: item.enabled,
            installable: false,
            conflicting_preference: m.conflicting_preference(),
            configurable,
            compatible,
            reason_code,
            reason,
            status: if !verified || !config_valid || (item.enabled && !compatible) {
                "Needs attention"
            } else if !compatible {
                "Incompatible"
            } else if latest.is_some() {
                "Update available"
            } else if item.enabled {
                "Enabled"
            } else {
                "Disabled"
            },
            package_status: if verified { "verified" } else { "damaged" },
            update_available: latest.is_some(),
            latest_version: latest.map_or(m.version.as_str(), |c| c.version.as_str()),
            update_compatible: latest.is_some() && update_reason.is_empty(),
            update_reason,
            config,
            revision,
        });
    }
    for source in s.repositories.values() {
        repositories.push(repository_row(source, false));
        for m in &source.catalog.plugins {
            if s.installed.contains_key(&m.id) {
                continue;
            }
            let issue = s.issue_detail(m);
            let compatible = issue.is_none();
            let (reason_code, reason) = issue
                .map(|i| (i.code, i.message))
                .unwrap_or(("", String::new()));
            available.push(PluginRow {
                revision: None,
                manifest: m,
                repo: &source.address,
                repo_name: &source.catalog.name,
                enabled: false,
                installable: s.platform_detail(m).is_none(),
                configurable: false,
                conflicting_preference: m.conflicting_preference(),
                compatible,
                reason_code,
                reason,
                status: if compatible {
                    "Available"
                } else {
                    "Incompatible"
                },
                package_status: "not_installed",
                update_available: false,
                latest_version: &m.version,
                update_compatible: false,
                update_reason: String::new(),
                config: effective_config(m, &empty),
            });
        }
    }
    Ok(Snapshot {
        installed,
        available,
        repositories,
        providers: providers.iter().map(|p| &p.descriptor).collect(),
        choices: packaged::choices(providers, prefs, picks),
        settings: settings::Catalog {
            contract: settings::CONTRACT,
            pages,
        },
    })
}

#[derive(Serialize)]
struct StateReply<'a> {
    ok: bool,
    code: &'static str,
    message: &'static str,
    state: Snapshot<'a>,
}
fn state_reply(manager: &Manager, state: &State, message: &'static str) -> Result<Vec<u8>> {
    reply_with(
        state,
        message,
        &packaged::inventory(manager),
        &store::read_core(manager)?,
        &store::read_picks(manager)?,
    )
}

fn reply_with(
    state: &State,
    message: &'static str,
    providers: &[packaged::Provider],
    prefs: &store::CoreSettings,
    picks: &packaged::Picks,
) -> Result<Vec<u8>> {
    line(&StateReply {
        ok: true,
        code: "ok",
        message,
        state: snapshot(state, providers, prefs, picks)?,
    })
}
fn mutate(
    manager: &Manager,
    message: &'static str,
    f: impl FnOnce(&mut State) -> Result<()>,
) -> Result<Vec<u8>> {
    store::change(manager, |state| {
        f(state)?;
        state_reply(manager, state, message)
    })
}
fn execute(manager: &Manager, command: Command) -> Result<Vec<u8>> {
    match command {
        Command::State => state_reply(manager, &store::read(manager)?, "Plugin library loaded."),
        Command::Preview(a) => {
            progress("synchronizing", -1);
            let source = repository::preview(a)?;
            line(
                &json!({"ok":true,"code":"ok","message":"Review the publisher fingerprint before adding this repository.","preview":repository_row(&source,true)}),
            )
        }
        Command::Trust(a, fp) => {
            if a == repository::OFFICIAL {
                return Err(Problem::BuiltIn.into());
            }
            progress("synchronizing", -1);
            let source = repository::trust(a, fp)?;
            mutate(manager, "Repository added.", |s| {
                if s.repositories.contains_key(&source.address) {
                    return Err(Problem::AlreadyTrusted.into());
                }
                s.repositories.insert(source.address.clone(), source);
                Ok(())
            })
        }
        Command::Refresh(a) => {
            let state = store::read(manager)?;
            let old = state.repositories.get(a).ok_or(Problem::UnknownRepo)?;
            progress("synchronizing", -1);
            let next = repository::refresh(old)?;
            mutate(manager, "The repository index is up to date.", |s| {
                // Do not re-add a removed repository, or publish a refresh over
                // a concurrent trust/rotation/serial change.
                let current = s.repositories.get(a).ok_or(Problem::UnknownRepo)?;
                if current != old {
                    return Err(Problem::Busy.into());
                }
                s.repositories.insert(a.to_string(), next);
                Ok(())
            })
        }
        Command::RemoveRepo(a) => mutate(manager, "Repository removed.", |s| {
            if a == repository::OFFICIAL {
                return Err(Problem::BuiltIn.into());
            }
            if s.installed.values().any(|i| i.repo == a) {
                return Err(Problem::RepoInUse.into());
            }
            s.repositories.remove(a).ok_or(Problem::UnknownRepo)?;
            Ok(())
        }),
        Command::Install(a, i) => mutate(
            manager,
            "Plugin installed. It is off until you enable it.",
            |s| s.install(a, i, false),
        ),
        Command::Update(i) => mutate(manager, "Plugin updated. Your settings were kept.", |s| {
            let repo = s
                .installed
                .get(i)
                .ok_or(Problem::NotInstalled)?
                .repo
                .clone();
            s.install(&repo, i, true)
        }),
        Command::Enable(i, on) => mutate(
            manager,
            if on {
                "Plugin enabled for your next stream."
            } else {
                "Plugin disabled for your next stream."
            },
            |s| s.enable(i, on),
        ),
        Command::Configure(i, cfg) => {
            mutate(manager, "Settings saved for your next stream.", |s| {
                s.configure(i, cfg)
            })
        }
        Command::SaveSettings(owner, revision, cfg) => {
            const SAVED: &str = "Plugin settings saved.";
            if owner.starts_with("core.") {
                store::change_core(manager, |prefs| {
                    // Never use the supplied ID as a filename. Resolve the exact
                    // active package binding under the common writer lock.
                    let providers = packaged::inventory(manager);
                    let provider = providers
                        .iter()
                        .find(|p| p.descriptor.id == owner && !p.settings.is_empty())
                        .ok_or(Problem::StaleSettings)?;
                    provider.page(prefs)?.check(revision, &cfg)?;
                    if cfg.is_empty() {
                        prefs.remove(owner);
                    } else {
                        prefs.insert(owner.into(), cfg);
                    }
                    reply_with(
                        &store::read(manager)?,
                        SAVED,
                        &providers,
                        prefs,
                        &store::read_picks(manager)?,
                    )
                })
            } else {
                mutate(manager, SAVED, |s| {
                    let item = s.installed.get(owner).ok_or(Problem::StaleSettings)?;
                    s.verify_installed(owner)?;
                    if item.manifest.settings.is_empty()
                        || s.platform_detail(&item.manifest).is_some()
                    {
                        return Err(Problem::Incompatible.into());
                    }
                    settings::Page::managed(item)?.check(revision, &cfg)?;
                    s.configure(owner, cfg)
                })
            }
        }
        Command::Choose(claim, pick) => store::change_picks(manager, |picks| {
            // Only an answer to a question that is open right now.
            let (providers, prefs) = (packaged::inventory(manager), store::read_core(manager)?);
            if !packaged::choices(&providers, &prefs, picks)
                .iter()
                .any(|c| c.claim == claim && c.options.iter().any(|o| o.id == pick))
            {
                return Err(Problem::StaleSettings.into());
            }
            picks.insert(claim.into(), pick.into());
            reply_with(
                &store::read(manager)?,
                "Choice saved for your next stream.",
                &providers,
                &prefs,
                picks,
            )
        }),
        Command::Uninstall(i) => mutate(manager, "Plugin uninstalled.", |s| s.uninstall(i)),
    }
}

// A launcher's progress budget must never leak into an embedded operation
// on the same thread, including nested requests and early returns.
fn dispatch(manager: &Manager, args: &[&str], events: u8) -> Result<Vec<u8>> {
    struct Restore(u8);
    impl Drop for Restore {
        fn drop(&mut self) {
            EVENTS_LEFT.set(self.0);
        }
    }
    let _progress = Restore(EVENTS_LEFT.replace(events));
    execute(manager, parse(args)?)
}

/// Run an operation without writing management records to stdout. Returns
/// one newline-terminated success record or a sanitized [Problem] error.
pub fn request(manager: &Manager, args: &[&str]) -> Result<Vec<u8>> {
    dispatch(manager, args, 0).map_err(|error| classify(&error).into())
}

/// Application-level failures use the same one-terminal-record protocol as
/// successes. Nonzero exit/no complete terminal line means a transport failure.
pub fn run(manager: &Manager, args: &[&str]) -> Result<()> {
    let result = dispatch(manager, args, 32);
    let bytes = match result {
        Ok(bytes) => bytes,
        Err(err) => {
            let problem = classify(&err);
            line(&json!({"ok":false,"code":problem.code(),"message":problem.message()}))?
        }
    };
    let mut out = io::stdout().lock();
    out.write_all(&bytes)?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn accepts_only_bounded_commands_and_unambiguous_configuration() {
        assert!(matches!(parse(&["state"]), Ok(Command::State)));
        let revision = "a".repeat(64);
        for owner in ["core.video-filter.levels", "core.vrr", "example.filter"] {
            assert!(parse(&["save-settings", owner, &revision, "{}"]).is_ok());
        }
        for owner in [
            "core",
            "core.",
            "core../x",
            "core.1",
            "core.UP",
            "core.a..b",
        ] {
            assert!(parse(&["save-settings", owner, &revision, "{}"]).is_err());
        }
        assert!(
            matches!(parse(&["configure","example.filter",r#"{"strength":35}"#]),Ok(Command::Configure(_, cfg)) if cfg["strength"] == 35)
        );
        for args in [
            vec!["state", "extra"],
            vec!["enable", "core.grayscale"],
            vec!["uninstall", "nul.test"],
            vec!["trust", "https://example.com", "wrong hash"],
            vec!["install", "https://example.test", "a/b"],
            vec!["preview", "a\nb"],
            vec!["configure", "x", "null"],
            vec!["configure", "x", "{}{}"],
            vec!["configure", "x", "[]"],
            vec!["configure", "x", r#"{"strength":12,"strength":35}"#],
            vec!["save-settings", "core.vrr", "bad revision", "{}"],
            vec![
                "save-settings",
                "example.filter",
                &revision,
                r#"{"k":1,"k":2}"#,
            ],
            vec![],
        ] {
            assert!(parse(&args).is_err(), "accepted {args:?}");
        }
        let oversize = " ".repeat(16385);
        assert_eq!(
            classify(&parse(&["configure", "x", &oversize]).err().unwrap()),
            Problem::Limit
        );
        assert!(parse(&["preview", &"x".repeat(2049)]).is_err());
        assert!(parse(&["enable", &"x".repeat(65)]).is_err());
    }

    #[test]
    fn unexpected_causes_are_never_displayed_or_classified_by_text() {
        let secret = "bad_signature: access error at /private/store (key=secret)";
        for (input, expected) in [
            (Report::from(secret), Problem::Failed),
            (Report::from(io::Error::other(secret)), Problem::Storage),
            (Report::from(Problem::BadSignature), Problem::BadSignature),
        ] {
            assert_eq!(classify(&input), expected);
            assert!(!classify(&input).message().contains("secret"));
        }
    }

    #[test]
    fn output_cap_measures_encoded_bytes_including_lf() {
        assert_eq!(line(&"a\nb").unwrap(), b"\"a\\nb\"\n");
        assert_eq!(line(&"x".repeat(LINE_LIMIT - 3)).unwrap().len(), LINE_LIMIT);
        assert_eq!(
            classify(&line(&"x".repeat(LINE_LIMIT - 2)).unwrap_err()),
            Problem::Limit
        );
        assert!(line(&"\n".repeat(LINE_LIMIT / 2)).is_err());
    }

    #[test]
    fn update_means_newer_semver_precedence_not_new_build_label() {
        assert!(newer("1.10.0", "1.9.9"));
        assert!(newer("1.0.0", "1.0.0-rc.1"));
        assert!(!newer("1.0.0+b", "1.0.0+a"));
        assert!(!newer("1.0.0", "2.0.0"));
        assert!(!newer("future", "2.0.0"));
    }

    fn sample() -> State {
        let mut s = State::default();
        s.repositories
            .insert(repository::OFFICIAL.into(), repository::official().unwrap());
        s
    }
    fn rows(s: &State) -> Value {
        let filter = serde_json::from_value(json!({
            "id": "core.video-filter.levels", "contract": "video-filter/1", "name": "Levels"
        }))
        .unwrap();
        let raw = reply_with(
            s,
            "Loaded.",
            &[filter],
            &Default::default(),
            &Default::default(),
        )
        .unwrap();
        serde_json::from_slice::<Value>(&raw).unwrap()["state"].take()
    }

    fn manager(id: &str, data: &tempfile::TempDir, bundle: &tempfile::TempDir) -> Manager {
        Manager::new(
            id,
            "1.0.0",
            crate::Paths {
                private_data: Some(data.path().to_owned()),
                bundled_plugins: Some(bundle.path().to_owned()),
            },
        )
        .unwrap()
    }

    fn state(manager: &Manager) -> Value {
        let bytes = request(manager, &["state"]).unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()["state"].take()
    }

    #[test]
    fn embedded_requests_isolate_clients_and_restore_outer_progress() {
        let data = tempfile::tempdir().unwrap();
        let bundle = tempfile::tempdir().unwrap();
        let first = manager("com.example.one", &data, &bundle);
        let second = manager("com.example.two", &data, &bundle);
        let id = "moonlight.shadow-lift";
        EVENTS_LEFT.set(9);
        let install = ["install", repository::OFFICIAL, id];
        let reply = request(&first, &install).unwrap();
        assert_eq!(reply.iter().filter(|&&b| b == b'\n').count(), 1);
        assert_eq!(EVENTS_LEFT.get(), 9);
        assert_eq!(
            classify(&request(&first, &install).unwrap_err()),
            Problem::AlreadyInstalled
        );
        assert_eq!(
            classify(&request(&first, &["bad"]).unwrap_err()),
            Problem::InvalidRequest
        );
        assert_eq!(EVENTS_LEFT.replace(0), 9);

        assert!(state(&second)["installed"].as_array().unwrap().is_empty());
        request(&first, &["enable", id]).unwrap();
        let resumed = state(&manager("com.example.one", &data, &bundle));
        assert_eq!(resumed["installed"][0]["id"], id);
        assert_eq!(resumed["installed"][0]["enabled"], true);
    }

    #[test]
    fn settings_and_claims_follow_the_app_without_loading_native_code() {
        let data = tempfile::tempdir().unwrap();
        let bundle = tempfile::tempdir().unwrap();
        for name in ["first", "second"] {
            let owner = format!("core.video-filter.{name}");
            let binding = json!({
                "id": owner, "name": name, "contract": "video-filter/1",
                "settings": [{"key": "amount", "label": "Amount", "kind": "integer",
                              "min": 0, "max": 100, "default": 5}]
            });
            std::fs::write(
                bundle.path().join(format!("video-filter.{name}.json")),
                binding.to_string(),
            )
            .unwrap();
            // Metadata must remain usable without executing the provider.
            let extension = std::env::consts::DLL_EXTENSION;
            std::fs::write(bundle.path().join(format!("{owner}.{extension}")), []).unwrap();
        }
        let first = manager("com.example.one", &data, &bundle);
        let second = manager("com.example.two", &data, &bundle);
        let original = state(&first);
        assert_eq!(original["choices"][0]["needed"], true);
        let owner = "core.video-filter.first";
        let page = &original["settings"]["pages"][0];
        assert_eq!(page["id"], owner);
        let token = page["revision"].as_str().unwrap();
        let save = ["save-settings", owner, token, r#"{"amount":25}"#];
        request(&first, &save).unwrap();
        assert_eq!(
            classify(&request(&first, &save).unwrap_err()),
            Problem::StaleSettings
        );
        request(&first, &["choose", "video-filter", owner]).unwrap();

        let resumed = state(&manager("com.example.one", &data, &bundle));
        assert_eq!(resumed["settings"]["pages"][0]["config"]["amount"], 25);
        assert_eq!(resumed["choices"][0]["active"], json!([owner]));
        let untouched = state(&second);
        assert_eq!(untouched["settings"], original["settings"]);
        assert_eq!(untouched["choices"], original["choices"]);
    }

    #[test]
    fn snapshot_projects_only_wire_metadata_and_verifies_disabled_installations() {
        const ID: &str = "moonlight.shadow-lift";
        let mut s = sample();
        let before = rows(&s);
        assert_eq!(before["repositories"][0]["official"], true);
        assert_eq!(before["providers"][0]["id"], "core.video-filter.levels");
        let available = before["available"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == ID)
            .unwrap();
        assert!(available.get("revision").is_none());
        assert_eq!(available["packageStatus"], "not_installed");
        assert_eq!(available["compatible"], true);
        assert_eq!(available["installable"], true);
        assert_eq!(available["conflictingPreference"], "grayscale");
        s.install(repository::OFFICIAL, ID, false).unwrap();
        let installed = rows(&s);
        assert!(
            !installed["available"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["id"] == ID)
        );
        let row = &installed["installed"][0];
        assert_eq!(row["status"], "Disabled");
        assert_eq!(row["configurable"], true);
        assert_eq!(row["packageStatus"], "verified");
        assert_eq!(row["config"]["strength"], row["settings"][0]["default"]);
        for private in ["bytes", "key", "signature", "receipt", "signed_catalog"] {
            assert!(row.get(private).is_none());
        }
        // The status token must be identical to the one the child actually
        // advertises. A preference change alone does not alter the pinned bytes.
        s.enable(ID, true).unwrap();
        let (_, report) = super::super::Selected::default()
            .with_state(&s, false)
            .unwrap();
        assert_eq!(row["revision"], report[0].revision);
        s.enable(ID, false).unwrap();
        s.installed.get_mut(ID).unwrap().bytes.clear(); // persisted but disabled is not a free pass
        let damaged = rows(&s);
        let row = &damaged["installed"][0];
        assert_eq!(row["status"], "Needs attention");
        assert_eq!(row["packageStatus"], "damaged");
        assert!(row.get("revision").is_none());
        assert_eq!(row["reasonCode"], "damaged_package");
        assert_eq!(row["compatible"], false);
        assert_eq!(row["configurable"], false);
    }
    #[test]
    fn snapshot_separates_installability_from_enable_conflicts() {
        let mut s = sample();
        s.install(repository::OFFICIAL, "moonlight.shadow-lift", false)
            .unwrap();
        s.enable("moonlight.shadow-lift", true).unwrap();
        let inventory = rows(&s);
        let other = inventory["available"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "moonlight.evening")
            .unwrap();
        assert_eq!(other["installable"], true);
        assert_eq!(other["compatible"], false);
        assert_eq!(other["reasonCode"], "contract_conflict");
        assert!(other["reason"].as_str().unwrap().contains("Shadow Lift"));
    }
}
