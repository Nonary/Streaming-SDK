#[path = "media.rs"]
mod media;

use crate::{
    Database, Error, PluginSettings, VerifiedModule,
    interfaces::{CaptureDiagnostics, EncoderDevice, WorkerAccount, worker_outcome_logger},
};
use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
use std::{
    fs::File,
    io::{BufReader, IoSlice, Seek, Write},
    mem::MaybeUninit,
    net::Shutdown,
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use vibeshine::plugin_cleanup::{CLEANUP_GRACE, warn_within};
use vibeshine_sdk::interfaces::Services;
use vibeshine_sdk::lifecycle::{CleanupFailure, ResourceClaim, ResourceReuse};
#[cfg(test)]
use vibeshine_sdk::logging::worker::forward;
use vibeshine_sdk::logging::{Logger, worker::forward_with_stages};
use vibeshine_sdk::outcome::{Violation, report_violation};
use vibeshine_sdk::state::{ProtectedStateStore, worker};
use vibeshine_sdk::trace::{Outcome, Trace};

#[derive(Default)]
pub(crate) struct Resources<'a> {
    pub network: Option<vibeshine::PluginNetwork>,
    pub encoder: Option<&'a EncoderDevice>,
    /// Separate from the GPU grant. Only an approved encoder session receives it.
    pub encoder_channel: Option<&'a UnixStream>,
    pub settings: Option<std::sync::Arc<dyn worker::SettingsRegistration>>,
    pub services: Option<std::sync::Arc<dyn Services>>,
    pub state: Option<std::sync::Arc<dyn vibeshine_sdk::state::StateStore>>,
    pub observer_error_replies: bool,
    pub stdio_settings: bool,
}

