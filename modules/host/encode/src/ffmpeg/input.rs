//! Validate CPU plane bounds and wait for DRM acquire fences. Linux capture
//! routes can also use synchronized linear readback or the shared EGL importer.
#![allow(unsafe_code)]

use super::backend::{invalid, unsupported};
use super::ffi::default_source;
use std::{ffi::CStr, marker::PhantomData, ptr};
use vibeshine_sdk::encoder::{ColorInfo, CpuFrame, CpuPlane, EncoderResult, PixelFormat};

pub(super) struct Pixels<'a> {
    pub planes: [*const u8; 4],
    pub strides: [i32; 4],
    pub format: &'static CStr,
    pub color: ColorInfo,
    pub width: i32,
    pub height: i32,
    _pixels: PhantomData<&'a CpuFrame>,
}

impl<'a> Pixels<'a> {
    pub fn from_cpu(frame: &'a CpuFrame, default: ColorInfo) -> EncoderResult<Self> {
        frame.validate()?;
        use PixelFormat::*;
        let format = match frame.format {
            Rgba8 => c"rgba",
            Bgra8 => c"bgra",
            Rgb10a2 => c"x2bgr10le",
            Bgr10a2 => c"x2rgb10le",
            Nv12 => c"nv12",
            P010 => c"p010le",
            I420 => c"yuv420p",
            I444 => c"yuv444p",
            I420P10 => c"yuv420p10le",
            I444P10 => c"yuv444p10le",
            _ => return Err(unsupported("FFmpeg cannot import the requested CPU format")),
        };
        let mut planes = [ptr::null(); 4];
        let mut strides = [0; 4];
        for (index, plane) in frame.planes.iter().enumerate() {
            planes[index] = frame.bytes.as_ptr().wrapping_add(plane.offset);
            strides[index] = i32::try_from(plane.stride)
                .map_err(|_| invalid("The input stride exceeds the FFmpeg API range"))?;
        }
        let limit = |_| invalid("Input dimensions exceed the FFmpeg API range");
        let default = if matches!(frame.format, Rgba8 | Bgra8 | Rgb10a2 | Bgr10a2) {
            default_source()
        } else {
            default
        };
        Ok(Self {
            width: i32::try_from(frame.width).map_err(limit)?,
            height: i32::try_from(frame.height).map_err(limit)?,
            planes,
            strides,
            format,
            color: frame.color.unwrap_or(default),
            _pixels: PhantomData,
        })
    }
}

fn layout(format: PixelFormat) -> &'static [(usize, usize, usize)] {
    use PixelFormat::*;
    match format {
        Rgba8 | Bgra8 | Rgb10a2 | Bgr10a2 => &[(1, 1, 4)],
        Rgba16Float => &[(1, 1, 8)],
        Nv12 => &[(1, 1, 1), (2, 2, 2)],
        P010 => &[(1, 1, 2), (2, 2, 4)],
        I420 => &[(1, 1, 1), (2, 2, 1), (2, 2, 1)],
        I444 => &[(1, 1, 1), (1, 1, 1), (1, 1, 1)],
        I420P10 => &[(1, 1, 2), (2, 2, 2), (2, 2, 2)],
        I444P10 => &[(1, 1, 2), (1, 1, 2), (1, 1, 2)],
    }
}

pub(super) fn probe_picture(
    width: u32,
    height: u32,
    format: PixelFormat,
    color: ColorInfo,
) -> EncoderResult<CpuFrame> {
    let mut planes = Vec::new();
    let mut bytes = Vec::new();
    for &(horizontal, vertical, sample_bytes) in layout(format) {
        let stride = (width as usize)
            .div_ceil(horizontal)
            .checked_mul(sample_bytes);
        let length =
            stride.and_then(|stride| stride.checked_mul((height as usize).div_ceil(vertical)));
        let (stride, length) = stride
            .zip(length)
            .filter(|&(_, length)| length <= 128 * 1024 * 1024 - bytes.len())
            .ok_or_else(|| invalid("The requested probe frame exceeds its memory limit"))?;
        planes.push(CpuPlane {
            offset: bytes.len(),
            stride,
        });
        bytes.resize(bytes.len() + length, 0x80);
    }
    if format == PixelFormat::Rgba16Float {
        // A finite, nonblack full-range scRGB sample in little-endian binary16.
        for pixel in bytes.as_chunks_mut::<8>().0 {
            *pixel = [0, 0x3c, 0, 0x38, 0, 0x34, 0, 0x3c];
        }
    }
    Ok(CpuFrame {
        width,
        height,
        format,
        color: Some(color),
        sequence: 0,
        timestamp_ns: 0,
        bytes,
        planes,
    })
}

