//! A launcher owns a single return path. The isolated seat and the viewer
//! never supply socket addresses. Neither gets handles to console capture.
use super::negotiation::Mode;
use data_encoding::HEXLOWER;
use std::{
    io::{self, Read, Write},
    os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixListener, UnixStream},
    },
    sync::{Arc, Mutex, Weak, mpsc},
    thread,
    time::{Duration, Instant},
};
use streaming_host_sdk::{
    logging::Logger,
    stream::{dmabuf::DmaBufFrame, local::LocalFrames},
};
use subtle::ConstantTimeEq;

pub(super) const ENV: &str = "STREAMING_LOCAL_VIDEO_V1";
const FRAME_WAIT: Duration = Duration::from_secs(3);

fn random() -> io::Result<[u8; 32]> {
    let mut bytes = [0; 32];
    aws_lc_rs::rand::fill(&mut bytes)
        .map_err(|_| io::Error::other("local video entropy unavailable"))?;
    Ok(bytes)
}

struct Endpoint {
    listener: UnixListener,
    address: String,
    key: [u8; 32],
}
impl Endpoint {
    fn new() -> io::Result<Self> {
        let address = HEXLOWER.encode(&random()?);
        let listener = UnixListener::bind_addr(&SocketAddr::from_abstract_name(&address)?)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            address,
            key: random()?,
        })
    }

    fn accept(&self, proof: &[u8]) -> io::Result<UnixStream> {
        let (mut socket, _) = self.listener.accept()?;
        socket.set_read_timeout(Some(Duration::from_millis(200)))?;
        socket.set_write_timeout(Some(Duration::from_millis(200)))?;
        let mut received = vec![0; proof.len()];
        socket.read_exact(&mut received)?;
        if !bool::from(proof.ct_eq(&received)) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(socket)
    }
}

#[derive(Default)]
struct State {
    generation: u64,
    active: bool,
    latest: Option<DmaBufFrame>,
}

pub(crate) struct Source {
    viewer: Endpoint,
    size: (u32, u32),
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
    pub(crate) fn new(width: u32, height: u32) -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            viewer: Endpoint::new()?,
            size: (width, height),
            state: Mutex::default(),
        }))
    }

    pub(crate) fn environment(&self) -> String {
        format!(
            "{}:{}:{}x{}",
            self.viewer.address,
            HEXLOWER.encode(&self.viewer.key),
            self.size.0,
            self.size.1
        )
    }

    /// None means capture the console. Some(None) holds the previous game
    /// picture until the processor finishes. Never queue a presentation.
    pub(crate) fn poll(&self) -> Option<Option<DmaBufFrame>> {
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
        // Bind the pending local socket to this exact authenticated launch.
        // No launcher capability travels in an HTTP request or worker setup.
        let proof = crate::identity::hash(&[&self.viewer.key, key.as_bytes()]);
        let mut viewer = LocalFrames::new(self.viewer.accept(&proof)?)?;
        let seat = Endpoint::new()?;
        let grant = format!("{}:{}", seat.address, HEXLOWER.encode(&seat.key));
        let owner = Arc::downgrade(self);
        thread::Builder::new()
            .name("local-video".into())
            .spawn(move || {
                let end = Instant::now() + Duration::from_secs(45);
                let mut socket = loop {
                    if owner.strong_count() == 0 {
                        return;
                    }
                    match seat.accept(&seat.key[..16]) {
                        Ok(s) => break s,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < end => {
                            thread::sleep(Duration::from_millis(5))
                        }
                        Err(_) => {
                            let _ = logger.log_warning(
                                "Local video unavailable",
                                "The private seat did not complete the authorized handoff",
                                "The viewer can use ordinary video",
                            );
                            return;
                        }
                    }
                };
                if socket.write_all(&seat.key[16..]).is_err() {
                    let _ = logger.log_warning(
                        "Local video unavailable",
                        "The seat closed during authorization",
                        "The viewer can use ordinary video",
                    );
                    return;
                }
                let result = relay(&owner, socket, &mut viewer);
                if result.is_err_and(|e| {
                    !matches!(
                        e.kind(),
                        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
                    )
                }) {
                    let _ = logger.log_warning(
                        "Local video interrupted",
                        "The seat or viewer did not complete a valid frame in time",
                        "Console capture resumes while the viewer returns to the launcher",
                    );
                }
            })?;
        Ok(grant)
    }
}

