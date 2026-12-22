use super::{CaptureProvider, ProviderResult};
use crate::{
    encoder::{ColorInfo, ColorRange, ColorSpace, CpuFrame, CpuPlane, EncoderFrame, PixelFormat},
    outcome::Decision,
};

/// An opaque black frame source for input-only streams. Does not request
/// desktop capture, a display, or an audio capability. The host controls pacing.
pub struct BlackFrames {
    width: u32,
    height: u32,
    sequence: u64,
    clock_ns: fn() -> u64,
}

impl BlackFrames {
    /// Use dimensions from a verified media plan.
    ///
    /// # Panics
    /// Panics for zero dimensions or more than 8192 x 8192 pixels.
    pub fn new(width: u32, height: u32, clock_ns: fn() -> u64) -> Self {
        assert!((1..=8192 * 8192).contains(&(u64::from(width) * u64::from(height))));
        Self {
            width,
            height,
            sequence: 0,
            clock_ns,
        }
    }

    fn next_picture(&mut self) -> EncoderFrame {
        self.sequence += 1;
        let pixel_count = self.width as usize * self.height as usize;
        let bytes = [0, 0, 0, 255].repeat(pixel_count);
        EncoderFrame::Cpu(CpuFrame {
            width: self.width,
            height: self.height,
            format: PixelFormat::Rgba8,
            color: Some(ColorInfo {
                space: ColorSpace::Srgb,
                range: ColorRange::Full,
                hdr: None,
            }),
            sequence: self.sequence,
            // Packetization and client clock probes use this same host clock.
            // A stream-relative timestamp would report the host's uptime.
            timestamp_ns: (self.clock_ns)(),
            bytes,
            planes: vec![CpuPlane {
                offset: 0,
                stride: self.width as usize * 4,
            }],
        })
    }
}

impl CaptureProvider for BlackFrames {
    type Frame = EncoderFrame;
    fn capture(&mut self, decision: &mut Decision) -> ProviderResult<Option<Self::Frame>> {
        decision.fulfill(Ok(Some(self.next_picture())))
    }
}
