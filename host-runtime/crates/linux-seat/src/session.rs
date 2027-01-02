//! Bootstrap services only inside the anonymous worker namespace.
use super::{native::Display, *};
use std::os::unix::{
    fs::DirBuilderExt,
    fs::{PermissionsExt, symlink},
};

fn service(name: &str, args: &[&str]) -> io::Result<Child> {
    Command::new(name)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

fn wait_for(
    child: &mut Child,
    mut ready: impl FnMut() -> bool,
    reason: &'static str,
) -> io::Result<()> {
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end && child.try_wait()?.is_none() {
        if ready() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    Err(io::Error::other(reason))
}

fn compositor(w: u32, h: u32) -> io::Result<(Child, String)> {
    let var = |key| env::var(key).map_err(|_| io::ErrorKind::InvalidInput);
    let runtime = PathBuf::from(var("XDG_RUNTIME_DIR")?);
    let card = var("SEAT_CARD")?;
    let name = var("SEAT_CONNECTOR")?;
    let hz = var("SEAT_HZ")?;
    let device = fs::canonicalize(format!(
        "/sys/class/drm/{}/device",
        card.trim_start_matches("/dev/dri/")
    ))?;
    let id = device
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| {
            s.strip_prefix("vibe-seat")
                .is_some_and(|n| matches!(n, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8"))
        })
        .ok_or(io::ErrorKind::InvalidData)?;
    // A private unprivileged copy has no file capabilities. KWin gets only the
    // assigned DRM node, never control of the real login session or its VT.
    fs::copy("/usr/bin/kwin_wayland", "/tmp/seat/kwin_wayland")?;
    #[cfg(seat_native)]
    fs::write(
        "/tmp/seat/allocator.so",
        include_bytes!(concat!(env!("OUT_DIR"), "/seat-allocator.so")),
    )?;
    let mut kwin = Command::new("/tmp/seat/kwin_wayland")
        .env("LD_PRELOAD", "/tmp/seat/allocator.so")
        .env("SEAT_NAME", format!("seat-{id}"))
        .env("KWIN_DRM_DEVICES", &card)
        .env("KWIN_DRM_USE_COLOR_PIPELINE", "0")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .args([
            "--drm",
            "--socket",
            "kwin-seat",
            "--no-kactivities",
            "--no-lockscreen",
            "--no-global-shortcuts",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()?;
    let enabled = format!(
        "/sys/class/drm/{}-{name}/enabled",
        card.trim_start_matches("/dev/dri/")
    );
    wait_for(
        &mut kwin,
        || {
            runtime.join("kwin-seat").exists()
                && fs::read_to_string(&enabled).is_ok_and(|s| s.trim() == "enabled")
        },
        "KWin did not enable VDisplay",
    )?;
    let hdr = var("SEAT_HDR")? == "1";
    let state = if hdr { "enable" } else { "disable" };
    let mut config = Command::new("kscreen-doctor");
    config.args([
        format!("output.{name}.mode.1"),
        format!("output.{name}.scale.1"),
        format!("output.{name}.hdr.{state}"),
        format!("output.{name}.wcg.{state}"),
    ]);
    if hdr {
        config.arg(format!("output.{name}.sdr-brightness.203"));
    }
    if !config.stdin(Stdio::null()).status()?.success() {
        return Err(io::Error::other("Private KWin mode setup failed"));
    }
    let _ = Logger::stderr(ID).info(format!(
        "Private KWin {name} requested {w}x{h}@{hz} HDR={hdr}"
    ));
    Ok((kwin, "kwin-seat".into()))
}

fn display(w: u32, h: u32) -> io::Result<Child> {
    let (kwin, wayland) = compositor(w, h)?;
    let display = env::var("DISPLAY").map_err(|_| io::ErrorKind::InvalidInput)?;
    let mut cookie = [0u8; 16];
    getrandom::fill(&mut cookie).map_err(|_| io::Error::other("X authority unavailable"))?;
    let mut auth = Command::new("xauth")
        .args(["-q", "source", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let hex = cookie
        .iter()
        .map(|v| format!("{v:02x}"))
        .collect::<String>();
    writeln!(auth.stdin.take().unwrap(), "add {display} . {hex}")?;
    if !auth.wait()?.success() {
        return Err(io::Error::other("X authority failed"));
    }
    let mut server = Command::new("Xwayland")
        .env("LD_PRELOAD", "/tmp/seat/allocator.so")
        .env("SEAT_XWAYLAND", "1")
        .env("WAYLAND_DISPLAY", wayland)
        .args([
            &display,
            "-geometry",
            &format!("{w}x{h}"),
            "-fullscreen",
            "-auth",
            "/tmp/seat/Xauthority",
            "-nolisten",
            "tcp",
            "-noreset",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()?;
    wait_for(
        &mut server,
        || Display::open(w, h, None).is_some(),
        "Private X server did not become ready",
    )?;
    if Path::new("/usr/bin/openbox").is_file() {
        service("openbox", &["--sm-disable"])?;
    }
    Ok(kwin)
}

fn audio() -> io::Result<()> {
    let runtime = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").ok_or(io::ErrorKind::InvalidData)?);
    let mut bus = service(
        "dbus-daemon",
        &[
            "--session",
            "--nofork",
            "--address",
            &env::var("DBUS_SESSION_BUS_ADDRESS").map_err(|_| io::ErrorKind::InvalidInput)?,
        ],
    )?;
    wait_for(
        &mut bus,
        || runtime.join("bus").exists(),
        "Private D-Bus unavailable",
    )?;
    let mut pw = service("pipewire", &[])?;
    wait_for(
        &mut pw,
        || runtime.join("pipewire-0").exists(),
        "Private PipeWire unavailable",
    )?;
    service("wireplumber", &[])?;
    let mut pulse = service("pipewire-pulse", &[])?;
    wait_for(
        &mut pulse,
        || runtime.join("pulse/native").exists(),
        "Private PulseAudio unavailable",
    )?;
    if !service(
        "pactl",
        &[
            "load-module",
            "module-null-sink",
            "sink_name=seat",
            "channels=2",
            "rate=48000",
        ],
    )?
    .wait()?
    .success()
    {
        return Err(io::Error::other("Private audio sink unavailable"));
    }
    wait_for(
        &mut pulse,
        || {
            Command::new("pactl")
                .args(["list", "short", "sources"])
                .output()
                .is_ok_and(|o| {
                    o.status.success()
                        && String::from_utf8_lossy(&o.stdout).contains("\tseat.monitor\t")
                })
        },
        "Private monitor unavailable",
    )?;
    // PipeWire can advertise the monitor before WirePlumber has
    // published the metadata that accepts a default sink change.
    wait_for(
        &mut pulse,
        || {
            service("pactl", &["set-default-sink", "seat"])
                .and_then(|mut child| child.wait())
                .is_ok_and(|status| status.success())
                && Command::new("pactl")
                    .arg("get-default-sink")
                    .output()
                    .is_ok_and(|o| o.status.success() && o.stdout.trim_ascii() == b"seat")
        },
        "No default seat sink",
    )
}

fn prepare_steam(root: &Path, online: bool) -> io::Result<()> {
    let path = root.join("config/loginusers.vdf");
    let mut text = String::new();
    fs::File::open(&path)?
        .take(256 * 1024 + 1)
        .read_to_string(&mut text)?;
    let data = preferences::view(&text, online)
        .filter(|s| text.len() <= 256 * 1024 && preferences::selected(s, online))
        .ok_or(io::Error::other(
            "A remembered native Steam profile is required",
        ))?;
    let mut staged = tempfile::NamedTempFile::new_in(root.join("config"))?;
    staged.write_all(data.as_bytes())?;
    staged.as_file().sync_all()?;
    staged.persist(&path)?;
    let profile =
        PathBuf::from(env::var_os("HOME").ok_or(io::ErrorKind::InvalidInput)?).join(".steam");
    fs::create_dir_all(&profile)?;
    for name in ["steam", "root"] {
        symlink(root, profile.join(name))?;
    }
    fs::File::create_new(if online {
        "/tmp/seat/online"
    } else {
        "/tmp/seat/offline"
    })?;
    Ok(())
}

pub fn initialize(
    mut pipe: UnixStream,
    mode: &str,
) -> io::Result<Option<(UnixStream, Child, UnixStream)>> {
    rustix::stdio::dup2_stderr(io::stdout())?;
    rustix::stdio::dup2_stdout(fs::OpenOptions::new().write(true).open("/dev/null")?)?;
    let verification = if mode == "serve" {
        pipe.write_all(b"V")?;
        Some(verification::receive(&pipe)?)
    } else {
        pipe.write_all(b"A")?;
        None
    };
    let (width, height) = size()?;
    fs::DirBuilder::new().mode(0o700).create("/tmp/seat")?;
    fs::create_dir("/tmp/.X11-unix")?;
    audio()?;
    let compositor = display(width, height).inspect_err(|_| {
        warn("Private KWin or Xwayland startup failed on the allocated VKMS card")
    })?;

    let root = env::current_dir()?.join(".local/share/Steam");
    if mode == "check" {
        let mut request = [0; 9];
        pipe.read_exact(&mut request)?;
        if &request != b"\x05\0\0\0check" {
            return Err(io::ErrorKind::InvalidData.into());
        }
        fs::create_dir_all(root.join("config"))?;
        fs::write(
            root.join("config/loginusers.vdf"),
            "\"users\"\n{\n\"1\"\n{\n\"AccountName\" \"fixture\"\n}\n}\n",
        )?;
        prepare_steam(&root, false)?;
        fs::write(
            "/tmp/steam-native",
            r#"#!/bin/sh
test "$VIBESHINE_PRIVATE_PROTON" = 1 &&
test "$1" = "-offlinemode" && test "$3" = "-applaunch" && test "$4" = "42" &&
test "$(awk 'NR > 2 {print $1}' /proc/net/dev)" = "lo:" &&
test ! -e /dev/uinput && test ! -e "$HOME/.steam/steam.pipe" &&
xprop -root >/dev/null
"#,
        )?;
        fs::set_permissions("/tmp/steam-native", fs::Permissions::from_mode(0o700))?;
        if service("steam", &["-applaunch", "42"])?.wait()?.success() {
            return Err(io::Error::other("Launch accepted before offline login"));
        }
        fs::File::create_new("/tmp/seat/ready")?;
        if !service("steam", &["-applaunch", "42"])?.wait()?.success() {
            return Err(io::Error::other("Offline fixture failed"));
        }
        use streaming_host_sdk::{
            outcome::Decision,
            stream::{CaptureProvider, InputEvent, InputProvider},
        };
        let logger = Logger::stderr(ID);
        let mut input = Input::open(logger.clone()).map_err(io::Error::other)?;
        let before = input.display.position();
        let mut decision = Decision::default();
        input
            .apply(InputEvent::PointerMove { dx: 11, dy: 0 }, &mut decision)
            .map_err(io::Error::other)?;
        if before < 0
            || input.display.position() != before + 11
            || decision != Decision::fulfilled()
        {
            return Err(io::Error::other("Private pointer did not move"));
        }
        #[cfg(seat_fuse)]
        if env::var_os("SEAT_GAMEPADS").is_some() {
            use streaming_host_sdk::stream::{GamepadEffect, GamepadFeedback};
            let fd = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/input/event0")?;
            input
                .apply(
                    InputEvent::GamepadState {
                        pad: 0,
                        active_mask: 1,
                        buttons: 0x1000,
                        left_trigger: 13,
                        right_trigger: 67,
                        left_x: -12345,
                        left_y: 25000,
                        right_x: 0,
                        right_y: 0,
                    },
                    &mut decision,
                )
                .map_err(io::Error::other)?;
            if decision != Decision::fulfilled() || !crate::native::pad_probe(&fd) {
                return Err(io::Error::other("Seat gamepad state was not delivered"));
            }
            let feedback = input
                .poll_feedback(&mut decision)
                .map_err(io::Error::other)?;
            if decision != Decision::fulfilled()
                || feedback
                    != [GamepadFeedback {
                        pad: 0,
                        effect: GamepadEffect::Rumble {
                            low: 21034,
                            high: 4567,
                        },
                    }]
            {
                return Err(io::Error::other("Seat gamepad rumble was not returned"));
            }
            input
                .cleanup()
                .map_err(|_| io::Error::other("Seat gamepad cleanup failed"))?;
            let _ = Logger::stderr(ID)
                .info("Private gamepad button, sticks, triggers and rumble passed");
        }
        let mut source = Screen::open(logger, width, height, 60).map_err(io::Error::other)?;
        // Publication sequences belong to DRM. An idle desktop can legitimately
        // have no new frame, so force damage and wait for two distinct flips.
        let mut last = 0;
        let hdr = env::var("SEAT_HDR").as_deref() == Ok("1");
        let node = env::var("SEAT_RENDER_NODE").unwrap();
        let mut probe =
            Display::open(width, height, Some(&node)).ok_or(io::Error::other("No readback GPU"))?;
        for (color, expected) in [
            ("black", 0),
            ("#808080", if hdr { 439 } else { 128 }),
            ("white", if hdr { 594 } else { 255 }),
        ] {
            if !service("xsetroot", &["-solid", color])?.wait()?.success() {
                return Err(io::Error::other("Failed to paint private display"));
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let frame = source.capture(&mut decision).map_err(io::Error::other)?;
                if decision.check_result(true).is_err() {
                    return Err(io::Error::other("Missing capture outcome"));
                }
                if let Some(frame) = frame {
                    if frame.sequence <= last
                        || frame.width != width
                        || frame.height != height
                        || frame.planes.is_empty()
                    {
                        return Err(io::Error::other("Invalid private DRM presentation"));
                    }
                    last = frame.sequence;
                    let pq = matches!(
                        frame.color,
                        streaming_host_sdk::stream::dmabuf::FrameColor::Bt2020Pq(_)
                    );
                    if pq != hdr {
                        return Err(io::Error::other("Wrong transfer function"));
                    }
                    let pixels = probe
                        .read_pixels(&frame)
                        .ok_or(io::Error::other("DMA-BUF read failed"))?;
                    let i = ((height / 4 * width + width / 4) * 4) as usize;
                    let word = u32::from_le_bytes(pixels[i..i + 4].try_into().unwrap());
                    let ten = frame.fourcc.to_le_bytes()[2..] == *b"30";
                    let rgb = [0, 1, 2].map(|c| {
                        if ten {
                            (word >> (10 * c)) & 1023u32
                        } else {
                            (word >> (8 * c)) & 255u32
                        }
                    });
                    // Scanout calibration is part of the picture. Apply the same per-frame LUT as the encoder.
                    let max = if ten { 1023 } else { 255 };
                    let rgb = frame.gamma_lut.as_ref().map_or(rgb, |lut| {
                        lut.sample(rgb.map(|v| ((v * 65535 + max / 2) / max) as u16))
                            .map(|v| (u32::from(v) * max + 32767) / 65535)
                    });
                    let _ = Logger::stderr(ID).info(format!(
                        "Patch {color} gamma={} format {:?} channels {rgb:?} target {expected}",
                        frame.gamma_lut.is_some(),
                        String::from_utf8_lossy(&frame.fourcc.to_le_bytes())
                    ));
                    if hdr && !ten {
                        return Err(io::Error::other("Missing 10-bit scanout"));
                    }
                    if rgb
                        .iter()
                        .all(|v| (if ten && !hdr { *v / 4 } else { *v }).abs_diff(expected) < 10)
                    {
                        break;
                    }
                }
                if Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
            }
        }
        if env::var_os("SEAT_CHECK_CADENCE").is_some() {
            drop(source);
            let mut source =
                Screen::open(Logger::stderr(ID), width, height, 157).map_err(io::Error::other)?;
            let mut cube = service(
                "vkcube",
                &[
                    "--wsi",
                    "xcb",
                    "--width",
                    "2400",
                    "--height",
                    "1300",
                    "--present_mode",
                    "2",
                ],
            )?;
            let start = Instant::now();
            let mut stamps = Vec::new();
            let mut empty = 0;
            let mut gaps = 0;
            let mut previous = None;
            while start.elapsed() < Duration::from_secs(16) {
                if cube.try_wait()?.is_some() {
                    return Err(io::Error::other("Vulkan test exited"));
                }
                let frame = source.capture(&mut decision).map_err(io::Error::other)?;
                if decision.check_result(true).is_err() {
                    return Err(io::Error::other("Missing capture outcome"));
                }
                if start.elapsed() < Duration::from_secs(1) {
                    continue;
                }
                if let Some(frame) = frame {
                    if stamps.is_empty() {
                        let _ = Logger::stderr(ID).info(format!(
                            "Virtual Screen {}x{} {:?} modifier {:#x} fence {}",
                            frame.width,
                            frame.height,
                            frame.color,
                            frame.modifier,
                            frame.planes[0].acquire_fence.is_some()
                        ));
                    }
                    if let Some(last) = previous {
                        gaps += frame.sequence.saturating_sub(last + 1);
                    }
                    previous = Some(frame.sequence);
                    stamps.push(frame.timestamp_ns);
                } else {
                    empty += 1;
                }
            }
            let elapsed = start.elapsed().as_secs_f64() - 1.0;
            if stamps.len() < 2 || stamps.windows(2).any(|v| v[0] >= v[1]) {
                return Err(io::Error::other("No advancing VKMS presentations"));
            }
            let _=Logger::stderr(ID).info(format!("Virtual Screen cadence {} frames over {elapsed:.3}s ({:.2} fps), {gaps} skipped DRM sequences, {empty} idle polls",stamps.len(),stamps.len() as f64/elapsed));
        }
        pipe.write_all(b"\x05\0\0\0ready")?;
        return Ok(None);
    }
    if mode == "steam-check" {
        let mut request = [0; 9];
        pipe.read_exact(&mut request)?;
        if &request[4..] != b"check" || !matches!(request[..4], [5 | 9, 0, 0, 0]) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        start_steam(&root, false)?;
        if request[0] == 9 {
            let mut bytes = [0; 4];
            pipe.read_exact(&mut bytes)?;
            check_game(&root, u32::from_le_bytes(bytes))?;
        }
        pipe.write_all(b"\x05\0\0\0ready")?;
        return Ok(None);
    }
    let online = mode == "serve" && env::var("SEAT_STEAM_ONLINE").as_deref() == Ok("1");
    if root.is_dir() && start_steam(&root, online).is_err() {
        warn("Private Steam startup was not confirmed. Standalone applications remain available");
    }
    Ok(Some((
        pipe,
        compositor,
        verification.ok_or(io::ErrorKind::InvalidData)?,
    )))
}

fn start_steam(root: &Path, online: bool) -> io::Result<()> {
    prepare_steam(root, online)?;
    let log = root.join("logs/steamui_login.txt");
    // Replace the inherited log in the overlay. A successful login from the
    // console must never count as evidence for this worker.
    fs::create_dir_all(root.join("logs"))?;
    fs::write(&log, [])?;
    let mut bootstrap = service("/usr/bin/steam", &[])?;
    let deadline = Instant::now() + Duration::from_secs(22);
    while Instant::now() < deadline {
        if let Some(status) = bootstrap.try_wait()?
            && !status.success()
        {
            return Err(io::Error::other(
                "The private Steam bootstrap exited unsuccessfully",
            ));
        }
        let mut data = String::new();
        if fs::File::open(&log)
            .and_then(|f| f.take(512 * 1024).read_to_string(&mut data))
            .is_ok()
            && if online {
                online_login(&data)
            } else {
                offline_login(&data)
            }
        {
            fs::File::create_new("/tmp/seat/ready")?;
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    Err(io::Error::other(
        "Steam did not confirm the requested login mode",
    ))
}

pub(super) fn online_login(events: &str) -> bool {
    let mut connecting = false;
    let mut ready = false;
    for line in events.lines() {
        if line.contains("Client version:") || line.ends_with("Start offline - 1") {
            connecting = false;
            ready = false;
        } else if line.contains("SetLoginState:") {
            if line.contains("WaitingForNetwork") {
                connecting = false;
            }
            if line.ends_with("SetLoginState: WaitingForServerResponse - OK") {
                connecting = true;
            }
            ready = connecting && line.ends_with("SetLoginState: Success - OK");
        }
    }
    ready
}

pub(super) fn offline_login(events: &str) -> bool {
    let mut offline = false;
    let mut ready = false;
    for line in events.lines() {
        if line.contains("Client version:") || line.contains("Start offline -") {
            offline = line.ends_with("Start offline - 1");
            ready = false;
        } else if line.contains("SetLoginState:") {
            if [
                "WaitingForNetwork",
                "WaitingForServerResponse",
                "WaitingForCredentials",
            ]
            .iter()
            .any(|s| line.contains(s))
            {
                offline = false
            }
            ready = offline && line.ends_with("SetLoginState: Success - OK");
        }
    }
    ready
}

#[test]
fn online_requires_a_successful_server_login() {
    let ok = "SetLoginState: WaitingForServerResponse - OK\nStart offline - 0\nSetLoginState: Success - OK";
    assert!(online_login(ok));
    assert!(!offline_login(ok));
    assert!(!online_login("SetLoginState: Success - OK"));
    assert!(!online_login(&format!(
        "{ok}\nStart offline - 1\nSetLoginState: Success - OK"
    )));
    assert!(!online_login(&format!("{ok}\nClient version: 2")));
}

#[test]
fn login_requires_fresh_offline_evidence() {
    let ok = "Start offline - 1\nSetLoginState: Success - OK";
    assert!(offline_login(ok));
    assert!(!offline_login("SetLoginState: Success - OK"));
    assert!(!offline_login(&format!("{ok}\nStart offline - 0")));
    assert!(!offline_login(
        "Start offline - 1\nSetLoginState: WaitingForNetwork\nSetLoginState: Success - OK"
    ));
}

/// The optional real-game check runs in the seat PID namespace. A launcher
/// exit alone does not demonstrate that Steam handed off to an application.
fn check_game(root: &Path, id: u32) -> io::Result<()> {
    let games = streaming_host_steam_library::discover(&[root.to_owned()], &Logger::stderr(ID));
    let game = games
        .games
        .iter()
        .find(|game| game.app_id == id)
        .ok_or(io::Error::other("No installed Steam game matches this ID"))?;
    let dir = game.install_directory.canonicalize()?;
    let (w, h) = size()?;
    let mut display =
        Display::open(w, h, None).ok_or(io::Error::other("Missing private display"))?;
    let mut launcher = service("steam", &["-applaunch", &id.to_string()])?;
    let end = Instant::now() + Duration::from_secs(75);
    while Instant::now() < end {
        if let Some(status) = launcher.try_wait()?
            && !status.success()
        {
            return Err(io::Error::other("The private Steam launcher failed"));
        }
        for item in fs::read_dir("/proc")?.flatten() {
            let Ok(id) = item.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let pid = item.path();
            if game_image(&pid, &dir) && display.visible(id) {
                std::thread::sleep(Duration::from_secs(3));
                if game_image(&pid, &dir) && display.visible(id) {
                    return Ok(());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(io::Error::other(
        "The seat did not observe a visible window owned by a game in its installation directory",
    ))
}

/// Under Proton the process executable points at Wine and the working
/// directory can be unrelated. Require a mapped game image in that case.
fn game_image(pid: &Path, dir: &Path) -> bool {
    if fs::read_link(pid.join("exe")).is_ok_and(|path| path.starts_with(dir)) {
        return true;
    }
    use std::io::{BufRead, BufReader};
    let Ok(file) = fs::File::open(pid.join("maps")) else {
        return false;
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .any(|line| {
            let Some(pos) = line.find('/') else {
                return false;
            };
            let image = Path::new(&line[pos..]);
            image.starts_with(dir)
                && image
                    .extension()
                    .is_some_and(|s| s.eq_ignore_ascii_case("exe"))
        })
}

/// Ask only the worker's private Steam to flush its profile. The private
/// pipe mount and network namespace are still available at this point.
pub fn shutdown() {
    if !Path::new("/tmp/seat/ready").exists() {
        return;
    }
    let Ok(mut client) = service("/usr/bin/steam", &["-shutdown"]) else {
        warn("Steam did not accept the private profile shutdown request");
        return;
    };
    let end = Instant::now() + Duration::from_secs(6);
    while Instant::now() < end {
        let _ = client.try_wait();
        // Steam may leave its pid file behind. Check the process inside
        // this worker's PID namespace, never signal a pid from that file.
        let alive = fs::read_to_string(".steam/steam.pid")
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
            .and_then(|pid| fs::read_to_string(format!("/proc/{pid}/stat")).ok())
            .is_some_and(|stat| stat.contains("(steam) ") && !stat.contains("(steam) Z"));
        if !alive {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = Logger::stderr(ID).log_warning(
        "Private Steam shutdown timed out",
        "Steam is still running after its shutdown request",
        "Saved files remain on disk but unsaved changes may be lost",
    );
}
