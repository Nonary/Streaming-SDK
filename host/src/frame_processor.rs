//! Optional Linux v1 processor transport. One isolated worker per stream,
//! one outstanding pair of disposable, linear XRGB8888 surfaces. The host
//! retains both allocations until the native completion fence signals.
//! Do not lend pooled, shared or reusable capture allocations to this route.
//! A worker can retain any file descriptor it receives until process exit.
use crate::{
    encoder::worker::media::Media,
    lifecycle::{CleanupResult, ProviderContext, ProviderScope},
    logging::{FailureAction, Logger, Warning, worker::with_buffered_logger},
    outcome::{Completion, Decision, Violation, report_violation},
    privileges::{EffectiveGrants, Level, WORKER_INTERFACE, WORKER_MAJOR},
    stream::dmabuf::{DmaBufFrame, FrameColor},
};
use serde::{Deserialize, Serialize};

#[cfg(test)]
mod tests;
use std::{
    io,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
        unix::{fs::MetadataExt, net::UnixStream},
    },
    time::{Duration, Instant},
};

pub const OPERATION: &str = "process";
const PROTOCOL: &str = "vibeshine.frame-processor/1";
const XRGB: u32 = u32::from_le_bytes(*b"XR24");

/// The host selects this shape once per worker and binds it to approval.
/// Protocol v1 is tightly packed SDR sRGB without a calibration LUT.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Format {
    pub width: u32,
    pub height: u32,
}

fn require(ok: bool) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

impl Format {
    pub fn validate(self) -> io::Result<()> {
        require((1..=8192).contains(&self.width) && (1..=8192).contains(&self.height))
    }

    fn surface(self, frame: &DmaBufFrame) -> io::Result<(u64, u64)> {
        require(
            frame.width == self.width
                && frame.height == self.height
                && frame.fourcc == XRGB
                && frame.modifier == 0
                && frame.color == FrameColor::Srgb
                && frame.gamma_lut.is_none(),
        )?;
        let [plane] = frame.planes.as_slice() else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        require(
            plane.offset == 0 && plane.pitch == self.width * 4 && plane.acquire_fence.is_some(),
        )?;
        let path = format!("/proc/self/fd/{}", plane.dma_buf.as_raw_fd());
        require(
            std::fs::read_link(&path)?
                .as_os_str()
                .as_encoded_bytes()
                .starts_with(b"/dmabuf:"),
        )?;
        let stat = std::fs::metadata(path)?;
        require(stat.len() >= u64::from(plane.pitch) * u64::from(self.height))?;
        Ok((stat.dev(), stat.ino()))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Open {
    protocol: String,
    format: Format,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    lease: u64,
    sequence: u64,
    timestamp_ns: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    lease: u64,
    outcome: Completion<bool>,
}

/// Borrowed assignments for a single invocation. Import only for this call.
/// The host has checked successful completion of both acquire fences.
pub struct Frame<'a> {
    pub sequence: u64,
    pub timestamp_ns: u64,
    pub input: BorrowedFd<'a>,
    pub output: BorrowedFd<'a>,
}

/// Return the native sync_file covering the final input read and output write.
/// The host will reject an absent, expired or failed fence, independently of
/// the disposition. A failed invocation ends the worker's lease.
pub trait Processor {
    fn process(&mut self, frame: Frame<'_>, decision: &mut Decision) -> io::Result<OwnedFd>;

    /// Runs on the same worker thread before deferred cleanup and destruction.
    fn cleanup(&mut self) -> CleanupResult {
        Ok(())
    }
}

/// Start a persistent worker with the host's approved DRM render node.
/// Construct GPU state inside `open` after checking the negotiated shape.
pub fn serve<P: Processor>(
    open: impl FnOnce(Format, &ProviderContext) -> io::Result<P>,
) -> io::Result<()> {
    with_buffered_logger(|logger| {
        let run = || {
            let grants = EffectiveGrants::from_env()
                .map_err(io::Error::other)?
                .ok_or(io::ErrorKind::PermissionDenied)?;
            require(
                grants.level() == Level::User
                    && grants.allows(WORKER_INTERFACE, WORKER_MAJOR, OPERATION),
            )?;
            let media = Media::new(UnixStream::from(rustix::io::dup(io::stdin())?))?;
            serve_channel(media, &logger, open)
        };
        run().inspect_err(|error| {
            let _ = logger.record_warning(
                Warning::new(
                    "Frame processor stopped",
                    &format!("Worker exchange failed ({})", error.kind()),
                    "No further frames will be published by this worker.",
                )
                .for_operation("frame.process", FailureAction::FailOperation),
            );
        })
    })
}

fn serve_channel<P: Processor>(
    media: Media,
    logger: &Logger,
    open: impl FnOnce(Format, &ProviderContext) -> io::Result<P>,
) -> io::Result<()> {
    let startup = Instant::now() + Duration::from_secs(5);
    let hello = media.receive::<Open>(0, 0, startup)?.metadata;
    require(hello.protocol == PROTOCOL)?;
    hello.format.validate()?;
    let mut scope = ProviderScope::new(logger.clone());
    let mut processor = open(hello.format, &scope.context())?;
    scope.started();
    let result = dispatch(media, hello, &mut processor, startup);
    scope.finish_with(|| processor.cleanup());
    scope.drop_owner(processor);
    result
}

fn dispatch(
    media: Media,
    hello: Open,
    processor: &mut impl Processor,
    startup: Instant,
) -> io::Result<()> {
    media.send(&hello, &[], &[], 0, startup)?;
    let mut lease = 0u64;
    loop {
        let request =
            match media.receive::<Request>(0, 2, Instant::now() + Duration::from_secs(86_400)) {
                Ok(request) => request,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(e) => return Err(e),
            };
        lease = lease.checked_add(1).ok_or(io::ErrorKind::InvalidData)?;
        require(request.metadata.lease == lease)?;
        let [input, output] = request.fds.as_slice() else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        let frame = Frame {
            sequence: request.metadata.sequence,
            timestamp_ns: request.metadata.timestamp_ns,
            input: input.as_fd(),
            output: output.as_fd(),
        };
        let mut decision = Decision::default();
        let fence = processor.process(frame, &mut decision).ok();
        let reply = Reply {
            lease,
            outcome: Completion {
                result: fence.is_some(),
                decision,
            },
        };
        let descriptors = fence.as_ref().map(|fd| [fd.as_fd()]);
        media.send(
            &reply,
            &[],
            descriptors.as_ref().map_or(&[], |fds| &fds[..]),
            0,
            Instant::now() + Duration::from_secs(1),
        )?;
        if fence.is_none() {
            return Ok(());
        }
    }
}

/// Broker-side transport. Use a fresh socket and a fresh approval on reopen.
/// A caller must never publish, recycle or reassign either input on failure.
pub struct Client {
    media: Media,
    format: Format,
    lease: u64,
    usable: bool,
}

impl Client {
    pub fn open(socket: UnixStream, format: Format, deadline: Instant) -> io::Result<Self> {
        format.validate()?;
        let media = Media::new(socket)?;
        media.send(
            &Open {
                protocol: PROTOCOL.into(),
                format,
            },
            &[],
            &[],
            0,
            deadline,
        )?;
        let echo = media.receive::<Open>(0, 0, deadline)?.metadata;
        require(echo.protocol == PROTOCOL && echo.format == format)?;
        Ok(Self {
            media,
            format,
            lease: 0,
            usable: true,
        })
    }

