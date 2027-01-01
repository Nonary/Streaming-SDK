#[cfg(target_os = "macos")]
use super::macos::{anchor, group_has_members};
use super::{App, GLOBAL_PREP, PREP_GATE, Prep, local_prep};
#[cfg(test)]
use super::{catalog_records, global_prep, resource, xml};
use crate::frame_limiter;
#[cfg(target_os = "linux")]
use crate::{
    frame_limiter::proton::{LaunchColor, Limiter},
    moonlight::steam_tracking::{Retirement, Tracker},
};
#[cfg(target_os = "macos")]
type Placement = std::convert::Infallible;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::{
    collections::{BTreeMap, BTreeSet},
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    sync::{Arc, OnceLock},
    thread,
    time::{Duration, Instant},
};
#[cfg(target_os = "linux")]
use streaming_host_display_engine::linux::placement::Placement;
#[cfg(target_os = "linux")]
use streaming_host_sdk::library::LibraryEntryKind;
use streaming_host_sdk::{application::ApplicationExit, logging::Logger};

#[cfg(target_os = "linux")]
fn anchor() -> std::io::Result<Child> {
    shell("trap '' TERM; exec /usr/bin/sleep infinity", None)?.spawn()
}

fn shell(command: &str, dir: Option<&str>) -> std::io::Result<Command> {
    let mut c = Command::new("/bin/sh");
    c.arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    if let Some(dir) = dir {
        c.current_dir(dir);
    }
    crate::desktop_identity::restrict(&mut c)?;
    Ok(c)
}
// The sentinel pins each process group ID until all of its descendants have
// exited, even after the shell leader exits. Keep setup helpers until cleanup.
struct PrepGroup {
    anchor: Option<Child>,
    #[cfg(test)]
    inspection_hold: Option<Arc<std::sync::atomic::AtomicBool>>,
}
#[cfg(test)]
static PREP_INSPECTION_HOLD: std::sync::Mutex<Option<Arc<std::sync::atomic::AtomicBool>>> =
    std::sync::Mutex::new(None);
