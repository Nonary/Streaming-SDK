//! Own native snapshot resources on the broker thread that created EGL.
#![allow(unsafe_code)]

use super::{FramePlane, Outcome, VirtualFrame, packed_rgb_depth};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{self, FileType, Mode, OFlags};
use rustix::io::Errno;
use std::ffi::c_void;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr::NonNull;
use std::time::{Duration, Instant};
use vibeshine_sdk::logging::{FailureAction, Logger, Warning};

const MAX_PLANES: usize = 4;
const DRM_MAJOR: u32 = 226;
const CAPTURE_RESPONSE_WINDOW: Duration = Duration::from_millis(100);
const CAPTURE_FAILURE_WINDOW: Duration = Duration::from_secs(2);
const COPY_FENCE_WAIT_NS: u32 = 1_000_000;

#[repr(C)]
struct Input {
    width: u32,
    height: u32,
    fourcc: u32,
    plane_count: u32,
    modifier: u64,
    fds: [i32; MAX_PLANES],
    pitches: [u32; MAX_PLANES],
    offsets: [u32; MAX_PLANES],
    acquire_fence_fds: [i32; MAX_PLANES],
}

impl Input {
    fn new(frame: &VirtualFrame, planes: &[FramePlane]) -> Option<Self> {
        if planes.is_empty()
            || planes.len() > MAX_PLANES
            || planes.len() != frame.planes.len()
            || packed_rgb_depth(frame.fourcc).is_none()
        {
            return None;
        }
        let mut input = Self {
            width: frame.width,
            height: frame.height,
            fourcc: frame.fourcc,
            plane_count: planes.len() as u32,
            modifier: frame.modifier,
            fds: [-1; MAX_PLANES],
            pitches: [0; MAX_PLANES],
            offsets: [0; MAX_PLANES],
            acquire_fence_fds: [-1; MAX_PLANES],
        };
        for (index, (plane, guard)) in planes.iter().zip(&frame.planes).enumerate() {
            if plane.pitch != guard.pitch || plane.offset != guard.offset {
                return None;
            }
            input.fds[index] = plane.dma_buf.as_raw_fd();
            input.pitches[index] = plane.pitch;
            input.offsets[index] = plane.offset;
            if let Some(fence) = &plane.acquire_fence {
                input.acquire_fence_fds[index] = fence.as_raw_fd();
            }
        }
        Some(input)
    }
}

#[repr(C)]
struct Output {
    fd: i32,
    fence_fd: i32,
    fourcc: u32,
    pitch: u32,
    modifier: u64,
    offset: u32,
    reserved: u32,
}

const _: () = {
    assert!(std::mem::size_of::<Input>() == 88);
    assert!(std::mem::size_of::<Output>() == 32);
};

unsafe extern "C" {
    fn vibe_snapshot_create(render_fd: i32) -> *mut c_void;
    fn vibe_snapshot_copy(snapshot: *mut c_void, input: *const Input, output: *mut Output) -> i32;
    fn vibe_snapshot_poll(snapshot: *mut c_void, timeout_ns: u64) -> i32;
    fn vibe_snapshot_prepare_next(snapshot: *mut c_void);
    fn vibe_snapshot_destroy(snapshot: *mut c_void);
}

struct Copy {
    fourcc: u32,
    modifier: u64,
    plane: FramePlane,
}

impl Copy {
    /// The SDK permits import before the acquire fence signals. Transfer only
    /// the independent output, keeping both source handles in Pending. If we
    /// cannot duplicate the descriptors, deliver the original copy after EGL
    /// retirement as usual.
    fn fenced_frame(&self, source: &VirtualFrame) -> Option<VirtualFrame> {
        let fence = self.plane.acquire_fence.as_ref()?.try_clone().ok()?;
        Some(VirtualFrame {
            width: source.width,
            height: source.height,
            fourcc: self.fourcc,
            modifier: self.modifier,
            sequence: source.sequence,
            timestamp_ns: source.timestamp_ns,
            color: source.color,
            gamma_lut: source.gamma_lut.clone(),
            planes: vec![FramePlane {
                dma_buf: self.plane.dma_buf.try_clone().ok()?,
                acquire_fence: Some(fence),
                pitch: self.plane.pitch,
                offset: self.plane.offset,
            }],
        })
    }

