//! Local recovery belongs to the presenting desktop. Only register while
//! this console owns a virtual display, including a retained desktop.
#![allow(unsafe_code)]
use super::{Pairing, Sessions, cancel_launch, media::DisplayHold};
use std::{
    sync::{Arc, Weak, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};
use streaming_host_display_engine::windows::virtual_display::in_remote_session;
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{
        HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
        UnregisterHotKey,
    },
    WindowsAndMessaging::{MSG, PM_REMOVE, PeekMessageW, WM_HOTKEY},
};

const ID: i32 = 1;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shortcut {
    key: u32,
    modifiers: HOT_KEY_MODIFIERS,
}

fn parse(key: &str, modifiers: &str) -> Option<Shortcut> {
    let key = key.trim().to_ascii_uppercase();
    let key = match key.as_bytes() {
        [ch] if ch.is_ascii_alphanumeric() => u32::from(*ch),
        [b'F', b'1'..=b'9', ..] if key.len() <= 3 => {
            let n = key[1..].parse::<u32>().ok()?;
            if n > 24 {
                return None;
            }
            0x70 + n - 1
        }
        _ => return None,
    };
    let mut flags = HOT_KEY_MODIFIERS(0);
    for part in modifiers
        .split(|c: char| c.is_ascii_whitespace() || "+|,;".contains(c))
        .filter(|part| !part.is_empty())
    {
        flags |= match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => MOD_CONTROL,
            "shift" => MOD_SHIFT,
            "alt" => MOD_ALT,
            "win" | "windows" | "meta" => MOD_WIN,
            _ => return None,
        };
    }
    (flags.0 != 0).then_some(Shortcut {
        key,
        modifiers: flags,
    })
}

fn configured(pairing: &Pairing) -> Option<Shortcut> {
    let snapshot = pairing.config.snapshot().ok()?;
    let setting = |name| snapshot.value.option(name)?.as_str();
    parse(
        setting("dd_snapshot_restore_hotkey")?,
        setting("dd_snapshot_restore_hotkey_modifiers")?,
    )
}

impl Sessions {
    fn owned_display(&self) -> Option<Weak<()>> {
        let slot = self.lock();
        let paused = self.paused();
        if let Some(game) = paused
            .as_ref()
            .filter(|p| p.display.as_ref().is_some_and(DisplayHold::owned_virtual))
        {
            return Some(Arc::downgrade(&game.game.lifetime));
        }
        slot.as_ref()
            .filter(|l| l.display.as_ref().is_some_and(DisplayHold::owned_virtual))
            .map(|l| Arc::downgrade(&l.game.lifetime))
    }

    // Bind the key to the generation that registered it. Closing through
    // normal cancellation prevents the reconnect path retaining the lease.
    fn recover(&self, generation: &Weak<()>) {
        let Some(owner) = generation.upgrade() else {
            return;
        };
        let mut slot = self.lock();
        let mut paused = self.paused();
        let active = slot
            .as_ref()
            .is_some_and(|l| Arc::ptr_eq(&l.game.lifetime, &owner));
        let retained = paused
            .as_ref()
            .is_some_and(|p| Arc::ptr_eq(&p.game.lifetime, &owner));
        let owned = |display: Option<&DisplayHold>| display.is_some_and(DisplayHold::owned_virtual);
        if !(active && owned(slot.as_ref().and_then(|l| l.display.as_ref()))
            || retained && owned(paused.as_ref().and_then(|p| p.display.as_ref())))
        {
            return;
        }
        if active {
            cancel_launch(&mut slot);
        }
        let game = if retained { paused.take() } else { None };
        drop(paused);
        drop(slot);
        drop(game);
        let _ = self
            .logger
            .info("Emergency display shortcut requested retirement of the owned console display");
    }
}

struct Registration(Shortcut, Weak<()>);
impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: This thread owns the thread-local registration.
        unsafe {
            let _ = UnregisterHotKey(None, ID);
        }
    }
}

