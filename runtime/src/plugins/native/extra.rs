//! Optional size-checked provider_extensions.h tails.
use super::*;
mod pipe;
use crate::desktop::provider::{FocusedEvent, InputReport, Viewport};
use crate::local_audio::Format;
pub(crate) use pipe::transfer;

use streaming_plugins::native::extra::LegacyEffect;
pub(crate) use streaming_plugins::native::extra::{DataView, Details, LocalFeedback, Surface};

fn data_view(data: &[u8], encoding: &CStr, format: Format, frame_bytes: usize) -> DataView {
    DataView {
        size: size_of::<DataView>() as u32,
        encoding: encoding.as_ptr(),
        channels: format.channels,
        rate: format.rate,
        speaker_mask: format.speaker_mask,
        frame_bytes,
        data: data.as_ptr(),
        bytes: data.len(),
        record_bytes: data.len() as u64,
        offset: 0,
        event: 0,
        descriptor: ptr::null(),
        descriptor_bytes: 0,
    }
}

#[derive(Default)]
pub(crate) struct Effect {
    pub kind: u32,
    pub sequence: u32,
    pub low: u16,
    pub high: u16,
    pub duration_ms: u16,
    pub data: Vec<u8>,
    pub waveform: Option<(Format, usize, &'static CStr)>,
}
impl Effect {
    pub fn new(kind: u32) -> Self {
        Self {
            kind,
            ..Default::default()
        }
    }
}
impl Instance<Desktop> {
    /// It asked for no input of its own, only to see what goes by.
    pub fn watches(&self) -> bool {
        self.module().claims.is_empty()
    }
    /// The part of the ID it shares with its drawing half.
    pub fn name(&self) -> &str {
        self.id()
            .strip_prefix("core.desktop-input")
            .unwrap_or(self.id())
    }
    pub fn extended(&self) -> bool {
        self.module().extensions.extra.map.is_some()
    }
    pub fn map(&mut self, event: &FocusedEvent, out: &mut [InputReport]) -> i32 {
        let f = self.module().extensions.extra.map.unwrap();
        unsafe {
            f(
                self.raw().as_ptr(),
                ptr::from_ref(event).cast(),
                out.as_mut_ptr().cast(),
                out.len() as u32,
            )
        }
    }
}
impl Instance<VideoFilter> {
    pub fn viewport(&mut self) -> Result<Option<Viewport>> {
        let Some(f) = self.module().extensions.extra.layer.viewport else {
            return Ok(None);
        };
        let mut v = Viewport::default();
        unsafe { f(self.raw().as_ptr(), ptr::from_mut(&mut v).cast()) }
        if !v.valid() {
            return Err("invalid filter viewport".into());
        }
        Ok(Some(v))
    }
    pub fn can_redraw(&self) -> bool {
        self.module().extensions.extra.layer.redraw.is_some()
    }
    pub fn moves_picture(&self) -> bool {
        self.module().extensions.extra.layer.viewport.is_some()
    }
    pub fn redraw(&mut self, now: u64) -> Result<bool> {
        let Some(f) = self.module().extensions.extra.layer.redraw else {
            return Ok(false);
        };
        match unsafe { f(self.raw().as_ptr(), now) } {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err("invalid redraw request".into()),
        }
    }
    pub fn schedule(
        &mut self,
        meta: &FrameMeta,
        interval: u32,
        offsets: &mut [u32],
    ) -> Result<usize> {
        let Some(f) = self.module().extensions.extra.layer.schedule else {
            return Ok(0);
        };
        let n = unsafe {
            f(
                self.raw().as_ptr(),
                meta,
                interval,
                offsets.as_mut_ptr(),
                offsets.len() as u32,
            )
        };
        validate_schedule(offsets, n, interval)
    }
    pub fn generate(
        &mut self,
        data: &mut [u8],
        meta: &FrameMeta,
        now: u64,
        index: u32,
    ) -> Result<bool> {
        let Some(f) = self.module().extensions.extra.layer.extra else {
            return Ok(false);
        };
        match unsafe {
            f(
                self.raw().as_ptr(),
                data.as_mut_ptr(),
                data.len(),
                meta,
                now,
                index,
            )
        } {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err("invalid frame proposal".into()),
        }
    }
    pub fn submitted(&mut self, generated: bool, accepted: bool) {
        if let Some(f) = self.module().extensions.extra.layer.submitted {
            unsafe { f(self.raw().as_ptr(), generated.into(), accepted.into()) }
        }
    }
}
impl<Role> Instance<Role> {
    pub fn local_feedback(&mut self) -> Option<LocalFeedback> {
        let f = self.module().extensions.local_feedback?;
        let mut pulse = LocalFeedback::default();
        (unsafe {
            f(
                self.raw().as_ptr(),
                crate::local_audio::shared_clock(),
                &mut pulse,
            )
        } == 1
            && (1..=250).contains(&pulse.duration_ms))
        .then_some(pulse)
    }
}
impl Instance<Audio> {
    pub fn audio(&mut self, pcm: &[i16], format: Format) -> Result<bool> {
        let channels = format.channels as usize;
        if channels == 0 || format.rate == 0 || !pcm.len().is_multiple_of(channels) {
            return Err("invalid audio buffer dimensions".into());
        }
        let context = self.raw().as_ptr();
        let code = if let Some(submit) = self.module().extensions.extra.submit {
            // SAFETY: all initialized i16 samples can be borrowed as native-endian bytes.
            let bytes =
                unsafe { std::slice::from_raw_parts(pcm.as_ptr().cast::<u8>(), size_of_val(pcm)) };
            let encoding = if cfg!(target_endian = "little") {
                c"pcm_s16le"
            } else {
                c"pcm_s16be"
            };
            let stride = channels
                .checked_mul(size_of::<i16>())
                .ok_or("audio stride overflow")?;
            let view = data_view(bytes, encoding, format, stride);
            unsafe { submit(context, &view) }
        } else {
            let frames = u32::try_from(pcm.len() / channels)?;
            unsafe { self.module().api.audio.unwrap()(context, pcm.as_ptr(), frames) }
        };
        if code == 1 {
            return Ok(false);
        }
        self.check(code)?;
        Ok(true)
    }

