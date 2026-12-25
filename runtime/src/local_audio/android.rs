//! An Android activity cannot respawn its executable as an audio process.
//! Keep the bounded worker protocol, but run the sink on a dedicated thread.
use super::{Format, Output, Result};
use sdl2::sys as sdl;
use std::{net::Shutdown, os::unix::net::UnixStream, ptr, thread, time::Duration};

pub(super) struct Sink {
    cancel: UnixStream,
    thread: Option<thread::JoinHandle<()>>,
}

impl Sink {
    pub(super) fn open(ch: u8) -> Result<(Self, UnixStream, UnixStream)> {
        let (reader, worker) = UnixStream::pair()?;
        let writer = reader.try_clone()?;
        let cancel = reader.try_clone()?;
        let reply = worker.try_clone()?;
        let thread = thread::Builder::new()
            .name("audio-sink".into())
            .spawn(move || {
                if let Err(error) = super::serve(ch, worker, reply) {
                    crate::incident::warn(
                        "audio.sink",
                        "Local audio worker failed",
                        error,
                        "Local audio output stopped",
                    );
                }
            })?;
        Ok((
            Self {
                cancel,
                thread: Some(thread),
            },
            writer,
            reader,
        ))
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        let _ = self.cancel.shutdown(Shutdown::Both);
        if let Some(handle) = self.thread.take() {
            // Never let a stuck third-party sink stall the application's teardown.
            let deadline = std::time::Instant::now() + Duration::from_millis(250);
            while !handle.is_finished() && std::time::Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

// The video thread owns the process-wide sdl2::Sdl context. Only acquire a
// refcount on the audio subsystem here, never initialize or quit all of SDL.
struct Queue {
    device: sdl::SDL_AudioDeviceID,
    bytes_per_sec: u64,
    running: bool,
}

pub(crate) fn sdl_output(format: Format) -> Result<Box<dyn Output>> {
    // Even its dummy driver invokes Android's Java audio-thread callback.
    if !crate::android::has_jvm() {
        return Err("Android SDL audio requires an SDLActivity".into());
    }
    let spec = sdl::SDL_AudioSpec {
        freq: format.rate.try_into()?,
        format: sdl::AUDIO_S16SYS as u16,
        channels: format.channels.try_into()?,
        silence: 0,
        samples: 512,
        padding: 0,
        size: 0,
        callback: None,
        userdata: ptr::null_mut(),
    };
    if spec.freq <= 0 || spec.channels == 0 {
        return Err("invalid SDL audio output format".into());
    }
    // SAFETY: the queue is opened and exclusively owned on this sink thread.
    // No callbacks or borrowed buffers survive the SDL calls.
    let device = unsafe {
        if sdl::SDL_InitSubSystem(sdl::SDL_INIT_AUDIO) != 0 {
            return Err(sdl2::get_error().into());
        }
        let id = sdl::SDL_OpenAudioDevice(ptr::null(), 0, &spec, ptr::null_mut(), 0);
        if id == 0 {
            let error = sdl2::get_error();
            sdl::SDL_QuitSubSystem(sdl::SDL_INIT_AUDIO);
            return Err(error.into());
        }
        id
    };
    eprintln!(
        "[audio] SDL output opened: channels={} rate={}",
        spec.channels, spec.freq
    );
    Ok(Box::new(Queue {
        device,
        bytes_per_sec: u64::from(format.rate) * u64::from(format.channels) * 2,
        running: false,
    }))
}

impl Output for Queue {
    fn clear(&mut self) {
        // SAFETY: only the owner thread can access the open device.
        unsafe { sdl::SDL_ClearQueuedAudio(self.device) };
    }

    fn submit(&mut self, pcm: &[i16]) -> Result<bool> {
        let len = u32::try_from(size_of_val(pcm))?;
        // SAFETY: the device uses queue mode. SDL copies all len bytes
        // synchronously and this worker retains ownership of the device.
        unsafe {
            let queued = u64::from(sdl::SDL_GetQueuedAudioSize(self.device));
            if queued != 0 && queued + u64::from(len) > self.bytes_per_sec * 60 / 1000 {
                return Ok(false);
            }
            if sdl::SDL_QueueAudio(self.device, pcm.as_ptr().cast(), len) != 0 {
                return Err(sdl2::get_error().into());
            }
            if !self.running && queued + u64::from(len) >= self.bytes_per_sec * 20 / 1000 {
                sdl::SDL_PauseAudioDevice(self.device, 0);
                self.running = true;
            }
        }
        Ok(true)
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        // SAFETY: close exactly the worker's device and release its audio ref.
        unsafe {
            sdl::SDL_CloseAudioDevice(self.device);
            sdl::SDL_QuitSubSystem(sdl::SDL_INIT_AUDIO);
        }
    }
}