type Reap = (Child, ResourceClaim, Vec<(&'static str, JoinHandle<()>)>);

pub(crate) struct WorkerProcess {
    pub(crate) trace: Trace,
    channels: Vec<(&'static str, UnixStream, JoinHandle<()>)>,
    child: Option<Child>,
    media_revocation: Option<media::Revocation>,
    claim: Option<ResourceClaim>,
    reaper: Sender<Reap>,
    finished: Receiver<()>,
    logger: Logger,
}

fn cleanup_warning(logger: &Logger, reason: impl Into<String>) {
    CleanupFailure::new(reason).warn(
        logger,
        "Isolated worker cleanup was incomplete",
        "The host continues teardown and may start another provider.",
    );
}

// Linux ties --die-with-parent to the spawning thread. A transient setup
// thread can hand a live provider to a different session owner. Spawn on
// the reaper itself so the sandbox stays tied to its full host lifetime.
// Collect the process before waiting for any stalled diagnostic channel.
fn start_reaper(
    log: Logger,
    diagnostics: JoinHandle<()>,
    spawn: impl FnOnce() -> std::io::Result<Child> + Send + 'static,
) -> std::io::Result<(Child, Sender<Reap>, Receiver<()>)> {
    let (started, child) = mpsc::sync_channel(0);
    let (reaper, retiring) = mpsc::channel::<Reap>();
    let (done, finished) = mpsc::channel();
    thread::Builder::new()
        .name("plugin-reaper".into())
        .spawn(move || {
            if let Err(mpsc::SendError(result)) = started.send(spawn()) {
                if let Ok(mut child) = result {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                return;
            }
            if let Ok((mut child, claim, channels)) = retiring.recv() {
                match child.wait() {
                    Ok(_) => claim.confirm_release(),
                    Err(e) => cleanup_warning(
                        &log,
                        format!("Reaping the worker process failed ({})", e.kind()),
                    ),
                }
                if diagnostics.join().is_err() {
                    cleanup_warning(
                        &log,
                        "The worker diagnostic thread panicked during teardown",
                    );
                }
                for (name, channel) in channels {
                    if channel.join().is_err() {
                        cleanup_warning(
                            &log,
                            format!("The worker {name} channel thread panicked during teardown"),
                        );
                    }
                }
            }
            let _ = done.send(());
        })?;
    let child = child
        .recv()
        .map_err(|_| std::io::Error::other("Worker owner stopped during startup"))??;
    Ok((child, reaper, finished))
}

fn exit_by(child: &mut Child, deadline: Instant) -> std::io::Result<Option<ExitStatus>> {
    loop {
        if let Some(exit) = child.try_wait()? {
            return Ok(Some(exit));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        thread::sleep(remaining.min(Duration::from_millis(2)));
    }
}

impl WorkerProcess {
    /// Some is an observed process exit. Cleanup faults are diagnostics only.
    fn retire(&mut self, report_exit: bool) -> Option<ExitStatus> {
        self.retire_by(report_exit, Instant::now() + CLEANUP_GRACE)
    }

    pub(crate) fn retire_by(&mut self, report_exit: bool, deadline: Instant) -> Option<ExitStatus> {
        let mut child = self.child.take()?;
        let retiring = self.trace.action(
            "worker.cleanup",
            deadline.saturating_duration_since(Instant::now()),
        );
        let _scope = retiring.enter();
        let media_error = self
            .media_revocation
            .take()
            .and_then(|revoke| revoke.revoke());
        // Reserve the tail of the same budget for diagnostics and reaping.
        let exit_deadline = deadline - Duration::from_millis(25);
        let warn = |reason: String| {
            warn_within(
                &self.logger,
                reason,
                "Isolated worker cleanup was incomplete",
                "The host continues teardown and may start another provider.",
                deadline.saturating_duration_since(Instant::now()),
            )
        };
        drop(child.stdin.take());
        drop(child.stdout.take());
        let channels = self
            .channels
            .drain(..)
            .map(|(name, socket, thread)| {
                if let Err(e) = socket.shutdown(Shutdown::Both)
                    && e.kind() != std::io::ErrorKind::NotConnected
                {
                    warn(format!(
                        "Closing the worker {name} channel failed ({})",
                        e.kind()
                    ));
                }
                (name, thread)
            })
            .collect();
        if let Some(kind) = media_error {
            warn(format!("Revoking worker media sockets failed ({kind})"));
        }
        let observed = exit_by(&mut child, exit_deadline)
            .map_err(|e| format!("Checking worker exit failed ({})", e.kind()))
            .and_then(|exit| {
                exit.ok_or_else(|| {
                    "The worker did not exit within its shutdown deadline".to_owned()
                })
            });
        let exit = match observed {
            Ok(exit) => Some(exit),
            Err(reason) => {
                if let Err(e) = child.kill() {
                    warn(format!(
                        "Stopping the isolated worker failed ({})",
                        e.kind()
                    ));
                }
                warn(reason);
                // Reap a promptly killed process even if its diagnostic sink is stalled.
                // The reaper retains ownership if the kernel needs longer.
                if let Err(e) = exit_by(&mut child, deadline) {
                    warn(format!(
                        "Checking the stopped process failed ({})",
                        e.kind()
                    ));
                }
                None
            }
        };
        // The dedicated reaper owns the final wait, independently of diagnostics
        // and channel joins, even after our deadline.
        if self
            .reaper
            .send((child, self.claim.take().unwrap(), channels))
            .is_err()
        {
            warn("The worker reaper exited prematurely".into());
        } else if self
            .finished
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_err()
            && exit.is_some()
        {
            warn("The worker exited but its host channels did not finish within the shutdown deadline".into());
        }
        if report_exit
            && let Some(status) = exit
            && !status.success()
        {
            warn(format!("The retiring provider exited with {status}"));
        }
        retiring.finish(if exit.is_some() {
            Outcome::Completed
        } else {
            Outcome::TimedOut
        });
        exit
    }

    #[cfg(test)]
    pub(crate) fn test_child(child: Child) -> Self {
        let logger = Logger::stderr("test worker");
        let (child, reaper, finished) =
            start_reaper(logger.clone(), thread::spawn(|| {}), move || Ok(child)).unwrap();
        Self {
            child: Some(child),
            trace: Trace::default(),
            channels: Vec::new(),
            media_revocation: None,
            claim: Some(ResourceReuse::Independent.claim(&logger).unwrap()),
            reaper,
            finished,
            logger,
        }
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        self.retire(true);
    }
}

fn send_fd(host: &UnixStream, tag: &[u8; 1], fd: std::os::fd::BorrowedFd<'_>) -> Result<(), Error> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let fds = [fd];
    if !control.push(SendAncillaryMessage::ScmRights(&fds))
        || sendmsg(
            host,
            &[IoSlice::new(tag)],
            &mut control,
            SendFlags::NOSIGNAL,
        )? != 1
    {
        return Err("could not transfer worker descriptor".into());
    }
    Ok(())
}

pub(crate) fn spawn(
    module: &VerifiedModule,
    account: WorkerAccount,
    resources: Resources<'_>,
    input: Stdio,
    output: Stdio,
) -> Result<WorkerProcess, Error> {
    // Give the launcher the verified image as sealed data. A later rename
    // or edit of the original package cannot change the running code.
    let mut image = File::from(memfd_create(
        "vibeshine-worker",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )?);
    image.write_all(&module.artifact)?;
    image.rewind()?;
    fcntl_add_seals(
        &image,
        SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL,
    )?;

    let trace = Trace::bind(module.owner());
    let starting = trace.action("worker.spawn", Duration::from_secs(1));
    let _scope = starting.enter();
    let mut launch = Command::new("/usr/bin/python3");
    launch.args([
        "-I",
        "-S",
        "-c",
        concat!(include_str!("encoder.py"), "\n", include_str!("launch.py")),
    ]);
    launch.args([
        "--account",
        &account.uid.to_string(),
        &account.gid.to_string(),
    ]);
    if let Some(encoder) = resources.encoder {
        launch.arg("--encoder").arg(serde_json::to_string(encoder)?);
    }
    launch.env_clear().current_dir("/").args([
        "--unshare-all",
        "--unshare-user",
        "--unshare-pid",
        "--unshare-net",
        "--disable-userns",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--clearenv",
        "--setenv",
        "VIBESHINE_STRUCTURED_WARNINGS",
        "1",
        "--setenv",
        "VIBESHINE_LOG_LEVELS",
        "1",
        "--setenv",
        "VIBESHINE_TRACE_STAGES",
        "1",
        "--perms",
        "0500",
        "--ro-bind-data",
        "3",
        "/worker",
    ]);
    // Make only individual system runtime files available, never a host directory.
    // Statically linked workers need no additional files.
    #[cfg(target_arch = "x86_64")]
    let multiarch = "/lib/x86_64-linux-gnu";
    #[cfg(target_arch = "aarch64")]
    let multiarch = "/lib/aarch64-linux-gnu";
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let multiarch = "/lib";
    for base in ["/lib", "/lib64", "/usr/lib", multiarch] {
        for name in [
            "ld-linux-x86-64.so.2",
            "ld-linux-aarch64.so.1",
            "libc.so.6",
            "libm.so.6",
            "libdl.so.2",
            "libpthread.so.0",
            "librt.so.1",
            "libgcc_s.so.1",
            "libstdc++.so.6",
        ] {
            let path = Path::new(base).join(name);
            if path.is_file() {
                launch.arg("--ro-bind").arg(&path).arg(&path);
            }
        }
    }
    let (host, diagnostics) = UnixStream::pair()?;
    send_fd(&host, b"I", image.as_fd())?;
    let mut media = None;
    if let Some(network) = resources.network {
        let (broker, endpoint) = UnixStream::pair()?;
        send_fd(&host, b"N", endpoint.as_fd())?;
        launch.args(["--setenv", "VIBESHINE_STREAMING_CHANNEL", "1"]);
        media = Some((broker, network));
    }
    if let Some(endpoint) = resources.encoder_channel {
        send_fd(&host, b"E", endpoint.as_fd())?;
        launch.args(["--setenv", "VIBESHINE_ENCODER_CHANNEL", "1"]);
    }
    // Settings and independent outbound calls share a single serialized channel.
    // Never grant the ordinary store or interface access on the basis of a
    // settings registration alone.
    let private_rpc = resources.services.is_some() || resources.state.is_some();
    let capabilities = if resources.settings.is_some() || private_rpc {
        let (broker, endpoint) = UnixStream::pair()?;
        send_fd(&host, b"S", endpoint.as_fd())?;
        if resources.settings.is_some() {
            launch.args(["--setenv", "VIBESHINE_SETTINGS_CHANNEL", "1"]);
        }
        if private_rpc {
            launch.args(["--setenv", worker::PRIVATE_RPC_ENV, "1"]);
        }
        Some(broker)
    } else {
        None
    };
    if resources.observer_error_replies {
        launch.args([
            "--setenv",
            vibeshine_sdk::interfaces::capture_observer::ERROR_REPLIES_ENV,
            "1",
        ]);
    }
    if resources.stdio_settings {
        launch.args([
            "--setenv",
            worker::STDIO_SETTINGS_ENV,
            "1",
            "--setenv",
            worker::COMPLETION_ENV,
            "2",
            "--setenv",
            worker::INTERFACE_OUTCOMES_ENV,
            "1",
        ]);
    }
    host.shutdown(Shutdown::Write)?;
    let logger = if resources.observer_error_replies {
        CaptureDiagnostics::stderr().logger(module.owner())
    } else {
        crate::diagnostic_logger(module.owner())
    };
    let log = logger.clone();
    let stage_trace = trace.clone();
    // Forward diagnostics during graceful exit, independently of process reaping.
    let diagnostics_thread = thread::Builder::new()
        .name("plugin-log".into())
        .spawn(move || {
            let forwarded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                forward_with_stages(BufReader::new(host), &log, |name, omitted| {
                    stage_trace.worker_stage(name, omitted)
                })
            }));
            match forwarded {
                // A worker can exit without consuming an optional descriptor.
                // Unix then reports reset on the shared diagnostic socket after its last record.
                Ok(Ok(())) => (),
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionReset => (),
                Ok(Err(e)) => cleanup_warning(
                    &log,
                    format!("Reading worker diagnostics failed ({})", e.kind()),
                ),
                Err(_) => cleanup_warning(&log, "The worker diagnostic reader panicked"),
            }
        })?;
    let key = format!("worker:{}", module.owner());
    let reuse = match module.reuse {
        super::manifest::WorkerReuse::Independent => ResourceReuse::Shared(key),
        super::manifest::WorkerReuse::AfterProcessExit => ResourceReuse::AfterRelease(key),
    };
    let claim = reuse
        .claim(&logger)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::WouldBlock, error))?;
    launch
        .args(["--remount-ro", "/", "--chdir", "/", "--", "/worker"])
        .stdin(input)
        .stdout(output)
        .stderr(OwnedFd::from(diagnostics));
    let (child, reaper, finished) =
        match start_reaper(logger.clone(), diagnostics_thread, move || launch.spawn()) {
            Ok(owner) => owner,
            Err(error) => {
                // No process ever received the reserved resources.
                claim.confirm_release();
                return Err(error.into());
            }
        };
    let mut process = WorkerProcess {
        trace,
        child: Some(child),
        media_revocation: None,
        channels: Vec::new(),
        claim: Some(claim),
        reaper,
        finished,
        logger: logger.clone(),
    };
    if let Some((broker, network)) = media {
        let (network, revoke) = media::WorkerNetwork::new(network);
        process.media_revocation = Some(revoke);
        let log = logger.clone();
        let stop = broker.try_clone()?;
        let thread = thread::Builder::new()
            .name("plugin-network".into())
            .spawn(move || {
                if let Err(error) = vibeshine_sdk::network::streaming::serve(broker, &network)
                    && !network.is_retired()
                {
                    let _ = log.log_warning(
                        "Lost the worker streaming channel",
                        &format!("The packet exchange failed ({})", error.kind()),
                        "This worker cannot send more stream data through this channel.",
                    );
                }
            })?;
        process.channels.push(("media", stop, thread));
    }
    if let Some(broker) = capabilities {
        let stop = broker.try_clone()?;
        let requests = broker.try_clone()?;
        let thread = thread::Builder::new()
            .name("plugin-capabilities".into())
            .spawn(move || {
                if let Err(error) = worker::serve_with_settings(
                    resources.state.as_deref(), None, resources.services.as_deref(),
                    resources.settings.as_deref(), requests, broker,
                ) {
                    let _ = logger.log_warning(
                        "Lost the worker capability channel",
                        &format!("The private exchange failed ({})", error.kind()),
                        "Settings and any state or service calls on this channel are unavailable for the rest of this worker's run.",
                    );
                }
            })?;
        process.channels.push(("capabilities", stop, thread));
    }
    starting.finish(Outcome::Completed);
    Ok(process)
}