    pub fn reports(&self) -> bool {
        self.module().extensions.extra.audio.is_some()
            || self.module().extensions.local_feedback.is_some()
    }
    pub fn clock(&mut self) -> Option<hooks::Clock> {
        let f = self.module().extensions.extra.audio?;
        let mut clock = hooks::Clock::default();
        let now = crate::local_audio::shared_clock();
        (unsafe { f(self.raw().as_ptr(), now, &mut clock) } == 1
            && clock.rate != 0
            && (1..=now).contains(&clock.time_us))
        .then_some(clock)
    }
}
#[cfg(sdl_controllers)]
impl Instance<Controllers> {
    pub fn surface(&mut self) -> Result<Option<Surface>> {
        let Some(f) = self.module().extensions.extra.pad.surface else {
            return Ok(None);
        };
        let mut s = Surface::default();
        match unsafe { f(self.raw().as_ptr(), 1, &mut s) } {
            0 => Ok(None),
            1 if s.fingers < 4 && s.contact.iter().flatten().all(|v| (0.0..=1.0).contains(v)) => {
                Ok(Some(s))
            }
            _ => Err("invalid secondary surface".into()),
        }
    }
    pub fn attached(&mut self, index: u8) -> Result<bool> {
        let Some(f) = self.module().extensions.extra.pad.attached else {
            return Ok(false);
        };
        match unsafe { f(self.raw().as_ptr(), index) } {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err("invalid controller attachment".into()),
        }
    }
    pub fn has_indexed_battery(&self) -> bool {
        self.module().extensions.extra.pad.battery_at.is_some()
    }
    pub fn battery_at(&mut self, index: u8) -> Result<Option<(u8, u8)>> {
        let Some(f) = self.module().extensions.extra.pad.battery_at else {
            return Ok(None);
        };
        let (mut state, mut percent) = (255, 254);
        match unsafe { f(self.raw().as_ptr(), index, &mut state, &mut percent) } {
            0 => Ok(None),
            1 if state <= 5 && (percent <= 100 || percent == 255) => Ok(Some((state, percent))),
            _ => Err("invalid indexed battery".into()),
        }
    }
    pub fn attributes(&mut self, index: u8, out: &mut [u8]) -> Result<()> {
        let f = self
            .module()
            .extensions
            .extra
            .pad
            .attributes
            .ok_or("missing device attributes")?;
        if unsafe {
            f(
                self.raw().as_ptr(),
                index,
                out.as_mut_ptr(),
                out.len() as u32,
            )
        } != out.len() as i32
        {
            return Err("invalid device attribute length".into());
        }
        Ok(())
    }
    pub fn details(&mut self) -> Result<Option<Details>> {
        let Some(f) = self.module().extensions.extra.pad.details else {
            return Ok(None);
        };
        let mut d = Details::default();
        match unsafe { f(self.raw().as_ptr(), &mut d) } {
            0 => Ok(None),
            1 if d.fingers < 4
                && d.motion < 4
                && d.contact.iter().flatten().all(|v| (0.0..=1.0).contains(v))
                && d.sensor.iter().flatten().all(|v| v.is_finite()) =>
            {
                Ok(Some(d))
            }
            _ => Err("invalid primary controller details".into()),
        }
    }
    pub fn feedback(&mut self, e: &Effect) {
        let extra = &self.module().extensions.extra;
        if matches!(e.kind, 3 | 4)
            && let Some(f) = extra.payload
        {
            let (format, stride, encoding) =
                e.waveform
                    .unwrap_or((Format::default(), 0, c"application/octet-stream"));
            let view = data_view(&e.data, encoding, format, stride);
            unsafe { f(self.raw().as_ptr(), e.kind, e.sequence, &view) }
        } else if let Some(f) = extra.pad.feedback {
            let mut legacy = LegacyEffect {
                kind: e.kind,
                sequence: e.sequence,
                low: e.low,
                high: e.high,
                duration_ms: e.duration_ms,
                bytes: 0,
                data: [0; 960],
            };
            // Refuse an unrepresentable legacy report rather than truncating it.
            let Some(out) = legacy.data.get_mut(..e.data.len()) else {
                return;
            };
            out.copy_from_slice(&e.data);
            legacy.bytes = e.data.len() as u16;
            unsafe { f(self.raw().as_ptr(), &legacy) }
        }
    }
}

fn validate_schedule(offsets: &[u32], count: i32, interval: u32) -> Result<usize> {
    let list = offsets
        .get(..count as usize)
        .ok_or("invalid number of frame proposals")?;
    if list.iter().any(|&t| t == 0 || t >= interval) || list.windows(2).any(|w| w[0] >= w[1]) {
        return Err("invalid frame proposal timing".into());
    }
    Ok(list.len())
}

#[test]
fn proposals_must_fit_the_offered_interval_and_buffer() {
    assert_eq!(validate_schedule(&[0; 4], 0, 100).unwrap(), 0);
    assert_eq!(validate_schedule(&[7, 23, 85, 0], 3, 100).unwrap(), 3);
    for offsets in [[0, 50], [50, 50], [95, 45], [1, 100], [1, 101]] {
        assert!(validate_schedule(&offsets, 2, 100).is_err());
    }
    assert!(validate_schedule(&[1, 2], 3, 100).is_err());
    assert!(validate_schedule(&[1, 2], -1, 100).is_err());
}
