// Each COM interface and WASAPI buffer is confined to the capture worker.
#![allow(unsafe_code)]

mod seat;
use super::{CHANNELS, opus::Encoder};
use std::{
    io, ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    },
    thread,
    time::Duration,
};
use vibeshine_sdk::{
    audio::{AudioPacket, AudioProvider, AudioStream},
    lifecycle::CleanupResult,
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Media::Audio::{
            AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
            AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, IMMEndpoint,
            MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
        },
        System::{
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
            },
            Threading::{CreateEventW, WaitForSingleObject},
        },
    },
    core::{Interface, PCWSTR, Result as WinResult},
};

const SAMPLE_RATE: u32 = 48_000;
const FRAME_BYTES: u16 = 4;
const MAX_SAMPLES: usize = 480 * CHANNELS;
const OPEN_TIMEOUT: Duration = Duration::from_secs(2);
const CLEANUP_TIMEOUT: Duration = Duration::from_millis(100);
const WAIT_MS: u32 = 20;

/// Captures the specified active render endpoint by WASAPI endpoint ID.
/// The system's default console render endpoint is used when no ID is supplied.
pub struct WindowsDesktopAudioProvider {
    pub duration_ms: u32,
    pub sink: Option<String>,
}

impl AudioProvider for WindowsDesktopAudioProvider {
    fn open(&self, decision: &mut Decision) -> io::Result<Box<dyn AudioStream>> {
        self.open_with_logger(&Logger::stderr("desktop-audio"), decision)
    }
}

impl WindowsDesktopAudioProvider {
    /// Resolve the default candidate in a fresh diagnostic worker without
    /// opening a capture client or reading any samples.
    #[cfg(test)]
    fn inspect_desktop_endpoint() -> io::Result<bool> {
        let _apartment = Apartment::enter()?;
        // SAFETY: The enumerator and endpoint stay on this initialized worker.
        let devices: IMMDeviceEnumerator = checked("WASAPI device enumeration", unsafe {
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        })?;
        let (_, owner) = seat::select(&devices, None, true)?;
        let owner = owner.ok_or_else(|| io::Error::other("Missing audio session guard"))?;
        owner.check()?;
        Ok(matches!(owner, seat::Owner::Remote { .. }))
    }

    pub fn open_with_logger(
        &self,
        logger: &Logger,
        decision: &mut Decision,
    ) -> io::Result<Box<dyn AudioStream>> {
        self.open_for_desktop(logger, decision, false)
    }

    pub fn open_for_desktop(
        &self,
        logger: &Logger,
        decision: &mut Decision,
        require_session_audio: bool,
    ) -> io::Result<Box<dyn AudioStream>> {
        match WindowsDesktopAudio::start(
            self.duration_ms,
            self.sink.as_deref(),
            logger,
            require_session_audio,
        ) {
            Ok(stream) => {
                *decision = Decision::fulfilled();
                Ok(Box::new(stream))
            }
            Err(error) => {
                let cause = error.to_string();
                *decision = Decision::explained(
                    logger,
                    Warning::new(
                        "Desktop audio unavailable",
                        &cause,
                        "The host can continue without desktop audio and retry capture",
                    )
                    .for_operation("audio.open", FailureAction::FailOperation),
                );
                Err(error)
            }
        }
    }
}

struct WindowsDesktopAudio {
    packets: Receiver<AudioPacket>,
    done: Option<Receiver<io::Result<()>>>,
    cancelled: Arc<AtomicBool>,
    logger: Logger,
}