    fn finish(self, mut source: VirtualFrame) -> Outcome {
        source.fourcc = self.fourcc;
        source.modifier = self.modifier;
        source.planes.clear();
        source.planes.push(self.plane);
        Outcome::Copied(source)
    }
}

struct Device(NonNull<c_void>);

#[derive(PartialEq, Eq)]
enum Completion {
    Ready,
    Pending,
    Indeterminate,
}

impl Device {
    fn open(number: u32) -> Option<Self> {
        let path = format!("/dev/dri/renderD{number}");
        let fd = fs::open(
            &path,
            OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .ok()?;
        let meta = fs::fstat(&fd).ok()?;
        if FileType::from_raw_mode(meta.st_mode) != FileType::CharacterDevice
            || fs::major(meta.st_rdev) != DRM_MAJOR
            || fs::minor(meta.st_rdev) != number
        {
            return None;
        }
        // SAFETY: The descriptor is the exact, checked DRM render node. The
        // native constructor duplicates it and confines EGL to this thread.
        NonNull::new(unsafe { vibe_snapshot_create(fd.as_raw_fd()) }).map(Self)
    }

    fn copy(&mut self, input: &Input) -> Result<Copy, &'static str> {
        let mut output = Output {
            fd: -1,
            fence_fd: -1,
            fourcc: 0,
            pitch: 0,
            modifier: 0,
            offset: 0,
            reserved: 0,
        };
        // SAFETY: These initialized records share the checked C layouts.
        // All input descriptors are borrowed from the caller-owned frame.
        let code = unsafe { vibe_snapshot_copy(self.0.as_ptr(), input, &mut output) };
        let take = |fd: i32| {
            // SAFETY: The native adapter transfers any nonnegative result as
            // a new descriptor. We adopt each result at most once.
            (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
        };
        let dma_buf = take(output.fd);
        let acquire_fence = (output.fence_fd != output.fd)
            .then(|| take(output.fence_fd))
            .flatten();
        if code != 0 {
            return Err(match code {
                -1 => "The captured NVIDIA frame layout is not supported by the GPU snapshot",
                -2 => "The NVIDIA snapshot graphics context became unavailable",
                -3 => "The NVIDIA render device could not import the original capture allocation",
                -4 => "The NVIDIA render device could not allocate compatible snapshot storage",
                -5 => "The NVIDIA render device could not wait on the producer's acquire fence",
                -6 => "The NVIDIA render device could not submit the frame copy",
                -7 => "The NVIDIA render device could not export the snapshot's completion fence",
                _ => "The NVIDIA render device rejected the GPU snapshot",
            });
        }
        let (Some(dma_buf), Some(acquire_fence)) = (dma_buf, acquire_fence) else {
            return Err("The NVIDIA snapshot supplied no usable buffer or completion fence");
        };
        if packed_rgb_depth(output.fourcc) != packed_rgb_depth(input.fourcc)
            || input
                .width
                .checked_mul(4)
                .is_none_or(|row| output.pitch < row)
            || output.reserved != 0
        {
            return Err("The NVIDIA snapshot cannot preserve the captured RGB layout");
        }
        Ok(Copy {
            fourcc: output.fourcc,
            modifier: output.modifier,
            plane: FramePlane {
                dma_buf,
                acquire_fence: Some(acquire_fence),
                pitch: output.pitch,
                offset: output.offset,
            },
        })
    }

    fn wait_for_completion(&mut self, timeout_ns: u64) -> Completion {
        // SAFETY: This worker owns the context. Its callers use a bounded
        // wait or sample completion immediately with a zero timeout.
        match unsafe { vibe_snapshot_poll(self.0.as_ptr(), timeout_ns) } {
            1 => Completion::Ready,
            0 => Completion::Pending,
            _ => Completion::Indeterminate,
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: The caller retires or retains any pending copy before
        // destroying its context. All operations use the creating thread.
        unsafe { vibe_snapshot_destroy(self.0.as_ptr()) };
    }
}

struct Pending {
    device: usize,
    original: VirtualFrame,
    _native: Vec<FramePlane>,
    copy: Result<Copy, &'static str>,
    submitted_at: Instant,
    slow_reported: bool,
}

pub(super) struct Snapshotter {
    logger: Logger,
    devices: Vec<Device>,
    preferred_device: usize,
    pending: Option<Pending>,
    cleanup_warned: bool,
}

impl Snapshotter {
    pub(super) fn new(logger: Logger) -> Self {
        Self {
            logger,
            devices: Vec::new(),
            preferred_device: 0,
            pending: None,
            cleanup_warned: false,
        }
    }

    pub(super) fn prepare(&mut self) -> bool {
        self.devices = nvidia_render_nodes()
            .into_iter()
            .filter_map(Device::open)
            .collect();
        !self.devices.is_empty()
    }

    pub(super) fn can_capture(&self) -> bool {
        self.pending.is_none()
    }

    pub(super) fn fenced_frame(&self) -> Option<VirtualFrame> {
        let pending = self.pending.as_ref()?;
        pending.copy.as_ref().ok()?.fenced_frame(&pending.original)
    }

    pub(super) fn prepare_next(&mut self) {
        if self.can_capture()
            && let Some(device) = self.devices.get_mut(self.preferred_device)
        {
            // SAFETY: The worker owns this EGL context and retired the last
            // read. The native helper needs only the previous output mode.
            unsafe { vibe_snapshot_prepare_next(device.0.as_ptr()) };
        }
    }

    pub(super) fn report_pending_retirement(&mut self) {
        let Some(device) = self.pending.as_ref().map(|pending| pending.device) else {
            return;
        };
        if self.devices[device].wait_for_completion(0) != Completion::Ready {
            self.warn_cleanup();
        }
    }

    pub(super) fn copy(
        &mut self,
        mut original: VirtualFrame,
        mut native: Vec<FramePlane>,
    ) -> io::Result<Option<Outcome>> {
        if !self.can_capture() {
            return Err(io::Error::other(
                "The preceding GPU snapshot is still in use",
            ));
        }
        let Some(input) = Input::new(&original, &native) else {
            return Ok(Some(Outcome::Fallback(
                original,
                "The paired NVIDIA export did not supply the expected planes",
            )));
        };
        let mut failure = "No NVIDIA render node initialized the EGL snapshot path";
        for offset in 0..self.devices.len() {
            let device = (self.preferred_device + offset) % self.devices.len();
            let submitted_at = Instant::now();
            // Pin the source in this object's panic-safe pending state before
            // entering the driver, which can submit a read before returning.
            self.pending = Some(Pending {
                device,
                original,
                _native: native,
                copy: Err("The NVIDIA snapshot did not return from submission"),
                submitted_at,
                slow_reported: false,
            });
            let copy = self.devices[device].copy(&input);
            self.pending.as_mut().expect("installed pending copy").copy = copy;
            match self.devices[device].wait_for_completion(0) {
                Completion::Ready => {
                    let Pending {
                        original: source,
                        _native: planes,
                        copy,
                        ..
                    } = self.pending.take().expect("installed pending copy");
                    match copy {
                        Ok(copy) => {
                            self.preferred_device = device;
                            return Ok(Some(copy.finish(source)));
                        }
                        Err(reason) => {
                            failure = reason;
                            original = source;
                            native = planes;
                        }
                    }
                }
                completion => {
                    return match completion {
                        Completion::Indeterminate => Err(self.indeterminate()),
                        _ => Ok(None),
                    };
                }
            }
        }
        Ok(Some(Outcome::Fallback(original, failure)))
    }

    pub(super) fn wait_for_copy(&mut self) -> io::Result<Option<Outcome>> {
        let Some(pending) = &mut self.pending else {
            return Ok(None);
        };
        let fence = pending
            .copy
            .as_ref()
            .ok()
            .and_then(|copy| copy.plane.acquire_fence.as_ref());
        let still_waiting = fence.is_some_and(|fence| {
            let mut fds = [PollFd::new(fence, PollFlags::IN)];
            let timeout = Timespec {
                tv_sec: 0,
                tv_nsec: COPY_FENCE_WAIT_NS.into(),
            };
            matches!(poll(&mut fds, Some(&timeout)), Ok(0) | Err(Errno::INTR))
        });
        let completion = if still_waiting {
            Completion::Pending
        } else {
            // The descriptor wakes the worker. EGL still owns retirement and
            // handles a failed export or an inconclusive descriptor result.
            self.devices[pending.device].wait_for_completion(COPY_FENCE_WAIT_NS.into())
        };
        match completion {
            Completion::Ready => {
                let pending = self.pending.take().expect("checked pending copy");
                let outcome = match pending.copy {
                    Ok(copy) => {
                        self.preferred_device = pending.device;
                        copy.finish(pending.original)
                    }
                    Err(reason) => Outcome::Fallback(pending.original, reason),
                };
                Ok(Some(outcome))
            }
            Completion::Pending => {
                fail_if_stalled(&self.logger, pending.submitted_at.elapsed())?;
                if !pending.slow_reported
                    && pending.submitted_at.elapsed() >= CAPTURE_RESPONSE_WINDOW
                {
                    pending.slow_reported = true;
                    let _ = self.logger.record_warning(
                        Warning::new(
                            "Virtual Screen is waiting for a tiled NVIDIA frame copy",
                            "The GPU copy has not completed within the capture response window",
                            "Capture skips new acquisitions while this source lease is still in use.",
                        )
                        .for_operation("virtual_screen.snapshot", FailureAction::Degrade),
                    );
                }
                Ok(None)
            }
            Completion::Indeterminate => Err(self.indeterminate()),
        }
    }

    pub(super) fn retire_after_disconnect(&mut self) {
        let Some(device) = self.pending.as_ref().map(|pending| pending.device) else {
            return;
        };
        if self.devices[device].wait_for_completion(0) != Completion::Ready {
            self.warn_cleanup();
            loop {
                std::thread::sleep(Duration::from_millis(20));
                if self.devices[device].wait_for_completion(0) == Completion::Ready {
                    break;
                }
            }
        }
        self.pending.take();
    }

    fn indeterminate(&self) -> io::Error {
        let reason = "The NVIDIA snapshot could not verify completion of the GPU read";
        let _ = self.logger.record_warning(
            Warning::new(
                "Virtual Screen could not verify the tiled frame copy",
                reason,
                "Capture stops supplying new frames. The producer lease stays held while the GPU read may still be active.",
            )
            .for_operation("virtual_screen.snapshot", FailureAction::FailOperation),
        );
        io::Error::other(reason)
    }

    fn warn_cleanup(&mut self) {
        if self.cleanup_warned {
            return;
        }
        self.cleanup_warned = true;
        let _ = self.logger.record_warning(
            Warning::new(
                "Virtual Screen snapshot retirement is pending",
                "The NVIDIA render context has not confirmed completion of its source read",
                "The capture connection can close. Its broker retains only its source lease and GPU resources until the read completes.",
            )
            .for_operation("virtual_screen.snapshot.cleanup", FailureAction::Degrade),
        );
    }
}

fn fail_if_stalled(logger: &Logger, elapsed: Duration) -> io::Result<()> {
    if elapsed < CAPTURE_FAILURE_WINDOW {
        return Ok(());
    }
    let reason = "The GPU snapshot did not complete within the capture deadline";
    let _ = logger.record_warning(
        Warning::new(
            "Virtual Screen GPU snapshot timed out",
            reason,
            "The host can assess another capture route; the producer lease stays held while the GPU read may still be active.",
        )
        .for_operation("virtual_screen.snapshot", FailureAction::FailOperation),
    );
    Err(io::Error::new(io::ErrorKind::TimedOut, reason))
}

impl Drop for Snapshotter {
    fn drop(&mut self) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        if self.devices[pending.device].wait_for_completion(0) != Completion::Ready {
            self.warn_cleanup();
            // The broker explicitly retires pending copies after closing
            // the connection. Protect against dropping an uncertain source
            // from another path for the remaining process lifetime.
            let device = self.devices.remove(pending.device);
            std::mem::forget(device);
            std::mem::forget(pending);
        }
    }
}

fn nvidia_render_nodes() -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return Vec::new();
    };
    let mut nodes: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let number = name
                .to_str()?
                .strip_prefix("renderD")?
                .parse::<u32>()
                .ok()?;
            if !(128..(1 << 20)).contains(&number) || name != format!("renderD{number}").as_str() {
                return None;
            }
            let vendor = std::fs::read_to_string(entry.path().join("device/vendor")).ok()?;
            (vendor.trim() == "0x10de").then_some(number)
        })
        .collect();
    nodes.sort_unstable();
    nodes
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::logging::Diagnostic;

    #[test]
    fn early_delivery_requires_a_fence_and_only_shares_the_destination() {
        use std::os::unix::net::UnixStream;
        use vibeshine_sdk::stream::dmabuf::{GammaLut, GammaLutSource};

        let plane = |pitch| FramePlane {
            dma_buf: UnixStream::pair().unwrap().0.into(),
            acquire_fence: None,
            pitch,
            offset: 0,
        };
        let source = VirtualFrame {
            width: 4,
            height: 4,
            fourcc: u32::from_le_bytes(*b"XR24"),
            modifier: 0x03 << 56,
            sequence: 17,
            timestamp_ns: 123,
            color: crate::FrameColor::Srgb,
            gamma_lut: GammaLut::new(
                GammaLutSource {
                    drm_card: 1,
                    crtc_id: 2,
                    blob_id: 3,
                },
                vec![[0; 3], [65535; 3]],
            ),
            planes: vec![plane(16)],
        };
        let mut copy = Copy {
            fourcc: u32::from_le_bytes(*b"AR24"),
            modifier: 9,
            plane: plane(64),
        };
        assert!(copy.fenced_frame(&source).is_none());
        let fence: OwnedFd = UnixStream::pair().unwrap().0.into();
        let inode = |fd: &OwnedFd| fs::fstat(fd).unwrap().st_ino;
        let fence_id = inode(&fence);
        let output_id = inode(&copy.plane.dma_buf);
        copy.plane.acquire_fence = Some(fence);
        let delivered = copy.fenced_frame(&source).unwrap();
        assert_eq!((delivered.sequence, delivered.timestamp_ns), (17, 123));
        assert_eq!((delivered.fourcc, delivered.modifier), (copy.fourcc, 9));
        assert_eq!(delivered.gamma_lut, source.gamma_lut);
        assert_eq!(delivered.color, source.color);
        assert_ne!(inode(&source.planes[0].dma_buf), output_id);
        drop((source, copy));
        let output = &delivered.planes[0];
        assert_eq!(output.pitch, 64);
        assert_eq!(inode(&output.dma_buf), output_id);
        assert_eq!(inode(output.acquire_fence.as_ref().unwrap()), fence_id);
    }

    #[test]
    fn stalled_copy_reports_failure_at_the_deadline() {
        let (send, warnings) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |record| {
            send.send(record.clone()).unwrap();
            Err(io::Error::other("diagnostic sink unavailable"))
        });
        assert!(
            fail_if_stalled(&logger, CAPTURE_FAILURE_WINDOW - Duration::from_millis(1)).is_ok()
        );
        let error = fail_if_stalled(&logger, CAPTURE_FAILURE_WINDOW).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let Diagnostic::Warning(warning) = warnings.try_recv().unwrap() else {
            panic!("expected a timeout warning");
        };
        assert_eq!(warning.action, FailureAction::FailOperation);
        assert!(warning.reason.contains("deadline"));
        assert!(warning.outcome.contains("lease stays held"));
        assert!(warnings.try_recv().is_err());
    }
}
