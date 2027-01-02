//! A private evdev view. The console never creates a kernel input device.
use super::*;
use streaming_host_gamepad_reports::snapshot::{BUTTONS, Snapshot};
use streaming_host_sdk::stream::{GamepadEffect, GamepadFeedback, InputEvent};

// Version 1 of the deployed socket service transmits only the suffix.
// Keep both ends on the same prefix, including across mixed upgrades.
#[cfg(seat_fuse)]
const MOUNT_PREFIX: &str = "amaterasu-pads-";

pub(super) struct Mount {
    path: PathBuf,
    metadata: Option<tempfile::TempDir>,
    life: UnixStream,
    done: Option<std::sync::mpsc::Receiver<()>>,
}

// Socket activation lets a regular user service do the fusermount3 step
// while the streaming host and its children keep NoNewPrivileges. Neither
// the client nor the game chooses a filesystem path in the mount service.
#[cfg(seat_fuse)]
fn check_peer(socket: &UnixStream) -> io::Result<()> {
    let uid = rustix::process::geteuid();
    if uid.is_root() || rustix::net::sockopt::socket_peercred(socket)?.uid != uid {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    socket.set_read_timeout(Some(Duration::from_secs(4)))?;
    socket.set_write_timeout(Some(Duration::from_secs(4)))
}

#[cfg(seat_fuse)]
pub(super) fn serve_connection(mut socket: UnixStream) -> io::Result<()> {
    check_peer(&socket)?;
    let mut request = [0; 2];
    socket.read_exact(&mut request)?;
    let [1, count @ 1..=4] = request else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let mount = tempfile::Builder::new()
        .prefix(MOUNT_PREFIX)
        .rand_bytes(16)
        .tempdir_in("/tmp")?;
    let name = mount.path().file_name().unwrap().as_encoded_bytes();
    socket.write_all(&name[name.len() - 16..])?;
    // pad_serve sends R only once the mount is usable. EOF retires it.
    if !crate::native::serve(mount.path(), &socket, count) {
        return Err(io::Error::other("Private gamepad service failed"));
    }
    mount.close()
}

impl Mount {
    // libudev requires sysfs inodes. Use a read-only HID directory as a
    // template in the worker's private mount namespace. Never bind the
    // corresponding device node. Both data paths end at this seat's FUSE.
    pub(super) fn dualsense(&mut self, cmd: &mut Command) -> io::Result<()> {
        use streaming_host_gamepad_reports::dualsense_usb::{DESCRIPTOR, get_feature};
        let root = "/sys/devices/virtual/misc/uhid";
        fs::metadata(root)?;
        let (source, leaf) = fs::read_dir("/sys/class/hidraw")?
            .flatten()
            .find_map(|entry| {
                let path = entry.path().canonicalize().ok()?;
                let parent = path.parent()?.parent()?;
                if !parent.starts_with("/sys/devices")
                    || parent.starts_with(root)
                    || parent.components().count() < 7
                    || parent.join("subsystem").canonicalize().ok()? != Path::new("/sys/bus/hid")
                    || !parent.join("uevent").is_file()
                    || !path.join("uevent").is_file()
                {
                    return None;
                }
                Some((parent.to_owned(), entry.file_name()))
            })
            .ok_or(io::ErrorKind::NotFound)?;
        let mut target = PathBuf::from(root);
        // Keep relative subsystem symlinks at the original depth.
        while target.components().count() + 1 < source.components().count() {
            target.push("seat");
        }
        target.push("0003:054C:0CE6.0001");
        let raw = target.join("hidraw").join(leaf);
        let meta = tempfile::tempdir()?;
        let dir = meta.path();
        fs::write(
            dir.join("hid"),
            "HID_ID=0003:0000054C:00000CE6\nHID_NAME=DualSense Wireless Controller\nHID_PHYS=usb-seat/input0\nHID_UNIQ=02:56:47:50:53:00\n\n",
        )?;
        fs::write(dir.join("raw"), "MAJOR=240\nMINOR=240\nDEVNAME=hidraw240\n")?;
        fs::create_dir(dir.join("class"))?;
        std::os::unix::fs::symlink(&raw, dir.join("class/hidraw240"))?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(self.path.join(".control"))?;
        file.write_all(&[&[0xfd][..], DESCRIPTOR].concat())?;
        for id in [5, 9, 32] {
            let mut buf = [0u8; 65];
            buf[0] = 0xfc;
            let n = get_feature(id, [0, 0x53, 0x50, 0x47, 0x56, 2], &mut buf[1..]);
            file.write_all(&buf[..=n])?;
        }
        file.write_all(streaming_host_gamepad_reports::Report::default().bytes())?;
        cmd.arg("--bind")
            .arg(self.path.join(".ds5"))
            .arg("/dev/hidraw240")
            .args(["--tmpfs", root, "--ro-bind"])
            .arg(source)
            .arg(&target)
            .arg("--ro-bind")
            .arg(dir.join("hid"))
            .arg(target.join("uevent"))
            .arg("--ro-bind")
            .arg(dir.join("raw"))
            .arg(raw.join("uevent"))
            .arg("--ro-bind")
            .arg(dir.join("class"))
            .arg("/sys/class/hidraw");
        self.metadata = Some(meta);
        let _ = Logger::stderr(ID)
            .info("Private pad 0: one DualSense (054c:0ce6) with matching HID and evdev identity");
        Ok(())
    }

    pub(super) fn select_playstation(&self, mask: u16) -> io::Result<()> {
        fs::OpenOptions::new()
            .write(true)
            .open(self.path.join(".control"))?
            .write_all(&[0xff, mask as u8])
    }

    #[cfg(seat_fuse)]
    fn remote(mut life: UnixStream, count: u8) -> io::Result<(PathBuf, UnixStream)> {
        check_peer(&life)?;
        life.write_all(&[1, count])?;
        let mut suffix = [0; 16];
        life.read_exact(&mut suffix)?;
        if !suffix.iter().all(u8::is_ascii_alphanumeric) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let name = std::str::from_utf8(&suffix).map_err(|_| io::ErrorKind::InvalidData)?;
        Ok((PathBuf::from(format!("/tmp/{MOUNT_PREFIX}{name}")), life))
    }

    #[cfg(seat_fuse)]
    fn local(count: u8) -> io::Result<(PathBuf, UnixStream, std::sync::mpsc::Receiver<()>)> {
        let path = tempfile::Builder::new()
            .prefix(MOUNT_PREFIX)
            .tempdir_in("/tmp")?
            .keep();
        let (life, server) = UnixStream::pair()?;
        let (sent, done) = std::sync::mpsc::channel();
        let mount = path.clone();
        std::thread::Builder::new()
            .name("private-evdev".into())
            .spawn(move || {
                let ok = crate::native::serve(&mount, &server, count);
                if fs::remove_dir(mount).is_err() || !ok {
                    let _ = Logger::stderr(ID).log_warning(
                        "Private gamepad service unavailable",
                        "The input filesystem could not start or retire cleanly",
                        "No console device is used",
                    );
                }
                let _ = sent.send(());
            })?;
        Ok((path, life, done))
    }

    #[cfg(seat_fuse)]
    fn create(cmd: &mut Command, count: u8) -> io::Result<Self> {
        let (path, mut life, done) = if let Some(addr) = env::var_os("AMATERASU_SEAT_PAD_SOCKET") {
            let (path, socket) = Self::remote(UnixStream::connect(addr)?, count)?;
            (path, socket, None)
        } else {
            let (path, socket, done) = Self::local(count)?;
            (path, socket, Some(done))
        };
        life.set_read_timeout(Some(Duration::from_secs(4)))?;
        let mut ready = [0];
        life.read_exact(&mut ready)?;
        if ready != *b"R" {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let devices = (0..count)
            .map(|i| format!("/dev/input/event{i}"))
            .collect::<Vec<_>>()
            .join(":");
        cmd.arg("--bind")
            .arg(&path)
            .arg("/dev/input")
            .env("SDL_JOYSTICK_DEVICE", devices)
            .env("SDL_JOYSTICK_HIDAPI", "0")
            .env("SEAT_GAMEPADS", count.to_string());
        Ok(Self {
            path,
            life,
            done,
            metadata: None,
        })
    }

    pub(super) fn setup(cmd: &mut Command) -> Option<Self> {
        let count = env::var("AMATERASU_SEAT_GAMEPADS").map_or(Some(1), |n| n.parse::<u8>().ok());
        if count == Some(0) {
            return None;
        }
        #[cfg(seat_fuse)]
        if let Some(n @ 1..=4) = count
            && let Ok(mount) = Self::create(cmd, n)
        {
            return Some(mount);
        }
        #[cfg(not(seat_fuse))]
        let _ = cmd;
        let _ = Logger::stderr(ID).log_warning(
            "Private controllers unavailable",
            "Check the 0 to 4 slot setting, FUSE 3 support and mount permissions",
            "Only private keyboard and mouse remain available",
        );
        None
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        let _ = self.life.shutdown(std::net::Shutdown::Both);
        if let Some(done) = &self.done
            && done.recv_timeout(Duration::from_millis(500)).is_err()
        {
            let _ = Logger::stderr(ID).log_warning(
                "Private controller cleanup delayed",
                "The mount has not acknowledged shutdown",
                "A new seat uses a different mount",
            );
        }
    }
}

pub(super) struct Pads {
    file: fs::File,
    state: Vec<Snapshot>,
    cross_cycle_logged: bool,
    hid: Option<(streaming_host_gamepad_reports::Report, Instant, bool, bool)>,
}

impl Pads {
    pub(super) fn open() -> Option<Self> {
        let count = env::var("SEAT_GAMEPADS")
            .ok()?
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=4).contains(n))?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/input/.control")
            .ok()?;
        Some(Self {
            file,
            state: vec![Snapshot::default(); count],
            cross_cycle_logged: false,
            hid: Path::new("/dev/hidraw240")
                .exists()
                .then(|| (Default::default(), Instant::now(), false, false)),
        })
    }

    fn send(&mut self, pad: u8, s: Snapshot) -> io::Result<()> {
        let bits = BUTTONS.iter().enumerate().fold(0i16, |v, (i, (flag, _))| {
            v | ((i16::from(s.buttons & flag != 0)) << i)
        });
        let (x, y) = s.hat();
        let words = [
            i16::from(pad),
            bits,
            s.x,
            s.y.saturating_neg(),
            s.lt.into(),
            s.rx,
            s.ry.saturating_neg(),
            s.rt.into(),
            x as i16,
            y as i16,
        ];
        let packet = words.map(i16::to_ne_bytes);
        self.file.write_all(packet.as_flattened())?;
        if pad == 0
            && let Some((report, started, _, clicked)) = &mut self.hid
        {
            report.state(s);
            self.file.write_all(report.advance(started.elapsed()))?;
            if !self.cross_cycle_logged
                && self.state[0].buttons & 0x1000 != 0
                && s.buttons & 0x1000 == 0
            {
                self.cross_cycle_logged = true;
                let _ = Logger::stderr(ID)
                    .info("Private DualSense: first Cross press and release written to HID");
            }
            if !*clicked && s.buttons & 0x100000 != 0 {
                *clicked = true;
                let _ = Logger::stderr(ID)
                    .info("Private DualSense: first touchpad click written to HID");
            }
        }
        self.state[pad as usize] = s;
        Ok(())
    }

    pub(super) fn apply(&mut self, event: InputEvent) -> io::Result<()> {
        let pad = event.controller_slot().ok_or(io::ErrorKind::InvalidInput)?;
        let old = *self
            .state
            .get(pad as usize)
            .ok_or(io::ErrorKind::Unsupported)?;
        if let InputEvent::GamepadConnected { family, .. } = event {
            use streaming_host_sdk::stream::GamepadFamily;
            let profile = match family {
                GamepadFamily::PlayStation => Some(1),
                GamepadFamily::Xbox => Some(0),
                GamepadFamily::Nintendo => Some(2),
                GamepadFamily::Steam => Some(3),
                _ => None,
            };
            if let Some(profile) = profile {
                self.file.write_all(&[pad, profile])?;
            }
        }
        if pad == 0
            && let Some((report, started, touched, _)) = &mut self.hid
        {
            match event {
                InputEvent::GamepadTouch {
                    contact,
                    phase,
                    x,
                    y,
                    ..
                } => {
                    report.touch(contact, phase, x, y);
                    self.file.write_all(report.advance(started.elapsed()))?;
                    if !*touched {
                        *touched = true;
                        let _ = Logger::stderr(ID)
                            .info("Private DualSense: first touch contact written to HID");
                    }
                    return Ok(());
                }
                InputEvent::GamepadMotion { sensor, sample, .. } => {
                    report.motion(sensor, sample);
                    return self.file.write_all(report.advance(started.elapsed()));
                }
                InputEvent::GamepadBattery {
                    status, percent, ..
                } => {
                    report.battery(status, percent);
                    return self.file.write_all(report.advance(started.elapsed()));
                }
                InputEvent::GamepadState { active_mask, .. } if active_mask & 1 == 0 => {
                    *report = Default::default()
                }
                _ => {}
            }
        }
        let next = match event {
            InputEvent::GamepadArrival { .. } | InputEvent::GamepadConnected { .. } => old,
            InputEvent::GamepadState { active_mask, .. } if active_mask & (1 << pad) == 0 => {
                Snapshot::default()
            }
            _ => old.updated(event)?.ok_or(io::ErrorKind::Unsupported)?,
        };
        self.send(pad, next)
    }

    pub(super) fn feedback(&mut self) -> io::Result<Vec<GamepadFeedback>> {
        let mut out = Vec::new();
        for _ in 0..self.state.len() {
            let mut bytes = [0u8; 6];
            match self.file.read(&mut bytes) {
                Ok(6) => {
                    let [pad, low, high] = bytes
                        .as_chunks::<2>()
                        .0
                        .first_chunk::<3>()
                        .unwrap()
                        .map(u16::from_ne_bytes);
                    if usize::from(pad) >= self.state.len() {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    out.push(GamepadFeedback {
                        pad: pad as u8,
                        effect: GamepadEffect::Rumble { low, high },
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        Ok(out)
    }

    pub(super) fn reset(&mut self) -> bool {
        if let Some((report, ..)) = &mut self.hid {
            *report = Default::default();
        }
        let mut ok = true;
        for i in 0..self.state.len() {
            ok &= self.send(i as u8, Snapshot::default()).is_ok();
            ok &= self.file.write_all(&[i as u8]).is_ok();
        }
        ok
    }
}

#[cfg(all(test, seat_fuse))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    #[test]
    fn broker_rejects_invalid_requests_and_path_components() {
        for request in [[0, 1], [1, 0], [1, 5]] {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.write_all(&request).unwrap();
            assert_eq!(
                serve_connection(server).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let (client, mut server) = UnixStream::pair().unwrap();
        server.write_all(b"../other/dir/abc").unwrap();
        assert_eq!(
            Mount::remote(client, 1).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    #[ignore = "requires FUSE 3, bubblewrap, SDL2 development files and cc"]
    fn simultaneous_sdl_controllers_keep_input_and_rumble_separate() {
        let tmp = tempfile::tempdir().unwrap();
        let probe = tmp.path().join("pad-test");
        assert!(
            Command::new("cc")
                .args(["tests/controller-check.c", "-lSDL2", "-o"])
                .arg(&probe)
                .status()
                .unwrap()
                .success()
        );
        let open = |sign: &str| {
            let mut cmd = Command::new("bwrap");
            cmd.env_clear()
                .env("PATH", "/usr/bin")
                .args([
                    "--die-with-parent",
                    "--unshare-net",
                    "--unshare-pid",
                    "--ro-bind",
                    "/",
                    "/",
                    "--proc",
                    "/proc",
                    "--dev",
                    "/dev",
                    "--tmpfs",
                    "/run/user",
                    "--tmpfs",
                    "/tmp",
                    "--ro-bind",
                ])
                .arg(&probe)
                .arg("/tmp/test");
            let mut mount = Mount::create(&mut cmd, 1).unwrap();
            if sign == "1" {
                mount.select_playstation(1).unwrap();
                mount.dualsense(&mut cmd).unwrap();
            }
            let mut child = cmd
                .args(["--", "timeout", "12", "/tmp/test", sign])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
            assert_eq!(output.next().transpose().unwrap().as_deref(), Some("ready"));
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(mount.path.join(".control"))
                .unwrap();
            (
                mount,
                child,
                output,
                Pads {
                    file,
                    state: vec![Snapshot::default()],
                    cross_cycle_logged: false,
                    hid: (sign == "1").then(|| (Default::default(), Instant::now(), false, false)),
                },
            )
        };
        let (first, mut a, mut left, mut p) = open("1");
        let (second, mut b, mut right, mut q) = open("-1");
        let drive = |pads: &mut Pads, x| {
            pads.apply(InputEvent::GamepadAxis {
                pad: 0,
                usage: 0x30,
                value: x,
            })
            .unwrap();
            pads.apply(InputEvent::GamepadState {
                pad: 0,
                active_mask: 1,
                buttons: if x > 0 { 0x100000 } else { 0 },
                left_trigger: 0,
                right_trigger: 0,
                left_x: x,
                left_y: 0,
                right_x: x / 4,
                right_y: -x / 8,
            })
            .unwrap();
            pads.apply(InputEvent::GamepadButton {
                pad: 0,
                usage: 1,
                pressed: true,
            })
            .unwrap();
        };
        p.apply(InputEvent::GamepadTouch {
            pad: 0,
            contact: 12,
            phase: streaming_host_sdk::stream::TouchPhase::Down,
            x: 65535,
            y: 0,
        })
        .unwrap();
        drive(&mut p, 24000);
        assert_eq!(left.next().transpose().unwrap().as_deref(), Some("moving"));
        assert!(q.feedback().unwrap().is_empty());
        drive(&mut q, -24000);
        assert_eq!(right.next().transpose().unwrap().as_deref(), Some("moving"));
        let expected = |low, high| {
            vec![GamepadFeedback {
                pad: 0,
                effect: GamepadEffect::Rumble { low, high },
            }]
        };
        assert_eq!(p.feedback().unwrap(), expected(47001, 11005));
        assert_eq!(q.feedback().unwrap(), expected(21003, 53007));
        assert!(p.reset());
        assert!(a.wait().unwrap().success());
        drop(p);
        drop(first);
        assert!(b.try_wait().unwrap().is_none());
        assert!(q.reset());
        assert!(b.wait().unwrap().success());
        drop(q);
        drop(second);
    }
}
