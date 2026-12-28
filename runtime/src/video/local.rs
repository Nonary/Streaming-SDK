//! Linux viewer for the SDK local video v1 protocol. The session worker owns
//! launch authorization. Only the main thread imports and completes pictures.
use super::*;
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, recvmsg};
use std::{
    io::{self, IoSliceMut, Read, Write},
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, OwnedFd},
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixStream},
    },
};

const ENV: &str = "AMATERASU_LOCAL_VIDEO_V1";

pub(crate) fn size(mode: Mode) -> Option<Mode> {
    let value = std::env::var(ENV).ok()?;
    let size = value.rsplit_once(':')?.1;
    let mode = Mode::parse(&format!("{size}x{}", mode.fps)).ok()?;
    (mode.width >= 640
        && mode.height >= 480
        && mode.width.is_multiple_of(2)
        && mode.height.is_multiple_of(2))
    .then_some(mode)
}

impl Providers {
    pub(crate) fn local_supported(&self, profile: Profile) -> bool {
        self.decoder.is_none()
            && self.renderer.is_none()
            && profile.0 < 0x10000
            && !profile.ten()
            && !profile.full()
            && !profile.1
    }
}

pub(crate) struct Channel {
    socket: UnixStream,
    count: u64,
}
impl Channel {
    pub(crate) fn open(mode: Mode, key: &[u8]) -> Option<Self> {
        let value = std::env::var(ENV).ok()?;
        let connect = || -> Result<Self> {
            if size(mode) != Some(mode) {
                return Err("render size differs from launcher".into());
            }
            let mut parts = value.split(':');
            let name = parts.next().ok_or("missing address")?;
            let token = hex::decode(parts.next().ok_or("missing token")?)?;
            if token.len() != 32 || name.len() != 64 {
                return Err("invalid local video capability".into());
            }
            let mut socket = UnixStream::connect_addr(&SocketAddr::from_abstract_name(name)?)?;
            socket.set_write_timeout(Some(Duration::from_millis(250)))?;
            socket.set_read_timeout(Some(Duration::from_millis(250)))?;
            let mut proof = openssl::sha::Sha256::new();
            proof.update(&token);
            proof.update(hex::encode(key).as_bytes());
            socket.write_all(&proof.finish())?;
            Ok(Self { socket, count: 0 })
        };
        connect()
            .map_err(|_| {
                eprintln!("[local video] launcher handoff unavailable; using encoded video")
            })
            .ok()
    }

