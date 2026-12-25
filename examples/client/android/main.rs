//! Native entry point for SDLActivity. No command shell or child process.
#![cfg(target_os = "android")]

use std::{
    ffi::{c_char, c_int},
    sync::{Arc, atomic::AtomicBool},
};
use streaming_client::{Application, FixtureOptions, Result};

fn play() -> Result<()> {
    let mut client = Application::new("Standalone Player", "standalone-client")
        .version(env!("CARGO_PKG_VERSION"))
        .initialize_android(None)?;
    let stop = Arc::new(AtomicBool::new(false));
    client.play_fixture_bytes(
        include_bytes!("../../../runtime/assets/sweep-720p.h264au"),
        FixtureOptions::default(),
        &stop,
    )
}

/// SDLActivity invokes this function on its SDL main thread.
#[unsafe(no_mangle)]
pub extern "C" fn SDL_main(_argc: c_int, _argv: *mut *mut c_char) -> c_int {
    match play() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("Playback failed. {error}");
            1
        }
    }
}
