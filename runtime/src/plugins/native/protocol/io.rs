//! Synchronous callbacks lent to one trusted session-provider/1 worker.
use super::*;
use crate::local_audio::Format;
use extra::{DataView, LocalFeedback};
use std::sync::atomic::Ordering;

#[repr(C)]
pub(super) struct Io {
    version: u32,
    size: u32,
    context: Context,
    now_us: unsafe extern "C" fn() -> u64,
    stopped: unsafe extern "C" fn(Context) -> i32,
    video: unsafe extern "C" fn(Context, *const u8, usize, u32, u64, u32) -> i32,
    submit: unsafe extern "C" fn(Context, *const c_char, *const DataView) -> i32,
    feedback: unsafe extern "C" fn(Context, *const LocalFeedback) -> i32,
    discontinuity: unsafe extern "C" fn(Context),
    audio_clock: unsafe extern "C" fn(Context, *mut hooks::Clock) -> i32,
    video_frame: unsafe extern "C" fn(Context, *const stream_compat::FrameView) -> i32,
}
pub(super) struct Outputs<'a> {
    io: &'a StreamIo<'a>,
    data: Option<Instance<Data>>,
    audio: Option<(Format, Option<Instance<Audio>>)>,
    prefs: Preferences,
    muted: bool,
}
impl<'a> Outputs<'a> {
    pub fn new(io: &'a StreamIo<'a>) -> Self {
        Self {
            io,
            data: None,
            audio: None,
            prefs: crate::plugins::preferences(),
            muted: false,
        }
    }
    pub fn table(&mut self) -> Io {
        Io {
            version: 1,
            size: size_of::<Io>() as u32,
            context: ptr::from_mut(self).cast(),
            now_us: crate::session::wire::ml_frame_clock,
            stopped,
            video,
            submit,
            feedback,
            discontinuity,
            audio_clock,
            video_frame,
        }
    }

    fn deliver(&mut self, target: &[u8], view: &DataView) -> Result<i32> {
        if view.encoding.is_null()
            || view.bytes > isize::MAX as usize
            || view.descriptor_bytes > isize::MAX as usize
            || (view.bytes != 0 && view.data.is_null())
            || (view.descriptor_bytes != 0 && view.descriptor.is_null())
            || view.event > 2
            || view.offset > view.record_bytes
            || view.bytes as u64 > view.record_bytes - view.offset
            || (view.event != 0 && (view.record_bytes != 0 || view.bytes != 0))
            || (view.frame_bytes != 0 && !view.record_bytes.is_multiple_of(view.frame_bytes as u64))
            || (view.speaker_mask != 0 && view.speaker_mask.count_ones() != view.channels)
        {
            return Err("invalid data view".into());
        }
        let format = Format {
            channels: view.channels,
            rate: view.rate,
            speaker_mask: view.speaker_mask,
        };
        if target == b"data-output" {
            if self.data.is_none() {
                let factory =
                    Factory::<Data>::select(&mut self.prefs)?.ok_or("missing data output")?;
                self.data = Some(factory.open(Open {
                    channels: view.channels,
                    rate: view.rate,
                    ..Default::default()
                })?);
            }
            return forward(self.data.as_ref().unwrap(), view);
        }
        if target != b"audio-output"
            || view.channels == 0
            || view.rate == 0
            || view.frame_bytes == 0
        {
            return Err("unsupported stream output".into());
        }
        if self
            .audio
            .as_ref()
            .is_none_or(|(current, _)| *current != format)
        {
            self.audio.take();
            let audio = Factory::<Audio>::select(&mut self.prefs)?
                .map(|f| f.audio(format))
                .transpose()?;
            self.audio = Some((format, audio));
        }
        let device = &mut self.audio.as_mut().unwrap().1;
        let muted = self.io.progress.muted.load(Ordering::Acquire);
        if muted
            && !self.muted
            && let Some(d) = device.as_mut()
        {
            d.reset();
        }
        self.muted = muted;
        if muted && view.event == 0 {
            return Ok(1);
        }
        if let Some(d) = device.as_ref()
            && d.module().extensions.extra.submit.is_some()
        {
            return forward(d, view);
        }
        // The compatibility output accepts complete signed 16-bit PCM only.
        // Bound copies on the viewer queue independently of rate and duration.
        if unsafe { CStr::from_ptr(view.encoding) } != c"pcm_s16le"
            || view.frame_bytes as u64 != 2 * u64::from(view.channels)
            || view.offset != 0
            || view.record_bytes != view.bytes as u64
            || view.bytes > 1024 * 1024
        {
            return Err("incompatible PCM sink".into());
        }
        if view.event != 0 {
            return Ok(0);
        }
        if view.bytes == 0 {
            return Err("empty PCM block".into());
        }
        let bytes = unsafe { std::slice::from_raw_parts(view.data, view.bytes) };
        let pcm: Vec<_> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(i16::from_le_bytes)
            .collect();
        if let Some(d) = device.as_mut() {
            return Ok(i32::from(!d.audio(&pcm, format)?));
        }
        Ok(i32::from(self.io.sound.try_send((format, pcm)).is_err()))
    }
}
fn forward<T>(sink: &Instance<T>, view: &DataView) -> Result<i32> {
    let submit = sink
        .module()
        .extensions
        .extra
        .submit
        .ok_or("missing output callback")?;
    let code = unsafe { submit(sink.raw().as_ptr(), view) };
    Ok(if matches!(code, 0 | 1) { code } else { -1 })
}