impl WindowsDesktopAudio {
    fn start(
        duration_ms: u32,
        sink: Option<&str>,
        logger: &Logger,
        isolated: bool,
    ) -> io::Result<Self> {
        let samples = match duration_ms {
            5 => 240 * CHANNELS,
            10 => MAX_SAMPLES,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "unsupported audio packet duration",
                ));
            }
        };
        let sink = sink.map(endpoint_id).transpose()?;
        let (ready_tx, ready) = mpsc::sync_channel(1);
        let (packet_tx, packets) = mpsc::sync_channel(4);
        let (done_tx, done) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let worker_logger = logger.clone();
        thread::Builder::new()
            .name("wasapi-loopback".into())
            .spawn(move || {
                let result = run_capture(
                    sink.as_deref(),
                    isolated,
                    samples,
                    ready_tx,
                    &packet_tx,
                    &worker_cancelled,
                    &worker_logger,
                );
                // Publish the result before closing the packet channel.
                let _ = done_tx.send(result);
            })
            .map_err(|_| io::Error::other("WASAPI capture worker could not start"))?;
        let result = match ready.recv_timeout(OPEN_TIMEOUT) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "WASAPI loopback startup timed out",
            )),
            Err(RecvTimeoutError::Disconnected) => {
                Err(io::Error::other("WASAPI startup worker stopped"))
            }
        };
        if let Err(error) = result {
            cancelled.store(true, Ordering::Release);
            return Err(error);
        }
        Ok(Self {
            packets,
            done: Some(done),
            cancelled,
            logger: logger.clone(),
        })
    }

    fn stop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        let Some(done) = self.done.take() else { return };
        match done.recv_timeout(CLEANUP_TIMEOUT) {
            Ok(_) => {}
            Err(error) => {
                let cause = match error {
                    RecvTimeoutError::Timeout => {
                        "The capture worker did not finish before the cleanup deadline"
                    }
                    RecvTimeoutError::Disconnected => {
                        "The capture worker exited without a cleanup acknowledgement"
                    }
                };
                let _ = self.logger.log_warning(
                    "WASAPI cleanup unconfirmed",
                    cause,
                    "Stream cleanup continues",
                );
            }
        }
    }
}

impl AudioStream for WindowsDesktopAudio {
    fn next_packet(
        &mut self,
        timeout: Duration,
        decision: &mut Decision,
    ) -> io::Result<Option<AudioPacket>> {
        let result = match self.packets.recv_timeout(timeout) {
            Ok(packet) => Ok(Some(packet)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(self
                .done
                .take()
                .and_then(|done| done.try_recv().ok())
                .and_then(Result::err)
                .unwrap_or_else(|| io::Error::other("WASAPI capture worker stopped"))),
        };
        *decision = match &result {
            Ok(_) => Decision::fulfilled(),
            Err(error) => Decision::explained(
                &self.logger,
                Warning::new(
                    "Desktop audio stopped",
                    &error.to_string(),
                    "The host can continue without desktop audio and retry capture",
                )
                .for_operation("audio.capture", FailureAction::FailOperation),
            ),
        };
        result
    }

    fn cleanup(&mut self) -> CleanupResult {
        self.stop();
        Ok(())
    }
}

impl Drop for WindowsDesktopAudio {
    fn drop(&mut self) {
        self.stop();
    }
}

fn endpoint_id(sink: &str) -> io::Result<Vec<u16>> {
    if sink.is_empty() || sink.len() > 4096 || sink.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid WASAPI render endpoint ID",
        ));
    }
    Ok(sink.encode_utf16().chain(Some(0)).collect())
}