#[cfg(any(target_os = "linux", all(target_os = "freebsd", vibeshine_ffmpeg_dma)))]
pub(super) fn wait_fences(frame: &vibeshine_sdk::stream::dmabuf::DmaBufFrame) -> EncoderResult<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use std::time::{Duration, Instant};
    use vibeshine_sdk::encoder::{EncoderError, EncoderErrorKind};

    #[cfg(target_os = "freebsd")]
    if frame
        .planes
        .iter()
        .any(|plane| plane.acquire_fence.is_none())
    {
        return Err(invalid(
            "FreeBSD DMA-BUF input requires an acquire sync file",
        ));
    }
    let deadline = Instant::now() + Duration::from_millis(100);
    for fence in frame
        .planes
        .iter()
        .filter_map(|plane| plane.acquire_fence.as_ref())
    {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let mut waited = [PollFd::new(fence, PollFlags::IN)];
            let timeout = Timespec {
                tv_sec: remaining.as_secs() as _,
                tv_nsec: remaining.subsec_nanos().into(),
            };
            match poll(&mut waited, Some(&timeout)) {
                Ok(1)
                    if waited[0].revents().contains(PollFlags::IN)
                        && !waited[0]
                            .revents()
                            .intersects(PollFlags::ERR | PollFlags::NVAL | PollFlags::HUP) =>
                {
                    #[cfg(target_os = "linux")]
                    crate::linux_frame::require_sync_file_success(std::os::fd::AsFd::as_fd(fence))?;
                    #[cfg(target_os = "freebsd")]
                    require_freebsd_fence_success(fence)?;
                    break;
                }
                Err(rustix::io::Errno::INTR) if Instant::now() < deadline => continue,
                _ => {
                    return Err(EncoderError::new(
                        EncoderErrorKind::Failed,
                        "The DMA-BUF acquire fence did not signal successfully",
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(all(target_os = "freebsd", vibeshine_ffmpeg_dma))]
fn require_freebsd_fence_success(fence: &std::os::fd::OwnedFd) -> EncoderResult<()> {
    use std::ffi::c_int;
    use std::os::fd::AsRawFd;

    unsafe extern "C" {
        fn vibe_freebsd_acquire_fence_status(fd: c_int) -> c_int;
    }

    // Native DRM sync files can become readable when producer work fails.
    // SAFETY: the caller holds the descriptor throughout the ioctl.
    if unsafe { vibe_freebsd_acquire_fence_status(fence.as_raw_fd()) } != 1 {
        return Err(invalid(
            "The FreeBSD acquire sync file could not confirm successful completion",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) use linux::{cuda_adapter, read_linear};

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::ffi::{CString, c_int, c_uint};
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
    use std::ptr::NonNull;
    use vibeshine_sdk::stream::dmabuf::DmaBufFrame;

    unsafe extern "C" {
        fn vibe_dmabuf_sync(fd: c_int, end: c_int) -> c_int;
    }

    struct Mapping<'a> {
        ptr: NonNull<u8>,
        length: usize,
        fd: BorrowedFd<'a>,
    }

    impl<'a> Mapping<'a> {
        fn read(fd: BorrowedFd<'a>, length: usize) -> EncoderResult<Self> {
            // DMA-BUF fds support SEEK_END for their allocation size. Reject
            // lengths that would fault a mapped page outside the allocation.
            let size = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
            if size < 0 || (size as u64) < length as u64 {
                return Err(unsupported("The linear DMA-BUF size could not be verified"));
            }
            // Keep the borrowed descriptor and the read-only mapping for the copy.
            let raw = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    length,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                )
            };
            if raw == libc::MAP_FAILED {
                return Err(unsupported(
                    "The capture lease cannot be read with a CPU mapping",
                ));
            }
            let Some(ptr) = NonNull::new(raw.cast::<u8>()) else {
                unsafe { libc::munmap(raw, length) };
                return Err(unsupported(
                    "The capture lease did not produce a valid CPU mapping",
                ));
            };
            if unsafe { vibe_dmabuf_sync(fd.as_raw_fd(), 0) } != 0 {
                unsafe { libc::munmap(raw, length) };
                return Err(unsupported(
                    "The capture DMA-BUF did not permit synchronized CPU access",
                ));
            }
            Ok(Self { ptr, length, fd })
        }
    }

    impl Drop for Mapping<'_> {
        fn drop(&mut self) {
            // End CPU read ownership before releasing the mapping and fd borrow.
            unsafe {
                vibe_dmabuf_sync(self.fd.as_raw_fd(), 1);
                libc::munmap(self.ptr.as_ptr().cast(), self.length);
            }
        }
    }

    pub fn read_linear(frame: &DmaBufFrame, color: Option<ColorInfo>) -> EncoderResult<CpuFrame> {
        if frame.modifier != 0 {
            return Err(unsupported(
                "Only an explicitly linear DMA-BUF can use CPU readback",
            ));
        }
        use PixelFormat::*;
        let format = match &frame.fourcc.to_le_bytes() {
            b"XR24" | b"AR24" => Bgra8,
            b"XB24" | b"AB24" => Rgba8,
            b"XR30" | b"AR30" => Bgr10a2,
            b"XB30" | b"AB30" => Rgb10a2,
            b"NV12" => Nv12,
            b"P010" => P010,
            _ => return Err(unsupported("The DRM format has no supported CPU layout")),
        };
        let layout = layout(format);
        if layout.len() != frame.planes.len() {
            return Err(invalid(
                "The DMA-BUF plane count does not match the DRM format",
            ));
        }
        wait_fences(frame)?;
        let mut bytes = Vec::new();
        let mut planes = Vec::new();
        for (plane, &(horizontal, vertical, sample_bytes)) in frame.planes.iter().zip(layout) {
            let rows = (frame.height as usize).div_ceil(vertical);
            let stride = (frame.width as usize)
                .div_ceil(horizontal)
                .checked_mul(sample_bytes)
                .ok_or_else(|| invalid("A DMA-BUF row exceeds the address range"))?;
            let pitch = plane.pitch as usize;
            let offset = plane.offset as usize;
            if pitch < stride {
                return Err(invalid("A DMA-BUF row exceeds its declared pitch"));
            }
            let span = (rows - 1)
                .checked_mul(pitch)
                .and_then(|end| end.checked_add(stride))
                .and_then(|end| end.checked_add(offset))
                .filter(|span| *span <= isize::MAX as usize)
                .ok_or_else(|| invalid("A DMA-BUF plane exceeds the address range"))?;
            let start = bytes.len();
            let size = rows
                .checked_mul(stride)
                .and_then(|size| start.checked_add(size))
                .filter(|&size| size <= 128 * 1024 * 1024)
                .ok_or_else(|| invalid("A DMA-BUF frame exceeds its CPU readback limit"))?;
            let map = Mapping::read(plane.dma_buf.as_fd(), span)?;
            bytes.resize(size, 0);
            for (row, target) in bytes[start..].chunks_exact_mut(stride).enumerate() {
                // Span arithmetic includes the last row's active bytes, and the
                // fence plus the producer lease keeps the source stable during copy.
                unsafe {
                    ptr::copy_nonoverlapping(
                        map.ptr.as_ptr().add(offset + pitch * row),
                        target.as_mut_ptr(),
                        stride,
                    );
                }
            }
            planes.push(CpuPlane {
                offset: start,
                stride,
            });
        }
        Ok(CpuFrame {
            width: frame.width,
            height: frame.height,
            format,
            color,
            sequence: frame.sequence,
            timestamp_ns: frame.timestamp_ns,
            bytes,
            planes,
        })
    }

    pub fn cuda_adapter(selected: &str) -> EncoderResult<CString> {
        let node = crate::linux_frame::render_node(Some(selected))?;
        let pci = std::fs::canonicalize(
            std::path::Path::new("/sys/class/drm")
                .join(
                    node.file_name()
                        .ok_or_else(|| invalid("Missing render node name"))?,
                )
                .join("device"),
        )
        .map_err(|_| unsupported("The chosen render node has no verifiable PCI identity"))?;
        let address = CString::new(
            pci.file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| {
                    unsupported("The chosen render node has no verifiable PCI identity")
                })?,
        )
        .map_err(|_| invalid("The PCI identity contains an invalid byte"))?;
        // These functions only query CUDA adapter identity. The context is
        // created by FFmpeg after the PCI identity has resolved to its ordinal.
        unsafe {
            let cuda = libloading::Library::new("libcuda.so.1")
                .map_err(|_| unsupported("The CUDA device library is unavailable"))?;
            let init = cuda
                .get::<unsafe extern "C" fn(c_uint) -> c_int>(b"cuInit\0")
                .map_err(|_| unsupported("The CUDA initialization symbol is unavailable"))?;
            let get = cuda
                .get::<unsafe extern "C" fn(*mut c_int, *const std::ffi::c_char) -> c_int>(
                    b"cuDeviceGetByPCIBusId\0",
                )
                .map_err(|_| {
                    unsupported("CUDA cannot bind to a PCI identity through this driver")
                })?;
            let mut device = -1;
            if init(0) != 0 || get(&mut device, address.as_ptr()) != 0 || device < 0 {
                return Err(unsupported("CUDA cannot open the selected PCI device"));
            }
            Ok(CString::new(device.to_string()).expect("CUDA ordinal uses decimal digits"))
        }
    }
}
