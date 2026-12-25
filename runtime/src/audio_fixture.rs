//! The same timed Opus packets and two loss markers exercise both audio paths.
use crate::Result;
use std::{
    ffi::{c_int, c_void},
    ptr::NonNull,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
const RATE: c_int = 48_000;
const CHANNELS: c_int = 2;
const MAX_PACKET: usize = 1275;

unsafe extern "C" {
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

pub(crate) struct ToneEncoder(NonNull<c_void>);

impl ToneEncoder {
    pub(crate) fn new() -> Result<Self> {
        let mut error = 0;
        // SAFETY: known valid OPUS_APPLICATION_AUDIO, rate and channels.
        NonNull::new(unsafe { opus_encoder_create(RATE, CHANNELS, 2049, &mut error) })
            .map(Self)
            .ok_or_else(|| format!("cannot open fixture Opus encoder ({error})").into())
    }

    pub(crate) fn encode(
        &mut self,
        pcm: &[i16; 480],
        data: &mut [u8; MAX_PACKET],
    ) -> Result<usize> {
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

pub(crate) fn generate(signal: &AtomicBool, mut submit: impl FnMut(&[u8])) -> Result<()> {
    let mut encoder = ToneEncoder::new()?;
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
            submit(&[]);
        } else {
            submit(&packet[..size]);
        }
        let deadline = epoch + Duration::from_millis((index as u64 + 1) * 5);
        thread::sleep(deadline.saturating_duration_since(Instant::now()));
    }
    thread::sleep(Duration::from_millis(70));
    Ok(())
}
