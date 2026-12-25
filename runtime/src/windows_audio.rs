//! Legacy `--audio` worker is Linux-specific. The Windows launcher uses the
//! portable Opus/SDL worker in `local_audio` via `--channels`.
use crate::control::Result;
use std::{
    ffi::{c_char, c_int},
    sync::atomic::AtomicBool,
};
pub struct Worker;
impl Worker {
    pub fn start() -> Result<Self> {
        Err("Windows client audio is not supported; use host playback".into())
    }
    pub fn stop(&mut self) {}
}
pub fn sink_process() -> Result<()> {
    Err("Windows audio worker unavailable".into())
}
pub fn fixture(_: &AtomicBool) -> Result<()> {
    Err("Windows audio fixture unavailable".into())
}
#[unsafe(no_mangle)]
extern "C" fn ml_audio_format(_: c_int) {}
#[unsafe(no_mangle)]
extern "C" fn ml_audio_packet(_: *const c_char, _: c_int) {}
