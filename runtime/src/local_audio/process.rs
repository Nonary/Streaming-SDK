//! Desktop playback isolates SDL audio in the consumer's worker process.
use super::Result;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

pub(super) struct Sink(Child);

impl Sink {
    pub(super) fn open(ch: u8) -> Result<(Self, ChildStdin, ChildStdout)> {
        let mut sink = Self(
            Command::new(std::env::current_exe()?)
                .args(["--local-audio-worker", &ch.to_string()])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?,
        );
        let input = sink.0.stdin.take().ok_or("sink stdin unavailable")?;
        let output = sink.0.stdout.take().ok_or("sink stdout unavailable")?;
        Ok((sink, input, output))
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}