impl Registration {
    fn pressed(&self) -> bool {
        let mut message = MSG::default();
        // SAFETY: PeekMessageW writes a complete MSG on the registering thread.
        let received = unsafe { PeekMessageW(&mut message, None, WM_HOTKEY, WM_HOTKEY, PM_REMOVE) };
        received.as_bool()
            && message.message == WM_HOTKEY
            && message.wParam.0 == ID as usize
            && (message.lParam.0 as u32 >> 16) == self.0.key
            && (message.lParam.0 as u32 & 0xffff) == self.0.modifiers.0
    }
}

fn listen(sessions: Weak<Sessions>, pairing: Weak<Pairing>) {
    let mut registered: Option<Registration> = None;
    let mut refresh = Instant::now();
    let mut warned = None;
    while let (Some(runtime), Some(pairing)) = (sessions.upgrade(), pairing.upgrade()) {
        if runtime.stopping.load(Ordering::Acquire) {
            break;
        }
        if Instant::now() >= refresh {
            let desired = runtime.owned_display().and_then(|generation| {
                if in_remote_session() != Ok(false) {
                    return None;
                }
                Some((configured(&pairing)?, generation))
            });
            let unchanged = matches!((&registered, &desired),
                (Some(Registration(old, owner)), Some((next, generation)))
                if old == next && owner.ptr_eq(generation));
            if !unchanged {
                drop(registered.take());
                if let Some((shortcut, generation)) = desired {
                    // SAFETY: No HWND is supplied. Windows posts only to this thread.
                    let result = unsafe {
                        RegisterHotKey(None, ID, shortcut.modifiers | MOD_NOREPEAT, shortcut.key)
                    };
                    match result {
                        Ok(()) => {
                            registered = Some(Registration(shortcut, generation));
                            warned = None;
                        }
                        Err(error) if warned != Some(shortcut) => {
                            warned = Some(shortcut);
                            let _ = runtime.logger.log_warning(
                                "Emergency display shortcut unavailable",
                                &error.to_string(),
                                "Choose a free shortcut. Registration will be retried.",
                            );
                        }
                        Err(_) => {}
                    }
                }
            }
            refresh = Instant::now() + Duration::from_millis(500);
        }
        if let Some(binding) = &registered
            && binding.pressed()
            && in_remote_session() == Ok(false)
            && configured(&pairing) == Some(binding.0)
        {
            runtime.recover(&binding.1);
            drop(registered.take());
        }
        drop(pairing);
        drop(runtime);
        thread::sleep(Duration::from_millis(if registered.is_some() {
            40
        } else {
            250
        }));
    }
}

// The RTSP owner joins the listener before confirming shutdown. This also
// releases the thread-local hotkey before a supervised restart.
pub(super) fn start(
    runtime: &Arc<Sessions>,
    pairing: &Arc<Pairing>,
) -> Option<thread::JoinHandle<()>> {
    if runtime.parallel
        || pairing.greeter_client.is_some()
        || pairing.extensions.remote_output.is_some()
    {
        return None;
    }
    let sessions = Arc::downgrade(runtime);
    let pairing = Arc::downgrade(pairing);
    thread::Builder::new()
        .name("display-recovery".into())
        .spawn(move || listen(sessions, pairing))
        .map_err(|error| {
            let _ = runtime.logger.log_warning(
                "Emergency display shortcut unavailable",
                &error.to_string(),
                "The desktop listener could not start",
            );
        })
        .ok()
}

#[test]
fn recovery_requires_a_supported_key_and_explicit_modifiers() {
    assert_eq!(
        parse("F12", "ctrl+alt+shift"),
        Some(Shortcut {
            key: 0x7b,
            modifiers: MOD_CONTROL | MOD_ALT | MOD_SHIFT
        })
    );
    assert_eq!(parse("f24", "Win").unwrap().key, 0x87);
    assert_eq!(parse("a", "control | alt").unwrap().key, 65);
    assert_eq!(parse("7", "meta").unwrap().key, 55);
    for (k, m) in [
        ("", "ctrl"),
        ("F0", "ctrl"),
        ("F25", "ctrl"),
        ("F01", "ctrl"),
        ("key", "alt"),
        ("a", ""),
        ("a", "none"),
        ("1", "alt+unknown"),
    ] {
        assert_eq!(parse(k, m), None);
    }
}
