//! Bounded KWin window placement for newly launched, identified applications.
use std::{
    io::{self, BufRead, BufReader, Write},
    process::{Child, ChildStdin, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use vibeshine_sdk::logging::{FailureAction, Logger, Warning};

const SCRIPT: &str = include_str!("placement_bridge.py");
pub(super) const READY_LIMIT: Duration = Duration::from_secs(3);

/// A session-local watcher; establish it before spawning the application.
/// Only windows created after `begin` may be moved. Dropping it retires the
/// watcher and its KWin script without changing the display topology.
pub struct Placement {
    input: Option<ChildStdin>,
    child: Option<Child>,
    armed: mpsc::Receiver<()>,
}

pub(super) fn warn(logger: &Logger, cause: &str) {
    let _ = logger.record_warning(Warning::new(
        "Application window placement did not complete",
        cause,
        "The application continues on the compositor-selected display and may not appear in the stream.",
    ).for_operation("display_engine.place_window", FailureAction::Degrade));
}

fn process_identity(pid: u32) -> io::Result<(u32, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let tail = stat
        .rsplit_once(')')
        .ok_or_else(|| io::Error::other("invalid process identity"))?
        .1;
    let fields: Vec<_> = tail.split_whitespace().collect();
    let group = fields
        .get(2)
        .ok_or_else(|| io::Error::other("missing process group"))?
        .parse()
        .map_err(|_| io::Error::other("invalid process group"))?;
    let start = fields
        .get(19)
        .ok_or_else(|| io::Error::other("missing process start time"))?
        .parse()
        .map_err(|_| io::Error::other("invalid process start time"))?;
    Ok((group, start))
}

impl Placement {
    pub fn begin(connector: u32, logger: Logger) -> io::Result<Self> {
        Self::begin_before(connector, logger, Instant::now() + READY_LIMIT)
    }

    pub(super) fn begin_before(
        connector: u32,
        logger: Logger,
        deadline: Instant,
    ) -> io::Result<Self> {
        Self::begin_on(connector, logger, deadline, &super::Desktop::current())
    }
    pub(super) fn begin_on(
        connector: u32,
        logger: Logger,
        deadline: Instant,
        desktop: &super::Desktop,
    ) -> io::Result<Self> {
        if Instant::now() >= deadline {
            warn(
                &logger,
                "The window placement budget expired before the helper could start",
            );
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut child = desktop
            .command("python3")
            .map_err(|cause| {
                warn(&logger, &cause.to_string());
                io::Error::other(cause)
            })?
            .args(["-u", "-c", SCRIPT, &connector.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .inspect_err(|_| warn(&logger, "The KWin placement helper could not start"))?;
        let input = child.stdin.take();
        let stdout = child.stdout.take().expect("piped helper output");
        let (ready, received) = mpsc::sync_channel(1);
        let (armed_sender, armed) = mpsc::sync_channel(1);
        let worker_logger = logger.clone();
        thread::spawn(move || {
            let mut placed = false;
            let mut overlap = false;
            let mut announced = false;
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                match line.as_str() {
                    "READY" if !announced => {
                        announced = true;
                        let _ = ready.send(());
                    }
                    "ARMED" => {
                        let _ = armed_sender.try_send(());
                    }
                    line if line.starts_with("MOVED ") => placed = true,
                    "OVERLAP" => overlap = true,
                    "WAITING" if !placed => warn(
                        &worker_logger,
                        if overlap {
                            "KWin left a matching window on an output at the same position as the requested output; the watcher remains active"
                        } else {
                            "KWin has not confirmed a matching window after 20 seconds; the watcher remains active"
                        },
                    ),
                    _ => {}
                }
            }
            if announced && !placed {
                warn(
                    &worker_logger,
                    if overlap {
                        "KWin left a matching window on another output at the same position as the requested output"
                    } else {
                        "KWin did not confirm a matching new window on the requested output"
                    },
                );
            }
        });
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(READY_LIMIT);
        if received.recv_timeout(remaining).is_err() {
            warn(
                &logger,
                "The KWin placement helper did not establish its window watcher",
            );
            drop(input);
            retire(child);
            return Err(io::Error::other("KWin placement watcher unavailable"));
        }
        Ok(Self {
            input,
            child: Some(child),
            armed,
        })
    }

    /// Arm immediately before spawning, after all preparation commands finish.
    /// The acknowledgement establishes the boundary for buffering new windows.
    pub fn arm(&mut self) -> io::Result<()> {
        let input = self
            .input
            .as_mut()
            .ok_or_else(|| io::Error::other("placement watcher closed"))?;
        writeln!(input, "{{\"arm\":true}}")?;
        input.flush()?;
        self.armed
            .recv_timeout(READY_LIMIT)
            .map_err(|_| io::Error::other("placement watcher did not acknowledge arming"))
    }

    /// Capture the generation of the session-owned group leader before launch.
    pub fn group_identity(pid: u32) -> io::Result<(u32, u64)> {
        let (group, start) = process_identity(pid)?;
        if group != pid {
            return Err(io::Error::other("placement sentinel is not a group leader"));
        }
        Ok((group, start))
    }

    /// Supply the freshly spawned process ID, and optionally a catalog-owned
    /// numeric Steam game ID. This must run immediately after spawn.
    pub fn watch(
        &mut self,
        pid: u32,
        steam_id: Option<&str>,
        track_descendants: bool,
        group: Option<(u32, u64)>,
    ) -> io::Result<()> {
        if pid == 0
            || steam_id.is_some_and(|id| id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid placement identity",
            ));
        }
        let start = process_identity(pid).ok().map(|(_, start)| start);
        if track_descendants && group.is_none() {
            return Err(io::Error::other(
                "the session process group identity is unavailable",
            ));
        }
        let input = self
            .input
            .as_mut()
            .ok_or_else(|| io::Error::other("placement watcher closed"))?;
        serde_json::to_writer(
            &mut *input,
            &serde_json::json!({"pid": pid, "steam": steam_id, "track_descendants": track_descendants, "start": start, "group": group}),
        )?;
        writeln!(input)?;
        input.flush()
    }
}

fn retire(mut child: Child) {
    thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
            }
        }
    });
}

impl Drop for Placement {
    fn drop(&mut self) {
        if let Some(mut input) = self.input.take() {
            let _ = writeln!(input, "{{\"stop\":true}}");
        }
        if let Some(child) = self.child.take() {
            // Never hold session teardown on a D-Bus service or helper cleanup.
            retire(child);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::process_identity;

    #[test]
    fn launched_process_generation_can_be_observed_and_missing_pid_is_rejected() {
        assert!(process_identity(std::process::id()).unwrap().1 > 0);
        assert!(process_identity(u32::MAX).is_err());
    }
}
