#[cfg(target_os = "linux")]
const EXIT_REPORT_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use std::process::ExitCode;

    let result = stop_signal()
        .and_then(|stop| vibeshine_virtual_screen::serve_capture_broker(std::io::stdin(), stop));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => report_failure(error),
    }
}

#[cfg(target_os = "linux")]
fn report_failure(error: std::io::Error) -> std::process::ExitCode {
    let message = format!("Virtual Screen capture broker: {error}");
    report_bounded(move || {
        use std::io::Write as _;
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "{message}");
    });
    std::process::ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
fn report_bounded(report: impl FnOnce() + Send + 'static) {
    let (complete, completed) = std::sync::mpsc::sync_channel(1);
    if std::thread::Builder::new()
        .name("virtual-screen-exit-diagnostic".into())
        .spawn(move || {
            report();
            let _ = complete.send(());
        })
        .is_ok()
    {
        let _ = completed.recv_timeout(EXIT_REPORT_WAIT);
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn stop_signal() -> std::io::Result<std::os::fd::OwnedFd> {
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::FromRawFd;

    // The broker starts here on one thread. Its GPU worker inherits this mask
    // so SIGTERM wakes the socket loop without interrupting a submitted copy.
    let mut mask = MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: sigemptyset initializes writable storage for one sigset_t.
    if unsafe { libc::sigemptyset(mask.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The set is initialized and valid for each call. The resulting
    // descriptor is new and owned by this broker process.
    unsafe {
        if libc::sigaddset(mask.as_mut_ptr(), libc::SIGTERM) != 0 {
            return Err(io::Error::last_os_error());
        }
        let status = libc::pthread_sigmask(libc::SIG_BLOCK, mask.as_ptr(), std::ptr::null_mut());
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status));
        }
        let fd = libc::signalfd(-1, mask.as_ptr(), libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(std::os::fd::OwnedFd::from_raw_fd(fd))
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("Virtual Screen capture broker is available on Linux");
    std::process::ExitCode::FAILURE
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn stalled_exit_diagnostic_does_not_block_process_completion() {
        let (started, entered) = mpsc::sync_channel(1);
        let (release, blocked) = mpsc::sync_channel::<()>(1);
        let (returned, done) = mpsc::sync_channel(1);
        let caller = std::thread::spawn(move || {
            report_bounded(move || {
                let _ = started.send(());
                let _ = blocked.recv();
            });
            let _ = returned.send(());
        });

        entered.recv_timeout(Duration::from_secs(1)).unwrap();
        let completed_without_waiting = done.recv_timeout(Duration::from_secs(1)).is_ok();
        let _ = release.send(());
        caller.join().unwrap();
        assert!(completed_without_waiting);
    }

    #[test]
    fn healthy_exit_diagnostic_finishes_before_process_completion() {
        let (reported, output) = mpsc::sync_channel(1);
        report_bounded(move || {
            let _ = reported.send(());
        });
        output.try_recv().unwrap();
    }
}
