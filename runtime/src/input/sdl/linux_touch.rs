//! Linux evdev splits DualSense touch and click from the mapped joystick.
//! Read only the matching controller's reports when SDL lacks that surface.
use super::{Contact, Touchpad};
use sdl3::sys::gamepad::*;
use std::{
    ffi::CStr,
    fs,
    io::{ErrorKind, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    ptr::NonNull,
};

pub(super) struct Reader {
    file: Source,
    state: (bool, [Option<Contact>; 2]),
}

impl Reader {
    pub(super) fn open(handle: NonNull<SDL_Gamepad>) -> Option<Self> {
        // SAFETY: called with an open controller under SDL's joystick lock.
        let path = unsafe {
            let h = handle.as_ptr();
            if SDL_GetGamepadVendor(h) != 0x054c
                || !matches!(SDL_GetGamepadProduct(h), 0x0ce6 | 0x0df2)
            {
                return None;
            }
            let path = SDL_GetGamepadPath(h);
            if path.is_null() {
                return None;
            }
            CStr::from_ptr(path).to_str().ok()?
        };
        let node = if let Some(number) = path.strip_prefix("/dev/hidraw") {
            Path::new("/dev").join(format!("hidraw{}", number.parse::<u32>().ok()?))
        } else {
            let number = path.strip_prefix("/dev/input/event")?.parse::<u32>().ok()?;
            let root =
                fs::canonicalize(format!("/sys/class/input/event{number}/device/device")).ok()?;
            let entry = fs::read_dir(root.join("hidraw")).ok()?.next()?.ok()?;
            Path::new("/dev").join(entry.file_name())
        };
        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&node)
        {
            Ok(file) => Source::Hid(file),
            Err(e) if e.kind() == ErrorKind::PermissionDenied => Source::companion(&node)?,
            Err(_) => return None,
        };
        println!(
            "[input] DualSense touchpad via {} {} for {path}",
            if matches!(file, Source::Hid(_)) {
                "direct"
            } else {
                "touch service"
            },
            node.display()
        );
        Some(Self {
            file,
            state: Default::default(),
        })
    }

    pub(super) fn sample(&mut self, device: i32) -> Option<(bool, Touchpad)> {
        let mut bytes = [0; 128];
        for _ in 0..64 {
            match self.file.read(&mut bytes) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(_) | Ok(0) => {
                    return None;
                }
                Ok(n) => self.state = decode(&bytes[..n]).unwrap_or_default(),
            }
        }
        Some((
            self.state.0,
            Touchpad {
                device,
                fingers: self.state.1,
            },
        ))
    }
}

fn decode(report: &[u8]) -> Option<(bool, [Option<Contact>; 2])> {
    let body = match (report.first()?, report.len()) {
        (1, 64) => &report[1..],
        (0x31, 78) => &report[2..],
        _ => return None,
    };
    let fingers = std::array::from_fn(|i| {
        let p = &body[32 + i * 4..];
        if p[0] & 128 != 0 {
            return None;
        }
        let x = u16::from_le_bytes([p[1], p[2]]) & 4095;
        let y = u16::from_le_bytes([p[2], p[3]]) >> 4;
        Some(Contact {
            x: x.min(1919) as f32 / 1919.,
            y: y.min(1079) as f32 / 1079.,
            pressure: 1.,
        })
    });
    Some((body[9] & 2 != 0, fingers))
}

#[test]
fn touchpad_usb_and_bluetooth() {
    for (id, n, offset) in [(1, 64, 1), (0x31, 78, 2)] {
        let mut b = vec![0; n];
        b[0] = id;
        b[offset + 9] = 2;
        b[offset + 32..offset + 40].copy_from_slice(&[1, 127, 119, 67, 2, 0, 0, 0]);
        let (click, f) = decode(&b).unwrap();
        assert!(click);
        assert_eq!((f[0].unwrap().x, f[0].unwrap().y), (1., 1.));
        assert_eq!(f[1].unwrap().x, 0.);
        b[offset + 9] = 4;
        b[offset + 32] = 128;
        b[offset + 36] = 128;
        assert_eq!(decode(&b), Some((false, [None, None])));
        assert!(decode(&b[..n - 1]).is_none());
    }
}

enum Source {
    Hid(fs::File),
    // SteamOS inhibits the evdev surface when Steam uses hidraw. A local
    // user service supplies only the click bit and two four-byte contacts.
    Touch {
        socket: std::os::unix::net::UnixStream,
        frame: [u8; 9],
        filled: usize,
    },
}

impl Source {
    fn companion(node: &Path) -> Option<Self> {
        use std::io::Write;
        let index = node
            .file_name()?
            .to_str()?
            .strip_prefix("hidraw")?
            .parse::<u32>()
            .ok()?;
        let path =
            std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME")?).join("sooki-touch.sock");
        let mut socket = std::os::unix::net::UnixStream::connect(path).ok()?;
        socket.set_nonblocking(true).ok()?;
        socket.write_all(&index.to_le_bytes()).ok()?;
        Some(Self::Touch {
            socket,
            frame: [0; 9],
            filled: 0,
        })
    }
    fn read(&mut self, bytes: &mut [u8; 128]) -> std::io::Result<usize> {
        match self {
            Self::Hid(file) => file.read(bytes),
            Self::Touch {
                socket,
                frame,
                filled,
            } => {
                while *filled < frame.len() {
                    let n = socket.read(&mut frame[*filled..])?;
                    if n == 0 {
                        return Ok(0);
                    }
                    *filled += n;
                }
                *filled = 0;
                // Reuse the USB decoder with all unrelated fields zero.
                bytes[0] = 1;
                bytes[10] = frame[0] & 2;
                bytes[33..41].copy_from_slice(&frame[1..]);
                Ok(64)
            }
        }
    }
}

#[test]
fn partial_touch_frames_and_disconnect() {
    use std::{io::Write, os::unix::net::UnixStream};
    let (socket, mut writer) = UnixStream::pair().unwrap();
    socket.set_nonblocking(true).unwrap();
    let mut source = Source::Touch {
        socket,
        frame: [0; 9],
        filled: 0,
    };
    let mut bytes = [0; 128];
    writer.write_all(&[2, 1, 127]).unwrap();
    assert_eq!(
        source.read(&mut bytes).unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    writer
        .write_all(&[119, 67, 128, 0, 0, 0, 0, 128, 0, 0, 0, 128, 0, 0, 0])
        .unwrap();
    let n = source.read(&mut bytes).unwrap();
    let (click, f) = decode(&bytes[..n]).unwrap();
    assert!(click && f[0].unwrap().x == 1. && f[1].is_none());
    let n = source.read(&mut bytes).unwrap();
    assert_eq!(decode(&bytes[..n]), Some((false, [None, None])));
    drop(writer);
    assert_eq!(source.read(&mut bytes).unwrap(), 0);
}