fn relay(owner: &Weak<Source>, socket: UnixStream, viewer: &mut LocalFrames) -> io::Result<()> {
    let mut seat = LocalFrames::new(socket)?;
    let Some(source) = owner.upgrade() else {
        return Ok(());
    };
    let mut state = source.state.lock().unwrap_or_else(|e| e.into_inner());
    state.generation = state.generation.wrapping_add(1);
    let generation = state.generation;
    let size = source.size;
    drop(state);
    drop(source);
    let result = (|| {
        let mut wait = Duration::from_secs(30);
        loop {
            let input = seat.receive_pixels(Instant::now() + wait)?;
            wait = FRAME_WAIT;
            if input.size() != size {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let deadline = Instant::now() + FRAME_WAIT;
            viewer.forward(&input, deadline)?;
            seat.complete(input.sequence(), deadline)?;
            // The capture provider uploads only completed pixels. Host capture
            // hooks still run before the GPU surface crosses the seat boundary.
            let frame = seat.receive(deadline)?;
            if frame.sequence != input.sequence()
                || frame.timestamp_ns != input.timestamp_ns()
                || (frame.width, frame.height) != size
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let sequence = frame.sequence;
            let Some(source) = owner.upgrade() else {
                return Ok(());
            };
            let mut state = source.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.generation != generation {
                return Ok(());
            }
            state.latest = Some(frame);
            state.active = true;
            drop(state);
            drop(source);
            seat.complete(sequence, deadline)?;
        }
    })();
    if let Some(source) = owner.upgrade() {
        let mut state = source.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.generation == generation {
            state.active = false;
            state.latest = None;
        }
    }
    result
}

/// Two phases of one capture. The editor stays dormant during qualification.
/// Only the private provider can offer pre-upload pixels. A replacement
/// receives the same editor and cannot silently skip an unfinished edit.
#[derive(Default, Clone)]
pub(super) struct Editor {
    installed: Arc<std::sync::atomic::AtomicBool>,
    closed: Arc<std::sync::atomic::AtomicBool>,
    channel: Arc<Mutex<Option<LocalFrames>>>,
}

impl Editor {
    pub(super) fn install(&self, provider: &mut impl streaming_host_sdk::stream::CaptureProvider) {
        let channel = self.channel.clone();
        let closed = self.closed.clone();
        let installed = provider.set_local_editor(Arc::new(move |seq, stamp, w, h, pixels| {
            let mut channel = channel.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(video) = channel.as_mut()
                && let Err(error) =
                    video.edit(seq, stamp, w, h, pixels, Instant::now() + FRAME_WAIT)
            {
                // A late acknowledgement must never release another frame.
                *channel = None;
                closed.store(true, std::sync::atomic::Ordering::Release);
                return Err(error);
            }
            Ok(())
        }));
        self.installed
            .store(installed, std::sync::atomic::Ordering::Release);
    }
}

/// One in-flight frame and no waiting queue. An unresponsive processor
/// cannot stall input, control, teardown or another seat.
pub(super) struct Sink {
    pub(super) editor: Editor,
    frames: mpsc::SyncSender<DmaBufFrame>,
    available: Arc<std::sync::atomic::AtomicBool>,
}
impl Sink {
    pub(super) fn open(
        grant: &str,
        first: &DmaBufFrame,
        logger: Logger,
        editor: Editor,
    ) -> io::Result<Self> {
        if !LocalFrames::accepts(first)
            || !editor.installed.load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let (address, key) = grant.split_once(':').ok_or(io::ErrorKind::InvalidInput)?;
        let key = HEXLOWER
            .decode(key.as_bytes())
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        if key.len() != 32 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut socket = UnixStream::connect_addr(&SocketAddr::from_abstract_name(address)?)?;
        socket.set_read_timeout(Some(Duration::from_millis(500)))?;
        socket.set_write_timeout(Some(Duration::from_millis(500)))?;
        socket.write_all(&key[..16])?;
        let mut proof = [0; 16];
        socket.read_exact(&mut proof)?;
        if !bool::from(key[16..].ct_eq(&proof)) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let video = LocalFrames::new(socket)?;
        let channel = editor.channel.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let available = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let returned = available.clone();
        thread::Builder::new()
            .name("seat-video".into())
            .spawn(move || {
                while let Ok(frame) = rx.recv() {
                    let mut guard = channel.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(video) = guard.as_mut() else { break };
                    if video.process(frame, Instant::now() + FRAME_WAIT).is_err() {
                        let _ = logger.log_warning(
                            "Local video interrupted",
                            "The compositor closed or missed a frame deadline",
                            "The viewer can return to the launcher and reconnect",
                        );
                        break;
                    }
                    returned.store(true, std::sync::atomic::Ordering::Release);
                }
            })?;
        *editor.channel.lock().unwrap_or_else(|e| e.into_inner()) = Some(video);
        Ok(Self {
            editor,
            frames: tx,
            available,
        })
    }

    pub(super) fn available(&self) -> bool {
        self.available.load(std::sync::atomic::Ordering::Acquire)
            && !self
                .editor
                .closed
                .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn offer(&self, frame: DmaBufFrame) -> bool {
        // Backpressure before rearming capture. The channel thread logs a
        // disconnect once and leaves intake closed until the viewer retires.
        self.available
            .store(false, std::sync::atomic::Ordering::Release);
        self.frames.try_send(frame).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use streaming_host_sdk::{
        logging::{FailureAction, Warning},
        outcome::{
            Decision,
            contract::{Effect, InvalidEffects, Scenario, verify_with_invalid_effects},
        },
        stream::{CaptureProvider, LocalEditor, ProviderResult},
    };

    struct Capture {
        case: Scenario,
        editor: Option<LocalEditor>,
        logger: Logger,
    }

    impl CaptureProvider for Capture {
        type Frame = [u8; 4];
        fn set_local_editor(&mut self, editor: LocalEditor) -> bool {
            self.editor = Some(editor);
            true
        }
        fn capture(&mut self, decision: &mut Decision) -> ProviderResult<Option<Self::Frame>> {
            let mut picture = [0; 4];
            let warn = |cause, action| {
                Decision::explained(
                    &self.logger,
                    Warning::new(
                        "Local capture changed",
                        cause,
                        "The test source uses its fallback or discards the frame",
                    )
                    .for_operation("test.local", action),
                )
            };
            match self.case {
                Scenario::Fulfilled | Scenario::Recovery => *decision = Decision::fulfilled(),
                Scenario::Idle => return Ok(decision.fulfill(None)),
                Scenario::Failed => {
                    *decision = warn("No private source", FailureAction::FailOperation);
                    return Err(io::Error::other("no source").into());
                }
                Scenario::Unanswered => {}
                Scenario::ExplainedFallback | Scenario::UnexplainedFallback => {
                    let reason = if self.case == Scenario::ExplainedFallback {
                        "Private display is busy"
                    } else {
                        ""
                    };
                    *decision = warn(reason, FailureAction::UseFallback);
                    picture[0] = 2;
                }
                Scenario::ContradictoryDisposition => {
                    *decision = warn("No private source", FailureAction::FailOperation)
                }
            }
            self.editor.as_ref().unwrap()(3, 4, 1, 1, &mut picture)?;
            Ok(Some(picture))
        }
    }

    #[test]
    fn capture_outcomes_keep_only_confirmed_local_edits() {
        use std::os::unix::fs::FileExt;
        let detected = Arc::new(AtomicBool::new(false));
        let logger = Logger::new({
            let detected = detected.clone();
            move |warning| {
                if warning.operation == "capture.frame" {
                    detected.store(true, Ordering::Release);
                }
                Err(io::Error::other("broken diagnostic sink"))
            }
        });
        let mut capture = Capture {
            case: Scenario::Idle,
            editor: None,
            logger: logger.clone(),
        };
        let (producer, receiver) = UnixStream::pair().unwrap();
        let editor = Editor::default();
        editor.install(&mut capture);
        *editor.channel.lock().unwrap() = Some(LocalFrames::new(producer).unwrap());
        let worker = thread::spawn(move || {
            let mut client = LocalFrames::new(receiver).unwrap();
            let deadline = Instant::now() + FRAME_WAIT;
            for _ in 0..6 {
                let input = client.receive_pixels(deadline).unwrap();
                input.file().write_all_at(&[88], 1).unwrap();
                client.complete(input.sequence(), deadline).unwrap();
            }
        });
        verify_with_invalid_effects(
            InvalidEffects {
                unanswered: Effect::Delivered,
                unexplained_fallback: Effect::Fallback,
                contradictory_disposition: Effect::Delivered,
            },
            |case| {
                capture.case = case;
                detected.store(false, Ordering::Release);
                let effect = match streaming_host_services::stream_layers::capture_frame(
                    &logger,
                    &mut capture,
                ) {
                    Ok(Some([2, 88, 0, 0])) => Effect::Fallback,
                    Ok(Some([0, 88, 0, 0])) => Effect::Delivered,
                    Ok(None) => Effect::Idle,
                    _ => Effect::Failed,
                };
                (effect, detected.load(Ordering::Acquire))
            },
        );
        worker.join().unwrap();
    }

    #[test]
    fn viewer_proof_is_bound_to_one_launch_and_not_a_public_address() {
        let source = Source::new(640, 480).unwrap();
        let mode = Mode::parse("640x480x60").unwrap();
        let logger = Logger::stderr("local-video-test");
        let addr = SocketAddr::from_abstract_name(&source.viewer.address).unwrap();
        let mut viewer = UnixStream::connect_addr(&addr).unwrap();
        viewer
            .write_all(&crate::identity::hash(&[&source.viewer.key, b"other"]))
            .unwrap();
        assert!(source.attach("expected", mode, logger.clone()).is_err());
        assert!(source.poll().is_none());
        let mut viewer = UnixStream::connect_addr(&addr).unwrap();
        viewer
            .write_all(&crate::identity::hash(&[&source.viewer.key, b"expected"]))
            .unwrap();
        assert!(source.attach("expected", mode, logger.clone()).is_ok());
        assert!(source.attach("expected", mode, logger).is_err());
    }
}
