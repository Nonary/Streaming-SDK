//! Network callbacks copy into a bounded primary-device mailbox. Only the
//! viewer thread touches the selected provider. Never coalesce a stop away.
use crate::plugins::native::{Controllers, Instance, extra::Effect};
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};

struct Mailbox {
    device: Option<(u32, u16)>,
    queue: VecDeque<Effect>,
    remote_motors: bool,
    reset: bool,
}
static BOX: Mutex<Option<Mailbox>> = Mutex::new(None);
pub(super) fn select(device: Option<(u32, u16)>, provider: &mut Instance<Controllers>) {
    let changed = {
        let mut slot = BOX.lock().unwrap();
        if slot.as_ref().is_some_and(|s| s.device == device) {
            false
        } else {
            *slot = Some(Mailbox {
                device,
                queue: VecDeque::with_capacity(16),
                remote_motors: false,
                reset: false,
            });
            true
        }
    };
    if changed {
        provider.feedback(&Effect::new(0))
    }
    let Some((reset, mut queue)) = BOX.lock().unwrap().as_mut().and_then(|s| {
        (!s.queue.is_empty() || s.reset).then(|| {
            (
                std::mem::take(&mut s.reset),
                std::mem::replace(&mut s.queue, VecDeque::with_capacity(16)),
            )
        })
    }) else {
        return;
    };
    if reset {
        provider.feedback(&Effect::new(0))
    }
    for effect in queue.drain(..) {
        provider.feedback(&effect)
    }
}
pub(super) fn retire(provider: &mut Instance<Controllers>) {
    BOX.lock().unwrap().take();
    provider.feedback(&Effect::new(0))
}

// Returns 1 when the package owns the primary output, including while
// unfocused. No callback can fall through to a retired linked device.
#[unsafe(no_mangle)]
extern "C" fn m7_pad_effect(
    kind: u32,
    low: u16,
    high: u16,
    seq: u32,
    data: *const u8,
    len: u16,
) -> i32 {
    let mut slot = BOX.lock().unwrap();
    let Some(s) = slot.as_mut() else { return 0 };
    let Some((_, caps)) = s.device else { return 1 };
    let required = match kind {
        1 => 0x2,
        2 => 0x4,
        3 => 0x8000,
        4 => 0x800,
        7 => 0x2000,
        6 if low == 1 => 0x10,
        6 if low == 2 => 0x20,
        _ => return 1,
    };
    if caps & required == 0 || (len != 0 && data.is_null()) {
        return 1;
    }
    let mut effect = Effect::new(kind);
    effect.low = low;
    effect.high = high;
    effect.sequence = seq;
    if kind == 3 {
        // ControllerHaptics.h wire format 1 is interleaved little-endian S16.
        if len == 0 || !len.is_multiple_of(4) {
            return 1;
        }
        effect.waveform = Some((
            crate::local_audio::Format {
                channels: 2,
                rate: 48_000,
                speaker_mask: 0,
            },
            4,
            c"pcm_s16le",
        ));
    }
    if len > 0 {
        // SAFETY: native callbacks lend exactly len bytes. The mailbox bounds
        // both the count of outstanding copies and each native u16 length.
        effect.data = unsafe { std::slice::from_raw_parts(data, len.into()) }.to_vec();
    }
    if kind == 1 {
        s.remote_motors = low != 0 || high != 0
    }
    if matches!(kind, 1 | 2 | 6) {
        s.queue
            .retain(|v| v.kind != kind || (kind == 6 && v.low != low))
    }
    if s.queue.len() == 16 {
        s.queue.clear();
        s.reset = true;
        s.remote_motors = kind == 1 && (low != 0 || high != 0);
    }
    s.queue.push_back(effect);
    1
}

unsafe extern "C" {
    fn ml_pad_local_feedback(low: u16, high: u16, milliseconds: u16);
}
pub(super) fn local(
    provider: Option<&mut Instance<Controllers>>,
    received: Instant,
    low: u16,
    high: u16,
    duration: u16,
) {
    let left = Duration::from_millis(duration.min(250).into())
        .saturating_sub(received.elapsed())
        .as_millis() as u16;
    if left == 0 {
        return;
    }
    if let Some(p) = provider {
        if !BOX
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.device.is_some_and(|(_, caps)| caps & 2 != 0) && !s.remote_motors)
        {
            return;
        }
        let mut e = Effect::new(5);
        e.low = low;
        e.high = high;
        e.duration_ms = left;
        p.feedback(&e)
    } else {
        // SAFETY: only called from the viewer thread between device polls.
        unsafe { ml_pad_local_feedback(low, high, left) }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn owner_drains_only_selected_feedback_and_arbitrates_motors() -> crate::control::Result<()> {
    use crate::plugins::{
        native::{Controller, Factory, extension_fixture},
        packaged::Slot,
    };
    let tmp = tempfile::tempdir()?;
    extension_fixture(tmp.path(), Slot::Controllers)?;
    let mut provider = Factory::<Controllers>::fixture(tmp.path())?.controllers()?;
    let mut pads = [Controller::default(); 16];
    assert_eq!(provider.controllers(&mut pads)?, 3);
    assert!(provider.attached(1)? && provider.attached(2)? && !provider.attached(3)?);
    assert_eq!(provider.battery_at(1)?, Some((2, 77)));
    assert_eq!(provider.battery_at(2)?, None);
    assert_eq!(provider.surface()?.unwrap().contact[1][0], 0.75);
    assert_eq!(pads[0].family, 4);
    let details = provider.details()?.unwrap();
    assert_eq!(details.contact[0][1], 0.25);
    assert_eq!(details.sensor[0][0], -0.5);
    unsafe extern "C" {
        fn ml_pad_attribute_size(family: u8, caps: u16) -> i32;
    }
    let size = unsafe { ml_pad_attribute_size(pads[0].family as u8, details.capabilities) };
    assert!(size > 0);
    assert_eq!(unsafe { ml_pad_attribute_size(1, 2) }, 0);
    assert_eq!(
        unsafe { ml_pad_attribute_size(1, details.capabilities) },
        -1
    );
    let mut attr = vec![0; size as usize];
    provider.attributes(0, &mut attr)?;
    assert_eq!(attr.last(), Some(&13));
    assert!(provider.attributes(0, &mut attr[1..]).is_err());
    select(Some((details.device, details.capabilities)), &mut provider);
    let data = [3; 4096];
    let send = |kind, low, n| m7_pad_effect(kind, low, 0, 0, data.as_ptr(), n);
    assert_eq!(send(1, 7, 0), 1);
    send(3, 0, 960);
    send(4, 0, 1);
    send(4, 0, 4096);
    local(Some(&mut provider), Instant::now(), 1, 1, 250);
    select(Some((details.device, details.capabilities)), &mut provider);
    send(1, 0, 0);
    select(Some((details.device, details.capabilities)), &mut provider);
    local(Some(&mut provider), Instant::now(), 1, 1, 250);
    send(3, 0, 960);
    select(None, &mut provider);
    send(1, 7, 0);
    select(Some((999, 0)), &mut provider);
    retire(&mut provider);
    assert_eq!(send(1, 7, 0), 0);
    drop(provider);
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("events"))?,
        "open\nreset\nmotors\nwave\ndevice\nwide\nlocal\nreset\nreset\nreset\nclose\n"
    );
    Ok(())
}
