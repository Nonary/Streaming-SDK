//! Version 1 local video handoff between trusted, host-authorized processes.
//!
//! Supply a connected, authenticated private socket. This API confers write
//! access to a whole allocation. Only lend disposable, exclusively owned
//! buffers, never a scanout, a pool slot or an unrelated client's surface.
//! The receiver waits on the acquire fence, completes all writes and releases
//! its import before acknowledging. Discard the frame and channel on error.
//! No descriptors from a processor are accepted back into the producer.
use super::dmabuf::{DmaBufFrame, DmaBufPlane, FrameColor};
use crate::encoder::worker::media::Media;
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io,
    os::unix::fs::FileExt,
    os::{fd::AsFd, unix::net::UnixStream},
    time::Instant,
};

#[derive(Serialize, Deserialize)]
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

/// A CPU picture in a disposable, size-sealed anonymous file. Its contents
/// can be edited before the capture provider uploads it to a native surface.
pub struct Pixels {
    layout: Layout,
    file: File,
}

impl Pixels {
    pub fn size(&self) -> (u32, u32) {
        (self.layout.width, self.layout.height)
    }
    pub fn sequence(&self) -> u64 {
        self.layout.sequence
    }
    pub fn timestamp_ns(&self) -> u64 {
        self.layout.timestamp_ns
    }
    pub fn file(&self) -> &File {
        &self.file
    }
}

fn pixel_len(w: u32, h: u32) -> io::Result<usize> {
    if !(1..=8192).contains(&w) || !(1..=8192).contains(&h) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok((w * h * 4) as usize)
}

/// One linear, SDR XRGB8888 picture at a time. All operations share the
/// caller's absolute deadline. Use separate channels for separate sessions.
pub struct LocalFrames(Media);

impl LocalFrames {
    pub fn new(stream: UnixStream) -> io::Result<Self> {
        Media::new(stream).map(Self)
    }

