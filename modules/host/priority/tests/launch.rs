//! Follow the capability from the installed launcher to the core's children.
//!
//! A user namespace stands in for root, so this checks the kernel's own rules
//! without changing the machine. It cannot check a GPU driver's decision.

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    if matches!(std::env::args().nth(1).as_deref(), Some("core" | "serve")) {
        return core::main();
    }
    let me = std::env::current_exe().unwrap();
    let launcher = env!("CARGO_BIN_EXE_streaming-host-launch");

    let output = std::process::Command::new(launcher)
        .arg(&me)
        .arg("core")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("adopted=false"), "{text}");
    assert!(text.contains("NoNewPrivs:\t1"), "{text}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("normal priority"));
    let refused = std::process::Command::new(launcher).arg("core").output();
    assert_eq!(refused.unwrap().status.code(), Some(64));
    println!("ordinary launch: ok");

    // File capabilities need a mount without nosuid that the namespace owns.
    let script = r#"set -e
        mount -t tmpfs none /mnt
        cp "$1" /mnt/launch; cp "$2" /mnt/core
        chmod 755 /mnt /mnt/launch /mnt/core
        setcap cap_sys_nice=p /mnt/launch
        mkdir -m 755 /mnt/etc /mnt/etc/streaming-host /mnt/usr /mnt/proc
        mkdir -m 755 /mnt/dev; touch /mnt/dev/null; chmod 644 /mnt/dev/null
        ln -s usr/lib /mnt/lib
        ln -s usr/lib64 /mnt/lib64
        mount --rbind /usr /mnt/usr
        mount --rbind /proc /mnt/proc
        digest=$(sha256sum /mnt/core | cut -d" " -f1)
        printf '{"version":1,"uid":1,"operation":"streaming_priority","executable":"/core","sha256":"%s","arguments":["serve"],"environment":{}}' "$digest" >/mnt/etc/streaming-host/priority-v1.json
        chmod 644 /mnt/etc/streaming-host/priority-v1.json
        denied=$(chroot /mnt /usr/bin/setpriv --reuid=1 --regid=1 --clear-groups /launch /core core)
        echo "$denied" | grep -qx adopted=false
        exec chroot /mnt /usr/bin/setpriv --reuid=1 --regid=1 --clear-groups /launch /core serve"#;
    let output = std::process::Command::new("unshare")
        .args(["--user", "--map-root-user", "--map-auto", "--mount"])
        .args(["sh", "-c", script, "sh", launcher])
        .arg(&me)
        .output();
    let output = match output {
        Ok(output) if output.status.success() => output,
        other => {
            // Fail where the environment is known to support this check.
            assert!(
                std::env::var_os("STREAMING_TEST_PRIORITY_NAMESPACE").is_none(),
                "{other:?}"
            );
            println!("capability launch: skipped, user namespaces are unavailable");
            return;
        }
    };

    let text = String::from_utf8(output.stdout).unwrap();
    for expected in [
        "adopted=true",
        // The program is not in the dynamic linker's secure mode.
        "secure=0",
        "dumpable=true",
        "elevated nice=true",
        "elevated thread differs=true",
        "panic returned=true",
        "raised=true nice=-10",
        "child nice=0",
        "main sets=0,0,0,0",
        "new thread sets=0,0,0,0",
        "child sets=0,0,0,0",
        "NoNewPrivs:\t1",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
    }
    println!("capability launch: ok");
}

#[cfg(target_os = "linux")]
mod core {
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;

    fn status(text: &str, name: &str) -> String {
        let line = text.lines().find(|line| line.starts_with(name)).unwrap();
        line.split_whitespace().nth(1).unwrap().to_owned()
    }

    fn sets(text: &str) -> String {
        ["CapInh:", "CapPrm:", "CapEff:", "CapAmb:"]
            .map(|name| {
                u64::from_str_radix(&status(text, name), 16)
                    .unwrap()
                    .to_string()
            })
            .join(",")
    }

    /// `AT_SECURE` from the vector the kernel passed to this program.
    fn secure_mode() -> usize {
        const AT_SECURE: usize = 23;
        let vector = std::fs::read("/proc/self/auxv").unwrap();
        let words: Vec<_> = vector
            .as_chunks()
            .0
            .iter()
            .map(|word| usize::from_ne_bytes(*word))
            .collect();
        let entries = words.as_chunks::<2>().0;
        entries.iter().find(|[kind, _]| *kind == AT_SECURE).unwrap()[1]
    }

    fn thread_status() -> String {
        std::fs::read_to_string("/proc/thread-self/status").unwrap()
    }

    pub fn main() {
        println!("adopted={}", streaming_host_priority::adopt().unwrap());
        println!("secure={}", secure_mode());
        // A process that is not dumpable cannot open its own `/proc` entries.
        let owner = std::fs::metadata("/proc/self").unwrap().uid();
        println!("dumpable={}", owner == rustix::process::geteuid().as_raw());
        let caller = std::thread::current().id();
        let (effective, thread) = streaming_host_priority::run(|| {
            (
                status(&thread_status(), "CapEff:"),
                std::thread::current().id(),
            )
        });
        let effective = u64::from_str_radix(&effective, 16).unwrap();
        println!("elevated nice={}", effective == 1 << 23);
        println!("elevated thread differs={}", thread != caller);
        let panicked = std::panic::catch_unwind(|| {
            streaming_host_priority::run(|| std::panic::resume_unwind(Box::new(7_u8)))
        });
        println!(
            "panic returned={}",
            panicked.unwrap_err().downcast_ref::<u8>() == Some(&7)
        );
        std::thread::spawn(|| {
            println!("new thread sets={}", sets(&thread_status()));
            let raised = streaming_host_priority::raise_current_thread();
            let nice = rustix::process::getpriority_process(None).unwrap();
            println!("raised={raised} nice={nice}");
            let child = Command::new("nice").output().unwrap().stdout;
            print!("child nice={}", String::from_utf8(child).unwrap());
        })
        .join()
        .unwrap();
        println!("main sets={}", sets(&thread_status()));
        let child = Command::new("cat").arg("/proc/self/status").output();
        let child = String::from_utf8(child.unwrap().stdout).unwrap();
        println!("child sets={}", sets(&child));
        println!("NoNewPrivs:\t{}", status(&child, "NoNewPrivs:"));
    }
}
