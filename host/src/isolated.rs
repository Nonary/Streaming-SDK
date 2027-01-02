//! Dedicated signed providers. The host selects the role, source and frame
//! dimensions. Only tightly packed, disposable pixels cross the process boundary.
use crate::{
    library::{ArtworkMime, ArtworkProvenance, LibraryProvider, LibrarySnapshot},
    logging::worker::logger,
    outcome::Decision,
    stream::{CaptureProvider, ProviderResult},
    worker_frame::{receive, send},
};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

const HEADER: usize = 2 * 1024 * 1024;
pub const MAX_ARTWORK: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Role {
    /// A plugin generates frames from its own approved resources.
    Source,
    /// Inspect an assigned session's pixels without changing them.
    Observe,
    /// Replace pixels of a host-selected frame.
    Process,
    Library,
    Target,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Format {
    Bgra8,
    Rgba8,
    Rgba16Float,
    Rgb10A2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    pub width: u32,
    pub height: u32,
    pub format: Format,
}
impl Layout {
    pub fn size(self) -> io::Result<usize> {
        let bpp = if self.format == Format::Rgba16Float {
            8
        } else {
            4
        };
        if !(1..=8192).contains(&self.width) || !(1..=8192).contains(&self.height) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let size = self.width as usize * self.height as usize * bpp;
        if size > 128 * 1024 * 1024 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(size)
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Stamp {
    pub sequence: u64,
    pub timestamp_ns: u64,
}
#[derive(Clone)]
pub struct Picture {
    pub layout: Layout,
    pub stamp: Stamp,
    pub pixels: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    Capture,
    Frame(Stamp),
    Discover,
    Resolve,
    Artwork(String, usize),
    Close,
}
#[derive(Serialize, Deserialize)]
pub enum Reply {
    Idle,
    Picture(Stamp),
    Observed,
    Target(Option<String>),
    Snapshot(LibrarySnapshot),
    Artwork(ArtworkMime, ArtworkProvenance, usize),
    Failed,
}
#[derive(Serialize, Deserialize)]
struct Open {
    version: u16,
    role: Role,
    layout: Option<Layout>,
}

fn required<T: serde::de::DeserializeOwned>(stream: &mut impl Read) -> io::Result<T> {
    receive(stream, HEADER)?.ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
}
fn data(stream: &mut impl Read, n: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; n];
    stream.read_exact(&mut bytes)?;
    Ok(bytes)
}
fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

/// One exchange at a time. The embedding host enforces a deadline, approval
/// and resource identity at both ends of each exchange.
pub struct Client<S> {
    pub stream: S,
    role: Role,
    layout: Option<Layout>,
}
impl<S: Read + Write> Client<S> {
    pub fn open(mut stream: S, role: Role, layout: Option<Layout>) -> io::Result<Self> {
        if matches!(role, Role::Library | Role::Target) != layout.is_none() {
            return Err(invalid());
        }
        layout.map(Layout::size).transpose()?;
        send(
            &mut stream,
            &Open {
                version: 1,
                role,
                layout,
            },
            256,
        )?;
        if required::<(u16, Role)>(&mut stream)? != (1, role) {
            return Err(invalid());
        }
        Ok(Self {
            stream,
            role,
            layout,
        })
    }
    pub fn close(&mut self) -> io::Result<()> {
        send(&mut self.stream, &Request::Close, 256)
    }
    pub fn exchange(
        &mut self,
        req: Request,
        pixels: &[u8],
    ) -> io::Result<(Decision, Reply, Vec<u8>)> {
        let size = self.layout.map(Layout::size).transpose()?.unwrap_or(0);
        match (&req, self.role) {
            (Request::Frame(_), Role::Process | Role::Observe) if pixels.len() == size => (),
            (Request::Resolve, Role::Target)
            | (Request::Capture, Role::Source)
            | (Request::Discover, Role::Library)
                if pixels.is_empty() => {}
            (Request::Artwork(id, max), Role::Library)
                if pixels.is_empty() && id.len() <= 4096 && *max <= MAX_ARTWORK => {}
            _ => return Err(invalid()),
        }
        send(&mut self.stream, &req, HEADER)?;
        self.stream.write_all(pixels)?;
        self.stream.flush()?;
        let (decision, reply): (Decision, Reply) = if self.role == Role::Target {
            receive(&mut self.stream, 4096)?.ok_or(io::ErrorKind::UnexpectedEof)?
        } else {
            required(&mut self.stream)?
        };
        decision
            .check_result(!matches!(reply, Reply::Failed))
            .map_err(|_| invalid())?;
        let count = match (&req, self.role, &reply) {
            (_, _, Reply::Failed) => 0,
            (Request::Resolve, Role::Target, Reply::Target(key))
                if key.as_deref().is_none_or(crate::launch::identifier) =>
            {
                0
            }
            (Request::Capture, _, Reply::Idle) => 0,
            (Request::Capture, _, Reply::Picture(_)) => size,
            (Request::Frame(_), Role::Observe, Reply::Observed) => 0,
            (Request::Frame(a), Role::Process, Reply::Picture(b)) if a == b => size,
            (Request::Discover, _, Reply::Snapshot(_)) => 0,
            (Request::Artwork(..), _, Reply::Idle) => 0,
            (Request::Artwork(_, limit), _, Reply::Artwork(_, _, n)) if n <= limit => *n,
            _ => return Err(invalid()),
        };
        Ok((decision, reply, data(&mut self.stream, count)?))
    }
}

fn serve(
    role: Role,
    mut handle: impl FnMut(
        Request,
        Option<Layout>,
        Vec<u8>,
        &mut Decision,
    ) -> ProviderResult<(Reply, Vec<u8>)>,
) -> io::Result<()> {
    let (mut input, mut output) = (io::stdin().lock(), io::stdout().lock());
    let Open {
        version,
        role: expected,
        layout,
    } = required(&mut input)?;
    if version != 1
        || expected != role
        || matches!(role, Role::Library | Role::Target) != layout.is_none()
    {
        return Err(invalid());
    }
    let size = layout.map(Layout::size).transpose()?.unwrap_or(0);
    send(&mut output, &(version, role), 256)?;
    while let Some(req) = receive(&mut input, HEADER)? {
        if matches!(req, Request::Close) {
            break;
        }
        let payload = if matches!(req, Request::Frame(_)) {
            data(&mut input, size)?
        } else {
            vec![]
        };
        let mut decision = Decision::default();
        let result = handle(req, layout, payload, &mut decision);
        decision
            .check_result(result.is_ok())
            .map_err(|_| invalid())?;
        let (reply, bytes) = result.unwrap_or((Reply::Failed, vec![]));
        send(&mut output, &(decision, reply), HEADER)?;
        output.write_all(&bytes)?;
        output.flush()?;
    }
    Ok(())
}

pub fn publish_capture(mut provider: impl CaptureProvider<Frame = Picture>) -> io::Result<()> {
    let result = serve(Role::Source, |req, layout, _, d| {
        if !matches!(req, Request::Capture) {
            return Err(invalid().into());
        }
        match provider.capture(d)? {
            None => Ok((Reply::Idle, vec![])),
            Some(frame)
                if Some(frame.layout) == layout && frame.pixels.len() == frame.layout.size()? =>
            {
                Ok((Reply::Picture(frame.stamp), frame.pixels))
            }
            _ => Err(invalid().into()),
        }
    });
    if let Err(e) = provider.cleanup() {
        e.warn(
            &logger(),
            "Capture cleanup failed",
            "The provider is retiring.",
        )
    }
    result
}
pub fn publish_observer(
    mut observe: impl FnMut(&Picture, &mut Decision) -> ProviderResult<()>,
) -> io::Result<()> {
    serve(Role::Observe, |req, layout, pixels, d| {
        let Request::Frame(stamp) = req else {
            return Err(invalid().into());
        };
        observe(
            &Picture {
                layout: layout.ok_or_else(invalid)?,
                stamp,
                pixels,
            },
            d,
        )?;
        Ok((Reply::Observed, vec![]))
    })
}
pub fn publish_processor(
    mut edit: impl FnMut(Layout, Stamp, &mut [u8], &mut Decision) -> ProviderResult<()>,
) -> io::Result<()> {
    serve(Role::Process, |req, layout, mut pixels, d| {
        let Request::Frame(stamp) = req else {
            return Err(invalid().into());
        };
        edit(layout.ok_or_else(invalid)?, stamp, &mut pixels, d)?;
        Ok((Reply::Picture(stamp), pixels))
    })
}
pub fn publish_library(provider: impl LibraryProvider) -> io::Result<()> {
    let log = logger();
    serve(Role::Library, |req, _, _, d| match req {
        Request::Discover => Ok((Reply::Snapshot(provider.discover(&log, d)?), vec![])),
        Request::Artwork(id, max) if max <= MAX_ARTWORK => {
            match provider.artwork_with_provenance(&id, max, &log, d)? {
                None => Ok((Reply::Idle, vec![])),
                Some(a) if a.artwork.bytes.len() <= max => Ok((
                    Reply::Artwork(a.artwork.mime, a.provenance, a.artwork.bytes.len()),
                    a.artwork.bytes,
                )),
                _ => Err(invalid().into()),
            }
        }
        _ => Err(invalid().into()),
    })
}

/// Resolve only the current opaque key. No application, client, executable,
/// peer address or desktop authority is passed to the worker.
pub fn publish_target(mut resolve: impl FnMut() -> Option<String>) -> io::Result<()> {
    serve(Role::Target, move |req, _, _, decision| {
        if !matches!(req, Request::Resolve) {
            return Err(invalid().into());
        }
        let key = resolve().filter(|key| crate::launch::identifier(key));
        decision.fulfill(Ok((Reply::Target(key), Vec::new())))
    })
}