    fn receive(&mut self, mode: Mode) -> Result<Option<Picture>> {
        let mut marker = [0];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let message = match recvmsg(
            &self.socket,
            &mut [IoSliceMut::new(&mut marker)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC | RecvFlags::DONTWAIT,
        ) {
            Err(rustix::io::Errno::AGAIN) => return Ok(None),
            other => other?,
        };
        let mut descriptors = Vec::new();
        for entry in control.drain() {
            match entry {
                RecvAncillaryMessage::ScmRights(fds) => descriptors.extend(fds),
                _ => return Err("unexpected ancillary message".into()),
            }
        }
        if message.bytes == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        if marker != *b"M" || message.flags.contains(ReturnFlags::CTRUNC) {
            return Err("invalid local frame marker".into());
        }
        let mut sizes = [0; 8];
        self.socket.read_exact(&mut sizes)?;
        let n = u32::from_be_bytes(sizes[..4].try_into().unwrap()) as usize;
        if !(1..=1024).contains(&n) || sizes[4..] != [0; 4] {
            return Err("invalid local frame record".into());
        }
        let mut bytes = vec![0; n];
        self.socket.read_exact(&mut bytes)?;
        let layout: Layout = serde_json::from_slice(&bytes)?;
        layout.validate(mode, descriptors.len())?;
        Ok(Some(Picture {
            layout,
            buffer: descriptors.pop().unwrap(),
            finished: false,
        }))
    }

    pub(crate) fn pump(&mut self, playback: &mut Playback<'_>) -> Result<bool> {
        let Some(picture) = self.receive(playback.decoder.mode)? else {
            return Ok(false);
        };
        let sequence = picture.layout.sequence;
        let mut frame = playback
            .frames
            .pop()
            .unwrap_or_else(|| playback.decoder.frame());
        picture.read(&mut frame)?;
        self.count += 1;
        playback.filter(self.count, &mut frame)?;
        let slot = playback
            .renderer
            .local_target()
            .ok_or("local video needs SDL")?;
        *slot = Some(picture);
        playback.present_frame(self.count, frame)?;
        let completed = playback
            .renderer
            .local_target()
            .and_then(Option::take)
            .is_some_and(|p| p.finished);
        if !completed {
            return Err("renderer did not finish local picture".into());
        }
        let ack = sequence.to_string();
        let mut record = vec![b'M'];
        record.extend_from_slice(&(ack.len() as u32).to_be_bytes());
        record.extend_from_slice(&[0; 4]);
        record.extend_from_slice(ack.as_bytes());
        self.socket.write_all(&record)?;
        if self.count == 1 {
            println!("local video: SDK v1 composited first picture");
        }
        Ok(true)
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Layout {
    version: u32,
    sequence: u64,
    timestamp_ns: u64,
    width: u32,
    height: u32,
    pitch: u32,
    fenced: bool,
    pixels: bool,
}
impl Layout {
    fn validate(&self, mode: Mode, fds: usize) -> Result<()> {
        if self.version != 1
            || !self.pixels
            || self.fenced
            || (self.width, self.height) != (mode.width, mode.height)
            || self.pitch != self.width * 4
            || !self.pitch.is_multiple_of(4)
            || fds != 1
        {
            return Err("incompatible local picture layout".into());
        }
        Ok(())
    }
}
pub(super) struct Picture {
    layout: Layout,
    buffer: OwnedFd,
    finished: bool,
}
unsafe extern "C" {
    fn ml_local_read(fd: i32, w: i32, h: i32, pitch: i32, dst: *mut u8, size: usize) -> i32;
    fn ml_local_finish(
        fd: i32,
        w: i32,
        h: i32,
        pitch: i32,
        renderer: *mut sdl3::sys::render::SDL_Renderer,
    ) -> i32;
}
impl Picture {
    fn read(&self, frame: &mut Frame) -> Result<()> {
        let l = &self.layout;
        // SAFETY: dimensions and stride were checked against this session. The
        // native importer checks allocation lengths before writing planar data.
        if unsafe {
            ml_local_read(
                self.buffer.as_raw_fd(),
                l.width as i32,
                l.height as i32,
                l.pitch as i32,
                frame.0.as_mut_ptr(),
                frame.0.len(),
            )
        } != 0
        {
            return Err("could not import the shared picture".into());
        }
        let now = unsafe { ml_frame_clock() };
        frame.1 = FrameMeta {
            tags: [l.sequence as u32, 0, 0, 0],
            receive_us: now,
            capture_host_us: l.timestamp_ns / 1000,
            ..Default::default()
        };
        frame.4 = now;
        frame.5 = None;
        Ok(())
    }

    pub(super) fn finish(&mut self, canvas: &mut sdl3::render::WindowCanvas) -> Result<()> {
        let l = &self.layout;
        // SAFETY: same validated, owned buffer as read(). SDL and its current
        // render target stay on this thread until the synchronous copy ends.
        if unsafe {
            ml_local_finish(
                self.buffer.as_raw_fd(),
                l.width as i32,
                l.height as i32,
                l.pitch as i32,
                canvas.raw(),
            )
        } != 0
        {
            return Err("could not complete the local SDL render target".into());
        }
        self.finished = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_wrong_session_dimensions_storage_or_descriptors() {
        let mode = Mode::default();
        let mut image = Layout {
            version: 1,
            width: mode.width,
            height: mode.height,
            pitch: mode.width * 4,
            timestamp_ns: 42,
            sequence: 3,
            fenced: false,
            pixels: true,
        };
        assert!(image.validate(mode, 1).is_ok());
        for count in [0, 2] {
            assert!(image.validate(mode, count).is_err());
        }
        image.pixels = false;
        assert!(image.validate(mode, 1).is_err());
        image.pixels = true;
        image.pitch -= 1;
        assert!(image.validate(mode, 1).is_err());
        image.pitch += 1;
        image.height += 2;
        assert!(image.validate(mode, 1).is_err());
    }

    #[test]
    fn receive_sealed_frame_and_reject_unsealed_storage() -> Result<()> {
        use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
        use std::{
            fs::File,
            io::IoSlice,
            os::fd::{AsFd, FromRawFd},
        };

        let mode = Mode::parse("640x480x60")?;
        let (mut host, socket) = UnixStream::pair()?;
        let mut viewer = Channel { socket, count: 0 };
        assert!(viewer.receive(mode)?.is_none());
        // SAFETY: valid string and flags. The new fd has exactly one owner.
        let raw = unsafe {
            libc::memfd_create(
                c"local-frame".as_ptr(),
                libc::MFD_ALLOW_SEALING | libc::MFD_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut image = unsafe { File::from_raw_fd(raw) };
        image.write_all(&vec![0xff; mode.pixels() * 4])?;
        let layout = br#"{"version":1,"sequence":17,"timestamp_ns":100000,"width":640,"height":480,"pitch":2560,"fenced":false,"pixels":true}"#;
        let mut frame = Frame(
            vec![0; Profile::H264.size(mode)],
            FrameMeta::default(),
            Profile::H264,
            mode,
            0,
            None,
        );
        for sealed in [false, true] {
            if sealed {
                // SAFETY: the file stays open throughout this call.
                assert_eq!(
                    unsafe {
                        libc::fcntl(
                            image.as_raw_fd(),
                            libc::F_ADD_SEALS,
                            libc::F_SEAL_GROW | libc::F_SEAL_SHRINK,
                        )
                    },
                    0
                );
            }
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let fds = [image.as_fd()];
            let mut control = SendAncillaryBuffer::new(&mut space);
            assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
            assert_eq!(
                sendmsg(
                    &host,
                    &[IoSlice::new(b"M")],
                    &mut control,
                    SendFlags::empty()
                )?,
                1
            );
            host.write_all(&(layout.len() as u32).to_be_bytes())?;
            host.write_all(&[0; 4])?;
            host.write_all(layout)?;
            let picture = viewer.receive(mode)?.expect("frame marker");
            assert_eq!(picture.read(&mut frame).is_ok(), sealed);
        }
        assert_eq!(frame.1.tags[0], 17);
        assert_eq!(frame.1.capture_host_us, 100);
        assert!(frame.0[..mode.pixels()].iter().all(|&y| y > 220));
        assert!(
            frame.0[mode.pixels()..]
                .iter()
                .all(|&uv| (127..=129).contains(&uv))
        );
        Ok(())
    }
}
