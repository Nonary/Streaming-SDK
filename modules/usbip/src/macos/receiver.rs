//! Supervise exactly one signed MacUSBIP CLI. Its attach command stays alive
//! after socket EOF. SIGTERM starts USBIPDetach, which can spend two seconds
//! waiting for the device-destroyed event before closing the USB/IP session.
use rustix::{
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    process::{Pid, Signal, kill_process},
};
use std::{
    io::{self, ErrorKind, Read},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const POLL: Duration = Duration::from_millis(10);
const DETACH_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Stop {
    BeforeImport,
    Cancel,
    TransportEnded,
}

pub(super) struct Receiver {
    child: Option<Child>,
}

impl Receiver {
    pub(super) fn spawn(command: &mut Command) -> io::Result<Self> {
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let receiver = Self { child: Some(child) };
        let pipe = receiver.child.as_ref().unwrap().stdout.as_ref().unwrap();
        fcntl_setfl(pipe, fcntl_getfl(pipe)? | OFlags::NONBLOCK)?;
        Ok(receiver)
    }

    pub(super) fn exited(&mut self) -> io::Result<bool> {
        Ok(self.child.as_mut().unwrap().try_wait()?.is_some())
    }

    pub(super) fn stop(self, reason: Stop) -> io::Result<()> {
        self.stop_with_timeout(reason, DETACH_TIMEOUT)
    }

    fn stop_with_timeout(mut self, reason: Stop, timeout: Duration) -> io::Result<()> {
        let child = self.child.as_mut().unwrap();
        let start = Instant::now();
        let mut next_signal = Duration::ZERO;
        let mut output = Vec::new();
        loop {
            // The signed CLI writes a small JSON result and literal status
            // lines. Never log the device metadata or wait on a blocking pipe.
            let status = child.try_wait()?;
            let pipe = child.stdout.as_mut().unwrap();
            let remaining = 8192 - output.len();
            if remaining == 0 {
                return Err(io::Error::other("unexpected MacUSBIP response size"));
            }
            if let Err(e) = pipe.take(remaining as u64).read_to_end(&mut output)
                && e.kind() != ErrorKind::WouldBlock
            {
                return Err(e);
            }
            let mut lines = output.split(|b| *b == b'\n');
            let ready = lines.any(|line| line.starts_with(b"ATTACH_READY:"));
            let detaching = ready && lines.any(|line| line == b"DETACH_BEGIN");
            if let Some(status) = status {
                self.child = None;
                // Revocation during SET_CONFIGURATION can make the CLI
                // roll back before it ever accepts a detach signal. Only
                // intentional cancellation can turn that into a clean close.
                let rolled_back = reason == Stop::Cancel
                    && !ready
                    && status.code() == Some(1)
                    && output
                        .split(|b| *b == b'\n')
                        .any(|line| line.starts_with(b"ATTACH_FAILED:"))
                    && !String::from_utf8_lossy(&output).contains("rollback failed");
                if reason == Stop::BeforeImport || rolled_back || (detaching && status.success()) {
                    return Ok(());
                }
                return Err(io::Error::other("MacUSBIP exited without a clean detach"));
            }
            let elapsed = start.elapsed();
            if elapsed >= timeout {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "MacUSBIP detach timed out",
                ));
            }
            // Before import there's no virtual port. During enumeration let
            // the CLI install its handlers. It writes READY immediately before
            // installing them, so retry an ignored signal until DETACH_BEGIN.
            if (reason == Stop::BeforeImport || ready) && !detaching && elapsed >= next_signal {
                // This thread exclusively owns the unreaped child.
                match kill_process(Pid::from_child(child), Signal::TERM) {
                    Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                    Err(e) => return Err(e.into()),
                }
                next_signal = elapsed + Duration::from_millis(100);
            }
            thread::sleep(POLL);
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        // Last resort for a failed or unresponsive helper. Never block the
        // controller path waiting for a child stuck in a kernel call.
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = thread::Builder::new()
                .name("macusbip-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Only run disposable children. These tests require neither the signed
    // receiver nor an interactive macOS login.
    fn fake(script: &str) -> Receiver {
        Receiver::spawn(Command::new("/bin/sh").args(["-c", script])).unwrap()
    }

    #[test]
    fn detach_waits_for_enumeration_and_native_completion() {
        let receiver = fake(
            "sleep 0.05
             trap 'echo DETACH_BEGIN; sleep 0.3; exit 0' TERM
             echo ATTACH_READY:
             while :; do sleep 0.02; done",
        );
        let start = Instant::now();
        receiver.stop(Stop::Cancel).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(300));
    }

    #[test]
    fn only_intentional_early_close_accepts_rollback() {
        let script = "echo ATTACH_FAILED: cancelled; exit 1";
        fake(script).stop(Stop::Cancel).unwrap();
        assert!(fake(script).stop(Stop::TransportEnded).is_err());
        assert!(
            fake("echo ATTACH_FAILED: rollback failed; exit 1")
                .stop(Stop::Cancel)
                .is_err()
        );
    }

    #[test]
    fn missing_ack_or_failed_detach_is_an_error() {
        for script in [
            "echo ATTACH_READY:; exit 0",
            "echo ATTACH_READY:; echo DETACH_BEGIN; exit 1",
        ] {
            assert!(fake(script).stop(Stop::Cancel).is_err());
        }
    }

    #[test]
    fn stuck_receiver_cannot_hold_another_slot_open() {
        let stalled = fake("trap '' TERM; echo ATTACH_READY:; while :; do sleep 0.05; done");
        let mut other = fake("exec sleep 10");
        let error = stalled
            .stop_with_timeout(Stop::Cancel, Duration::from_millis(150))
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(!other.exited().unwrap());
        other.stop(Stop::BeforeImport).unwrap();
    }
}
