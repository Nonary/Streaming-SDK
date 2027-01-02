//! Give online Steam its own loopback, abstract sockets and listening ports.
//! The optional packaged pasta helper runs in the worker, not the host service.
use super::*;

pub(super) const HELPER: &str = "/tmp/pasta";
const DNS: &str = "/tmp/seat/steam-resolv.conf";
const READY: &str = "/tmp/seat/steam-net.pid";

pub(super) fn mount(cmd: &mut Command, exe: &Path) {
    let Some(helper) = exe
        .parent()
        .map(|p| p.join("pasta"))
        .filter(|p| p.is_file())
    else {
        return;
    };
    cmd.arg("--ro-bind").arg(helper).arg(HELPER).args([
        "--dev-bind",
        "/dev/net/tun",
        "/dev/net/tun",
    ]);
}

fn child_pid(info: &str) -> io::Result<u32> {
    info.lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("\"child-pid\":")?
                .trim()
                .trim_end_matches(',')
                .parse()
                .ok()
        })
        .filter(|p| *p > 1)
        .ok_or(io::ErrorKind::InvalidData.into())
}

pub(super) fn start() -> io::Result<()> {
    fs::write(DNS, b"nameserver 169.254.1.1\n")?;
    let mut command = steam_command(true, &[]);
    let mut steam = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let result = connect(&mut steam);
    if result.is_err() {
        let _ = steam.kill();
    }
    let status = steam.wait()?;
    result?;
    if !status.success() {
        return Err(io::Error::other("Private Steam exited unsuccessfully"));
    }
    Ok(())
}

pub(super) fn prepare(cmd: &mut Command) {
    cmd.args([
        "--unshare-user",
        "--unshare-net",
        "--info-fd",
        "1",
        "--block-fd",
        "0",
    ]);
}
pub(super) fn resolver(cmd: &mut Command) {
    cmd.args(["--ro-bind", DNS, "/etc/resolv.conf"]);
}
fn connect(steam: &mut Child) -> io::Result<()> {
    // Bubblewrap closes the info descriptor and blocks before exec. Only use
    // its own returned child PID, not a pidfile or a path from a game.
    let mut info = String::new();
    steam
        .stdout
        .take()
        .ok_or(io::ErrorKind::BrokenPipe)?
        .take(4096)
        .read_to_string(&mut info)?;
    let pid = child_pid(&info)?;
    let resolver = fs::read_to_string("/etc/resolv.conf")?
        .lines()
        .find_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            if fields.next()? != "nameserver" {
                return None;
            }
            fields.next()?.parse::<std::net::Ipv4Addr>().ok()
        })
        .ok_or_else(|| io::Error::other("No IPv4 nameserver for private Steam"))?;
    let mut helper = Command::new(HELPER)
        .args([
            "--config-net",
            "--no-map-gw",
            "--dns-host",
            &resolver.to_string(),
            "--dns-forward",
            "169.254.1.1",
            "-t",
            "none",
            "-u",
            "none",
            "-T",
            "none",
            "-U",
            "none",
            "--userns",
            &format!("/proc/{pid}/ns/user"),
            "--netns",
            &format!("/proc/{pid}/ns/net"),
            "-f",
            "-P",
            READY,
            "-q",
        ])
        .stdin(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if helper.try_wait()?.is_some() {
            return Err(io::Error::other("Steam network helper exited"));
        }
        if fs::read_to_string(READY)
            .is_ok_and(|text| text.trim().parse::<u32>().ok() == Some(helper.id()))
        {
            // The worker owns this process via its PID namespace. It must
            // outlive the launcher even if the Steam supervisor reexecs.
            steam
                .stdin
                .take()
                .ok_or(io::ErrorKind::BrokenPipe)?
                .write_all(b"1")?;
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let _ = helper.kill();
    let _ = helper.wait();
    Err(io::ErrorKind::TimedOut.into())
}

#[test]
fn only_use_a_worker_child_from_bubblewrap() {
    assert_eq!(
        child_pid("{\n    \"child-pid\": 5,\n    \"net-namespace\": 4000\n}").unwrap(),
        5
    );
    for input in [
        "",
        "\"child-pid\": 1",
        "\"child-pid\": ../42",
        "\"net-namespace\": 2",
    ] {
        assert!(child_pid(input).is_err());
    }
}
