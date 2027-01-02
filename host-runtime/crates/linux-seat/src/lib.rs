//! An opt-in Linux desktop. The console retains pairing and network policy.
//! Every launch owns one anonymous socket and one disposable PID namespace.
#![cfg(target_os = "linux")]

use std::{
    env, fs,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use streaming_host_sdk::{
    logging::Logger,
    session::{ClientFeature, DesktopWorkerFactory, ExclusiveLaunch},
};

mod connectivity;
pub use connectivity::fields;
pub use registration::{configure_with_settings, port_policy};
mod image;
#[cfg(seat_native)]
mod native;
pub use image::MODULE;
mod output;
mod pads;
mod preferences;
mod profile;
mod providers;
mod registration;
mod session;
mod steam_network;
mod verification;
type VerifyServer = fn(UnixStream) -> io::Result<()>;
#[path = "../../multiuser/src/viewer.rs"]
pub mod viewer;
pub use providers::{Input, Screen};
pub use registration::{Invocation, Registration, command, configure};
const AVAILABLE: bool = cfg!(seat_native);
pub const ID: &str = "multiuser";
const WORKER: &str = "linux-seat-worker";
// The worker and older launchers share this mount point. Existing
// profiles must remain reachable when the embedding app supplies no root.
const WORKER_MOUNT: &str = "/tmp/amaterasu-worker";
const DEFAULT_PROFILES: &str = ".local/state/amaterasu/linux-seats";
const CHECK: &str = "linux-seat-check";

fn warn(reason: &str) {
    let _ = Logger::stderr(ID).log_warning(
        "Linux multiseat unavailable",
        reason,
        "This private operation stops. The console remains unchanged.",
    );
}
fn factory_at(
    exe: PathBuf,
    state: Option<PathBuf>,
    reader: Option<streaming_host_sdk::settings::Reader>,
    verifier: Option<VerifyServer>,
) -> DesktopWorkerFactory {
    Box::new(move |id, mode, _settings| {
        let home = PathBuf::from(env::var_os("HOME").ok_or(io::ErrorKind::NotFound)?);
        let root = state.clone().unwrap_or_else(|| home.join(DEFAULT_PROFILES));
        let profile = profile::Profile::claim(&root, id)
            .inspect_err(|_| warn("The private profile is busy or its storage is unavailable"))?;
        let online = reader
            .as_ref()
            .filter(|r| connectivity::automatic(r))
            .and_then(|_| connectivity::reserve(&root, &home));
        let mask = mode.playstation_mask;
        let mut child = start(
            mode.width,
            mode.height,
            mode.fps,
            mode.hdr,
            "serve",
            &exe,
            Some((profile, mask, online)),
        )
        .inspect_err(|_| warn("The private worker could not be created"))?;
        if let (Some(serve), Some(channel)) = (verifier, child.verification.take()) {
            serve(channel)?;
        }
        // The worker cannot launch a game until its first exchange.
        if let Some(mount) = &child._pads
            && mask != 0
            && mount.select_playstation(mask).is_err()
        {
            let _ = Logger::stderr(ID).log_warning(
                "Private gamepad profile unavailable",
                "The mount did not accept the launch controller mask",
                "The game may see the default profile until controller arrival",
            );
        }
        Ok(Box::new(move |data, timeout, reply| {
            child.exchange(data, timeout, reply).inspect_err(|_| {
                warn("The worker failed to acknowledge the request before its deadline")
            })
        }))
    })
}

fn check(real_steam: bool, game: Option<std::num::NonZeroU32>) -> io::Result<()> {
    let cadence = !real_steam && env::var_os("AMATERASU_SEAT_CHECK_CADENCE").is_some();
    let mut worker = start(
        if cadence { 2560 } else { 960 },
        if cadence { 1440 } else { 540 },
        if cadence { 157 } else { 60 },
        env::var_os("AMATERASU_SEAT_CHECK_HDR").is_some(),
        if real_steam { "steam-check" } else { "check" },
        &env::current_exe()?,
        None,
    )?;
    let mut reply = Vec::new();
    let mut request = b"check".to_vec();
    if let Some(id) = game {
        request.extend(id.get().to_le_bytes());
    }
    worker.exchange(&request, Duration::from_secs(115), &mut reply)?;
    if reply != b"ready" {
        return Err(io::Error::other("Private seat self-test failed"));
    }
    Ok(())
}

fn render_node() -> io::Result<PathBuf> {
    let node = env::var_os("AMATERASU_SEAT_RENDER_NODE")
        .or_else(|| env::var_os("STREAMING_RENDER_NODE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/dev/dri/renderD128"));
    validate_node(node)
}

fn validate_node(node: PathBuf) -> io::Result<PathBuf> {
    if node.parent() != Some(Path::new("/dev/dri"))
        || !node
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("renderD"))
            .and_then(|n| n.parse::<u32>().ok())
            .is_some_and(|n| n >= 128)
        || !node.exists()
    {
        return Err(io::Error::other("Invalid multiseat render node"));
    }
    Ok(node)
}