    /// An acquire fence may signal after permission withdrawal. Recheck the
    /// host's local gate immediately before sending either descriptor.
    pub fn process(
        &mut self,
        input: DmaBufFrame,
        mut output: DmaBufFrame,
        deadline: Instant,
        active: impl Fn() -> bool,
        logger: &Logger,
    ) -> io::Result<Completion<Option<DmaBufFrame>>> {
        if !std::mem::take(&mut self.usable) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        require(self.format.surface(&input)? != self.format.surface(&output)?)?;
        for frame in [&input, &output] {
            completed(
                frame.planes[0].acquire_fence.as_ref().unwrap().as_fd(),
                deadline,
            )?;
        }
        self.lease = self
            .lease
            .checked_add(1)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let lease = self.lease;
        let request = Request {
            lease,
            sequence: input.sequence,
            timestamp_ns: input.timestamp_ns,
        };
        if !active() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.media.send(
            &request,
            &[],
            &[
                input.planes[0].dma_buf.as_fd(),
                output.planes[0].dma_buf.as_fd(),
            ],
            0,
            deadline,
        )?;
        let packet = self.media.receive::<Reply>(0, 1, deadline)?;
        let Completion {
            result: _,
            decision,
        } = confirm(lease, packet.metadata, packet.fds.len(), logger)?;
        let Some(fence) = packet.fds.into_iter().next() else {
            return Ok(Completion {
                result: None,
                decision,
            });
        };
        completed(fence.as_fd(), deadline)?;
        if !active() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        output.planes[0].acquire_fence = Some(fence);
        output.sequence = input.sequence;
        output.timestamp_ns = input.timestamp_ns;
        self.usable = true;
        Ok(Completion {
            result: Some(output),
            decision,
        })
    }
}

fn confirm(
    lease: u64,
    reply: Reply,
    count: usize,
    logger: &Logger,
) -> io::Result<Completion<bool>> {
    require(reply.lease == lease && count == usize::from(reply.outcome.result))?;
    reply
        .outcome
        .decision
        .check_result(reply.outcome.result)
        .map_err(|reason| {
            report_violation(
                logger,
                "frame.process",
                reason,
                "The processor's result is unconfirmed. Its output will be discarded.",
            );
            Violation(reason)
        })?;
    Ok(reply.outcome)
}

#[allow(unsafe_code)]
fn completed(fd: BorrowedFd<'_>, deadline: Instant) -> io::Result<()> {
    use rustix::{
        event::{PollFd, PollFlags, Timespec, poll},
        ioctl::{Updater, ioctl, opcode},
    };
    let name = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
    require(name == std::path::Path::new("anon_inode:sync_file"))?;
    // Readability alone also signals producer failure. Query aggregate status
    // without allocating or trusting any user-supplied fence list.
    #[repr(C)]
    #[derive(Default)]
    struct Info {
        name: [u8; 32],
        status: i32,
        flags: u32,
        count: u32,
        pad: u32,
        details: u64,
    }
    const _: () = assert!(size_of::<Info>() == 56);
    const INFO: rustix::ioctl::Opcode = opcode::read_write::<Info>(b'>', 4);
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or(io::ErrorKind::TimedOut)?;
    let timeout = Timespec::try_from(remaining).map_err(io::Error::other)?;
    if poll(&mut [PollFd::new(&fd, PollFlags::IN)], Some(&timeout))? == 0 {
        return Err(io::ErrorKind::TimedOut.into());
    }
    let mut info = Info::default();
    // SAFETY: the fixed Linux sync_file_info UAPI matches Info, all fields
    // are initialized and the borrowed descriptor stays live for the ioctl.
    unsafe { ioctl(fd, Updater::<INFO, _>::new(&mut info))? };
    require(info.status == 1 && Instant::now() < deadline)
}
