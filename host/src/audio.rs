//! Audio capture and encoding providers. Stream policy remains host-owned.
use crate::outcome::Decision;
use std::io;
use std::time::Duration;

/// Encoded frame and capture clock position. Sequence advances on dropped frames.
#[derive(Debug)]
pub struct AudioPacket {
    pub sequence: u64,
    pub data: Vec<u8>,
}

/// A stream of raw, independently packetized Opus frames.
pub trait AudioStream: Send + 'static {
    /// Best-effort cleanup, called on the provider worker during retirement.
    fn cleanup(&mut self) -> crate::lifecycle::CleanupResult {
        Ok(())
    }

    /// Returns a packet, or `None` if none arrived before the deadline.
    fn next_packet(
        &mut self,
        timeout: Duration,
        decision: &mut Decision,
    ) -> io::Result<Option<AudioPacket>>;
}

/// Opens a provider-owned audio stream for the requested operation.
pub trait AudioProvider: Send + Sync {
    fn open(&self, decision: &mut Decision) -> io::Result<Box<dyn AudioStream>>;
}

impl<T: AudioStream + ?Sized> AudioStream for Box<T> {
    fn cleanup(&mut self) -> crate::lifecycle::CleanupResult {
        (**self).cleanup()
    }
    fn next_packet(
        &mut self,
        timeout: Duration,
        decision: &mut Decision,
    ) -> io::Result<Option<AudioPacket>> {
        (**self).next_packet(timeout, decision)
    }
}

/// Ordered hooks around encoded packet acquisition. Keep packet duration,
/// codec, sequence and negotiated size intact when transforming the payload.
pub type AudioHooks = crate::hooks::SendHooks<Duration, io::Result<Option<AudioPacket>>>;

pub struct HookedAudio<A> {
    provider: A,
    hooks: AudioHooks,
}

impl AudioHooks {
    pub fn wrap<A: AudioStream>(self, provider: A) -> HookedAudio<A> {
        HookedAudio {
            provider,
            hooks: self,
        }
    }
}

impl<A: AudioStream> AudioStream for HookedAudio<A> {
    fn cleanup(&mut self) -> crate::lifecycle::CleanupResult {
        self.provider.cleanup()
    }

    fn next_packet(
        &mut self,
        timeout: Duration,
        decision: &mut Decision,
    ) -> io::Result<Option<AudioPacket>> {
        self.hooks.run(
            timeout,
            decision,
            |result| result.as_ref().ok().map(Option::is_some),
            |wait, inner| self.provider.next_packet(wait.min(timeout), inner),
        )
    }
}