// SAFETY: the session API never outlives Outputs, and only one worker may
// call it. No provider-owned byte slice survives the call.
unsafe extern "C" fn audio_clock(p: Context, clock: *mut hooks::Clock) -> i32 {
    let out = unsafe { &mut *p.cast::<Outputs>() };
    if clock.is_null() {
        return 0;
    }
    let Some((_, Some(device))) = out.audio.as_mut() else {
        return 0;
    };
    let Some(mut sample) = device.clock() else {
        return 0;
    };
    // Audio outputs use the system-wide monotonic domain. Viewer ticks on
    // Linux may have a process-relative origin.
    let age = crate::local_audio::shared_clock().saturating_sub(sample.time_us);
    sample.time_us = unsafe { crate::session::wire::ml_frame_clock() }.saturating_sub(age);
    if sample.time_us == 0 {
        return 0;
    }
    unsafe {
        clock.write(sample);
    }
    1
}
unsafe extern "C" fn stopped(p: Context) -> i32 {
    i32::from(unsafe { &*p.cast::<Outputs>() }.io.cancellation.stopped())
}
unsafe extern "C" fn discontinuity(p: Context) {
    unsafe { &*p.cast::<Outputs>() }.io.discontinuity()
}
unsafe extern "C" fn video(
    p: Context,
    data: *const u8,
    len: usize,
    sequence: u32,
    source_us: u64,
    independent: u32,
) -> i32 {
    let io = unsafe { &*p.cast::<Outputs>() }.io;
    let Some(profile) = io.video else { return -1 };
    if data.is_null() || len == 0 || independent > 1 || io.cancellation.stopped() {
        return -1;
    }
    let now = unsafe { crate::session::wire::ml_frame_clock() };
    let idr = independent != 0;
    if StreamIo::ingest(len, idr, 0, || {
        Some(AccessUnit {
            data: unsafe { std::slice::from_raw_parts(data, len) }.to_vec(),
            pyro_packets: Vec::new(),
            critical_packets: 0,
            idr,
            sequence,
            // Derived only for the local presenter. No RTP header on the wire.
            rtp: ((u128::from(source_us) * 9) / 100) as u32,
            source_us,
            receive_us: now,
            reassembled_us: now,
            capture_host_us: 0,
            modeled_lead_us: 0,
            hdr: profile.1,
            full_range: false,
            #[cfg(linux_pyrowave)]
            mastering: None,
            arrived: std::time::Instant::now(),
        })
    }) {
        0
    } else {
        1
    }
}
// A provider lends one view for this call. Validate its prefix before taking
// a reference to the full versioned record. Never borrow data into the queue.
unsafe extern "C" fn video_frame(p: Context, view: *const stream_compat::FrameView) -> i32 {
    if p.is_null() || view.is_null() || !view.is_aligned() {
        return -1;
    }
    let header = unsafe { view.cast::<[u32; 2]>().read() };
    if header[0] != 1 || (header[1] as usize) < size_of::<stream_compat::FrameView>() {
        return -1;
    }
    let io = unsafe { &*p.cast::<Outputs>() }.io;
    let Some(profile) = io.video else {
        return -1;
    };
    let v = unsafe { &*view };
    let now = unsafe { crate::session::wire::ml_frame_clock() };
    let independent = v.flags & 1 != 0;
    let hdr = v.flags & 2 != 0;
    if io.cancellation.stopped()
        || hdr && !profile.1
        || (v.count > 0 && (profile.0 < 0x10000 || !independent))
        || v.receive_us > v.reassembled_us
        || v.reassembled_us > now
    {
        return -1;
    }
    let Some(f) = (unsafe { v.copy() }) else {
        return -1;
    };
    if StreamIo::ingest(f.data.len(), independent, f.packets.len(), || {
        Some(AccessUnit {
            data: f.data,
            pyro_packets: f.packets,
            critical_packets: f.critical,
            idr: independent,
            sequence: f.sequence,
            rtp: f.rtp,
            source_us: v.source_us,
            receive_us: f.receive_us,
            reassembled_us: f.reassembled_us,
            capture_host_us: f.capture_host_us,
            modeled_lead_us: 0,
            hdr,
            full_range: false,
            #[cfg(linux_pyrowave)]
            mastering: None,
            arrived: std::time::Instant::now(),
        })
    }) {
        0
    } else {
        1
    }
}
unsafe extern "C" fn submit(p: Context, target: *const c_char, v: *const DataView) -> i32 {
    if target.is_null() || v.is_null() || unsafe { (*v).size } < size_of::<DataView>() as u32 {
        return -1;
    }
    let out = unsafe { &mut *p.cast::<Outputs>() };
    if out.io.cancellation.stopped() {
        return -1;
    }
    let target = unsafe { CStr::from_ptr(target) }.to_bytes();
    let view = unsafe { &*v };
    let result = out.deliver(target, view).unwrap_or(-1);
    // Both the data-view and PCM callbacks return zero for an accepted block.
    // Never poll for BEGIN/END, a dropped block, or an unrelated data stream.
    if result == 0
        && target == b"audio-output"
        && view.event == 0
        && let Some((_, Some(sink))) = &mut out.audio
        && let Some(pulse) = sink.local_feedback()
        && out.io.video.is_some()
    {
        out.io.desktop.offer_feedback(pulse);
    }
    result
}
unsafe extern "C" fn feedback(p: Context, v: *const LocalFeedback) -> i32 {
    let out = unsafe { &*p.cast::<Outputs>() };
    if v.is_null() || out.io.video.is_none() || out.io.cancellation.stopped() {
        return -1;
    }
    if out.io.desktop.offer_feedback(unsafe { *v }) {
        0
    } else {
        -1
    }
}
