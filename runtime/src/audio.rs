//! Stereo Opus worker and bounded handoff from the native audio callbacks.
use crate::{control::Result, local_audio::Decoder};
use std::{
    env,
    ffi::c_int,
    fs,
    io::{Read, Write},
    mem::size_of_val,
    os::{
        fd::{AsFd, OwnedFd},
        unix::{
            fs::{FileTypeExt, MetadataExt},
            net::UnixStream,
        },
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const RATE: c_int = 48_000;
const CHANNELS: c_int = 2;
const MAX_PACKET: usize = 1275;
const PACKETS: usize = 8;
const MAX_SINK_BYTES: u64 = 48_000 * 2 * 2 * 60 / 1000;
const PREFILL_BYTES: u64 = 48_000 * 2 * 2 * 20 / 1000;
const POLL: Duration = Duration::from_millis(20);
const IPC_TIMEOUT: Duration = Duration::from_millis(500);
const SINK_START_TIMEOUT: Duration = Duration::from_secs(2);
const HEARTBEAT: u16 = u16::MAX;
const STOP: u16 = u16::MAX - 1;
const ACK: [u8; 1] = [1];

struct Packet {
    bytes: [u8; MAX_PACKET],
    len: usize,
}

impl Packet {
    fn new(bytes: &[u8]) -> Self {
        let mut packet = Self {
            bytes: [0; MAX_PACKET],
            len: bytes.len(),
        };
        packet.bytes[..bytes.len()].copy_from_slice(bytes);
        packet
    }
}

struct Ingress {
    packets: SyncSender<Packet>,
    state: Arc<State>,
}

impl Ingress {
    fn submit(&self, bytes: &[u8]) {
        if let Err(TrySendError::Full(_)) = self.packets.try_send(Packet::new(bytes)) {
            self.state.overrun.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[derive(Default)]
struct State {
    stop: AtomicBool,
    frame_size: AtomicU64,
    overrun: AtomicU64,
    sink_ready: AtomicBool,
}

static INGRESS: Mutex<Option<Ingress>> = Mutex::new(None);

// Native setup is called before any packets. Incompatible audio is ignored
// while the underlying GameStream audio protocol remains connected.
#[unsafe(no_mangle)]
extern "C" fn ml_audio_format(frame_size: c_int) {
    if let Ok(ingress) = INGRESS.lock()
        && let Some(ingress) = ingress.as_ref()
    {
        let size = match frame_size {
            120 | 240 | 480 | 960 => frame_size as u64,
            _ => u64::MAX,
        };
        ingress.state.frame_size.store(size, Ordering::Release);
    }
}

#[unsafe(no_mangle)]
extern "C" fn ml_audio_packet(data: *const u8, len: c_int) {
    let Ok(ingress) = INGRESS.try_lock() else {
        return;
    };
    let Some(ingress) = ingress.as_ref() else {
        return;
    };
    if ingress.state.stop.load(Ordering::Relaxed)
        || !(0..=MAX_PACKET as c_int).contains(&len)
        || (data.is_null() && len != 0)
    {
        return;
    }
    let bytes = if len == 0 {
        // Native common-c uses NULL/0 for a missing reordered RTP packet.
        &[]
    } else {
        // SAFETY: common-c retains the valid packet through the callback.
        unsafe { std::slice::from_raw_parts(data, len as usize) }
    };
    ingress.submit(bytes);
}

pub struct Worker {
    state: Arc<State>,
    thread: Option<JoinHandle<Option<Totals>>>,
}
crate::plugins::builtin!(
    Worker,
    "stereo-worker",
    "Stereo audio worker",
    "audio-output/1"
);

impl Worker {
    pub fn start() -> Result<Self> {
        let (packets, receiver) = mpsc::sync_channel(PACKETS);
        let state = Arc::new(State::default());
        let mut slot = INGRESS.lock().expect("audio ingress lock");
        if slot.is_some() {
            return Err("audio ingress already in use".into());
        }
        let worker_state = Arc::clone(&state);
        let thread =
            thread::Builder::new()
                .name("stereo-audio".into())
                .spawn(move || match play(&worker_state, receiver) {
                    Ok(result) => Some(result),
                    Err(error) => {
                        worker_state.stop.store(true, Ordering::Release);
                        eprintln!(
                            "[audio] output unavailable: {error}; video continues without audio"
                        );
                        None
                    }
                })?;
        *slot = Some(Ingress {
            packets,
            state: Arc::clone(&state),
        });
        Ok(Self {
            state,
            thread: Some(thread),
        })
    }

    pub fn stop(&mut self) -> Option<Totals> {
        let thread = self.thread.take()?;
        self.state.stop.store(true, Ordering::Release);
        INGRESS.lock().expect("audio ingress lock").take();
        match thread.join() {
            Ok(Some(totals)) => {
                println!(
                    "[audio] worker joined: {} decoded, {} concealed, {} submitted, {} ingress overrun, {} sink overrun, {} invalid",
                    totals.decoded,
                    totals.concealed,
                    totals.submitted,
                    self.state.overrun.load(Ordering::Relaxed),
                    totals.sink_drops,
                    totals.invalid
                );
                Some(totals)
            }
            Ok(None) => {
                println!("[audio] worker joined after output became unavailable");
                None
            }
            Err(_) => {
                eprintln!("[audio] worker exited unexpectedly");
                None
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Default)]
pub struct Totals {
    decoded: u64,
    concealed: u64,
    submitted: u64,
    sink_drops: u64,
    invalid: u64,
}

struct PulseSocket {
    path: PathBuf,
    identity: (u64, u64),
    next_check: Instant,
}

impl PulseSocket {
    fn open(driver: &str) -> Option<Self> {
        if driver != "pulseaudio" {
            return None;
        }
        let path = match env::var("PULSE_SERVER") {
            Ok(server) => PathBuf::from(server.strip_prefix("unix:")?),
            Err(env::VarError::NotPresent) => {
                PathBuf::from(env::var_os("XDG_RUNTIME_DIR")?).join("pulse/native")
            }
            Err(_) => return None,
        };
        let metadata = fs::metadata(&path).ok()?;
        if !path.is_absolute() || !metadata.file_type().is_socket() {
            return None;
        }
        Some(Self {
            path,
            identity: (metadata.dev(), metadata.ino()),
            next_check: Instant::now(),
        })
    }

    fn check(&mut self) -> Result<()> {
        let now = Instant::now();
        if now >= self.next_check {
            self.next_check = now + Duration::from_millis(100);
            let unchanged = fs::metadata(&self.path).is_ok_and(|metadata| {
                metadata.file_type().is_socket()
                    && (metadata.dev(), metadata.ino()) == self.identity
            });
            if !unchanged {
                return Err("local PulseAudio socket disappeared or changed".into());
            }
        }
        Ok(())
    }
}

struct Device {
    stream: crate::sdl_audio::Stream,
    running: bool,
    pulse: Option<PulseSocket>,
}

impl Device {
    fn open() -> Result<Self> {
        let name = std::ffi::CString::new(crate::application().name)?;
        let stream = std::ffi::CString::new(format!("{} Stereo", crate::application().name))?;
        // SAFETY: SDL copies both live C strings.
        unsafe {
            use sdl3::sys::hints::*;
            SDL_SetHint(SDL_HINT_APP_NAME, name.as_ptr());
            SDL_SetHint(SDL_HINT_AUDIO_DEVICE_STREAM_NAME, stream.as_ptr());
        }
        let stream = crate::sdl_audio::Stream::open(CHANNELS, RATE)?;
        let driver = stream.driver();
        println!("[audio] SDL default sink opened ({driver}, 48000 Hz stereo S16)");
        Ok(Self {
            stream,
            running: false,
            pulse: PulseSocket::open(&driver),
        })
    }
}

impl crate::local_audio::Output for Device {
    fn clear(&mut self) {
        self.stream.clear();
    }

    fn check(&mut self) -> Result<()> {
        if let Some(pulse) = self.pulse.as_mut() {
            pulse.check()?;
        }
        if !self.stream.bound() {
            return Err("SDL audio device stopped".into());
        }
        Ok(())
    }

    fn submit(&mut self, samples: &[i16]) -> Result<bool> {
        let total = self.stream.queued()? + size_of_val(samples) as u64;
        if total > MAX_SINK_BYTES {
            return Ok(false);
        }
        self.stream.put(samples)?;
        if !self.running && total >= PREFILL_BYTES {
            self.stream.resume()?;
            self.running = true;
        }
        Ok(true)
    }
}

struct SinkProcess(Child);

impl SinkProcess {
    fn wait_clean(&mut self) -> Result<()> {
        let start = Instant::now();
        while start.elapsed() < IPC_TIMEOUT {
            if let Some(status) = self.0.try_wait()? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!("audio subprocess exited ({status})").into())
                };
            }
            thread::sleep(Duration::from_millis(5));
        }
        Err("audio subprocess did not exit after closing its device".into())
    }
}

impl Drop for SinkProcess {
    fn drop(&mut self) {
        // Reap a normal close, or terminate a child that did not respond.
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn read_ack(socket: &mut UnixStream) -> Result<()> {
    let mut ack = [0];
    socket.read_exact(&mut ack)?;
    if ack == [2] {
        crate::local_audio::read_report(socket)?;
        return Ok(());
    }
    if ack != ACK {
        return Err("invalid acknowledgement from audio subprocess".into());
    }
    Ok(())
}

fn play(state: &State, receiver: Receiver<Packet>) -> Result<Totals> {
    let frame_size = loop {
        if state.stop.load(Ordering::Acquire) {
            return Ok(Totals::default());
        }
        match state.frame_size.load(Ordering::Acquire) {
            0 => thread::sleep(POLL),
            u64::MAX => {
                return Err("negotiated audio is outside the supported stereo profile".into());
            }
            size => break size as u16,
        }
    };
    println!("[audio] negotiated stereo Opus, 48000 Hz, {frame_size} samples per channel");
    let mut decoder = Decoder::stereo(frame_size.into())?;
    let (mut socket, endpoint) = UnixStream::pair()?;
    socket.set_read_timeout(Some(SINK_START_TIMEOUT))?;
    socket.set_write_timeout(Some(IPC_TIMEOUT))?;
    let mut child = SinkProcess(
        Command::new(std::env::current_exe()?)
            .arg("--audio-worker")
            .stdin(Stdio::from(OwnedFd::from(endpoint)))
            .spawn()?,
    );
    socket.write_all(&frame_size.to_le_bytes())?;
    read_ack(&mut socket).map_err(|error| format!("audio subprocess open failed: {error}"))?;
    socket.set_read_timeout(Some(IPC_TIMEOUT))?;
    state.sink_ready.store(true, Ordering::Release);
    while !state.stop.load(Ordering::Acquire) {
        if let Some(status) = child.0.try_wait()? {
            return Err(format!("audio subprocess exited ({status})").into());
        }
        match receiver.recv_timeout(POLL) {
            Ok(packet) => {
                let data = decoder.packet(&packet.bytes[..packet.len])?;
                // The high bit marks packet loss concealment. PCM replies
                // are bounded to 960 stereo samples plus the frame count.
                let header = data.len() as u16 | if packet.len == 0 { 0x8000 } else { 0 };
                socket.write_all(&header.to_le_bytes())?;
                socket.write_all(&data)?;
            }
            Err(RecvTimeoutError::Timeout) => socket.write_all(&HEARTBEAT.to_le_bytes())?,
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // One outstanding request bounds kernel buffering independently of the
        // channel. A wedged or aborted backend cannot stall the video loop.
        read_ack(&mut socket)
            .map_err(|error| format!("audio subprocess stopped responding: {error}"))?;
    }

    socket.write_all(&STOP.to_le_bytes())?;
    let mut wire = [0; 40];
    socket.read_exact(&mut wire)?;
    child.wait_clean()?;
    let values: [u64; 5] =
        std::array::from_fn(|index| u64::from_le_bytes(wire.as_chunks::<8>().0[index]));
    Ok(Totals {
        decoded: values[0],
        concealed: values[1],
        submitted: values[2],
        sink_drops: values[3],
        invalid: values[4],
    })
}

pub fn sink_process() -> Result<()> {
    // SAFETY: this subprocess alone changes its own core-file limit before
    // calling native audio libraries that can abort after a backend disconnect.
    let limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &limit) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    #[cfg(target_os = "linux")]
    // SAFETY: on Linux the subprocess also disables its own dumpability.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut socket = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let mut header = [0; 2];
    socket.read_exact(&mut header)?;
    let frame_size = u16::from_le_bytes(header) as usize;
    if !matches!(frame_size, 120 | 240 | 480 | 960) {
        return Err("unsupported audio subprocess frame length".into());
    }

    let mut packet = vec![0; 4 + frame_size * 4];
    let mut device = crate::local_audio::output(
        crate::local_audio::Format {
            channels: CHANNELS as u32,
            rate: RATE as u32,
            speaker_mask: 3,
        },
        || Ok(Box::new(Device::open()?)),
    )?;
    socket.write_all(&ACK)?;
    let mut totals = Totals::default();
    let mut pcm = Vec::new();
    while socket.read_exact(&mut header).is_ok() {
        let length = u16::from_le_bytes(header);
        if length == STOP {
            drop(device);
            for value in [
                totals.decoded,
                totals.concealed,
                totals.submitted,
                totals.sink_drops,
                totals.invalid,
            ] {
                socket.write_all(&value.to_le_bytes())?;
            }
            return Ok(());
        }
        device.check()?;
        let mut report = None;
        if length != HEARTBEAT {
            let len = usize::from(length & 0x7fff);
            let bytes = packet
                .get_mut(..len)
                .ok_or("oversized audio subprocess packet")?;
            socket.read_exact(bytes)?;
            let frames = crate::local_audio::unpack_pcm(bytes, frame_size, 2, &mut pcm)?;
            if frames != frame_size as c_int {
                totals.invalid += 1;
            } else {
                if length & 0x8000 != 0 {
                    totals.concealed += 1;
                } else {
                    totals.decoded += 1;
                }
                if device.submit(&pcm[..frame_size * 2])? {
                    totals.submitted += 1;
                    report = device.report();
                    if totals.submitted == 1 {
                        println!(
                            "[audio] first decoded stereo packet queued to {}",
                            device.name()
                        );
                    }
                } else {
                    totals.sink_drops += 1;
                }
            }
        }
        if let Some(r) = report {
            socket.write_all(&[2])?;
            crate::local_audio::write_report(&mut socket, r)?;
        } else {
            socket.write_all(&ACK)?;
        }
    }
    Ok(())
}

pub fn fixture(signal: &AtomicBool) -> Result<()> {
    let mut worker = Worker::start()?;
    println!("Audio fixture: 440 Hz left / 880 Hz right, then reversed");
    ml_audio_format(240);
    let starting = Instant::now();
    while !worker.state.sink_ready.load(Ordering::Acquire) {
        if signal.load(Ordering::Acquire) {
            return Err("audio fixture interrupted".into());
        }
        if starting.elapsed() >= SINK_START_TIMEOUT
            || worker.thread.as_ref().is_some_and(JoinHandle::is_finished)
        {
            return Err("audio fixture could not open the local sink".into());
        }
        thread::sleep(Duration::from_millis(5));
    }
    crate::audio_fixture::generate(signal, |packet| {
        let data = if packet.is_empty() {
            ptr::null()
        } else {
            packet.as_ptr()
        };
        ml_audio_packet(data, packet.len() as c_int);
    })?;
    let totals = worker
        .stop()
        .ok_or("audio fixture could not use the local sink")?;
    if totals.submitted < 700 || totals.concealed != 2 {
        return Err(
            "audio fixture did not submit expected Opus and loss-concealment output".into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_preserves_fifo_order_and_retains_native_loss_marker() {
        let (packets, receiver) = mpsc::sync_channel(PACKETS);
        let state = Arc::new(State::default());
        let ingress = Ingress {
            packets,
            state: Arc::clone(&state),
        };

        ingress.submit(&[1]);
        ingress.submit(&[]);
        for index in 3..=PACKETS + 2 {
            ingress.submit(&[index as u8]);
        }
        assert_eq!(state.overrun.load(Ordering::Relaxed), 2);
        assert_eq!(receiver.try_recv().unwrap().bytes[0], 1);
        assert_eq!(receiver.try_recv().unwrap().len, 0);
        for index in 3..=PACKETS {
            let packet = receiver.try_recv().unwrap();
            assert_eq!(&packet.bytes[..packet.len], &[index as u8]);
        }
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn isolated_opus_decoder_conceals_native_missing_packet() {
        let mut encoder = crate::audio_fixture::ToneEncoder::new().unwrap();
        let mut decoder = Decoder::stereo(240).unwrap();
        let mut input = [0; MAX_PACKET];
        let len = encoder.encode(&[0; 480], &mut input).unwrap();
        let mut output = Vec::new();
        assert_eq!(decoder.decode(&input[..len], &mut output).unwrap(), 240);
        assert_eq!(decoder.decode(&[], &mut output).unwrap(), 240);
        assert_eq!(decoder.decode(&input[..len], &mut output).unwrap(), 240);
    }
}
