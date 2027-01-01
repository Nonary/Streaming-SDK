//! Start one program with permission to request elevated scheduling.
//!
//! Install this file as root with `cap_sys_nice=p`, executable only by the
//! streaming account's group. The protected operator manifest names the
//! approved installation. Everything else receives ordinary user permissions.
#[cfg(target_os = "linux")]
mod approval;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, ExitCode};

    let mut args = std::env::args_os().skip(1);
    let Some(program) = args
        .next()
        .filter(|path| std::path::Path::new(path).is_absolute())
    else {
        eprintln!("usage: streaming-host-launch /ABSOLUTE/PROGRAM [ARGUMENT ...]");
        return ExitCode::from(64);
    };
    use rustix::{
        process::{getegid, geteuid, getgid, getuid},
        thread::{self, CapabilitySet, CapabilitySets},
    };
    if getuid().is_root()
        || getuid() != geteuid()
        || getgid().as_raw() == 0
        || getgid() != getegid()
    {
        eprintln!("streaming-host-launch requires a standard user identity");
        return ExitCode::from(71);
    }
    let args: Vec<_> = args.collect();
    let approved = approval::launch(std::path::Path::new(&program), &args).and_then(|command| {
        let held = thread::capabilities(None)?;
        if held.permitted != CapabilitySet::SYS_NICE {
            return Err(std::io::Error::other("scheduling capability unavailable"));
        }
        streaming_host_priority::hand_to_exec()?;
        Ok(command)
    });
    let mut command = match approved {
        Ok(command) => command,
        Err(reason) => {
            let empty = CapabilitySet::empty();
            if thread::clear_ambient_capability_set().is_err()
                || thread::set_capabilities(
                    None,
                    CapabilitySets {
                        effective: empty,
                        permitted: empty,
                        inheritable: empty,
                    },
                )
                .is_err()
            {
                return ExitCode::from(71);
            }
            eprintln!("streaming-host-launch: streaming continues at normal priority: {reason}");
            let mut command = Command::new(&program);
            command.args(args);
            command
        }
    };
    // The service cannot set this itself: it would also stop the kernel from
    // granting this launcher its file capability.
    if let Err(reason) = rustix::thread::set_no_new_privs(true) {
        eprintln!("streaming-host-launch: could not restrict new privileges: {reason}");
        return ExitCode::from(71);
    }
    let error = command.exec();
    eprintln!(
        "streaming-host-launch: could not start {}: {error}",
        program.display()
    );
    ExitCode::from(71)
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("streaming-host-launch is only needed on Linux");
    std::process::exit(64);
}
