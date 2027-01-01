//! One console-owned exchange per authorized viewer. No capture handles
//! leave their process. Only the managed seat ever supplies source pixels.
use super::{
    media::windows::{SessionFrame, wrap_frame},
    negotiation::Mode,
};
use data_encoding::HEXLOWER;
use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use streaming_host_sdk::{encoder::EncoderFrame, logging::Logger, stream::shared_texture::Picture};
use subtle::ConstantTimeEq;

#[path = "local_d3d11.rs"]
mod gpu;

pub(super) const ENV: &str = "STREAMING_LOCAL_VIDEO_V1";
const WAIT: Duration = Duration::from_secs(3);
const SETUP: Duration = Duration::from_millis(1500);
struct Endpoint {
    listener: TcpListener,
    port: u16,
    key: [u8; 32],
}
impl Endpoint {
    fn new() -> io::Result<Self> {
        let mut key = [0; 32];
        aws_lc_rs::rand::fill(&mut key)
            .map_err(|_| io::Error::other("local video entropy unavailable"))?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            port: listener.local_addr()?.port(),
            listener,
            key,
        })
    }

    fn accept(&self, proof: &[u8]) -> io::Result<TcpStream> {
        let (mut socket, peer) = self.listener.accept()?;
        if !peer.ip().is_loopback() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        // Sockets accepted by Winsock inherit nonblocking mode.
        socket.set_nonblocking(false)?;
        configure(&socket, Duration::from_millis(200))?;
        let mut received = [0; 16];
        socket.read_exact(&mut received)?;
        if !bool::from(proof[..16].ct_eq(&received)) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        socket.write_all(&proof[16..])?;
        configure(&socket, SETUP)?;
        Ok(socket)
    }
}

fn configure(socket: &TcpStream, timeout: Duration) -> io::Result<()> {
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(timeout))?;
    socket.set_write_timeout(Some(timeout))
}

#[derive(Default)]
struct State {
    generation: u64,
    active: bool,
    latest: Option<SessionFrame>,
}

pub(crate) struct Source {
    viewer: Endpoint,
    size: (u32, u32),
    adapter: Arc<str>,
    state: Mutex<State>,
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalVideo")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}
impl Source {
    pub(super) fn new(width: u32, height: u32, adapter: Arc<str>) -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            viewer: Endpoint::new()?,
            size: (width, height),
            adapter,
            state: Mutex::default(),
        }))
    }
    pub(super) fn environment(&self) -> String {
        format!(
            "{}:{}:{}x{}",
            self.viewer.port,
            HEXLOWER.encode(&self.viewer.key),
            self.size.0,
            self.size.1
        )
    }
    pub(super) fn poll(&self) -> Option<Option<SessionFrame>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active.then(|| state.latest.take())
    }
    pub(super) fn attach(
        self: &Arc<Self>,
        key: &str,
        mode: Mode,
        logger: Logger,
    ) -> io::Result<String> {
        if self.size != (mode.width, mode.height) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let proof = crate::identity::hash(&[&self.viewer.key, key.as_bytes()]);
        let viewer = self.viewer.accept(&proof)?;
        let seat = Endpoint::new()?;
        let grant = format!("{}:{}", seat.port, HEXLOWER.encode(&seat.key));
        let owner = Arc::downgrade(self);
        thread::Builder::new()
            .name("local-dxgi".into())
            .spawn(move || {
                let Err(error) = relay(&owner, seat, viewer) else {
                    return;
                };
                if owner.strong_count() == 0 {
                    return;
                }
                let cause = match error.kind() {
                    io::ErrorKind::PermissionDenied => {
                        "The local process or texture grant was unavailable"
                    }
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                        "The shared texture did not complete in time"
                    }
                    _ => "A local endpoint closed or could not exchange a compatible texture",
                };
                let _ = logger.log_warning(
                    "Local D3D11 handoff ended",
                    cause,
                    "The console remains visible and a new launch can retry shared playback",
                );
            })?;
        Ok(grant)
    }
}

