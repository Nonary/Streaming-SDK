//! Stereo Opus worker and bounded handoff from the native audio callbacks.
use crate::control::Result;
use sdl2::sys as sdl;
use std::{
    env,
    ffi::{CStr, c_int, c_void},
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
    ptr::{self, NonNull},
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
const MAX_FRAME: usize = 960;
const PACKETS: usize = 8;
const MAX_SINK_BYTES: u32 = 48_000 * 2 * 2 * 60 / 1000;
const PREFILL_BYTES: u32 = 48_000 * 2 * 2 * 20 / 1000;
const POLL: Duration = Duration::from_millis(20);
const IPC_TIMEOUT: Duration = Duration::from_millis(500);
const SINK_START_TIMEOUT: Duration = Duration::from_secs(2);
const HEARTBEAT: u16 = u16::MAX;
const STOP: u16 = u16::MAX - 1;
const ACK: [u8; 1] = [1];

unsafe extern "C" {
    fn opus_decoder_create(rate: c_int, channels: c_int, error: *mut c_int) -> *mut c_void;
    fn opus_decoder_destroy(decoder: *mut c_void);
    fn opus_decode(
        decoder: *mut c_void,
        data: *const u8,
        len: c_int,
        pcm: *mut i16,
        frame_size: c_int,
        decode_fec: c_int,
    ) -> c_int;
    fn opus_encoder_create(
        rate: c_int,
        channels: c_int,
        application: c_int,
        error: *mut c_int,
    ) -> *mut c_void;
    fn opus_encoder_destroy(encoder: *mut c_void);
    fn opus_encode(
        encoder: *mut c_void,
        pcm: *const i16,
        frame_size: c_int,
        packet: *mut u8,
        max_bytes: c_int,
    ) -> c_int;
}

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
crate::plugins::builtin!(Worker, "stereo-worker", "Stereo audio worker", "audio-output/1");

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

struct Decoder(NonNull<c_void>);

impl Decoder {
    fn new() -> Result<Self> {
        let mut error = 0;
        // SAFETY: rate/channels are supported Opus values and error is writable.
        NonNull::new(unsafe { opus_decoder_create(RATE, CHANNELS, &mut error) })
            .map(Self)
            .ok_or_else(|| format!("cannot open stereo Opus decoder ({error})").into())
    }

    fn decode(
        &mut self,
        packet: &Packet,
        frame_size: usize,
        pcm: &mut [i16; MAX_FRAME * 2],
    ) -> c_int {
        let input = if packet.len == 0 {
            ptr::null()
        } else {
            packet.bytes.as_ptr()
        };
        // SAFETY: input has packet.len bytes when non-null. The fixed PCM array
        // holds the largest admitted frame size times two channels.
        unsafe {
            opus_decode(
                self.0.as_ptr(),
                input,
                packet.len as c_int,
                pcm.as_mut_ptr(),
                frame_size as c_int,
                0,
            )
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: the decoder is owned and used solely by this audio thread.
        unsafe { opus_decoder_destroy(self.0.as_ptr()) };
    }
}

struct AudioSubsystem;

impl Drop for AudioSubsystem {
    fn drop(&mut self) {
        // SAFETY: corresponding initialization succeeded on this audio thread.
        unsafe { sdl::SDL_QuitSubSystem(sdl::SDL_INIT_AUDIO) };
    }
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
    id: u32,
    running: bool,
    pulse: Option<PulseSocket>,
    _subsystem: AudioSubsystem,
}

impl Device {
    fn open() -> Result<Self> {
        // SAFETY: one audio worker per process initializes and owns this SDL
        // subsystem; in a stream it is joined before the main SDL owner exits.
        if unsafe { sdl::SDL_InitSubSystem(sdl::SDL_INIT_AUDIO) } != 0 {
            return Err(sdl2::get_error().into());
        }
        let subsystem = AudioSubsystem;
        let name = std::ffi::CString::new(crate::application().name)?;
        let stream = std::ffi::CString::new(format!("{} Stereo", crate::application().name))?;
        // SAFETY: live C strings and queue-mode audio specification;
        // SDL copies the desired spec and defaults to the normal local device.
        let id = unsafe {
            sdl::SDL_SetHint(
                c"SDL_AUDIO_DEVICE_APP_NAME".as_ptr(),
                name.as_ptr(),
            );
            sdl::SDL_SetHint(
                c"SDL_AUDIO_DEVICE_STREAM_NAME".as_ptr(),
                stream.as_ptr(),
            );
            let spec = sdl::SDL_AudioSpec {
                freq: RATE,
                format: sdl::AUDIO_S16SYS as u16,
                channels: CHANNELS as u8,
                silence: 0,
                samples: 512,
                padding: 0,
                size: 0,
                callback: None,
                userdata: ptr::null_mut(),
            };
            sdl::SDL_OpenAudioDevice(ptr::null(), 0, &spec, ptr::null_mut(), 0)
        };
        if id == 0 {
            return Err(sdl2::get_error().into());
        }
        // SAFETY: SDL owns the static driver string for the lifetime of the subsystem.
        let driver = unsafe { CStr::from_ptr(sdl::SDL_GetCurrentAudioDriver()) }.to_string_lossy();
        println!("[audio] SDL default sink opened ({driver}, 48000 Hz stereo S16)");
        Ok(Self {
            id,
            running: false,
            pulse: PulseSocket::open(&driver),
            _subsystem: subsystem,
        })
    }
}

impl crate::local_audio::Output for Device {
    fn clear(&mut self) {
        // SAFETY: the audio worker owns the open SDL device.
        unsafe { sdl::SDL_ClearQueuedAudio(self.id) };
    }

    fn check(&mut self) -> Result<()> {
        if let Some(pulse) = self.pulse.as_mut() {
            pulse.check()?;
        }
        // SAFETY: device is open and owned by this worker.
        if unsafe { sdl::SDL_GetAudioDeviceStatus(self.id) }
            == sdl::SDL_AudioStatus::SDL_AUDIO_STOPPED
        {
            return Err("SDL audio device stopped".into());
        }
        Ok(())
    }

    fn submit(&mut self, samples: &[i16]) -> Result<bool> {
        let len = size_of_val(samples) as u32;
        // SAFETY: SDL copies the bounded PCM from the slice before returning.
        unsafe {
            let queued = sdl::SDL_GetQueuedAudioSize(self.id);
            if queued.saturating_add(len) > MAX_SINK_BYTES {
                return Ok(false);
            }
            if sdl::SDL_QueueAudio(self.id, samples.as_ptr().cast(), len) != 0 {
                return Err(sdl2::get_error().into());
            }
            if !self.running && queued + len >= PREFILL_BYTES {
                sdl::SDL_PauseAudioDevice(self.id, 0);
                self.running = true;
            }
        }
        Ok(true)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: the audio worker is the unique owner of this device.
        unsafe {
            sdl::SDL_ClearQueuedAudio(self.id);
            sdl::SDL_CloseAudioDevice(self.id);
        }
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
                socket.write_all(&(packet.len as u16).to_le_bytes())?;
                socket.write_all(&packet.bytes[..packet.len])?;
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

    let mut device = crate::local_audio::output(crate::local_audio::Format {
        channels: CHANNELS as u32, rate: RATE as u32, speaker_mask: 3,
    }, || Ok(Box::new(Device::open()?)))?;
    let mut decoder = Decoder::new()?;
    socket.write_all(&ACK)?;
    let mut totals = Totals::default();
    let mut pcm = [0; MAX_FRAME * 2];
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
            let len = usize::from(length);
            if len > MAX_PACKET {
                return Err("oversized audio subprocess packet".into());
            }
            let mut packet = Packet {
                bytes: [0; MAX_PACKET],
                len,
            };
            socket.read_exact(&mut packet.bytes[..len])?;
            let frames = decoder.decode(&packet, frame_size, &mut pcm);
            if frames != frame_size as c_int {
                totals.invalid += 1;
            } else {
                if packet.len == 0 {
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

struct ToneEncoder(NonNull<c_void>);

impl ToneEncoder {
    fn new() -> Result<Self> {
        let mut error = 0;
        // SAFETY: known valid OPUS_APPLICATION_AUDIO, rate and channels.
        NonNull::new(unsafe { opus_encoder_create(RATE, CHANNELS, 2049, &mut error) })
            .map(Self)
            .ok_or_else(|| format!("cannot open fixture Opus encoder ({error})").into())
    }

    fn encode(&mut self, pcm: &[i16; 480], data: &mut [u8; MAX_PACKET]) -> Result<usize> {
        // SAFETY: pcm has exactly 240 stereo frames and the packet buffer is writable.
        let bytes = unsafe {
            opus_encode(
                self.0.as_ptr(),
                pcm.as_ptr(),
                240,
                data.as_mut_ptr(),
                MAX_PACKET as c_int,
            )
        };
        if bytes <= 0 {
            return Err(format!("fixture Opus encode failed ({bytes})").into());
        }
        Ok(bytes as usize)
    }
}

impl Drop for ToneEncoder {
    fn drop(&mut self) {
        // SAFETY: the fixture is the unique owner and encoder is valid.
        unsafe { opus_encoder_destroy(self.0.as_ptr()) };
    }
}

pub fn fixture(signal: &AtomicBool) -> Result<()> {
    let mut encoder = ToneEncoder::new()?;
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
    let epoch = Instant::now();
    let mut pcm = [0; 480];
    let mut packet = [0; MAX_PACKET];
    for index in 0..800 {
        if signal.load(Ordering::Acquire) {
            return Err("audio fixture interrupted".into());
        }
        for (offset, stereo) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let time = (index * 240 + offset) as f32 / RATE as f32;
            let tones = if index < 400 {
                [440.0, 880.0]
            } else {
                [880.0, 440.0]
            };
            for (sample, hz) in stereo.iter_mut().zip(tones) {
                *sample = ((std::f32::consts::TAU * hz * time).sin() * 9000.0) as i16;
            }
        }
        let size = encoder.encode(&pcm, &mut packet)?;
        if index == 200 || index == 600 {
            ml_audio_packet(ptr::null(), 0);
        } else {
            ml_audio_packet(packet.as_ptr(), size as c_int);
        }
        let deadline = epoch + Duration::from_millis((index as u64 + 1) * 5);
        thread::sleep(deadline.saturating_duration_since(Instant::now()));
    }
    thread::sleep(Duration::from_millis(70));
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
        let mut encoder = ToneEncoder::new().unwrap();
        let mut decoder = Decoder::new().unwrap();
        let mut input = [0; MAX_PACKET];
        let len = encoder.encode(&[0; 480], &mut input).unwrap();
        let mut output = [0; MAX_FRAME * 2];
        let packet = Packet::new(&input[..len]);
        assert_eq!(decoder.decode(&packet, 240, &mut output), 240);
        assert_eq!(decoder.decode(&Packet::new(&[]), 240, &mut output), 240);
        assert_eq!(decoder.decode(&packet, 240, &mut output), 240);
    }
}