pub(crate) fn run(
    module: &VerifiedModule,
    db: &Database,
    protected: Option<&dyn ProtectedStateStore>,
    services: Option<&dyn Services>,
    account: WorkerAccount,
    mut resources: Resources<'_>,
) -> Result<(), Error> {
    // Stdio and the optional private channel belong to the same worker instance.
    let settings = match &resources.settings {
        Some(registration) => registration.clone(),
        None => std::sync::Arc::new(PluginSettings::for_worker(db, module)?),
    };
    let store = db.worker_store(module);
    resources.stdio_settings = true;
    let mut process = spawn(module, account, resources, Stdio::piped(), Stdio::piped())?;
    let running = process.trace.action("worker.run", Duration::from_secs(1));
    let _scope = running.enter();
    let child = process.child.as_mut().unwrap();
    let reported = worker::serve_run_reported(
        Some(&store),
        protected,
        services,
        Some(settings.as_ref()),
        child.stdout.take().unwrap(),
        child.stdin.take().unwrap(),
    )
    .inspect_err(|error| {
        let logger = worker_outcome_logger(module.owner(), &process.logger);
        if let Some(violation) = error.get_ref().and_then(|e| e.downcast_ref::<Violation>()) {
            report_violation(
                &logger,
                "worker.run",
                violation.0,
                "The host cannot confirm the worker operation.",
            );
        } else {
            let _ = logger.log_warning(
                "Lost the worker operation channel",
                &format!("The state exchange failed ({})", error.kind()),
                "The host cannot confirm the worker operation.",
            );
        }
    })?;
    let Some(completion) = reported else {
        process.retire(false);
        report_violation(
            &worker_outcome_logger(module.owner(), &process.logger),
            "worker.run",
            "The worker exited without a completion record",
            "The host cannot confirm the worker operation.",
        );
        return Err("The isolated worker did not confirm its operation result".into());
    };
    let checked = completion.decision.check_result(completion.result);
    running.finish(if completion.result && checked.is_ok() {
        Outcome::Completed
    } else {
        Outcome::Failed
    });
    process.retire(completion.result && checked.is_ok());
    if let Err(reason) = checked {
        report_violation(
            &worker_outcome_logger(module.owner(), &process.logger),
            "worker.run",
            reason,
            if completion.result {
                "The host cannot confirm the worker operation."
            } else {
                "The host keeps the worker's reported failure."
            },
        );
    }
    if completion.result {
        checked.map_err(|reason| Violation(reason).into())
    } else {
        Err(super::WorkerOperationFailure {
            explanation: checked
                .ok()
                .and_then(|()| completion.decision.explanation().cloned()),
        }
        .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Condvar, Mutex};
    use vibeshine_sdk::logging::{Failure, FailureAction};

    #[test]
    fn final_handoff_reaps_an_exited_child_while_diagnostic_sink_is_blocked() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (entered, blocked) = mpsc::channel();
        let logger = Logger::new({
            let gate = gate.clone();
            move |_| {
                let _ = entered.send(());
                let (lock, wake) = &*gate;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = wake.wait(released).unwrap();
                }
                Ok(())
            }
        });
        let event = Failure::new("cleanup", FailureAction::Degrade, "test warning");
        let mut wire = serde_json::to_vec(&event).unwrap();
        wire.push(b'\n');
        let diagnostic_log = logger.clone();
        let diagnostics = thread::spawn(move || {
            forward(BufReader::new(wire.as_slice()), &diagnostic_log).unwrap();
        });
        blocked.recv_timeout(Duration::from_secs(2)).unwrap();
        let claim = ResourceReuse::Independent.claim(&logger).unwrap();
        let (child, reaper, finished) =
            start_reaper(logger, diagnostics, || Command::new("/bin/true").spawn()).unwrap();
        let proc_path = format!("/proc/{}/stat", child.id());
        let deadline = Instant::now() + Duration::from_secs(2);
        // Confirm the child has exited without collecting it with try_wait.
        loop {
            let stat = std::fs::read_to_string(&proc_path).unwrap();
            if stat.rsplit_once(") ").unwrap().1.starts_with('Z') {
                break;
            }
            assert!(Instant::now() < deadline, "child did not exit");
            thread::sleep(Duration::from_millis(2));
        }
        reaper.send((child, claim, Vec::new())).unwrap();
        while Path::new(&proc_path).exists() {
            assert!(Instant::now() < deadline, "child was not reaped");
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            finished.try_recv().is_err(),
            "diagnostic sink should still be blocked"
        );
        let (lock, wake) = &*gate;
        *lock.lock().unwrap() = true;
        wake.notify_one();
        finished.recv_timeout(Duration::from_secs(2)).unwrap();
    }
}