fn ready(mut peer: &TcpStream) -> io::Result<()> {
    let mut status = [0];
    peer.read_exact(&mut status)?;
    if status != [1] {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(())
}

fn relay(owner: &Weak<Source>, listener: Endpoint, mut viewer: TcpStream) -> io::Result<()> {
    let end = Instant::now() + Duration::from_secs(45);
    let mut seat = loop {
        if owner.strong_count() == 0 {
            return Ok(());
        }
        match listener.accept(&listener.key) {
            Ok(s) => break s,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < end => {
                thread::sleep(Duration::from_millis(2))
            }
            Err(e) => return Err(e),
        }
    };
    let source = owner.upgrade().ok_or(io::ErrorKind::Interrupted)?;
    let adapter = source.adapter.clone();
    let texture = Arc::new(gpu::Exchange::new(&adapter, source.size)?);
    drop(source);
    texture.share(&mut viewer)?;
    texture.share(&mut seat)?;
    ready(&viewer)?;
    ready(&seat)?;
    configure(&viewer, WAIT)?;
    configure(&seat, WAIT)?;
    let source = owner.upgrade().ok_or(io::ErrorKind::Interrupted)?;
    let mut state = source.state.lock().unwrap_or_else(|e| e.into_inner());
    state.generation = state.generation.wrapping_add(1);
    let generation = state.generation;
    state.latest = None;
    state.active = false;
    drop(state);
    drop(source);
    let result = (|| {
        // This is the commit point for skipping the inner encoder.
        seat.write_all(&[1])?;
        loop {
            // A static desktop may be idle indefinitely. Bound only a partial
            // record or an outstanding frame. A clean seat close is normal.
            match seat.peek(&mut [0]) {
                Ok(0) => return Ok(()),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    let Some(source) = owner.upgrade() else {
                        return Ok(());
                    };
                    if source
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .generation
                        != generation
                    {
                        return Ok(());
                    }
                    continue;
                }
                Err(e) => return Err(e),
                Ok(_) => {}
            }
            let picture = Picture::receive(&seat)?;
            picture.send(&viewer)?;
            if !picture.processed(&viewer)? {
                // Never publish a source picture without its processing layers.
                texture.recycle()?;
                picture.send(&seat)?;
                continue;
            }
            let (tx, rx) = mpsc::sync_channel(1);
            let frame = texture.output(picture, tx);
            let Some(source) = owner.upgrade() else {
                return Ok(());
            };
            let mut state = source.state.lock().unwrap_or_else(|e| e.into_inner());
            if generation != state.generation {
                return Ok(());
            }
            state.latest = Some(wrap_frame(
                EncoderFrame::Native(frame),
                Some(adapter.clone()),
            ));
            state.active = true;
            drop(state);
            drop(source);
            // Encoder reads and skipped pictures both release their lease.
            rx.recv_timeout(WAIT).map_err(|_| io::ErrorKind::TimedOut)?;
            texture.recycle()?;
            picture.send(&seat)?;
        }
    })();
    if let Some(source) = owner.upgrade() {
        let mut state = source.state.lock().unwrap_or_else(|e| e.into_inner());
        if generation == state.generation {
            state.active = false;
            state.latest = None;
        }
    }
    result
}

pub(super) struct Sink {
    frames: mpsc::SyncSender<SessionFrame>,
    available: Arc<AtomicBool>,
}
impl Sink {
    pub(super) fn open(
        grant: &str,
        first: &EncoderFrame,
        adapter: &str,
        logger: Logger,
        deadline: Instant,
    ) -> io::Result<Self> {
        let (port, token) = grant.split_once(':').ok_or(io::ErrorKind::InvalidInput)?;
        let port = port
            .parse::<u16>()
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        let key = HEXLOWER
            .decode(token.as_bytes())
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        if key.len() != 32 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let end = deadline.min(Instant::now() + SETUP);
        let mut seat = TcpStream::connect_timeout(
            &(Ipv4Addr::LOCALHOST, port).into(),
            end.saturating_duration_since(Instant::now()),
        )?;
        configure(&seat, end.saturating_duration_since(Instant::now()))?;
        seat.write_all(&key[..16])?;
        let mut proof = [0; 16];
        seat.read_exact(&mut proof)?;
        if !bool::from(key[16..].ct_eq(&proof)) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let capture = gpu::Capture::open(&seat, adapter, first)?;
        configure(&seat, end.saturating_duration_since(Instant::now()))?;
        seat.write_all(&[1])?;
        ready(&seat)?;
        configure(&seat, WAIT)?;
        let (frames, rx) = mpsc::sync_channel::<SessionFrame>(1);
        let available = Arc::new(AtomicBool::new(true));
        let returned = available.clone();
        thread::Builder::new()
            .name("seat-dxgi".into())
            .spawn(move || {
                while let Ok(frame) = rx.recv() {
                    let transfer = || -> io::Result<()> {
                        let picture = capture.copy(&frame.frame)?;
                        picture.send(&seat)?;
                        picture.confirm(&seat)
                    };
                    if transfer().is_err() {
                        let _ = logger.log_warning(
                            "Local D3D11 video interrupted",
                            "The capture texture changed or a processor did not release its picture",
                            "The viewer can return to the launcher and reconnect",
                        );
                        break;
                    }
                    returned.store(true, Ordering::Release);
                }
            })?;
        Ok(Self { frames, available })
    }
    pub(super) fn available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }
    pub(super) fn offer(&self, frame: SessionFrame) -> bool {
        self.available.store(false, Ordering::Release);
        self.frames.try_send(frame).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn viewer_proof_is_bound_to_the_isolated_launch() {
        let source = Source::new(640, 480, "test".into()).unwrap();
        let mode = Mode::parse("640x480x60").unwrap();
        let log = Logger::stderr("local-test");
        let mut viewer = TcpStream::connect((Ipv4Addr::LOCALHOST, source.viewer.port)).unwrap();
        let proof = crate::identity::hash(&[&source.viewer.key, b"wrong"]);
        viewer.write_all(&proof[..16]).unwrap();
        assert!(source.attach("local", mode, log.clone()).is_err());
        assert!(source.poll().is_none());
        let mut viewer = TcpStream::connect((Ipv4Addr::LOCALHOST, source.viewer.port)).unwrap();
        let proof = crate::identity::hash(&[&source.viewer.key, b"local"]);
        viewer.write_all(&proof[..16]).unwrap();
        assert!(source.attach("local", mode, log.clone()).is_ok());
        let mut received = [0; 16];
        viewer.read_exact(&mut received).unwrap();
        assert_eq!(received, proof[16..]);
        assert!(source.attach("local", mode, log).is_err());
        assert!(source.poll().is_none());
    }
}