fn run_capture(
    sink: Option<&[u16]>,
    isolated: bool,
    samples: usize,
    ready: SyncSender<io::Result<()>>,
    packets: &SyncSender<AudioPacket>,
    cancelled: &AtomicBool,
    logger: &Logger,
) -> io::Result<()> {
    let initialize = || {
        let apartment = Apartment::enter()?;
        let encoder = Encoder::new()?;
        let capture = Loopback::start(sink, logger.clone(), cancelled, isolated)?;
        Ok::<_, io::Error>((apartment, encoder, capture))
    };
    let (_apartment, mut encoder, capture) = match initialize() {
        Ok(resources) => resources,
        Err(error) => {
            let _ = ready.send(Err(error));
            return Ok(());
        }
    };
    if ready.send(Ok(())).is_err() {
        return Ok(());
    }

    let mut pcm = Vec::new();
    let mut frame = [0; MAX_SAMPLES];
    let mut written = 0;
    let mut sequence = 0_u64;
    let mut congested = false;
    let mut discontinuous = false;
    let mut prior_frame_end: Option<u64> = None;
    let mut received_audio = false;
    while !cancelled.load(Ordering::Acquire) {
        capture.wait()?;
        while !cancelled.load(Ordering::Acquire) {
            let Some(buffer) = capture.read(&mut pcm)? else {
                break;
            };
            // Some drivers flag the initial buffer before there is a prior sample.
            if buffer.discontinuity && received_audio {
                if !discontinuous {
                    let _ = logger.log_warning(
                        "Desktop audio capture discontinuity",
                        "The render endpoint reported missing PCM samples",
                        "Some desktop audio will be skipped",
                    );
                }
                let missing_frames = prior_frame_end
                    .zip(buffer.position)
                    .map_or(0, |(expected, actual)| actual.saturating_sub(expected));
                let skipped = (missing_frames.saturating_add((written / CHANNELS) as u64)
                    / (samples / CHANNELS) as u64)
                    .max(1);
                written = 0;
                sequence = sequence.wrapping_add(skipped);
            }
            prior_frame_end = buffer
                .position
                .and_then(|start| start.checked_add((pcm.len() / CHANNELS) as u64));
            discontinuous = buffer.discontinuity;
            received_audio = true;

            let mut remaining = pcm.as_slice();
            while !remaining.is_empty() {
                let count = remaining.len().min(samples - written);
                frame[written..written + count].copy_from_slice(&remaining[..count]);
                written += count;
                remaining = &remaining[count..];
                if written == samples {
                    let packet = AudioPacket {
                        sequence,
                        data: encoder.encode(&frame[..samples])?,
                    };
                    sequence = sequence.wrapping_add(1);
                    written = 0;
                    match packets.try_send(packet) {
                        Ok(()) => congested = false,
                        Err(TrySendError::Full(_)) => {
                            if !congested {
                                let _ = logger.log_warning(
                                    "Desktop audio packets dropped",
                                    "The audio consumer could not keep up",
                                    "Some desktop audio will be skipped",
                                );
                                congested = true;
                            }
                        }
                        Err(TrySendError::Disconnected(_)) => return Ok(()),
                    }
                }
            }
        }
    }
    Ok(())
}

struct Apartment;

impl Apartment {
    fn enter() -> io::Result<Self> {
        checked("COM apartment initialization", unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()
        })?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct Event(HANDLE, Logger);

impl Drop for Event {
    fn drop(&mut self) {
        if let Err(error) = checked("WASAPI capture event close", unsafe { CloseHandle(self.0) }) {
            let _ = self.1.log_warning(
                "WASAPI event cleanup failed",
                &error.to_string(),
                "Stream cleanup continues",
            );
        }
    }
}

struct Loopback {
    owner: Option<seat::Owner>,
    capture: IAudioCaptureClient,
    client: IAudioClient,
    event: Event,
    buffer_frames: u32,
    logger: Logger,
}

struct CaptureBuffer {
    position: Option<u64>,
    discontinuity: bool,
}

impl Loopback {
    fn start(
        sink: Option<&[u16]>,
        logger: Logger,
        cancelled: &AtomicBool,
        isolated: bool,
    ) -> io::Result<Self> {
        // COM API objects and the event handle are created, used and released
        // on this initialized apartment. The requested PCM layout is fixed.
        unsafe {
            let devices: IMMDeviceEnumerator = checked(
                "WASAPI device enumeration",
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL),
            )?;
            let (device, owner) = seat::select(&devices, sink, isolated)?;
            let endpoint: IMMEndpoint = checked("WASAPI endpoint interface query", device.cast())?;
            let flow = checked("WASAPI endpoint direction query", endpoint.GetDataFlow())?;
            if flow != eRender {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the WASAPI endpoint is not a render device",
                ));
            }

