//! One queued SDL playback stream, shared by the stereo and multistream workers.
use crate::control::Result;
use sdl3::sys::{audio::*, hints::*, init::*};
use std::{ffi::CStr, mem::size_of_val, ptr, ptr::NonNull};

/// SDL converts from interleaved S16 at the requested rate. The device starts
/// paused and stays so until `resume`, to allow the caller to queue a prefill.
pub(crate) struct Stream(NonNull<SDL_AudioStream>);

impl Stream {
    pub(crate) fn open(channels: i32, rate: i32) -> Result<Self> {
        let spec = SDL_AudioSpec {
            format: SDL_AUDIO_S16,
            channels,
            freq: rate,
        };
        // SAFETY: each worker thread owns one reference to the audio subsystem.
        // SDL copies the specification and no callback is installed.
        unsafe {
            if !SDL_InitSubSystem(SDL_INIT_AUDIO) {
                return Err(sdl3::get_error().to_string().into());
            }
            // The specification no longer carries a buffer size. SDL would
            // otherwise choose a longer one, 1024 frames at 48 kHz.
            SDL_SetHint(SDL_HINT_AUDIO_DEVICE_SAMPLE_FRAMES, c"512".as_ptr());
            let stream = SDL_OpenAudioDeviceStream(
                SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK,
                &spec,
                None,
                ptr::null_mut(),
            );
            NonNull::new(stream).map(Self).ok_or_else(|| {
                let error = sdl3::get_error().to_string();
                SDL_QuitSubSystem(SDL_INIT_AUDIO);
                error.into()
            })
        }
    }

    pub(crate) fn driver(&self) -> String {
        // SAFETY: the subsystem is live, so SDL returns its static driver name.
        let name = unsafe { SDL_GetCurrentAudioDriver() };
        if name.is_null() {
            return "unknown".into();
        }
        unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned()
    }

    /// Bytes in the caller's format that the device has not taken yet.
    pub(crate) fn queued(&self) -> Result<u64> {
        // SAFETY: this worker owns the live stream.
        u64::try_from(unsafe { SDL_GetAudioStreamQueued(self.0.as_ptr()) })
            .map_err(|_| sdl3::get_error().to_string().into())
    }

    pub(crate) fn put(&mut self, pcm: &[i16]) -> Result<()> {
        let len = i32::try_from(size_of_val(pcm))?;
        // SAFETY: SDL copies len bytes from the slice before returning.
        if !unsafe { SDL_PutAudioStreamData(self.0.as_ptr(), pcm.as_ptr().cast(), len) } {
            return Err(sdl3::get_error().to_string().into());
        }
        Ok(())
    }

    pub(crate) fn resume(&mut self) -> Result<()> {
        // SAFETY: this worker owns the live stream.
        if !unsafe { SDL_ResumeAudioStreamDevice(self.0.as_ptr()) } {
            return Err(sdl3::get_error().to_string().into());
        }
        Ok(())
    }

    pub(crate) fn clear(&mut self) {
        // SAFETY: this worker owns the live stream.
        unsafe { SDL_ClearAudioStream(self.0.as_ptr()) };
    }

    /// False once SDL has closed the device underneath the stream. A lost
    /// default device instead stays bound until SDL moves it to the next one.
    #[cfg(legacy_stereo)]
    pub(crate) fn bound(&self) -> bool {
        // SAFETY: this worker owns the live stream.
        unsafe { SDL_GetAudioStreamDevice(self.0.as_ptr()).0 != 0 }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: closes the device opened with the stream, then releases the
        // subsystem reference acquired in open.
        unsafe {
            SDL_DestroyAudioStream(self.0.as_ptr());
            SDL_QuitSubSystem(SDL_INIT_AUDIO);
        }
    }
}