    /// Lend a private copy. Copy the edited result back only on completion.
    pub fn edit(
        &mut self,
        sequence: u64,
        timestamp_ns: u64,
        width: u32,
        height: u32,
        data: &mut [u8],
        deadline: Instant,
    ) -> io::Result<()> {
        use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
        if data.len() != pixel_len(width, height)? {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let file = File::from(memfd_create(
            c"local-picture",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?);
        file.write_all_at(data, 0)?;
        fcntl_add_seals(&file, SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL)?;
        let frame = Pixels {
            layout: Layout {
                version: 1,
                sequence,
                timestamp_ns,
                width,
                height,
                pitch: width * 4,
                fenced: false,
                pixels: true,
            },
            file,
        };
        self.forward(&frame, deadline)?;
        frame.file.read_exact_at(data, 0)
    }

    /// Delegate the edit to an authorized processor without copying pixels.
    pub fn forward(&mut self, pixels: &Pixels, deadline: Instant) -> io::Result<()> {
        self.0
            .send(&pixels.layout, &[], &[pixels.file.as_fd()], 0, deadline)?;
        if self.0.receive::<u64>(0, 0, deadline)?.metadata != pixels.sequence() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    pub fn receive_pixels(&mut self, deadline: Instant) -> io::Result<Pixels> {
        use rustix::fs::{SealFlags, fcntl_get_seals};
        let mut packet = self.0.receive::<Layout>(0, 1, deadline)?;
        let l = packet.metadata;
        let len = pixel_len(l.width, l.height)?;
        let file = File::from(packet.fds.pop().ok_or(io::ErrorKind::InvalidData)?);
        if l.version != 1
            || !l.pixels
            || l.fenced
            || l.pitch != l.width * 4
            || !fcntl_get_seals(&file)?.contains(SealFlags::SHRINK | SealFlags::GROW)
            || file.metadata()?.len() != len as u64
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Pixels { layout: l, file })
    }

    pub fn accepts(frame: &DmaBufFrame) -> bool {
        let [plane] = &frame.planes[..] else {
            return false;
        };
        frame.fourcc == u32::from_le_bytes(*b"XR24")
            && frame.modifier == 0
            && frame.color == FrameColor::Srgb
            && frame.gamma_lut.is_none()
            && plane.offset == 0
            && (1..=8192).contains(&frame.width)
            && (1..=8192).contains(&frame.height)
            && (frame.width * 4..=65536).contains(&plane.pitch)
            && plane.pitch.is_multiple_of(4)
    }

    /// Return the original allocation only after matching completion.
    pub fn process(&mut self, frame: DmaBufFrame, deadline: Instant) -> io::Result<DmaBufFrame> {
        if !Self::accepts(&frame) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let plane = &frame.planes[0];
        let mut descriptors = vec![plane.dma_buf.as_fd()];
        if let Some(fence) = &plane.acquire_fence {
            descriptors.push(fence.as_fd());
        }
        let layout = Layout {
            version: 1,
            width: frame.width,
            height: frame.height,
            pitch: plane.pitch,
            sequence: frame.sequence,
            timestamp_ns: frame.timestamp_ns,
            fenced: plane.acquire_fence.is_some(),
            pixels: false,
        };
        self.0.send(&layout, &[], &descriptors, 0, deadline)?;
        let completion = self.0.receive::<u64>(0, 0, deadline)?;
        if completion.metadata != frame.sequence {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(frame)
    }

    /// Receive one allocation from a trusted source. Call complete only
    /// after consuming the picture or handing it to its final owner.
    pub fn receive(&mut self, deadline: Instant) -> io::Result<DmaBufFrame> {
        let packet = self.0.receive::<Layout>(0, 2, deadline)?;
        let l = packet.metadata;
        if l.version != 1 || l.pixels || packet.fds.len() != 1 + usize::from(l.fenced) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut fds = packet.fds.into_iter();
        let frame = DmaBufFrame {
            width: l.width,
            height: l.height,
            sequence: l.sequence,
            timestamp_ns: l.timestamp_ns,
            fourcc: u32::from_le_bytes(*b"XR24"),
            modifier: 0,
            color: FrameColor::Srgb,
            gamma_lut: None,
            planes: vec![DmaBufPlane {
                dma_buf: fds.next().unwrap(),
                acquire_fence: fds.next(),
                offset: 0,
                pitch: l.pitch,
            }],
        };
        if !Self::accepts(&frame) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(frame)
    }

    pub fn complete(&mut self, sequence: u64, deadline: Instant) -> io::Result<()> {
        self.0.send(&sequence, &[], &[], 0, deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::File,
        io::{Read, Seek, Write},
        time::Duration,
    };

    fn frame() -> DmaBufFrame {
        DmaBufFrame {
            width: 1,
            height: 1,
            sequence: 9,
            timestamp_ns: 123,
            fourcc: u32::from_le_bytes(*b"XR24"),
            modifier: 0,
            color: FrameColor::Srgb,
            gamma_lut: None,
            planes: vec![DmaBufPlane {
                dma_buf: rustix::fs::memfd_create(c"picture", rustix::fs::MemfdFlags::CLOEXEC)
                    .unwrap(),
                acquire_fence: Some(File::open("/dev/null").unwrap().into()),
                offset: 0,
                pitch: 4,
            }],
        }
    }

    #[test]
    fn only_matching_completion_releases_the_original_buffer() {
        for ack in [8, 9] {
            let (a, b) = UnixStream::pair().unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            let receiver = std::thread::spawn(move || {
                let mut sink = LocalFrames::new(b).unwrap();
                let mut f = sink.receive(deadline).unwrap();
                assert_eq!((f.sequence, f.timestamp_ns), (9, 123));
                let plane = f.planes.pop().unwrap();
                assert!(plane.acquire_fence.is_some());
                File::from(plane.dma_buf).write_all(b"done").unwrap();
                sink.complete(ack, deadline).unwrap();
            });
            let result = LocalFrames::new(a).unwrap().process(frame(), deadline);
            receiver.join().unwrap();
            if ack == 9 {
                let mut file = File::from(result.unwrap().planes.pop().unwrap().dma_buf);
                file.rewind().unwrap();
                let mut bytes = [0; 4];
                file.read_exact(&mut bytes).unwrap();
                assert_eq!(&bytes, b"done");
            } else {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
            }
        }
    }

    #[test]
    fn rejects_implicit_modifiers_and_short_rows() {
        let mut f = frame();
        f.modifier = u64::MAX;
        assert!(!LocalFrames::accepts(&f));
        f.modifier = 0;
        f.planes[0].pitch = 3;
        assert!(!LocalFrames::accepts(&f));
    }

    #[test]
    fn edit_requires_matching_completion_before_copy_back() {
        for ack in [2, 3] {
            let (a, b) = UnixStream::pair().unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            let worker = std::thread::spawn(move || {
                let mut client = LocalFrames::new(b).unwrap();
                let image = client.receive_pixels(deadline).unwrap();
                assert_eq!(
                    (image.sequence(), image.timestamp_ns(), image.size()),
                    (3, 55, (1, 1))
                );
                assert!(image.file().set_len(0).is_err());
                image.file().write_all_at(b"done", 0).unwrap();
                client.complete(ack, deadline).unwrap();
            });
            let mut data = *b"orig";
            let result = LocalFrames::new(a)
                .unwrap()
                .edit(3, 55, 1, 1, &mut data, deadline);
            worker.join().unwrap();
            assert_eq!(result.is_ok(), ack == 3);
            assert_eq!(&data, if ack == 3 { b"done" } else { b"orig" });
        }
    }

    #[test]
    fn unresponsive_or_invalid_edit_does_not_replace_input() {
        let (a, _b) = UnixStream::pair().unwrap();
        let mut sender = LocalFrames::new(a).unwrap();
        let mut data = *b"orig";
        assert_eq!(
            sender
                .edit(1, 2, 3, 4, &mut data, Instant::now())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            sender
                .edit(
                    1,
                    2,
                    1,
                    1,
                    &mut data,
                    Instant::now() + Duration::from_millis(10)
                )
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(&data, b"orig");
    }
}
