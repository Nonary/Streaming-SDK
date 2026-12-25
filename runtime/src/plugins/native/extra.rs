//! Optional size-checked provider_extensions.h tails.
use super::*;
mod pipe;
use crate::desktop::provider::{FocusedEvent, InputReport, Viewport};
use crate::local_audio::Format;
pub(crate) use pipe::transfer;

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(crate) struct LocalFeedback {
    pub low: u16,
    pub high: u16,
    pub duration_ms: u16,
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(crate) struct Details {
    pub device: u32,
    pub buttons: u32,
    pub capabilities: u16,
    pub fingers: u8,
    pub motion: u8,
    pub contact: [[f32; 3]; 2],
    pub sensor: [[f32; 3]; 2],
}
#[repr(C)]
pub(super) struct DataView {
    pub(super) size: u32,
    pub(super) encoding: *const c_char,
    pub(super) channels: u32,
    pub(super) rate: u32,
    pub(super) speaker_mask: u64,
    pub(super) frame_bytes: usize,
    pub(super) data: *const u8,
    pub(super) bytes: usize,
    pub(super) record_bytes: u64,
    pub(super) offset: u64,
    pub(super) event: u32,
    pub(super) descriptor: *const u8,
    pub(super) descriptor_bytes: usize,
}
impl DataView {
    fn new(data: &[u8], encoding: &CStr, format: Format, frame_bytes: usize) -> Self {
        Self {
            size: size_of::<Self>() as u32,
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
}

#[repr(C)]
struct LegacyEffect {
    kind: u32,
    sequence: u32,
    low: u16,
    high: u16,
    duration_ms: u16,
    bytes: u16,
    data: [u8; 960],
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
#[repr(C)]
#[derive(Default)]
pub(crate) struct Surface {
    pub fingers: u8,
    pub contact: [[f32; 3]; 2],
}
pub(super) type FeedbackFn = unsafe extern "C" fn(Context, u64, *mut LocalFeedback) -> i32;
type Redraw = unsafe extern "C" fn(Context, u64) -> i32;
type Map = unsafe extern "C" fn(Context, *const FocusedEvent, *mut InputReport, u32) -> i32;
type AudioFn = unsafe extern "C" fn(Context, u64, *mut hooks::Clock) -> i32;
type DetailsFn = unsafe extern "C" fn(Context, *mut Details) -> i32;
type EffectFn = unsafe extern "C" fn(Context, *const LegacyEffect);
type SubmitFn = unsafe extern "C" fn(Context, *const DataView) -> i32;
type PayloadFn = unsafe extern "C" fn(Context, u32, u32, *const DataView);
#[derive(Default, Clone, Copy)]
#[repr(C)]
struct Layer {
    viewport: Option<unsafe extern "C" fn(Context, *mut Viewport)>,
    schedule: Option<unsafe extern "C" fn(Context, *const FrameMeta, u32, *mut u32, u32) -> i32>,
    extra: Option<unsafe extern "C" fn(Context, *mut u8, usize, *const FrameMeta, u64, u32) -> i32>,
    submitted: Option<unsafe extern "C" fn(Context, u32, u32)>,
    redraw: Option<Redraw>,
}
#[repr(C)]
struct Tail<B, T> {
    base: B,
    tail: T,
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct PadTail {
    details: Option<DetailsFn>,
    feedback: Option<EffectFn>,
    surface: Option<unsafe extern "C" fn(Context, u8, *mut Surface) -> i32>,
    attached: Option<unsafe extern "C" fn(Context, u8) -> i32>,
    battery_at: Option<unsafe extern "C" fn(Context, u8, *mut u8, *mut u8) -> i32>,
    attributes: Option<unsafe extern "C" fn(Context, u8, *mut u8, u32) -> i32>,
}
#[derive(Default)]
pub(super) struct Extra {
    map: Option<Map>,
    audio: Option<AudioFn>,
    pub(super) submit: Option<SubmitFn>,
    payload: Option<PayloadFn>,
    pad: PadTail,
    layer: Layer,
}
impl Extra {
    pub(super) unsafe fn load(p: *const Table, slot: Slot) -> Result<Self> {
        let mut out = Self::default();
        // SAFETY: loader validated the base prefix and trusted package contract.
        let caps = unsafe { (*p).capabilities };
        let view = caps & DATA_VIEW != 0;
        match caps & (EXTENDED_ROLE | ROLE_V2) {
            0 if slot == Slot::Data && caps == DATA_VIEW => (),
            0 if !view && slot != Slot::Data => return Ok(out),
            EXTENDED_ROLE if slot == Slot::Desktop && !view => (),
            ROLE_V2 if slot == Slot::Audio || (slot == Slot::VideoFilter && !view) => (),
            #[cfg(any(windows, target_os = "linux"))]
            ROLE_V2 if slot == Slot::Controllers => (),
            _ => return Err("unsupported media role version".into()),
        }
        macro_rules! tail {
            ($base:ty,$t:ty) => {{
                type Full = Tail<$base, $t>;
                if unsafe { (*p).size } < size_of::<Full>() as u32 {
                    return Err("short extended media table".into());
                }
                unsafe { &(*p.cast::<Full>()).tail }
            }};
        }
        match slot {
            Slot::Data => {
                out.submit = Some(tail!(Table, Option<SubmitFn>).ok_or("missing data callback")?);
            }
            Slot::Desktop => {
                out.map = Some(tail!(Table, Option<Map>).ok_or("missing extended mapper")?)
            }
            Slot::Audio => {
                out.audio = *tail!(Table, Option<AudioFn>);
                if view {
                    type Output = Tail<Table, Option<AudioFn>>;
                    out.submit =
                        Some(tail!(Output, Option<SubmitFn>).ok_or("missing audio data callback")?);
                } else if out.audio.is_none() {
                    return Err("missing audio clock".into());
                }
            }
            Slot::VideoFilter => {
                out.layer = *tail!(Table, Layer);
                if out.layer.schedule.is_some() != out.layer.extra.is_some()
                    || (out.layer.redraw.is_some() && out.layer.extra.is_some())
                {
                    return Err("invalid layer schedule callbacks".into());
                }
            }
            #[cfg(any(windows, target_os = "linux"))]
            Slot::Controllers => {
                out.pad = *tail!(ControllerTable, PadTail);
                if view {
                    type Source = Tail<ControllerTable, PadTail>;
                    out.payload = Some(
                        tail!(Source, Option<PayloadFn>).ok_or("missing device data callback")?,
                    );
                }
                if out.pad.battery_at.is_some() && out.pad.attached.is_none() {
                    return Err("indexed telemetry needs attached indices".into());
                }
            }
            _ => return Err("unsupported provider extension".into()),
        }
        Ok(out)
    }
}

impl Instance<Desktop> {
    /// It asked for no input of its own, only to see what goes by.
    pub fn watches(&self) -> bool {
        self.module.claims.is_empty()
    }
    /// The part of the ID it shares with its drawing half.
    pub fn name(&self) -> &str {
        self.id().strip_prefix("core.desktop-input").unwrap_or(self.id())
    }
    pub fn extended(&self) -> bool {
        self.module.extensions.extra.map.is_some()
    }
    pub fn map(&mut self, event: &FocusedEvent, out: &mut [InputReport]) -> i32 {
        let f = self.module.extensions.extra.map.unwrap();
        unsafe {
            f(
                self.context.as_ptr(),
                event,
                out.as_mut_ptr(),
                out.len() as u32,
            )
        }
    }
}
impl Instance<VideoFilter> {
    pub fn viewport(&mut self) -> Result<Option<Viewport>> {
        let Some(f) = self.module.extensions.extra.layer.viewport else {
            return Ok(None);
        };
        let mut v = Viewport::default();
        unsafe { f(self.context.as_ptr(), &mut v) }
        if !v.valid() {
            return Err("invalid filter viewport".into());
        }
        Ok(Some(v))
    }
    pub fn can_redraw(&self) -> bool {
        self.module.extensions.extra.layer.redraw.is_some()
    }
    pub fn moves_picture(&self) -> bool {
        self.module.extensions.extra.layer.viewport.is_some()
    }
    pub fn redraw(&mut self, now: u64) -> Result<bool> {
        let Some(f) = self.module.extensions.extra.layer.redraw else {
            return Ok(false);
        };
        match unsafe { f(self.context.as_ptr(), now) } {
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
        let Some(f) = self.module.extensions.extra.layer.schedule else {
            return Ok(0);
        };
        let n = unsafe {
            f(
                self.context.as_ptr(),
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
        let Some(f) = self.module.extensions.extra.layer.extra else {
            return Ok(false);
        };
        match unsafe {
            f(
                self.context.as_ptr(),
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
        if let Some(f) = self.module.extensions.extra.layer.submitted {
            unsafe { f(self.context.as_ptr(), generated.into(), accepted.into()) }
        }
    }
}
impl<Role> Instance<Role> {
    pub fn local_feedback(&mut self) -> Option<LocalFeedback> {
        let f = self.module.extensions.local_feedback?;
        let mut pulse = LocalFeedback::default();
        (unsafe {
            f(
                self.context.as_ptr(),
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
        let context = self.context.as_ptr();
        let code = if let Some(submit) = self.module.extensions.extra.submit {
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
            let view = DataView::new(bytes, encoding, format, stride);
            unsafe { submit(context, &view) }
        } else {
            let frames = u32::try_from(pcm.len() / channels)?;
            unsafe { self.module.api.audio.unwrap()(context, pcm.as_ptr(), frames) }
        };
        if code == 1 {
            return Ok(false);
        }
        self.check(code)?;
        Ok(true)
    }

    pub fn reports(&self) -> bool {
        self.module.extensions.extra.audio.is_some()
            || self.module.extensions.local_feedback.is_some()
    }
    pub fn clock(&mut self) -> Option<hooks::Clock> {
        let f = self.module.extensions.extra.audio?;
        let mut clock = hooks::Clock::default();
        let now = crate::local_audio::shared_clock();
        (unsafe { f(self.context.as_ptr(), now, &mut clock) } == 1
            && clock.rate != 0
            && (1..=now).contains(&clock.time_us))
        .then_some(clock)
    }
}
#[cfg(any(windows, target_os = "linux"))]
impl Instance<Controllers> {
    pub fn surface(&mut self) -> Result<Option<Surface>> {
        let Some(f) = self.module.extensions.extra.pad.surface else {
            return Ok(None);
        };
        let mut s = Surface::default();
        match unsafe { f(self.context.as_ptr(), 1, &mut s) } {
            0 => Ok(None),
            1 if s.fingers < 4 && s.contact.iter().flatten().all(|v| (0.0..=1.0).contains(v)) => {
                Ok(Some(s))
            }
            _ => Err("invalid secondary surface".into()),
        }
    }
    pub fn attached(&mut self, index: u8) -> Result<bool> {
        let Some(f) = self.module.extensions.extra.pad.attached else {
            return Ok(false);
        };
        match unsafe { f(self.context.as_ptr(), index) } {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err("invalid controller attachment".into()),
        }
    }
    pub fn has_indexed_battery(&self) -> bool {
        self.module.extensions.extra.pad.battery_at.is_some()
    }
    pub fn battery_at(&mut self, index: u8) -> Result<Option<(u8, u8)>> {
        let Some(f) = self.module.extensions.extra.pad.battery_at else {
            return Ok(None);
        };
        let (mut state, mut percent) = (255, 254);
        match unsafe { f(self.context.as_ptr(), index, &mut state, &mut percent) } {
            0 => Ok(None),
            1 if state <= 5 && (percent <= 100 || percent == 255) => Ok(Some((state, percent))),
            _ => Err("invalid indexed battery".into()),
        }
    }
    pub fn attributes(&mut self, index: u8, out: &mut [u8]) -> Result<()> {
        let f = self
            .module
            .extensions
            .extra
            .pad
            .attributes
            .ok_or("missing device attributes")?;
        if unsafe {
            f(
                self.context.as_ptr(),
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
        let Some(f) = self.module.extensions.extra.pad.details else {
            return Ok(None);
        };
        let mut d = Details::default();
        match unsafe { f(self.context.as_ptr(), &mut d) } {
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
        let extra = &self.module.extensions.extra;
        if matches!(e.kind, 3 | 4)
            && let Some(f) = extra.payload
        {
            let (format, stride, encoding) =
                e.waveform
                    .unwrap_or((Format::default(), 0, c"application/octet-stream"));
            let view = DataView::new(&e.data, encoding, format, stride);
            unsafe { f(self.context.as_ptr(), e.kind, e.sequence, &view) }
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
            unsafe { f(self.context.as_ptr(), &legacy) }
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