            let event = Event(
                checked(
                    "WASAPI capture event creation",
                    CreateEventW(None, false, false, PCWSTR::null()),
                )?,
                logger.clone(),
            );
            let client: IAudioClient = checked(
                "WASAPI audio client activation",
                device.Activate(CLSCTX_ALL, None),
            )?;
            let format = WAVEFORMATEX {
                wFormatTag: 1, // WAVE_FORMAT_PCM
                nChannels: CHANNELS as u16,
                nSamplesPerSec: SAMPLE_RATE,
                nAvgBytesPerSec: SAMPLE_RATE * u32::from(FRAME_BYTES),
                nBlockAlign: FRAME_BYTES,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            checked(
                "WASAPI loopback initialization",
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &format, None),
            )?;
            checked(
                "WASAPI capture event registration",
                client.SetEventHandle(event.0),
            )?;
            let buffer_frames = checked("WASAPI buffer size query", client.GetBufferSize())?;
            let capture = checked("WASAPI capture interface query", client.GetService())?;
            if cancelled.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "WASAPI startup was cancelled",
                ));
            }
            checked("WASAPI loopback start", client.Start())?;
            Ok(Self {
                owner,
                capture,
                client,
                event,
                buffer_frames,
                logger,
            })
        }
    }

    fn wait(&self) -> io::Result<()> {
        match unsafe { WaitForSingleObject(self.event.0, WAIT_MS) } {
            WAIT_OBJECT_0 | WAIT_TIMEOUT => Ok(()),
            _ => Err(io::Error::other("WASAPI capture event wait failed")),
        }
    }

    fn read(&self, pcm: &mut Vec<i16>) -> io::Result<Option<CaptureBuffer>> {
        unsafe {
            let frames = checked("WASAPI packet size query", self.capture.GetNextPacketSize())?;
            if frames == 0 {
                return Ok(None);
            }
            if let Some(owner) = &self.owner {
                owner.check()?;
            }
            let mut data = ptr::null_mut();
            let mut frames = 0;
            let mut flags = 0;
            let mut position = 0;
            checked(
                "WASAPI capture buffer read",
                self.capture.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    Some(&mut position),
                    None,
                ),
            )?;
            if frames == 0 {
                return Ok(None);
            }
            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
            let valid = frames <= self.buffer_frames && (silent || !data.is_null());
            if valid {
                let samples = frames as usize * CHANNELS;
                pcm.clear();
                if silent {
                    pcm.resize(samples, 0);
                } else {
                    // The kernel supplies the buffer for exactly `frames` frames
                    // in the little-endian PCM format passed to Initialize.
                    let bytes = std::slice::from_raw_parts(data, samples * size_of::<i16>());
                    pcm.extend(
                        bytes
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .copied()
                            .map(i16::from_le_bytes),
                    );
                }
            }
            checked(
                "WASAPI capture buffer release",
                self.capture.ReleaseBuffer(frames),
            )?;
            if !valid {
                return Err(io::Error::other(
                    "WASAPI returned an invalid capture buffer",
                ));
            }
            Ok(Some(CaptureBuffer {
                position: (flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 == 0)
                    .then_some(position),
                discontinuity: flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0,
            }))
        }
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        if let Err(error) = checked("WASAPI loopback stop", unsafe { self.client.Stop() }) {
            let _ = self.logger.log_warning(
                "WASAPI cleanup failed",
                &error.to_string(),
                "Stream cleanup continues and the capture interfaces are released",
            );
        }
    }
}

fn checked<T>(operation: &str, result: WinResult<T>) -> io::Result<T> {
    result
        .map_err(|e| io::Error::other(format!("{operation} failed (0x{:08X})", e.code().0 as u32)))
}

#[cfg(test)]
mod tests;
