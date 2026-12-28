//! An Android activity cannot respawn its executable as an audio process.
//! Keep the bounded worker protocol, but run the sink on a dedicated thread.
use super::Result;
use std::{net::Shutdown, os::unix::net::UnixStream, thread, time::Duration};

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
                if let Err(error) = super::serve(ch, true, worker, reply) {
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
