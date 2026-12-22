use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use rustix::ioctl::{self, IntegerSetter, Setter, Updater, opcode};
use vibeshine_sdk::stream::GamepadEffect;

use super::{Device, UI_SET_EVBIT};

const EV_FF: u16 = 0x15;
const EV_UINPUT: u16 = 0x0101;
const FF_RUMBLE: u16 = 0x50;
const UI_SET_FFBIT: ioctl::Opcode = opcode::write::<i32>(b'U', 107);
const UI_BEGIN_FF_UPLOAD: ioctl::Opcode = opcode::read_write::<libc::uinput_ff_upload>(b'U', 200);
const UI_END_FF_UPLOAD: ioctl::Opcode = opcode::write::<libc::uinput_ff_upload>(b'U', 201);
const UI_BEGIN_FF_ERASE: ioctl::Opcode = opcode::read_write::<libc::uinput_ff_erase>(b'U', 202);
const UI_END_FF_ERASE: ioctl::Opcode = opcode::write::<libc::uinput_ff_erase>(b'U', 203);
pub(super) const MAX_EFFECTS: u32 = 16;

pub(super) fn configure(file: &File) -> io::Result<()> {
    // SAFETY: Both Linux uinput requests take a scalar event code.
    unsafe {
        ioctl::ioctl(
            file,
            IntegerSetter::<UI_SET_EVBIT>::new_usize(usize::from(EV_FF)),
        )?;
        ioctl::ioctl(
            file,
            IntegerSetter::<UI_SET_FFBIT>::new_usize(usize::from(FF_RUMBLE)),
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Effect {
    low: u16,
    high: u16,
    delay: u16,
    length: u16,
    playback: Option<(Instant, Option<Instant>)>,
}

#[derive(Default)]
pub(crate) struct Rumble {
    effects: [Option<Effect>; MAX_EFFECTS as usize],
    previous: (u16, u16),
    last_report: Option<Instant>,
}

impl Rumble {
    pub fn poll(&mut self, device: &Device) -> io::Result<Option<GamepadEffect>> {
        let now = Instant::now();
        for _ in 0..32 {
            let Some(event) = read_event(&device.file)? else {
                break;
            };
            match (event.type_, event.code) {
                (EV_UINPUT, 1) => self.upload(&device.file, event.value as u32)?,
                (EV_UINPUT, 2) => self.erase(&device.file, event.value as u32)?,
                (EV_FF, id) => self.play(usize::from(id), event.value, now),
                _ => {}
            }
        }
        Ok(self.output(now))
    }

    fn play(&mut self, id: usize, repeats: i32, now: Instant) {
        if let Some(effect) = self.effects.get_mut(id).and_then(Option::as_mut) {
            effect.playback = (repeats > 0).then(|| {
                let start = now + Duration::from_millis(u64::from(effect.delay));
                // A zero-length Linux effect plays until the application stops it.
                let end = (effect.length != 0).then(|| {
                    start + Duration::from_millis(u64::from(effect.length) * repeats as u64)
                });
                (start, end)
            });
        }
    }

    fn output(&mut self, now: Instant) -> Option<GamepadEffect> {
        let (mut low, mut high) = (0, 0);
        for effect in self.effects.iter_mut().flatten() {
            if let Some((start, end)) = effect.playback {
                if end.is_some_and(|end| now >= end) {
                    effect.playback = None;
                } else if now >= start {
                    low = low.max(effect.low);
                    high = high.max(effect.high);
                }
            }
        }
        // Moonlight bounds each SDL rumble request to 30 seconds.
        let refresh = (low != 0 || high != 0)
            && self
                .last_report
                .is_some_and(|last| now.duration_since(last) >= Duration::from_secs(10));
        if self.previous == (low, high) && !refresh {
            return None;
        }
        self.previous = (low, high);
        self.last_report = Some(now);
        Some(GamepadEffect::Rumble { low, high })
    }

    fn upload(&mut self, file: &File, request: u32) -> io::Result<()> {
        // SAFETY: Zero represents the empty kernel request record. Read only
        // the rumble member of the returned C union after checking its tag.
        let mut upload: libc::uinput_ff_upload = unsafe { std::mem::zeroed() };
        upload.request_id = request;
        unsafe {
            ioctl::ioctl(file, Updater::<UI_BEGIN_FF_UPLOAD, _>::new(&mut upload))?;
        }
        let effect = upload.effect;
        let destination = self.effects.get_mut(effect.id as usize);
        upload.retval = match (effect.type_, destination) {
            (FF_RUMBLE, Some(slot)) => {
                let body = unsafe {
                    effect
                        .u
                        .as_ptr()
                        .cast::<libc::ff_rumble_effect>()
                        .read_unaligned()
                };
                *slot = Some(Effect {
                    low: body.strong_magnitude,
                    high: body.weak_magnitude,
                    delay: effect.replay.delay,
                    length: effect.replay.length,
                    playback: slot.and_then(|prior| prior.playback),
                });
                0
            }
            _ => -libc::EINVAL,
        };
        unsafe {
            ioctl::ioctl(file, Setter::<UI_END_FF_UPLOAD, _>::new(upload))?;
        }
        Ok(())
    }

    fn erase(&mut self, file: &File, request: u32) -> io::Result<()> {
        let mut erase = libc::uinput_ff_erase {
            request_id: request,
            retval: 0,
            effect_id: 0,
        };
        // SAFETY: These ioctls complete the kernel request on its owning fd.
        unsafe {
            ioctl::ioctl(file, Updater::<UI_BEGIN_FF_ERASE, _>::new(&mut erase))?;
        }
        if let Some(slot) = self.effects.get_mut(erase.effect_id as usize) {
            *slot = None;
        } else {
            erase.retval = -libc::EINVAL;
        }
        unsafe {
            ioctl::ioctl(file, Setter::<UI_END_FF_ERASE, _>::new(erase))?;
        }
        Ok(())
    }
}

fn read_event(file: &File) -> io::Result<Option<libc::input_event>> {
    // SAFETY: The kernel copies an input_event into this integer-only buffer.
    let mut event: libc::input_event = unsafe { std::mem::zeroed() };
    let size = size_of::<libc::input_event>();
    loop {
        let count = unsafe { libc::read(file.as_raw_fd(), (&raw mut event).cast(), size) };
        if count == size as isize {
            return Ok(Some(event));
        }
        if count >= 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(None),
            _ => return Err(error),
        }
    }
}