impl PrepGroup {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            anchor: Some(anchor()?),
            #[cfg(test)]
            inspection_hold: PREP_INSPECTION_HOLD.lock().unwrap().clone(),
        })
    }
    fn id(&self) -> u32 {
        self.anchor.as_ref().unwrap().id()
    }
    fn spawn(
        &self,
        command: &str,
        directory: Option<&str>,
        environment: &crate::client::actions::Environment,
    ) -> std::io::Result<Child> {
        shell(command, directory)?
            .envs(environment)
            .process_group(self.id() as i32)
            .spawn()
    }
    fn signal(&self) {
        if let Some(pid) = rustix::process::Pid::from_raw(self.id() as i32) {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }
    // The unreaped sentinel pins the process group while confirmation is pending.
    fn retire(&mut self, timeout: Duration) -> bool {
        #[cfg(test)]
        let hold = self.inspection_hold.clone();
        self.retire_with(timeout, |id| {
            #[cfg(test)]
            if hold
                .as_ref()
                .is_some_and(|hold| hold.load(std::sync::atomic::Ordering::Acquire))
            {
                return true;
            }
            group_has_members(id)
        })
    }
    fn retire_with(&mut self, timeout: Duration, has_members: impl Fn(u32) -> bool) -> bool {
        self.signal();
        let deadline = Instant::now() + timeout;
        loop {
            if !has_members(self.id()) {
                let anchor = self.anchor.as_mut().unwrap();
                let _ = anchor.kill();
                if matches!(anchor.try_wait(), Ok(Some(_))) {
                    self.anchor.take();
                    return true;
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}
// A worker unwinding must not abandon a still-running shell while releasing
// the transient serialization claim.
struct PrepChild(Child);
impl Drop for PrepChild {
    fn drop(&mut self) {
        terminate(&mut self.0);
    }
}
fn wait(child: &mut Child, cancelled: &dyn Fn() -> bool) -> std::io::Result<bool> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.success());
        }
        if cancelled() || Instant::now() >= deadline {
            terminate(child);
            return Ok(false);
        }
        thread::sleep(Duration::from_millis(25));
    }
}
fn terminate(child: &mut Child) {
    if child.try_wait().ok().flatten().is_none() {
        if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}
// The sentinel keeps the group ID reserved while we inspect it. Unknown proc
// entries make release unconfirmed, so wait until the grace deadline.
#[cfg(target_os = "linux")]
fn group_has_members(group: u32) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return true;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == group {
            continue;
        }
        // Filter unrelated tasks before reading stat; a hidden or unreadable
        // unrelated proc entry must not hold this group open. Kernel threads
        // can have PGID 0, which nix represents without a positive-PID assertion.
        let process_group = match nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid as i32)))
        {
            Ok(id) => id.as_raw(),
            Err(nix::errno::Errno::ESRCH) => continue,
            Err(_) => return true,
        };
        if process_group as u32 != group {
            continue;
        }
        let stat = match std::fs::read_to_string(entry.path().join("stat")) {
            Ok(stat) => stat,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return true,
        };
        let Some(rest) = stat.rsplit_once(')').map(|(_, s)| s) else {
            return true;
        };
        let fields: Vec<_> = rest.split_whitespace().collect();
        if fields.len() <= 2 {
            return true;
        }
        let Ok(process_group) = fields[2].parse::<u32>() else {
            return true;
        };
        if fields[0] != "Z" && process_group == group {
            return true;
        }
    }
    false
}
struct PrepUndo {
    command: String,
    claims: BTreeSet<String>,
    resource: Option<String>,
}
struct PendingPrep {
    group: PrepGroup,
    resource: Option<String>,
}
fn prep_overlaps(a: &Option<String>, b: &Option<String>) -> bool {
    a.is_none() || b.is_none() || a == b
}
fn run_undo(
    command: &str,
    directory: Option<&str>,
    environment: &crate::client::actions::Environment,
    resource: &Option<String>,
    pending: &mut Vec<PendingPrep>,
) -> bool {
    let Ok(mut group) = PrepGroup::new() else {
        return false;
    };
    let result = group
        .spawn(command, directory, environment)
        .and_then(|child| {
            let mut child = PrepChild(child);
            let completed = wait(&mut child.0, &|| false)?;
            if !completed {
                return Ok(false);
            }
            let deadline = Instant::now() + Duration::from_secs(20);
            while group_has_members(group.id()) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(25));
            }
            Ok(!group_has_members(group.id()))
        })
        .unwrap_or(false);
    if !group.retire(Duration::from_millis(250)) {
        pending.push(PendingPrep {
            group,
            resource: resource.clone(),
        });
    }
    result
}
pub(super) struct Running {
    child: Option<Child>,
    anchor: Option<Child>,
    undo: Vec<PrepUndo>,
    prep_claims: BTreeMap<String, streaming_host_sdk::lifecycle::ResourceClaim>,
    prep_groups: BTreeMap<Option<String>, PrepGroup>,
    prep_gate: Option<streaming_host_sdk::lifecycle::ResourceClaim>,
    uncertain_prep: BTreeSet<String>,
    cleaning: bool,
    directory: Option<String>,
    undo_environment: crate::client::actions::Environment,
    logger: Logger,
    external: bool,
    #[cfg(target_os = "linux")]
    tracking_directory: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    tracker: Option<Tracker>,
    observe_steam_launcher: bool,
    launcher_rejected: bool,
    exit_timeout: u64,
    auto_detach: bool,
    wait_all: bool,
    started: Option<Instant>,
    detached: bool,
    #[cfg(target_os = "linux")]
    limiter: Option<Limiter>,
    #[cfg(target_os = "linux")]
    launch_color: Option<LaunchColor>,
    launch_plan: Option<super::launch_plan::Plan>,
    #[cfg(target_os = "linux")]
    proton_policy: Option<frame_limiter::proton::Lease>,
}
impl Running {
    fn new(app: &App, logger: &Logger) -> Self {
        Self {
            child: None,
            anchor: None,
            undo: vec![],
            prep_claims: BTreeMap::new(),
            prep_groups: BTreeMap::new(),
            prep_gate: None,
            uncertain_prep: BTreeSet::new(),
            cleaning: false,
            directory: app.directory.clone(),
            undo_environment: app.environment_at("TERMINATING"),
            logger: logger.clone(),
            external: app.external_launcher,
            #[cfg(target_os = "linux")]
            tracking_directory: None,
            #[cfg(target_os = "linux")]
            tracker: None,
            observe_steam_launcher: app.steam_id.is_some(),
            launcher_rejected: false,
            exit_timeout: app.exit_timeout,
            auto_detach: app.auto_detach,
            wait_all: app.wait_all,
            started: None,
            detached: false,
            #[cfg(target_os = "linux")]
            limiter: None,
            #[cfg(target_os = "linux")]
            launch_color: None,
            launch_plan: None,
            #[cfg(target_os = "linux")]
            proton_policy: None,
        }
    }
    fn start(
        &mut self,
        app: &App,
        global: &[Prep],
        cancelled: &dyn Fn() -> bool,
        placement: &mut Option<Placement>,
    ) -> std::io::Result<streaming_host_sdk::outcome::Decision> {
        use streaming_host_sdk::lifecycle::ResourceReuse;
        #[cfg(target_os = "macos")]
        let _ = placement;

        let check_cancelled = || {
            if cancelled() {
                Err(std::io::Error::other("application launch cancelled"))
            } else {
                Ok(())
            }
        };
        let local_owner = local_prep(app);
        let preparation = global
            .iter()
            .map(|prep| (prep, GLOBAL_PREP))
            .chain(app.prep.iter().map(|prep| (prep, local_owner.as_str())))
            .filter(|(prep, _)| prep.active());
        let mut keys = BTreeSet::new();
        let mut has_unnamed_resource = false;
        for (prep, owner) in preparation.clone() {
            keys.extend(prep.keys(owner));
            has_unnamed_resource |= prep.resource.is_none();
        }
        if !keys.is_empty() {
            let gate = if has_unnamed_resource {
                ResourceReuse::AfterRelease(PREP_GATE.into())
            } else {
                ResourceReuse::Shared(PREP_GATE.into())
            };
            self.prep_gate = Some(
                gate.claim(&self.logger)
                    .map_err(super::super::application::reservation_failed)?,
            );
        }
        for key in keys {
            match streaming_host_sdk::lifecycle::ResourceReuse::AfterRelease(key.clone())
                .claim(&self.logger)
            {
                Ok(claim) => {
                    self.prep_claims.insert(key, claim);
                }
                Err(error) => {
                    for (_, claim) in std::mem::take(&mut self.prep_claims) {
                        claim.confirm_release();
                    }
                    if let Some(gate) = self.prep_gate.take() {
                        gate.confirm_release();
                    }
                    return Err(super::super::application::reservation_failed(error));
                }
            }
        }
        for (prep, owner) in preparation {
            check_cancelled()?;
            let keys = prep.keys(owner);
            if prep.command.trim().is_empty() {
                self.undo.push(PrepUndo {
                    command: prep.undo.clone(),
                    claims: keys,
                    resource: prep.resource.clone(),
                });
                continue;
            }
            // Spawn failure cannot have run the command, so it must not enqueue undo.
            if !self.prep_groups.contains_key(&prep.resource) {
                self.prep_groups
                    .insert(prep.resource.clone(), PrepGroup::new()?);
            }
            check_cancelled()?;
            // Reserve uncertainty before spawn so even an unwind during spawn
            // cannot confirm a possibly dirty resource.
            self.uncertain_prep.extend(keys.iter().cloned());
            let spawned = self.prep_groups.get(&prep.resource).unwrap().spawn(
                &prep.command,
                app.directory.as_deref(),
                &app.environment,
            );
            let mut child = match spawned {
                Ok(child) => PrepChild(child),
                Err(error) => {
                    for key in &keys {
                        self.uncertain_prep.remove(key);
                    }
                    let _ = self.logger.log_warning(
                        "Application preparation process could not start",
                        &format!("Process spawn failed: {:?}", error.kind()),
                        "This command did not run and needs no rollback; retry is possible after correcting the error and retiring earlier preparation",
                    );
                    return Err(error);
                }
            };
            if !prep.undo.trim().is_empty() {
                self.undo.push(PrepUndo {
                    command: prep.undo.clone(),
                    claims: keys.clone(),
                    resource: prep.resource.clone(),
                });
                for key in &keys {
                    self.uncertain_prep.remove(key);
                }
            }
            let result = wait(&mut child.0, cancelled);
            if result.is_err() {
                terminate(&mut child.0);
            }
            if !matches!(result, Ok(true)) {
                self.prep_groups.get(&prep.resource).unwrap().signal();
                return Err(std::io::Error::other(
                    "application preparation failed or was cancelled",
                ));
            }
            if prep.undo.trim().is_empty() {
                for key in &keys {
                    self.uncertain_prep.remove(key);
                }
            }
        }
        let environment = app.environment_at("RUNNING");
        for command in &app.detached {
            // Detached children outlive rollback, so never start another
            // command after this launch has been cancelled.
            check_cancelled()?;
            let mut child = shell(command, app.directory.as_deref())?
                .envs(&environment)
                .spawn()?;
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
        check_cancelled()?;
        if !app.has_command() {
            return Ok(super::launch_plan::apply(
                self.launch_plan.take(),
                app,
                self.external,
                &self.logger,
                |_| false,
            ));
        }
        // Keep the group ID reserved even if the application leader exits first.
        // This prevents signalling an unrelated reused process group during cleanup.
        if !self.external {
            self.anchor = Some(anchor()?);
        }
        #[cfg(target_os = "linux")]
        let placement_group = self.anchor.as_ref().and_then(|anchor| {
            streaming_host_display_engine::linux::placement::Placement::group_identity(anchor.id())
                .ok()
        });
        let mut command = shell(&app.command, app.directory.as_deref())?;
        command.envs(environment);
        // Keep the launcher capability out of prep commands, launch plans,
        // detached children and lifecycle hooks.
        if let Some(grant) = &app.launcher_grant {
            command.env(super::super::local_session::ENV, grant.value());
        }
        #[cfg(target_os = "linux")]
        if let Some(source) = &app.local_video {
            command.env(crate::moonlight::local::ENV, source.environment());
        }

        if let Some(anchor) = self.anchor.as_ref() {
            command.process_group(anchor.id() as i32);
        }
        #[cfg(target_os = "linux")]
        if let Some(watcher) = placement.as_mut()
            && watcher.arm().is_err()
        {
            let _ = self.logger.log_warning(
                "Application placement could not start",
                "The compositor watcher could not establish the launch barrier",
                "The application may appear on another display",
            );
            *placement = None;
        }
        check_cancelled()?;
        #[cfg(target_os = "linux")]
        let limiter = self.limiter.take();
        // Steam may already be running. Publish the game policy before the
        // handoff even when the operator has disabled frame limiting.
        #[cfg(target_os = "linux")]
        if let Some(app_id) = app.steam_id.as_deref() {
            self.proton_policy = frame_limiter::proton::Lease::start(
                limiter.as_ref(),
                self.launch_color,
                app_id,
                &self.logger,
            );
        }
        #[cfg(target_os = "linux")]
        let backend = limiter
            .as_ref()
            .filter(|_| app.steam_id.is_none())
            .and_then(|limiter| {
                if app.external_launcher {
                    frame_limiter::warn(
                        &self.logger,
                        "The external launcher owns the game's environment",
                    );
                    return None;
                }
                limiter
                    .policy
                    .apply(&mut command, limiter.context, &self.logger)
            });
        // Capture the baseline before the launcher can hand off to Steam or Lutris.
        #[cfg(target_os = "linux")]
        let tracker = self
            .tracking_directory
            .take()
            .and_then(|directory| Tracker::begin(&directory, app.steam_id.as_deref()));
        check_cancelled()?;
        let launch = super::launch_plan::apply(
            self.launch_plan.take(),
            app,
            self.external,
            &self.logger,
            |key| {
                if command.get_envs().any(|(name, _)| name == key)
                    || std::env::var_os(key).is_some()
                {
                    return false;
                }
                command.env(key, "0");
                true
            },
        );
        check_cancelled()?;
        let child = command.spawn()?;
        #[cfg(target_os = "linux")]
        {
            self.tracker = tracker;
        }
        self.started = Some(Instant::now());
        #[cfg(target_os = "linux")]
        if let Some(watcher) = placement.as_mut()
            && watcher
                .watch(
                    child.id(),
                    app.steam_id.as_deref(),
                    !app.external_launcher,
                    placement_group,
                )
                .is_err()
        {
            let _ = self.logger.log_warning(
                "Application placement could not start",
                "The compositor watcher did not accept the launched process identity",
                "The application may appear on another display",
            );
        }
        self.child = Some(child);
        thread::sleep(Duration::from_millis(100));
        if let Some(child) = self.child.as_mut()
            && let Some(status) = child.try_wait()?
            && !status.success()
        {
            return Err(std::io::Error::other("application command failed"));
        }
        #[cfg(target_os = "linux")]
        if let Some((limiter, backend)) = limiter.zip(backend) {
            let _ = limiter.backend.set(backend);
        }
        Ok(launch)
    }
    fn poll_exit(&mut self) -> std::io::Result<Option<ApplicationExit>> {
        #[cfg(target_os = "linux")]
        if self.tracker.as_mut().is_some_and(Tracker::game_exited) {
            return Ok(Some(ApplicationExit::Success));
        }
        if self.detached
            || self.started.is_none()
            || (self.external && !self.observe_steam_launcher)
        {
            return Ok(None);
        }
        let child = self.child.as_mut().ok_or_else(|| {
            std::io::Error::other("The launched application handle is unavailable")
        })?;
        let Some(status) = child.try_wait()? else {
            return Ok(None);
        };
        if self.external {
            // The launcher is owned, but Steam may have handed off the game to
            // another process. Its exit cannot establish the game's lifetime.
            self.detached = true;
            if !status.success() {
                self.launcher_rejected = true;
                return Err(std::io::Error::other(
                    "The Steam launcher exited unsuccessfully",
                ));
            }
            return Ok(None);
        }
        if self.wait_all
            && self
                .anchor
                .as_ref()
                .is_some_and(|anchor| group_has_members(anchor.id()))
        {
            return Ok(None);
        }
        if !status.success() {
            let _ = self.logger.log_warning(
                "Library application exited unsuccessfully",
                &status.to_string(),
                "The host assesses ending the session for this application",
            );
            return Ok(Some(ApplicationExit::Unsuccessful));
        }
        if self.auto_detach
            && self
                .started
                .is_some_and(|time| time.elapsed() < Duration::from_secs(5))
        {
            self.detached = true;
            return Ok(None);
        }
        Ok(Some(ApplicationExit::Success))
    }
    fn cleanup(&mut self) -> bool {
        self.cleaning = true;
        #[cfg(target_os = "linux")]
        self.proton_policy.take();
        #[cfg(target_os = "linux")]
        let retirement = self
            .tracker
            .take()
            .map(|tracker| tracker.stop(Duration::from_secs(self.exit_timeout)));
        #[cfg(target_os = "linux")]
        let mut success = !matches!(retirement, Some(Retirement::Unconfirmed));
        #[cfg(target_os = "macos")]
        let mut success = true;
        if let Some(mut anchor) = self.anchor.take() {
            if matches!(anchor.try_wait(), Ok(None)) {
                if let Some(pid) = rustix::process::Pid::from_raw(anchor.id() as i32) {
                    if self.exit_timeout > 0 {
                        let _ =
                            rustix::process::kill_process_group(pid, rustix::process::Signal::TERM);
                        // The sentinel ignores TERM, reserving the process-group ID
                        // while the owned application gets its configured grace period.
                        let deadline = Instant::now() + Duration::from_secs(self.exit_timeout);
                        while Instant::now() < deadline && group_has_members(anchor.id()) {
                            thread::sleep(Duration::from_millis(25));
                        }
                    }
                    if rustix::process::kill_process_group(pid, rustix::process::Signal::KILL)
                        .is_err()
                    {
                        success = false;
                    }
                    let deadline = Instant::now() + Duration::from_millis(250);
                    while Instant::now() < deadline && group_has_members(anchor.id()) {
                        thread::sleep(Duration::from_millis(10));
                    }
                    if group_has_members(anchor.id()) {
                        success = false;
                    }
                } else {
                    success = false;
                }
                let _ = anchor.kill();
                let _ = anchor.wait();
            } else {
                success = false;
            }
        }
        if let Some(mut child) = self.child.take() {
            if self.external {
                #[cfg(target_os = "macos")]
                let cause = Some("The macOS host owns only the external launcher process");
                #[cfg(target_os = "linux")]
                let cause = match retirement {
                    None => Some(
                        "The provider could not establish a process baseline for the game's install directory",
                    ),
                    Some(Retirement::Unattributed) => {
                        Some("The provider could not associate a game process with this launch")
                    }
                    Some(Retirement::Complete | Retirement::Unconfirmed) => None,
                };
                if let Some(cause) = cause {
                    let _ = self.logger.log_warning(
                        "External game closure is unavailable",
                        cause,
                        "The session closes and the externally managed game may keep running",
                    );
                }
                thread::spawn(move || {
                    let _ = child.wait();
                });
            } else {
                if child.try_wait().ok().flatten().is_none() {
                    let _ = child.kill();
                }
                if child.wait().is_err() {
                    success = false;
                }
            }
        }
        let mut pending = Vec::new();
        for (resource, mut group) in std::mem::take(&mut self.prep_groups) {
            if !group.retire(Duration::from_millis(250)) {
                pending.push(PendingPrep { group, resource });
            }
        }
        let mut remaining: Vec<_> = self.undo.drain(..).rev().collect();
        while !remaining.is_empty() {
            let mut deferred: Vec<PrepUndo> = Vec::new();
            for undo in remaining {
                if pending
                    .iter()
                    .any(|held| prep_overlaps(&undo.resource, &held.resource))
                    || deferred
                        .iter()
                        .any(|held| prep_overlaps(&undo.resource, &held.resource))
                {
                    deferred.push(undo);
                    continue;
                }
                if !run_undo(
                    &undo.command,
                    self.directory.as_deref(),
                    &self.undo_environment,
                    &undo.resource,
                    &mut pending,
                ) {
                    success = false;
                    self.uncertain_prep.extend(undo.claims);
                }
            }
            if deferred.is_empty() {
                break;
            }
            // At least one retiring group still owns a resource needed by the
            // deferred work. Independent undos above have already run.
            let _ = self.logger.log_warning(
                "Preparation undo remains pending",
                "A process group for an overlapping preparation action has not finished retiring",
                "Independent undo commands continue while conflicting cleanup remains ordered",
            );
            loop {
                let mut resolved = false;
                let mut index = 0;
                while index < pending.len() {
                    if pending[index].group.retire(Duration::from_millis(10)) {
                        pending.remove(index);
                        resolved = true;
                    } else {
                        index += 1;
                    }
                }
                if resolved {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            remaining = deferred;
        }
        if !pending.is_empty() {
            let _ = self.logger.log_warning(
                "Preparation cleanup remains pending",
                "A preparation process group has not finished retiring",
                "Independent undo commands have completed while conflicting preparation remains fenced",
            );
            for held in &mut pending {
                while !held.group.retire(Duration::from_secs(1)) {}
            }
        }
        for (key, claim) in std::mem::take(&mut self.prep_claims) {
            if !self.uncertain_prep.contains(&key) {
                claim.confirm_release();
            }
        }
        if let Some(gate) = self.prep_gate.take() {
            gate.confirm_release();
        }
        self.cleaning = false;
        success
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        // An unwind during cleanup leaves all still-held claims unconfirmed.
        if !self.cleaning {
            let _ = self.cleanup();
        }
    }
}

pub(in crate::moonlight) struct Provider {
    app: App,
    global: Vec<Prep>,
    logger: Logger,
    running: Option<Running>,
    #[cfg(target_os = "linux")]
    limiter: Option<Limiter>,
    #[cfg(target_os = "linux")]
    launch_color: Option<LaunchColor>,
    pub(super) launch_plan: Option<super::launch_plan::Plan>,
    placement: Option<Placement>,
    #[cfg(target_os = "linux")]
    pairing: Option<Arc<crate::pairing::Pairing>>,
}
impl Provider {
    pub fn new(app: App, global: Vec<Prep>, logger: Logger, placement: Option<Placement>) -> Self {
        Self {
            app,
            global,
            logger,
            running: None,
            #[cfg(target_os = "linux")]
            limiter: None,
            #[cfg(target_os = "linux")]
            launch_color: None,
            launch_plan: None,
            placement,
            #[cfg(target_os = "linux")]
            pairing: None,
        }
    }
    #[cfg(target_os = "linux")]
    pub(in crate::moonlight) fn with_pairing(
        mut self,
        pairing: Arc<crate::pairing::Pairing>,
    ) -> Self {
        self.pairing = Some(pairing);
        self
    }
    #[cfg(target_os = "linux")]
    pub(in crate::moonlight) fn with_launch_color(mut self, color: Option<LaunchColor>) -> Self {
        // Only the Proton hook knows the Steam game uses Proton. Direct
        // commands get the Vulkan WSI default without forcing a Wine driver.
        if self.app.steam_id.is_none()
            && color == Some(LaunchColor::WaylandHdr)
            && self
                .app
                .environment
                .get("ENABLE_HDR_WSI")
                .is_none_or(String::is_empty)
            && std::env::var_os("ENABLE_HDR_WSI").is_none_or(|v| v.is_empty())
        {
            self.app
                .environment
                .insert("ENABLE_HDR_WSI".into(), "1".into());
        }
        self.launch_color = color;
        self
    }

    #[cfg(target_os = "macos")]
    pub(in crate::moonlight) fn with_limiter(
        self,
        policy: Option<frame_limiter::Policy>,
        fps: u32,
        _: Arc<OnceLock<frame_limiter::Backend>>,
    ) -> Self {
        if policy.is_some_and(|policy| policy.requested(self.app.limiter_context(fps))) {
            frame_limiter::warn(&self.logger);
        }
        self
    }

    #[cfg(target_os = "linux")]
    pub(in crate::moonlight) fn with_limiter(
        mut self,
        policy: Option<frame_limiter::Policy>,
        fps: u32,
        backend: Arc<OnceLock<frame_limiter::Backend>>,
    ) -> Self {
        let context = self.app.limiter_context(fps);
        self.limiter = policy
            .filter(|policy| policy.requested(context))
            .map(|policy| Limiter {
                policy,
                context,
                backend,
            });
        self
    }
}
impl streaming_host_sdk::application::ApplicationProvider for Provider {
    fn launch(
        &mut self,
        request: &streaming_host_sdk::application::LaunchRequest,
        _context: &streaming_host_sdk::lifecycle::ProviderContext,
        decision: &mut streaming_host_sdk::outcome::Decision,
    ) -> streaming_host_sdk::stream::ProviderResult<()> {
        let running = self.running.insert(Running::new(&self.app, &self.logger));
        #[cfg(target_os = "linux")]
        {
            running.limiter = self.limiter.take();
            running.launch_color = self.launch_color;
        }
        running.launch_plan = self.launch_plan.take();
        #[cfg(target_os = "linux")]
        if let Some(pairing) = self.pairing.take().filter(|_| self.app.has_command()) {
            running.tracking_directory = if let Some(id) = &self.app.steam_id {
                crate::library_provider::discover(pairing.library_source.as_ref(), &self.logger)
                    .ok()
                    .and_then(|snapshot| {
                        snapshot
                            .entries
                            .into_iter()
                            .find(|entry| &entry.id == id && entry.kind == LibraryEntryKind::Game)?
                            .install_dir
                    })
            } else {
                self.app
                    .lutris_id
                    .and_then(crate::admin::lutris_install_directory)
            };
        }
        let result = if request.app_id == self.app.id {
            running.start(
                &self.app,
                &self.global,
                &|| request.is_cancelled(),
                &mut self.placement,
            )
        } else {
            Err(std::io::Error::other("Application ID did not match"))
        };
        let launch = result.inspect_err(|_| {
            *decision = streaming_host_sdk::outcome::Decision::explained(
                &self.logger,
                streaming_host_sdk::logging::Warning::new(
                    "Application launch failed",
                    if request.is_cancelled() {
                        "The host cancelled this application launch"
                    } else {
                        "The requested local application or its preparation could not start"
                    },
                    "The requested launch remains unavailable",
                )
                .for_operation(
                    "application.launch",
                    streaming_host_sdk::logging::FailureAction::FailOperation,
                ),
            );
        })?;
        *decision = if self.app.unsupported_options
            || self.app.output_requested
            || self.app.display_output_requested
        {
            let mut skipped = Vec::new();
            let mut effects = Vec::new();
            if self.app.unsupported_options {
                skipped.push("per-application streaming overrides");
                effects.push("host streaming settings are used");
            }
            if self.app.output_requested {
                skipped.push("application output file");
                effects.push("application stdout and stderr are discarded");
            }
            if self.app.display_output_requested {
                skipped.push("per-application display output");
                effects.push("the host display selection is used");
            }
            streaming_host_sdk::outcome::Decision::explained(
                &self.logger,
                streaming_host_sdk::logging::Warning::new(
                    "Some application overrides are unavailable",
                    &format!(
                        "The streaming provider does not implement the requested {}",
                        skipped.join(", ")
                    ),
                    &format!("The application starts; {}", effects.join("; ")),
                )
                .for_operation(
                    "application.launch",
                    streaming_host_sdk::logging::FailureAction::Degrade,
                ),
            )
        } else {
            launch
        };
        Ok(())
    }
    fn poll_exit(
        &mut self,
        decision: &mut streaming_host_sdk::outcome::Decision,
    ) -> streaming_host_sdk::stream::ProviderResult<Option<ApplicationExit>> {
        let result = self
            .running
            .as_mut()
            .ok_or_else(|| std::io::Error::other("Application was not launched"))
            .and_then(Running::poll_exit);
        let launcher_rejected = self
            .running
            .as_mut()
            .is_some_and(|running| std::mem::take(&mut running.launcher_rejected));
        match result {
            Ok(exit) => {
                *decision = streaming_host_sdk::outcome::Decision::fulfilled();
                Ok(exit)
            }
            Err(error) => {
                *decision = streaming_host_sdk::outcome::Decision::explained(
                    &self.logger,
                    streaming_host_sdk::logging::Warning::new(
                        if launcher_rejected {
                            "Steam launcher exited unsuccessfully"
                        } else {
                            "Application status is unavailable"
                        },
                        if launcher_rejected {
                            "The owned Steam launcher returned a nonzero exit status"
                        } else {
                            "The owned process could not be inspected"
                        },
                        if launcher_rejected {
                            "The game state is unconfirmed; the session continues"
                        } else {
                            "The host retains the stream while it assesses the application"
                        },
                    )
                    .for_operation(
                        "application.running",
                        streaming_host_sdk::logging::FailureAction::FailOperation,
                    ),
                );
                Err(error.into())
            }
        }
    }
    fn cleanup(&mut self) -> streaming_host_sdk::lifecycle::CleanupResult {
        self.placement.take();
        let ok = self
            .running
            .take()
            .is_none_or(|mut running| running.cleanup());
        if ok {
            Ok(())
        } else {
            Err(streaming_host_sdk::lifecycle::CleanupFailure::new(
                "Application processes or preparation cleanup did not complete",
            ))
        }
    }
}
#[cfg(test)]
mod tests {
    use super::super::{lock_test_preparation, wait_for_test_preparation_cleanup};
    use super::*;

    #[test]
    fn frame_generation_activates_limiter_and_explicit_off_overrides_legacy_mode() {
        let mut settings = crate::config::Settings::default();
        settings.options.insert(
            "frame_limiter_auto_virtual_framegen".into(),
            json!("disabled"),
        );
        for (mode, expected) in [("lossless-scaling", true), ("off", false)] {
            let app = catalog_records(&[json!({
                "uuid": "frame-generation", "name": "Game", "cmd": "true",
                "frame-generation-mode": mode, "lossless-scaling-framegen": true,
                "lossless-scaling-target-fps": 117,
            })])
            .remove(0);
            let policy = frame_limiter::Policy::read(&settings, None).unwrap();
            let context = app.limiter_context(60);
            assert_eq!(policy.requested(context), expected);
            assert_eq!(
                context.resolve_rate(None).unwrap().millihertz(),
                if expected { 117_000 } else { 60_000 }
            );
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn direct_hdr_launch_preserves_explicit_values_and_skips_proton_defaults() {
        let logger = Logger::with_diagnostics(|_| Ok(()));
        for (steam, color, explicit, expected) in [
            ("", LaunchColor::WaylandHdr, Some("0"), Some("0")),
            ("", LaunchColor::Sdr10, None, None),
            ("", LaunchColor::Hdr, None, None),
            ("427", LaunchColor::WaylandHdr, None, None),
        ] {
            let mut app = catalog_records(&[
                json!({"uuid":"color-test", "name":"Game", "cmd":"true", "steam-id":steam}),
            ])
            .remove(0);
            if let Some(value) = explicit {
                app.environment
                    .insert("ENABLE_HDR_WSI".into(), value.into());
            }
            let provider =
                Provider::new(app, vec![], logger.clone(), None).with_launch_color(Some(color));
            let env = provider.app.environment_at("RUNNING");
            assert_eq!(env.get("ENABLE_HDR_WSI").map(String::as_str), expected);
            for key in ["PROTON_ENABLE_HDR", "PROTON_ENABLE_WAYLAND", "DXVK_HDR"] {
                assert!(!env.contains_key(key));
            }
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn frame_limiter_reaches_the_owned_child_and_recovers_after_soft_failure() {
        use std::sync::atomic::AtomicBool;
        use streaming_host_sdk::{
            application::{ApplicationProvider, LaunchRequest},
            lifecycle::ProviderScope,
            outcome::Completion,
        };

        let mut settings = crate::config::Settings::default();
        settings
            .options
            .insert("frame_limiter_enable".into(), json!(true));
        let logger = Logger::with_diagnostics(|_| Err(std::io::Error::other("sink unavailable")));
        let scope = ProviderScope::new(logger.clone());

        for (selected, limit, expected) in [
            ("unavailable", 0.0_f64, None),
            ("proton", 0.0, Some(("60", "60"))),
            ("proton", 59.94, Some(("60", "59.94"))),
        ] {
            settings
                .options
                .insert("frame_limiter_provider".into(), json!(selected));
            settings
                .options
                .insert("frame_limiter_fps_limit".into(), json!(limit));
            let dir = std::env::temp_dir().join(format!(
                "vibeshine-frame-limiter-{}-{selected}-{}",
                std::process::id(),
                limit.to_bits(),
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let cmd = if expected.is_some() {
                r#"printf '%s:%s:%s' "$DXVK_FRAME_RATE" "$VKD3D_FRAME_RATE" "$ENABLE_HDR_WSI" > cap; exec sleep 30"#
            } else {
                "printf fallback > cap; exec sleep 30"
            };
            let app = catalog_records(&[json!({
                "uuid": "frame-limiter-test", "name": "Game", "cmd": cmd,
                "working-dir": dir, "exit-timeout": 0
            })])
            .remove(0);
            let request = LaunchRequest::new(app.id, Arc::new(AtomicBool::new(false)));
            let backend = Arc::<OnceLock<_>>::default();
            let mut provider = Provider::new(app, vec![], logger.clone(), None)
                .with_limiter(
                    frame_limiter::Policy::read(&settings, None),
                    60,
                    backend.clone(),
                )
                .with_launch_color(Some(LaunchColor::WaylandHdr));
            let launch =
                Completion::run(|decision| provider.launch(&request, &scope.context(), decision));
            assert!(launch.result.is_ok());
            assert!(launch.decision.check_result(true).is_ok());
            let deadline = Instant::now() + Duration::from_secs(2);
            let output = loop {
                if let Ok(value) = std::fs::read_to_string(dir.join("cap"))
                    && !value.is_empty()
                {
                    break value;
                }
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(10));
            };
            if let Some((dxvk, vkd3d)) = expected {
                let wsi = std::env::var("ENABLE_HDR_WSI")
                    .ok()
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| "1".into());
                assert_eq!(output, format!("{dxvk}:{vkd3d}:{wsi}"));
                assert_eq!(backend.get(), Some(&frame_limiter::Backend::Proton));
            } else {
                assert_eq!(output, "fallback");
                assert_eq!(backend.get(), None);
            }
            provider.cleanup().unwrap();
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn steam_launcher_failure_is_reported_once_without_claiming_game_exit() {
        use streaming_host_sdk::{
            application::{ApplicationProvider, LaunchRequest},
            lifecycle::ProviderScope,
            logging::FailureAction,
            outcome::{Completion, Disposition},
        };
        for (code, sink_fails) in [(9, false), (9, true), (0, false)] {
            let logger = Logger::with_diagnostics(move |_| {
                if sink_fails {
                    Err(std::io::Error::other("sink unavailable"))
                } else {
                    Ok(())
                }
            });
            let app = catalog_records(&[json!({"uuid":"steam-launcher-test", "name":"Fake Steam", "cmd":format!("sleep 0.3; exit {code}"), "steam-id":"42"})]).remove(0);
            let mut provider = Provider::new(app.clone(), vec![], logger.clone(), None);
            let scope = ProviderScope::new(logger);
            let request = LaunchRequest::new(app.id, Arc::new(AtomicBool::new(false)));
            let launch =
                Completion::run(|decision| provider.launch(&request, &scope.context(), decision));
            assert!(launch.result.is_ok());
            assert!(launch.decision.check_result(true).is_ok());
            thread::sleep(Duration::from_millis(450));
            let first = Completion::run(|decision| provider.poll_exit(decision));
            if code == 0 {
                assert_eq!(first.result.unwrap(), None);
                assert_eq!(first.decision.disposition(), Disposition::Fulfilled);
            } else {
                assert!(first.result.is_err());
                assert!(first.decision.check_result(false).is_ok());
                assert_eq!(
                    first.decision.disposition(),
                    Disposition::Changed(FailureAction::FailOperation)
                );
                let warning = first.decision.explanation().unwrap();
                assert!(warning.reason.contains("nonzero"));
                assert!(warning.outcome.contains("session continues"));
            }
            let next = Completion::run(|decision| provider.poll_exit(decision));
            assert_eq!(next.result.unwrap(), None);
            assert!(next.decision.check_result(true).is_ok());
            assert!(provider.cleanup().is_ok());
        }
    }

    #[test]
    fn steam_launcher_failure_does_not_end_the_host_session() {
        use crate::moonlight::application;
        use streaming_host_sdk::{
            application::LaunchRequest, lifecycle::ResourceReuse, logging::Diagnostic,
        };
        let (send, receive) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |diagnostic| {
            if let Diagnostic::Warning(warning) = diagnostic {
                let _ = send.send(warning.clone());
            }
            Ok(())
        });
        let app = catalog_records(&[json!({"uuid":"steam-adapter-test", "name":"Fake Steam", "cmd":"sleep 0.3; exit 9", "steam-id":"42"})]).remove(0);
        let mut running = application::launch(
            Provider::new(app.clone(), vec![], logger.clone(), None),
            LaunchRequest::new(app.id, Arc::new(AtomicBool::new(false))),
            logger,
            ResourceReuse::Independent,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            assert_eq!(running.poll_exit(), None);
            if let Ok(warning) = receive.try_recv()
                && warning.warning == "Steam launcher exited unsuccessfully"
            {
                assert_eq!(warning.operation, "application.running");
                break;
            }
            assert!(Instant::now() < deadline, "missing launcher diagnostic");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(running.poll_exit(), None);
    }

    #[test]
    fn owned_process_exit_status_reaches_application_adapter() {
        use crate::moonlight::application;
        use streaming_host_sdk::{application::LaunchRequest, lifecycle::ResourceReuse};
        for (command, expected) in [
            ("sleep 0.3; exit 0", ApplicationExit::Success),
            ("sleep 0.3; exit 7", ApplicationExit::Unsuccessful),
        ] {
            let app = catalog_records(&[json!({"uuid":"exit-status", "name":"Exit status", "cmd":command, "auto-detach":false, "wait-all":false, "exit-timeout":0})]).remove(0);
            let logger = Logger::stderr("owned exit test");
            let mut running = application::launch(
                Provider::new(app.clone(), vec![], logger.clone(), None),
                LaunchRequest::new(app.id, Arc::new(AtomicBool::new(false))),
                logger,
                ResourceReuse::Independent,
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(4);
            let exit = loop {
                if let Some(exit) = running.poll_exit() {
                    break Some(exit);
                }
                if Instant::now() >= deadline {
                    break None;
                }
                thread::sleep(Duration::from_millis(10));
            };
            assert_eq!(exit, Some(expected));
        }
    }
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};
    #[test]
    fn catalog_ids_survive_reordering_and_names_are_xml_safe() {
        let a = json!({"uuid":"one", "name":"A & <game>", "cmd":"true"});
        let b = json!({"uuid":"two", "name":"Two", "cmd":["true"]});
        let first = catalog_records(&[a.clone(), b.clone()]);
        let second = catalog_records(&[b, a]);
        assert_eq!(
            first.iter().map(|a| a.id).collect::<Vec<_>>(),
            second.iter().map(|a| a.id).collect::<Vec<_>>()
        );
        assert_eq!(first.len(), 2);
        assert!(first.iter().all(|a| a.id > 1));
        assert!(xml(&first, false).contains("A &amp; &lt;game&gt;"));
        assert_eq!(
            xml(&first, false)
                .matches("<IsHdrSupported>0</IsHdrSupported>")
                .count(),
            first.len() + 1
        );
        assert_eq!(
            xml(&first, true)
                .matches("<IsHdrSupported>1</IsHdrSupported>")
                .count(),
            first.len() + 1
        );
        assert!(
            catalog_records(&[
                json!({"uuid":"one","name":"x","cmd":"a"}),
                json!({"uuid":"one","name":"x","cmd":"b"})
            ])
            .is_empty()
        );
    }
    #[test]
    fn blank_launcher_ids_keep_local_process_ownership() {
        for (steam, lutris) in [("", ""), ("  ", "\t")] {
            let app = catalog_records(&[json!({"uuid":"blank-ids", "name":"Local", "cmd":"sleep 30", "steam-id":steam, "lutris-id":lutris})]).remove(0);
            assert!(!app.external_launcher);
            assert_eq!(app.steam_id, None);
            let mut running = Running::new(&app, &Logger::stderr("blank launcher identity test"));
            running.start(&app, &[], &|| false, &mut None).unwrap();
            assert!(running.anchor.is_some());
            assert!(running.cleanup());
        }
        for record in [
            json!({"uuid":"steam", "name":"Steam", "cmd":"true", "steam-id":"123"}),
            json!({"uuid":"lutris", "name":"Lutris", "cmd":"true", "lutris-id":"game"}),
            json!({"uuid":"steam-cmd", "name":"Steam", "cmd":"steam game", "steam-id":""}),
        ] {
            assert!(catalog_records(&[record]).remove(0).external_launcher);
        }
    }

    #[test]
    fn local_command_starts_and_failed_command_is_reported() {
        let logger = Logger::stderr("library test");
        let cancel = AtomicBool::new(false);
        let apps = catalog_records(&[json!({"uuid":"x", "name":"X", "cmd":"exit 7"})]);
        let mut running = Running::new(&apps[0], &logger);
        assert!(
            running
                .start(&apps[0], &[], &|| cancel.load(Ordering::Acquire), &mut None)
                .is_err()
        );
        let apps = catalog_records(&[json!({"uuid":"y", "name":"Y", "cmd":"sleep 3"})]);
        let mut running = Running::new(&apps[0], &logger);
        assert!(
            running
                .start(&apps[0], &[], &|| cancel.load(Ordering::Acquire), &mut None)
                .is_ok()
        );
        running.exit_timeout = 0;
    }
    #[test]
    fn group_survives_launcher_exit_and_is_retired_without_killing_an_unrelated_process() {
        let logger = Logger::stderr("library test");
        let apps = catalog_records(&[
            json!({"uuid":"group", "name":"X", "cmd":"sleep 30 &", "auto-detach":false, "wait-all":true, "exit-timeout":0}),
        ]);
        let mut unrelated = Command::new("sleep").arg("30").spawn().unwrap();
        let mut running = Running::new(&apps[0], &logger);
        running.start(&apps[0], &[], &|| false, &mut None).unwrap();
        let group = running.anchor.as_ref().unwrap().id();
        assert!(group_has_members(group));
        assert_eq!(running.poll_exit().unwrap(), None);
        assert!(running.cleanup());
        assert!(unrelated.try_wait().unwrap().is_none());
        unrelated.kill().unwrap();
        unrelated.wait().unwrap();
    }
    #[test]
    fn prep_ownership_tracks_retirement_and_explicit_shared_resources() {
        let _serial = lock_test_preparation();
        let logger = Logger::stderr("prep ownership test");
        let apps = catalog_records(&[
            json!({"uuid":"ownership-a", "name":"A", "cmd":"true", "prep-cmd":[{"do":"true", "undo":"false", "resource":"ownership-test-display"}]}),
            json!({"uuid":"ownership-b", "name":"B", "cmd":"true", "prep-cmd":[{"do":"true # different", "undo":"true # different", "resource":"ownership-test-display"}]}),
            json!({"uuid":"ownership-c", "name":"C", "cmd":"true", "prep-cmd":[{"do":"true", "undo":"true"}]}),
            json!({"uuid":"ownership-d", "name":"D", "cmd":"true"}),
        ]);
        let find = |name: &str| apps.iter().find(|app| app.name == name).unwrap();
        let (a, b, c, d) = (find("A"), find("B"), find("C"), find("D"));
        let mut first = Running::new(a, &logger);
        first.start(a, &[], &|| false, &mut None).unwrap();
        let mut different = Running::new(c, &logger);
        assert!(different.start(c, &[], &|| false, &mut None).is_err());
        let mut no_prep = Running::new(d, &logger);
        no_prep.start(d, &[], &|| false, &mut None).unwrap();
        assert!(no_prep.cleanup());
        assert!(!first.cleanup());
        let mut shared = Running::new(b, &logger);
        assert!(shared.start(b, &[], &|| false, &mut None).is_err());
        different.start(c, &[], &|| false, &mut None).unwrap();
        assert!(different.cleanup());
    }

    #[test]
    fn unspawned_preparation_does_not_run_undo_or_fence_retry() {
        let _serial = lock_test_preparation();
        let warnings = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = warnings.clone();
        let logger = Logger::with_diagnostics(move |event| {
            if let streaming_host_sdk::logging::Diagnostic::Warning(warning) = event {
                recorded.lock().unwrap().push(warning.clone());
            }
            Ok(())
        });
        let dir =
            std::env::temp_dir().join(format!("vibeshine-missing-prep-{}", std::process::id()));
        let app = catalog_records(&[json!({"uuid":"missing-prep", "name":"Missing", "working-dir":dir, "cmd":"true", "prep-cmd":[{"do":"printf prepared > prepared", "undo":"printf undone > undone"}]})]).remove(0);
        let mut first = Running::new(&app, &logger);
        assert!(first.start(&app, &[], &|| false, &mut None).is_err());
        assert!(first.undo.is_empty());
        assert!(first.cleanup());
        let warnings = warnings.lock().unwrap();
        let warning = warnings
            .iter()
            .find(|w| w.warning == "Application preparation process could not start")
            .unwrap();
        assert!(warning.reason.contains("NotFound"));
        assert!(warning.outcome.contains("needs no rollback"));
        assert!(!warning.reason.contains(dir.to_str().unwrap()));
        drop(warnings);
        let mut retry = Running::new(&app, &logger);
        std::fs::create_dir_all(&dir).unwrap();
        retry.start(&app, &[], &|| false, &mut None).unwrap();
        assert_eq!(std::fs::read(dir.join("prepared")).unwrap(), b"prepared");
        assert!(retry.cleanup());
        assert_eq!(std::fs::read(dir.join("undone")).unwrap(), b"undone");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn global_claim_releases_and_failed_acquisition_rolls_back() {
        use streaming_host_sdk::lifecycle::ResourceReuse;
        let _serial = lock_test_preparation();
        let logger = Logger::stderr("global prep claims");
        let apps = catalog_records(&[
            json!({"uuid":"global-claim-a", "name":"A", "cmd":"true", "prep-cmd":[{"do":"true", "undo":"false"}]}),
            json!({"uuid":"global-claim-b", "name":"B", "cmd":"true", "prep-cmd":[{"do":"true", "undo":"true"}]}),
        ]);
        let a = apps.iter().find(|app| app.name == "A").unwrap();
        let b = apps.iter().find(|app| app.name == "B").unwrap();
        let global = global_prep(Some(&json!([{"do":"true", "undo":"true"}]))).unwrap();
        let mut first = Running::new(a, &logger);
        first.start(a, &global, &|| false, &mut None).unwrap();
        assert!(!first.cleanup());
        let mut second = Running::new(b, &logger);
        second.start(b, &global, &|| false, &mut None).unwrap();
        assert!(second.cleanup());
        let blocked = ResourceReuse::AfterRelease(GLOBAL_PREP.into())
            .claim(&logger)
            .unwrap();
        let mut attempt = Running::new(b, &logger);
        assert!(attempt.start(b, &global, &|| false, &mut None).is_err());
        ResourceReuse::AfterRelease(local_prep(b))
            .claim(&logger)
            .unwrap()
            .confirm_release();
        blocked.confirm_release();
        second.start(b, &global, &|| false, &mut None).unwrap();
        assert!(second.cleanup());
    }

    #[test]
    fn adapter_fences_different_commands_until_async_undo_finishes() {
        use crate::moonlight::application;
        use streaming_host_sdk::{application::LaunchRequest, lifecycle::ResourceReuse};
        let _serial = lock_test_preparation();
        let dir =
            std::env::temp_dir().join(format!("vibeshine-prep-retire-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let apps = catalog_records(&[
            json!({"uuid":"retire-a", "name":"A", "working-dir":dir, "cmd":"true", "prep-cmd":[{"do":"printf old > state", "undo":"(touch undo-started; while [ ! -f release ]; do sleep .02; done; printf retired > state) &"}]}),
            json!({"uuid":"retire-b", "name":"B", "working-dir":dir, "cmd":"true", "prep-cmd":[{"do":"printf new > state", "undo":"true"}]}),
        ]);
        let a = apps.iter().find(|app| app.name == "A").unwrap();
        let b = apps.iter().find(|app| app.name == "B").unwrap();
        let logger = Logger::stderr("async preparation retirement");
        let launch = |app: &App| {
            application::launch(
                Provider::new(app.clone(), vec![], logger.clone(), None),
                LaunchRequest::new(app.id, Arc::new(AtomicBool::new(false))),
                logger.clone(),
                ResourceReuse::Independent,
            )
        };
        let first = launch(a).unwrap();
        drop(first);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !dir.join("undo-started").exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(dir.join("undo-started").exists());
        assert!(matches!(launch(b), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock));
        assert_eq!(std::fs::read(dir.join("state")).unwrap(), b"old");
        let mut attempts = 0;
        let second = application::launch_for_play(
            || {
                attempts += 1;
                if attempts == 2 {
                    std::fs::write(dir.join("release"), b"").unwrap();
                }
                Provider::new(b.clone(), vec![], logger.clone(), None)
            },
            LaunchRequest::new(b.id, Arc::new(AtomicBool::new(false))),
            logger.clone(),
            ResourceReuse::Independent,
            deadline,
        )
        .unwrap();
        assert!(attempts >= 2);
        assert_eq!(std::fs::read(dir.join("state")).unwrap(), b"new");
        drop(second);
        wait_for_test_preparation_cleanup();
        assert_eq!(std::fs::read(dir.join("state")).unwrap(), b"new");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unavailable_group_inspection_does_not_block_retirement_caller() {
        let _serial = lock_test_preparation();
        let mut group = PrepGroup::new().unwrap();
        let start = Instant::now();
        assert!(!group.retire_with(Duration::from_millis(40), |_| true));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(group.anchor.is_some());
        assert!(group.retire(Duration::from_secs(1)));
    }

    #[test]
    fn pending_setup_only_defers_overlapping_undo_and_prior_unknown_work() {
        let _serial = lock_test_preparation();
        let dir =
            std::env::temp_dir().join(format!("vibeshine-setup-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = catalog_records(&[json!({"uuid":"setup-order", "name":"Order", "working-dir":dir, "cmd":"true", "prep-cmd":[
            {"do":"true", "undo":"touch after_unknown", "resource":"other"},
            {"do":"true", "undo":"touch unknown"},
            {"do":"true", "undo":"touch stuck", "resource":"stuck"},
            {"do":"true", "undo":"touch independent", "resource":"free"}
        ]})]).remove(0);
        let mut running = Running::new(&app, &Logger::stderr("setup order"));
        running.start(&app, &[], &|| false, &mut None).unwrap();
        let hold = Arc::new(AtomicBool::new(true));
        running
            .prep_groups
            .get_mut(&Some("stuck".into()))
            .unwrap()
            .inspection_hold = Some(hold.clone());
        let cleanup = thread::spawn(move || running.cleanup());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !dir.join("independent").exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(dir.join("independent").exists());
        assert!(!dir.join("stuck").exists());
        assert!(!dir.join("unknown").exists());
        assert!(!dir.join("after_unknown").exists());
        hold.store(false, Ordering::Release);
        assert!(cleanup.join().unwrap());
        assert!(dir.join("stuck").exists());
        assert!(dir.join("unknown").exists());
        assert!(dir.join("after_unknown").exists());
        let mut retry = Running::new(&app, &Logger::stderr("setup order retry"));
        retry.start(&app, &[], &|| false, &mut None).unwrap();
        assert!(retry.cleanup());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pending_undo_preserves_order_and_runs_independent_undo() {
        let _serial = lock_test_preparation();
        let dir = std::env::temp_dir().join(format!("vibeshine-undo-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = catalog_records(&[json!({"uuid":"undo-order", "name":"Order", "working-dir":dir, "cmd":"true", "prep-cmd":[
            {"do":"true", "undo":"touch later", "resource":"local-order"},
            {"do":"true", "undo":"touch first", "resource":"local-order"}
        ]})]).remove(0);
        let global = global_prep(Some(
            &json!([{"do":"true", "undo":"touch independent", "resource":"global-order"}]),
        ))
        .unwrap();
        let mut running = Running::new(&app, &Logger::stderr("undo order"));
        running.start(&app, &global, &|| false, &mut None).unwrap();
        let hold = Arc::new(AtomicBool::new(true));
        *PREP_INSPECTION_HOLD.lock().unwrap() = Some(hold.clone());
        let cleanup = thread::spawn(move || running.cleanup());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !dir.join("independent").exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(dir.join("first").exists());
        assert!(dir.join("independent").exists());
        assert!(!dir.join("later").exists());
        hold.store(false, Ordering::Release);
        assert!(cleanup.join().unwrap());
        assert!(dir.join("later").exists());
        *PREP_INSPECTION_HOLD.lock().unwrap() = None;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn delayed_retirement_allows_late_relaunch_and_independent_launch() {
        use crate::moonlight::application;
        use streaming_host_sdk::application::LaunchRequest;
        let _serial = lock_test_preparation();
        let apps = catalog_records(&[
            json!({"uuid":"delayed-inspection-a", "name":"A", "cmd":"true", "prep-cmd":[{"do":"true", "undo":"true", "resource":"display"}]}),
            json!({"uuid":"delayed-inspection-b", "name":"B", "cmd":"true"}),
            json!({"uuid":"delayed-inspection-c", "name":"C", "cmd":"true", "prep-cmd":[{"do":"true", "resource":"audio"}]}),
            json!({"uuid":"delayed-inspection-d", "name":"D", "cmd":"true", "prep-cmd":[{"do":"true", "resource":"display"}]}),
            json!({"uuid":"delayed-inspection-e", "name":"E", "cmd":"true", "prep-cmd":[{"do":"true"}]}),
        ]);
        let a = apps.iter().find(|a| a.name == "A").unwrap();
        let b = apps.iter().find(|a| a.name == "B").unwrap();
        let logger = Logger::stderr("delayed prep retirement");
        let hold = Arc::new(AtomicBool::new(true));
        *PREP_INSPECTION_HOLD.lock().unwrap() = Some(hold.clone());
        let launch = |app: &App| {
            application::launch(
                Provider::new(app.clone(), vec![], logger.clone(), None),
                LaunchRequest::new(app.id, Arc::new(AtomicBool::new(false))),
                logger.clone(),
                resource(app),
            )
        };
        let first = launch(a).unwrap();
        *PREP_INSPECTION_HOLD.lock().unwrap() = None;
        drop(first);
        thread::sleep(Duration::from_millis(350));
        assert!(launch(a).is_err());
        drop(launch(b).unwrap());
        let find = |name| apps.iter().find(|app| app.name == name).unwrap();
        assert!(launch(find("D")).is_err());
        assert!(launch(find("E")).is_err());
        drop(launch(find("C")).unwrap());
        hold.store(false, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(5);
        let retry = loop {
            if let Ok(session) = launch(a) {
                break session;
            }
            assert!(
                Instant::now() < deadline,
                "late retirement kept the application fenced"
            );
            thread::sleep(Duration::from_millis(25));
        };
        drop(retry);
        wait_for_test_preparation_cleanup();
    }

    #[test]
    fn cancelled_launch_skips_preparation_and_detached_commands_before_retry() {
        use streaming_host_sdk::{
            application::{ApplicationProvider, LaunchRequest},
            lifecycle::ProviderScope,
            outcome::Completion,
        };
        let _serial = lock_test_preparation();
        let dir =
            std::env::temp_dir().join(format!("vibeshine-cancel-start-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let logger = Logger::with_diagnostics(|_| Err(std::io::Error::other("sink unavailable")));
        for prep in [true, false] {
            let mut app = catalog_records(&[json!({
                "uuid": "cancel-start", "name": "Cancel", "working-dir": dir,
                "prep-cmd": [{"undo": "touch rollback"}],
                "detached": ["touch detached"]
            })])
            .remove(0);
            if !prep {
                app.prep.clear();
            }
            let request = LaunchRequest::new(app.id, Arc::new(AtomicBool::new(false)));
            request.cancel_attempt();
            let scope = ProviderScope::new(logger.clone());
            let mut provider = Provider::new(app, vec![], logger.clone(), None);
            let launch =
                Completion::run(|decision| provider.launch(&request, &scope.context(), decision));
            assert!(launch.result.is_err());
            assert!(launch.decision.check_result(false).is_ok());
            let warning = launch.decision.explanation().unwrap();
            assert!(warning.reason.contains("cancelled"));
            provider.cleanup().unwrap();
        }
        let app = catalog_records(&[json!({
            "uuid": "cancel-start", "name": "Retry", "working-dir": dir,
            "prep-cmd": [{"do": "touch prepared", "undo": "touch retired"}],
            "detached": ["touch started"]
        })])
        .remove(0);
        let mut running = Running::new(&app, &logger);
        running.start(&app, &[], &|| false, &mut None).unwrap();
        assert!(running.cleanup());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !dir.join("started").exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        for file in ["prepared", "started", "retired"] {
            assert!(dir.join(file).exists());
        }
        assert!(!dir.join("rollback").exists());
        assert!(!dir.join("detached").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cancelled_preparation_signals_its_owned_group() {
        let _serial = lock_test_preparation();
        let dir =
            std::env::temp_dir().join(format!("vibeshine-cancel-prep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = catalog_records(&[json!({"uuid":"cancel-prep", "name":"Cancel", "working-dir":dir, "cmd":"true", "prep-cmd":[{"do":"(touch started; while [ ! -f release ]; do sleep .02; done; touch escaped) & wait", "undo":"true"}]})]).remove(0);
        let mut running = Running::new(&app, &Logger::stderr("cancel prep"));
        assert!(
            running
                .start(&app, &[], &|| dir.join("started").exists(), &mut None)
                .is_err()
        );
        assert!(running.cleanup());
        std::fs::write(dir.join("release"), b"").unwrap();
        thread::sleep(Duration::from_millis(100));
        assert!(!dir.join("escaped").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn setup_background_helper_is_retired_before_undo() {
        let _serial = lock_test_preparation();
        let dir =
            std::env::temp_dir().join(format!("vibeshine-prep-helper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = catalog_records(&[json!({"uuid":"prep-helper", "name":"Helper", "working-dir":dir, "cmd":"true", "prep-cmd":[{"do":"(touch helper-started; while [ ! -f release ]; do sleep .02; done; printf late > state) &", "undo":"printf undo > state"}]})]).remove(0);
        let mut running = Running::new(&app, &Logger::stderr("setup helper"));
        running.start(&app, &[], &|| false, &mut None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !dir.join("helper-started").exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(dir.join("helper-started").exists());
        assert!(running.cleanup());
        std::fs::write(dir.join("release"), b"").unwrap();
        thread::sleep(Duration::from_millis(100));
        assert_eq!(std::fs::read(dir.join("state")).unwrap(), b"undo");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn identical_relative_scripts_in_distinct_directories_do_not_share_failed_claims() {
        let _serial = lock_test_preparation();
        let logger = Logger::stderr("relative prep");
        let root =
            std::env::temp_dir().join(format!("vibeshine-relative-prep-{}", std::process::id()));
        let a_dir = root.join("a");
        let b_dir = root.join("b");
        std::fs::create_dir_all(&a_dir).unwrap();
        std::fs::create_dir_all(&b_dir).unwrap();
        for dir in [&a_dir, &b_dir] {
            std::fs::write(dir.join("setup"), b"exit 0\n").unwrap();
        }
        let apps = catalog_records(&[
            json!({"uuid":"relative-a", "name":"A", "working-dir":a_dir, "cmd":"true", "prep-cmd":[{"do":"sh setup", "undo":"false"}]}),
            json!({"uuid":"relative-b", "name":"B", "working-dir":b_dir, "cmd":"true", "prep-cmd":[{"do":"sh setup", "undo":"false"}]}),
        ]);
        let a = apps.iter().find(|app| app.name == "A").unwrap();
        let b = apps.iter().find(|app| app.name == "B").unwrap();
        let mut first = Running::new(a, &logger);
        first.start(a, &[], &|| false, &mut None).unwrap();
        assert!(!first.cleanup());
        let mut second = Running::new(b, &logger);
        second.start(b, &[], &|| false, &mut None).unwrap();
        assert!(!second.cleanup());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn panic_after_no_undo_spawn_fences_owner() {
        let _serial = lock_test_preparation();
        let logger = Logger::stderr("panic prep");
        let dir = std::env::temp_dir().join(format!("vibeshine-panic-prep-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let app = catalog_records(&[json!({
            "uuid": "panic-no-undo", "name": "Panic", "cmd": "true", "working-dir": dir,
            "prep-cmd": [{"do": "touch started; exec sleep 5"}]
        })])
        .remove(0);
        let mut first = Running::new(&app, &logger);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // Cancellation is also checked before spawn. Exercise the case
            // where the preparation command has already changed the system.
            first.start(
                &app,
                &[],
                &|| {
                    if dir.join("started").exists() {
                        panic!("injected panic after spawn");
                    }
                    false
                },
                &mut None,
            )
        }));
        assert!(outcome.is_err());
        assert!(dir.join("started").exists());
        assert!(first.cleanup());
        let mut retry = Running::new(&app, &logger);
        assert!(retry.start(&app, &[], &|| false, &mut None).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_invalid_shared_preparation_identity() {
        assert!(Prep::parse(&json!({"do":"true", "resource":"bad resource"})).is_err());
        assert!(Prep::parse(&json!({"do":"true", "resource":7})).is_err());
        assert!(Prep::parse(&json!({"do":"true", "resource":"display.main-1"})).is_ok());
    }

    #[test]
    fn provider_launch_completion_and_cleanup_restore_the_owned_setup() {
        let _serial = lock_test_preparation();
        use crate::moonlight::application;
        use streaming_host_sdk::{application::LaunchRequest, lifecycle::ResourceReuse};
        let dir = std::env::temp_dir().join(format!(
            "vibeshine-library-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(target_os="linux")]
        let app = catalog_records(&[json!({
            "uuid":"provider","name":"Provider","working-dir":dir.to_str().unwrap(),
            "cmd":"cat /proc/self/status > main-id; printf started > started; sleep 0.3; printf done > ended",
            "auto-detach":false,"wait-all":false,"exit-timeout":0,
            "prep-cmd":[{"do":"cat /proc/self/status > prep-id; printf prep > prepared # provider-lifecycle",
                 "undo":"cat /proc/self/status > cleanup-id; printf undo > undone # provider-lifecycle"}]
        })]).remove(0);
        #[cfg(not(target_os="linux"))]
        let app = catalog_records(&[json!({"uuid":"provider", "name":"Provider", "working-dir":dir.to_str().unwrap(), "cmd":"printf started > started; sleep 0.3; printf done > ended", "auto-detach":false, "wait-all":false, "exit-timeout":0, "prep-cmd":[{"do":"printf prep > prepared # provider-lifecycle", "undo":"printf undo > undone # provider-lifecycle"}]} )]).remove(0);
        let logger = Logger::stderr("library provider test");
        let key = format!(
            "library-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let launch = || {
            application::launch(
                Provider::new(app.clone(), vec![], logger.clone(), None),
                LaunchRequest::new(app.id, Arc::new(AtomicBool::new(false))),
                logger.clone(),
                ResourceReuse::AfterRelease(key.clone()),
            )
            .unwrap()
        };
        let mut session = launch();
        assert!(dir.join("prepared").exists());
        assert!(dir.join("started").exists());
        let deadline = Instant::now() + Duration::from_secs(4);
        while session.poll_exit().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        assert!(dir.join("ended").exists());
        drop(session);
        let deadline = Instant::now() + Duration::from_secs(4);
        while !dir.join("undone").exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        assert!(dir.join("undone").exists());
        #[cfg(target_os = "linux")]
        for stage in ["prep-id", "main-id", "cleanup-id"] {
            let uid = rustix::process::getuid().as_raw();
            let status = std::fs::read_to_string(dir.join(stage)).unwrap();
            assert!(status.contains(&format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n")));
            assert!(status.contains("NoNewPrivs:\t1\n"));
            assert!(status.contains("CapEff:\t0000000000000000\n"));
        }
        let retry = loop {
            if Instant::now() >= deadline {
                panic!("application resource remained fenced after cleanup");
            }
            match application::launch(
                Provider::new(app.clone(), vec![], logger.clone(), None),
                LaunchRequest::new(app.id, Arc::new(AtomicBool::new(false))),
                logger.clone(),
                ResourceReuse::AfterRelease(key.clone()),
            ) {
                Ok(s) => break s,
                Err(_) => thread::sleep(Duration::from_millis(25)),
            }
        };
        drop(retry);
        // Wait for actual retirement before deleting the directory or letting
        // another test attempt to acquire the shared preparation gate.
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            if let Ok(claim) = ResourceReuse::AfterRelease(key.clone()).claim(&logger) {
                claim.confirm_release();
                break;
            }
            assert!(Instant::now() < deadline, "retry cleanup remained fenced");
            thread::sleep(Duration::from_millis(25));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn failed_preparation_runs_its_own_undo() {
        let _serial = lock_test_preparation();
        let dir = std::env::temp_dir().join(format!(
            "vibeshine-prep-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let app = catalog_records(&[json!({"uuid":"prep", "name":"Prep", "working-dir":dir.to_str().unwrap(), "cmd":"true", "prep-cmd":[{"do":"printf before > prepared; exit 1", "undo":"printf after > undone"}]})]).remove(0);
        let mut running = Running::new(&app, &Logger::stderr("prep test"));
        assert!(running.start(&app, &[], &|| false, &mut None).is_err());
        assert!(running.cleanup());
        assert_eq!(std::fs::read(dir.join("prepared")).unwrap(), b"before");
        assert_eq!(std::fs::read(dir.join("undone")).unwrap(), b"after");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn launch_plan_only_reaches_the_selected_main_process_and_rechecks_after_prep() {
        use crate::moonlight::extensions::Leased;
        use streaming_host_sdk::{
            application::{ApplicationProvider, LaunchRequest},
            lifecycle::ProviderScope,
            outcome::Completion,
            session::processing::LaunchPlan,
        };

        let _serial = lock_test_preparation();
        let dir = std::env::temp_dir().join(format!(
            "streaming-host-launch-plan-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let logger = Logger::stderr("game-launch-plan");
        let inherited = || std::env::var("SDL_VIDEO_MINIMIZE_ON_FOCUS_LOSS").ok();
        let before = inherited();
        let unchanged = format!("{},1", before.as_deref().unwrap_or_default());
        let selected = format!("{},1", before.as_deref().unwrap_or("0"));
        let action = |file: &str| {
            format!(
                r#"printf '%s,%s' "$SDL_VIDEO_MINIMIZE_ON_FOCUS_LOSS" "$SDL_RENDER_VSYNC" > {file}"#
            )
        };
        let mut sessions = Vec::new();
        for (name, revoke) in [("selected", false), ("revoked", true)] {
            let path = dir.join(name);
            std::fs::create_dir(&path).unwrap();
            let mut app = catalog_records(&[json!({
                "uuid":format!("launch-plan-{name}"), "name":"Game", "working-dir":path,
                "cmd":format!("{}; exec sleep 30", action("game")),
                "prep-cmd":[{"do":format!("{}; n=0; while [ ! -f release ] && [ $n -lt 500 ]; do sleep 0.01; n=$((n+1)); done; test -f release", action("prep")),
                    "undo":action("undo"),"resource":format!("test.launch.{name}")}],
                "detached":[action("detached")], "exit-timeout":0
            })]).remove(0);
            app.environment
                .insert("SDL_RENDER_VSYNC".into(), "1".into());
            let request = LaunchRequest::new(app.id, Arc::new(AtomicBool::new(false)));
            let (lease, grant) = Leased::for_test(LaunchPlan::new(app.id, 9, true, true).unwrap());
            let scope = ProviderScope::new(logger.clone());
            scope.context().reserve(resource(&app)).unwrap();
            let mut provider =
                Provider::new(app, vec![], logger.clone(), None).with_launch_plan(Some(lease));
            let outcome = thread::scope(|threads| {
                threads.spawn(|| {
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while !path.join("prep").exists() && Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(5));
                    }
                    if revoke {
                        grant.store(false, Ordering::Release);
                    }
                    std::fs::write(path.join("release"), "").unwrap();
                    assert!(path.join("prep").exists());
                });
                Completion::run(|decision| provider.launch(&request, &scope.context(), decision))
            });
            outcome.result.unwrap();
            outcome.decision.check_result(true).unwrap();
            assert_eq!(
                outcome
                    .decision
                    .explanation()
                    .unwrap()
                    .reason
                    .contains("grant ended"),
                revoke
            );
            scope.started();
            sessions.push((name, path, revoke, provider, scope));
        }
        // Retiring the revoked session must leave the first game running.
        for (name, path, revoke, mut provider, mut scope) in sessions.into_iter().rev() {
            let exit = Completion::run(|decision| provider.poll_exit(decision));
            assert_eq!(exit.result.unwrap(), None);
            scope.finish_with(|| provider.cleanup());
            scope.drop_owner(provider);
            let expected = if revoke { &unchanged } else { &selected };
            for (file, value) in [
                ("prep", &unchanged),
                ("detached", &unchanged),
                ("game", expected),
                ("undo", &unchanged),
            ] {
                let deadline = Instant::now() + Duration::from_secs(3);
                while std::fs::read_to_string(path.join(file)).as_ref().ok() != Some(value) {
                    assert!(
                        Instant::now() < deadline,
                        "unexpected {name}/{file} settings"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
            }
            assert_eq!(before, inherited());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn launch_plan_does_not_bypass_request_checks_or_cleanup_after_failure() {
        use crate::moonlight::extensions::Leased;
        use streaming_host_sdk::{
            application::{ApplicationProvider, LaunchRequest},
            lifecycle::ProviderScope,
            outcome::Completion,
            session::processing::LaunchPlan,
        };

        let _serial = lock_test_preparation();
        let dir = std::env::temp_dir().join(format!(
            "streaming-host-launch-failure-{}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let logger = Logger::stderr("game-launch-failure");
        let app = catalog_records(&[json!({
            "uuid":"launch-plan-failure", "name":"Game", "working-dir": dir,
            "prep-cmd":[{"do":"echo prepared > prep","undo":"echo retired > undo","resource":"test.launch.failed"}],
            "cmd":"exit 7", "exit-timeout":0
        })]).remove(0);
        for (target, cancelled) in [(1, false), (app.id, true), (app.id, false)] {
            let (lease, _) = Leased::for_test(LaunchPlan::new(app.id, 9, true, true).unwrap());
            let request = LaunchRequest::new(target, Arc::new(AtomicBool::new(cancelled)));
            let mut provider = Provider::new(app.clone(), vec![], logger.clone(), None)
                .with_launch_plan(Some(lease));
            let scope = ProviderScope::new(logger.clone());
            let outcome =
                Completion::run(|decision| provider.launch(&request, &scope.context(), decision));
            assert!(outcome.result.is_err());
            outcome.decision.check_result(false).unwrap();
            provider.cleanup().unwrap();
            let prepared = target == app.id && !cancelled;
            assert_eq!(dir.join("prep").exists(), prepared);
            assert_eq!(dir.join("undo").exists(), prepared);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn apollo_environment_reaches_only_the_launched_processes_for_each_phase() {
        let _serial = lock_test_preparation();
        let dir = std::env::temp_dir().join(format!(
            "streaming-host-apollo-env-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let action = |file: &str| {
            format!(r#"printf '%s %s' "$APOLLO_APP_STATUS" "$SUNSHINE_CLIENT_WIDTH" > {file}"#)
        };
        let mut app = catalog_records(&[
            json!({"uuid":"env","name":"Environment","working-dir":dir.to_str().unwrap(),
            "prep-cmd":[{"do":action("start"),"undo":action("end")}],
            "detached":[action("detached")],"cmd":action("main")}),
        ])
        .pop()
        .unwrap();
        let before = std::env::var_os("APOLLO_APP_STATUS");
        app.environment = crate::client::actions::Environment::from([
            ("APOLLO_APP_STATUS".into(), "STARTING".into()),
            ("SUNSHINE_CLIENT_WIDTH".into(), "2560".into()),
        ]);
        let logger = Logger::stderr("apollo-environment");
        let mut running = Running::new(&app, &logger);
        running.start(&app, &[], &|| false, &mut None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        for (file, status) in [
            ("start", "STARTING"),
            ("detached", "RUNNING"),
            ("main", "RUNNING"),
        ] {
            let expected = format!("{status} 2560");
            while std::fs::read_to_string(dir.join(file)).unwrap_or_default() != expected {
                assert!(
                    Instant::now() < deadline,
                    "{file} did not receive the expected environment"
                );
                thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(running.cleanup());
        assert_eq!(
            std::fs::read_to_string(dir.join("end")).unwrap(),
            "TERMINATING 2560"
        );
        assert_eq!(before, std::env::var_os("APOLLO_APP_STATUS"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn commandless_entries_keep_actions_and_undo_but_empty_entries_are_omitted() {
        let _serial = lock_test_preparation();
        let dir = std::env::temp_dir().join(format!(
            "vibeshine-commandless-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let records = [
            json!({"uuid":"prep-only", "name":"Prep", "working-dir":dir.to_str().unwrap(), "prep-cmd":[{"do":"printf prep > prepared", "undo":"printf undo > undone"}]}),
            json!({"uuid":"detached-only", "name":"Detached", "cmd":[], "working-dir":dir.to_str().unwrap(), "detached":["printf detached > detached"]}),
            json!({"uuid":"blank-main", "name":"Blank", "cmd":"  ", "prep-cmd":[{"do":"true"}]}),
            json!({"uuid":"empty", "name":"Empty", "cmd":"", "detached":[" "]}),
        ];
        let apps = catalog_records(&records);
        assert_eq!(apps.len(), 3);
        assert!(apps.iter().all(|app| !app.has_command()));
        let logger = Logger::stderr("commandless test");
        let app = apps.iter().find(|app| app.name == "Prep").unwrap();
        let mut prep = Running::new(app, &logger);
        prep.start(app, &[], &|| false, &mut None).unwrap();
        assert_eq!(prep.poll_exit().unwrap(), None);
        assert!(dir.join("prepared").exists());
        assert!(prep.cleanup());
        assert!(dir.join("undone").exists());
        let app = apps.iter().find(|app| app.name == "Detached").unwrap();
        let mut detached = Running::new(app, &logger);
        detached.start(app, &[], &|| false, &mut None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !dir.join("detached").exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(dir.join("detached").exists());
        assert!(detached.cleanup());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn launch_outcome_explains_ignored_overrides_and_preserves_failures() {
        use streaming_host_sdk::{
            application::{ApplicationProvider, LaunchRequest},
            lifecycle::ProviderScope,
            logging::FailureAction,
            outcome::{Decision, Disposition},
        };
        let logger = Logger::new(|_| Err(std::io::Error::other("sink unavailable")));
        let scope = ProviderScope::new(logger.clone());
        for (command, expected) in [
            ("exit 7", FailureAction::FailOperation),
            ("sleep 1", FailureAction::Degrade),
        ] {
            let app = catalog_records(&[json!({"uuid":"outcome", "name":"Outcome", "cmd":command, "exit-timeout":0, "config-overrides":{"test":true}, "output":"private-file", "display-output":"private-display"})]).remove(0);
            let request = LaunchRequest::new(app.id, Arc::new(AtomicBool::new(false)));
            let mut provider = Provider::new(app, vec![], logger.clone(), None);
            let mut decision = Decision::default();
            let result = provider.launch(&request, &scope.context(), &mut decision);
            assert_eq!(result.is_ok(), expected == FailureAction::Degrade);
            assert_eq!(decision.disposition(), Disposition::Changed(expected));
            assert_eq!(
                decision.explanation().unwrap().operation,
                "application.launch"
            );
            assert!(decision.check_result(result.is_ok()).is_ok());
            if result.is_ok() {
                let explanation = decision.explanation().unwrap();
                assert!(explanation.reason.contains("application output file"));
                assert_eq!(
                    explanation
                        .reason
                        .contains("per-application display output"),
                    cfg!(target_os = "linux")
                );
                assert!(explanation.reason.contains("streaming overrides"));
            }
            let _ = provider.cleanup();
        }
    }

    #[test]
    fn launch_reports_output_and_display_overrides_without_exposing_values() {
        use streaming_host_sdk::{
            application::{ApplicationProvider, LaunchRequest},
            lifecycle::ProviderScope,
            logging::{Diagnostic, FailureAction},
            outcome::{Decision, Disposition},
        };
        for (output, display, other) in [
            (true, false, false),
            (false, true, false),
            (true, true, true),
            (false, false, false),
        ] {
            let (send, receive) = std::sync::mpsc::channel();
            let logger = Logger::with_diagnostics(move |event| {
                send.send(event.clone()).unwrap();
                Ok(())
            });
            let app = catalog_records(&[json!({
                "uuid":"settings", "name":"Settings", "cmd":"sleep 1",
                "exit-timeout":0,
                "output":if output { "/private/path" } else { "" },
                "display-output":if display { "private-display" } else { "" },
                "config-overrides":if other { json!({"test":true}) } else { json!({}) }
            })])
            .remove(0);
            // macOS resolves the output when opening capture. The process
            // provider must report only options it actually discarded.
            #[cfg(target_os = "macos")]
            assert_eq!(
                app.display.output.as_deref(),
                display.then_some("private-display")
            );
            let skipped_display = display && cfg!(target_os = "linux");
            let request = LaunchRequest::new(app.id, Arc::new(AtomicBool::new(false)));
            let mut provider = Provider::new(app, vec![], logger.clone(), None);
            let scope = ProviderScope::new(logger);
            let mut decision = Decision::default();
            assert!(
                provider
                    .launch(&request, &scope.context(), &mut decision)
                    .is_ok()
            );
            assert!(decision.check_result(true).is_ok());
            if output || skipped_display || other {
                assert_eq!(
                    decision.disposition(),
                    Disposition::Changed(FailureAction::Degrade)
                );
                let warning = decision.explanation().unwrap();
                assert_eq!(warning.reason.contains("application output file"), output);
                assert_eq!(
                    warning.outcome.contains("stdout and stderr are discarded"),
                    output
                );
                assert_eq!(
                    warning.reason.contains("per-application display output"),
                    skipped_display
                );
                assert_eq!(
                    warning.outcome.contains("host display selection"),
                    skipped_display
                );
                assert_eq!(warning.reason.contains("streaming overrides"), other);
                assert!(!warning.reason.contains("private"));
                assert!(!warning.outcome.contains("private"));
                assert_eq!(
                    receive.try_recv().unwrap(),
                    Diagnostic::Warning(warning.clone())
                );
            } else {
                assert_eq!(decision.disposition(), Disposition::Fulfilled);
                assert!(receive.try_recv().is_err());
            }
            let _ = provider.cleanup();
        }
    }
}