fn start(
    w: u32,
    h: u32,
    hz: u32,
    hdr: bool,
    mode: &str,
    exe: &Path,
    profile: Option<(profile::Profile, u16, Option<fs::File>)>,
) -> io::Result<Worker> {
    let (profile, mask, online) =
        profile.map_or((None, 0, None), |(p, m, lease)| (Some(p), m, lease));
    let check = mode == "check";
    let uid = rustix::process::getuid().as_raw();
    let home = PathBuf::from(env::var_os("HOME").ok_or(io::ErrorKind::NotFound)?);
    if !AVAILABLE
        || uid == 0
        || home.canonicalize()? != home
        || home.parent().is_none()
        || !(640..=7680).contains(&w)
        || !(480..=4320).contains(&h)
    {
        return Err(io::Error::other(
            "A non-root graphical host and a supported mode are required",
        ));
    }
    // Select once per new desktop. An existing channel retains its worker.
    let selected = image::selected()?;
    let worker_exe = selected.as_deref().unwrap_or(exe);
    let node = render_node()?;
    let mut number = [0u8; 2];
    getrandom::fill(&mut number).map_err(|_| io::Error::other("Display allocation failed"))?;
    let display = format!(":{}", 1000 + u16::from_ne_bytes(number) % 20000);
    let runtime = format!("/run/user/{uid}");
    let mut cmd = Command::new("/usr/bin/bwrap");
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("USER", env::var_os("USER").ok_or(io::ErrorKind::NotFound)?)
        .env("LANG", "C.UTF-8")
        .env("DISPLAY", &display)
        .env("XAUTHORITY", "/tmp/seat/Xauthority")
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("XDG_SESSION_TYPE", "wayland")
        .env("VIBESHINE_PRIVATE_PROTON", "1")
        .env("XDG_CURRENT_DESKTOP", "KDE")
        .env("WAYLAND_DISPLAY", "kwin-seat")
        .env("SEAT_HDR", if hdr { "1" } else { "0" })
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={runtime}/bus"),
        )
        .env("PULSE_SERVER", format!("unix:{runtime}/pulse/native"))
        .env("STREAMING_AUDIO_MONITOR_SOURCE", "seat.monitor")
        .env("SEAT_RENDER_NODE", &node)
        .env("SEAT_WIDTH", w.to_string())
        .env("SEAT_HEIGHT", h.to_string())
        .args([
            "--die-with-parent",
            "--new-session",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--ro-bind",
            "/",
            "/",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/dev/shm",
            "--tmpfs",
            "/tmp",
            "--tmpfs",
            "/run",
            "--ro-bind",
            "/run/udev",
            "/run/udev",
            "--perms",
            "0700",
            "--dir",
            &runtime,
        ]);
    if mode == "serve" {
        for key in [registration::PORT_GROUP, registration::RTSP_PEERS] {
            if let Some(value) = env::var_os(key) {
                cmd.env(key, value);
            }
        }
    }
    if check && env::var_os("AMATERASU_SEAT_CHECK_CADENCE").is_some() {
        cmd.env("SEAT_CHECK_CADENCE", "1");
    }
    if let Some(profile) = &profile {
        profile.home(&mut cmd, &home)?;
    } else {
        cmd.args(["--perms", "0700", "--tmpfs"]).arg(&home);
    }
    cmd.args(["--perms", "0700", "--tmpfs"])
        .arg(home.join(".steam"))
        .arg("--dev-bind")
        .arg(&node)
        .arg(&node);
    let output = output::Output::claim(&mut cmd, w, h, hz)
        .inspect_err(|_| warn("A dedicated Vibeshine DRM output could not be allocated"))?;
    // The worker executable lives under /tmp, without the console's
    // adjacent codec. Expose only that packaged library, read-only.
    let library = env::var_os("STREAMING_PYROWAVE_LIBRARY")
        .map(PathBuf::from)
        .or_else(|| {
            exe.parent()
                .map(|dir| dir.join("pyrowave/libpyrowave-shared.so.1.0.0"))
        });
    if let Some(path) = library.filter(|p| p.is_absolute() && p.is_file()) {
        cmd.arg("--ro-bind")
            .arg(path)
            .arg("/tmp/pyrowave/libpyrowave-shared.so.1.0.0");
    }
    cmd.env("STREAMING_RENDER_NODE", &node);
    for entry in fs::read_dir("/dev")? {
        let entry = entry?;
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(b"nvidia") {
            cmd.arg("--dev-bind").arg(entry.path()).arg(entry.path());
        }
    }
    // The lower layers are never writable. Do not expose the console's
    // .steam directory (its live FIFO would hand work to the wrong client).
    let steam = home.join(".local/share/Steam");
    if !check && steam.is_dir() {
        if steam.canonicalize()? != steam {
            return Err(io::Error::other("Expected a native Steam root"));
        }
        let overlay = |cmd: &mut Command, dir: &Path| -> io::Result<()> {
            cmd.arg("--overlay-src").arg(dir);
            if let Some(profile) = &profile {
                profile.library(cmd, dir)?;
            } else {
                cmd.arg("--tmp-overlay").arg(dir);
            }
            Ok(())
        };
        overlay(&mut cmd, &steam)?;
        if online.is_some() && mode == "serve" {
            cmd.env("SEAT_STEAM_ONLINE", "1");
            steam_network::mount(&mut cmd, exe);
            // /run is private; retain DNS on systemd-resolved hosts.
            if let Ok(target) = Path::new("/etc/resolv.conf").canonicalize()
                && target.starts_with("/run")
            {
                cmd.arg("--ro-bind").arg(&target).arg(&target);
            }
        }
        let libraries = match env::var_os("AMATERASU_SEAT_LIBRARIES") {
            Some(paths) => env::split_paths(&paths)
                .filter(|dir| !dir.as_os_str().is_empty())
                .collect(),
            None => streaming_host_steam_library::indexed_roots(&steam).unwrap_or_default(),
        };
        let mut mounted = std::collections::BTreeSet::new();
        for dir in libraries {
            if dir == steam || !mounted.insert(dir.clone()) {
                continue;
            }
            if dir.canonicalize().ok().as_ref() != Some(&dir)
                || !dir.join("steamapps").is_dir()
                || dir.starts_with(&steam)
                || steam.starts_with(&dir)
                || !(dir.starts_with(&home)
                    || ["/run/media", "/media", "/mnt"]
                        .iter()
                        .any(|prefix| dir.starts_with(prefix)))
            {
                let _ = Logger::stderr(ID).log_warning(
                    "Additional Steam library skipped",
                    "The mount is unavailable or outside the supported library locations",
                    "That library has no private write layer",
                );
                continue;
            }
            overlay(&mut cmd, &dir)?;
        }
    }

    if !check && Path::new("/usr/bin/steam").is_file() {
        cmd.args(["--ro-bind", "/usr/bin/steam", "/tmp/steam-native"]);
        cmd.arg("--ro-bind").arg(worker_exe).arg("/usr/bin/steam");
    } else {
        // The Library launcher would otherwise try Flatpak, Snap or URI
        // dispatch. Keep it on the offline gate even without native Steam.
        cmd.env("PATH", "/tmp/seat-bin:/usr/bin:/bin")
            .args(["--dir", "/tmp/seat-bin", "--ro-bind"])
            .arg(worker_exe)
            .arg("/tmp/seat-bin/steam");
    }
    let mut pads = pads::Mount::setup(&mut cmd);
    if mask & 1 != 0
        && let Some(mount) = &mut pads
        && let Err(e) = mount.dualsense(&mut cmd)
    {
        let _ = Logger::stderr(ID).log_warning(
            "Private DualSense HID unavailable",
            &e.to_string(),
            "The PlayStation evdev profile remains available",
        );
    }
    cmd.arg("--ro-bind")
        .arg(worker_exe)
        .args([WORKER_MOUNT, "--chdir"])
        .arg(home)
        .args(["--", WORKER_MOUNT, WORKER, mode])
        // Separate bwrap setup diagnostics from the worker logger. The
        // worker restores stderr from stdout before acknowledging startup.
        .stdout(Stdio::from(io::stderr().as_fd().try_clone_to_owned()?))
        .stderr(Stdio::piped());

    // A reaped supervisor does not prove that the kernel has released
    // overlayfs. Retry only before the child acknowledges its namespace.
    // Nothing, including a Steam command or a launch request, is replayed.
    let limit = Instant::now() + Duration::from_secs(5);
    let mut delay = Duration::from_millis(40);
    let (socket, child, verification) = loop {
        let (mut socket, worker) = UnixStream::pair()?;
        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut child = cmd.stdin(Stdio::from(OwnedFd::from(worker))).spawn()?;
        cmd.stdin(Stdio::null());
        let mut ack = [0];
        let result = socket.read_exact(&mut ack);
        if result.is_ok() && ack == *b"A" {
            break (socket, child, None);
        }
        if result.is_ok() && ack == *b"V" && mode == "serve" {
            match verification::offer(&socket) {
                Ok(channel) => break (socket, child, Some(channel)),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error);
                }
            }
        }
        let early = result
            .as_ref()
            .is_err_and(|e| e.kind() == io::ErrorKind::UnexpectedEof);
        if !early {
            let _ = child.kill();
        }
        let status = child.wait()?;
        let mut details = String::new();
        if let Some(stderr) = child.stderr.take() {
            let _ = stderr.take(4096).read_to_string(&mut details);
        }
        let busy = details.lines().any(|line| {
            line.starts_with("bwrap: Can't make overlay mount")
                && line.ends_with("Device or resource busy")
        });
        if !early
            || !busy
            || status.code() != Some(1)
            || profile.is_none()
            || Instant::now() >= limit
        {
            return Err(io::Error::other(
                "The worker did not acquire its private namespace",
            ));
        }
        if delay == Duration::from_millis(40) {
            let _ =
                Logger::stderr(ID).info("Waiting for the previous Linux seat filesystem to retire");
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_millis(500));
    };
    Ok(Worker {
        verification,
        socket,
        child,
        _profile: profile,
        _online: online,
        _output: Some(output),
        _pads: pads,
    })
}

struct Worker {
    verification: Option<UnixStream>,
    socket: UnixStream,
    child: Child,
    _pads: Option<pads::Mount>,
    _output: Option<output::Output>,
    _profile: Option<profile::Profile>,
    _online: Option<fs::File>,
}
const LIMIT: usize = 1024 * 1024;
impl Worker {
    fn exchange(&mut self, data: &[u8], timeout: Duration, reply: &mut Vec<u8>) -> io::Result<()> {
        if !(1..=LIMIT).contains(&data.len()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let end = Instant::now() + timeout;
        let remaining = || {
            end.checked_duration_since(Instant::now())
                .ok_or(io::ErrorKind::TimedOut)
        };
        self.socket.set_write_timeout(Some(remaining()?))?;
        self.socket.write_all(&(data.len() as u32).to_le_bytes())?;
        self.socket.set_write_timeout(Some(remaining()?))?;
        self.socket.write_all(data)?;
        let mut len = [0; 4];
        for part in 0..2 {
            let mut pending = if part == 0 {
                &mut len[..]
            } else {
                let n = u32::from_le_bytes(len) as usize;
                if !(1..=LIMIT).contains(&n) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                reply.resize(n, 0);
                &mut reply[..]
            };
            while !pending.is_empty() {
                self.socket.set_read_timeout(Some(remaining()?))?;
                let count = self.socket.read(pending)?;
                if count == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                pending = &mut pending[count..];
            }
        }
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
        let end = Instant::now() + Duration::from_secs(8);
        while Instant::now() < end {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if self.child.kill().is_err() {
            warn("The private namespace supervisor did not acknowledge stop");
        }
        let end = Instant::now() + Duration::from_millis(500);
        while Instant::now() < end {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // Keep the profile leased if the supervisor is still exiting.
        if let Some(output) = self._output.take() {
            let lease = (self._profile.take(), output);
            let pid = self.child.id();
            let _ = std::thread::Builder::new()
                .name("seat-retirement".into())
                .spawn(move || {
                    if let Some(pid) = rustix::process::Pid::from_raw(pid as i32) {
                        while matches!(
                            rustix::process::waitpid(
                                Some(pid),
                                rustix::process::WaitOptions::empty(),
                            ),
                            Err(rustix::io::Errno::INTR)
                        ) {}
                    }
                    drop(lease);
                });
        }
        warn("The worker has not confirmed retirement");
    }
}

fn size() -> io::Result<(u32, u32)> {
    let dimension = |k| {
        env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .ok_or(io::ErrorKind::InvalidData)
    };
    Ok((dimension("SEAT_WIDTH")?, dimension("SEAT_HEIGHT")?))
}

fn channel() -> io::Result<UnixStream> {
    let socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    if std::process::id() != 2
        || !native::channel()
        || rustix::process::getuid().is_root()
        || Path::new("/dev/uinput").exists()
        || Path::new("/dev/uhid").exists()
        || (Path::new("/dev/input").exists() && !Path::new("/dev/input/.control").is_file())
        || !Path::new(WORKER_MOUNT).is_file()
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    socket.peer_addr()?;
    Ok(socket)
}

// This executable is mounted over the distribution's Steam launcher inside
// the worker only. Offline Steam and its games get loopback alone.
fn steam(args: &[String]) -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    let online = Path::new("/tmp/seat/online").is_file();
    if online == Path::new("/tmp/seat/offline").is_file()
        || (!args.is_empty() && !Path::new("/tmp/seat/ready").is_file())
        || args.iter().any(|a| {
            matches!(
                a.to_ascii_lowercase().as_str(),
                "-login" | "-online" | "-onlinemode"
            )
        })
    {
        warn("A private Steam profile is unavailable or incompatible options were requested");
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if online && args.is_empty() && Path::new(steam_network::HELPER).is_file() {
        return steam_network::start();
    }
    Err(steam_command(online, args).exec())
}

fn steam_command(online: bool, args: &[String]) -> Command {
    let mut launcher = Command::new("/usr/bin/bwrap");
    let private = online && args.is_empty() && Path::new(steam_network::HELPER).is_file();
    if private {
        steam_network::prepare(&mut launcher);
    } else if !online {
        launcher.arg("--unshare-net");
    }
    launcher.args([
        "--bind",
        "/",
        "/",
        "--dev-bind",
        "/dev",
        "/dev",
        "--proc",
        "/proc",
    ]);
    if private {
        steam_network::resolver(&mut launcher);
    }
    launcher.args(["--", "/tmp/steam-native"]);
    if !matches!(args, [arg] if arg=="-shutdown") {
        if !online {
            launcher.arg("-offlinemode");
        }
        launcher.arg("-nobootstrapupdate");
    }
    launcher.args(args);
    launcher
}

#[test]
fn offline_only_restricts_network_and_forces_steam_mode() {
    for online in [true, false] {
        let command = steam_command(online, &["-applaunch".into(), "42".into()]);
        let has = |flag: &str| command.get_args().any(|arg| arg == flag);
        assert_eq!(has("--unshare-net"), !online);
        assert_eq!(has("-offlinemode"), !online);
        assert!(has("-applaunch"));
    }
}

// Keep ordinary builds usable on distributions without the X11 headers.
// Registration and worker startup reject this build before launching a seat.
#[cfg(not(seat_native))]
mod native {
    pub fn channel() -> bool {
        false
    }
    pub struct Display;
    impl Display {
        pub fn open(_: u32, _: u32, _: Option<&str>) -> Option<Self> {
            None
        }
        pub fn event(&mut self, _: u8, _: u8, _: i16, _: i16) -> bool {
            false
        }
        pub fn visible(&mut self, _: u32) -> bool {
            false
        }
        pub fn position(&mut self) -> i32 {
            -1
        }
        pub fn read_pixels(
            &mut self,
            _: &streaming_host_sdk::stream::dmabuf::DmaBufFrame,
        ) -> Option<Vec<u8>> {
            None
        }
        pub fn calibrated_pixels(
            &mut self,
            _: &streaming_host_sdk::stream::dmabuf::DmaBufFrame,
        ) -> Option<Vec<u8>> {
            None
        }
        pub fn upload(
            &mut self,
            _: u64,
            _: u64,
            _: &[u8],
        ) -> Option<streaming_host_sdk::stream::dmabuf::DmaBufFrame> {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A separate probe from paired PLAY. The title runs only when the
    // operator explicitly supplies its installed app ID.
    #[test]
    #[ignore = "requires a built seat host and an offline-capable game"]
    fn same_profile_opens_game_window_in_two_fresh_namespaces() {
        let exe = PathBuf::from(env::var_os("AMATERASU_SEAT_HOST").unwrap());
        let game = env::var("AMATERASU_SEAT_GAME")
            .unwrap()
            .parse::<std::num::NonZeroU32>()
            .unwrap();
        let mut message = b"check".to_vec();
        message.extend(game.get().to_le_bytes());
        let state = tempfile::tempdir_in("/tmp").unwrap();
        let root = state.path().join("profiles");
        let id = "cccccccc-5555-4444-9999-000000000000";
        for _ in 0..2 {
            let profile = profile::Profile::claim(&root, id).unwrap();
            let mut worker = start(
                960,
                540,
                60,
                false,
                "steam-check",
                &exe,
                Some((profile, 0, None)),
            )
            .unwrap();
            let mut reply = Vec::new();
            worker
                .exchange(&message, Duration::from_secs(115), &mut reply)
                .unwrap();
            assert_eq!(reply, b"ready");
        }
        state.close().unwrap();
    }
}
