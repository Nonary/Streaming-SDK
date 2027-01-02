//! Signed Windows keyboard and relative mouse backend. The host filters grants,
//! protects physical presses and merges per-viewer ownership before calling us.
//! Hold one backend for the lifetime of that shared seat, including final releases.
#![allow(unsafe_code)]
use std::io;

pub const DESKTOP: streaming_updates::Module = streaming_updates::Module {
    id: "host.input.desktop",
    contract: "desktop-input/1",
    ..super::POINTER
};

const KEY: u8 = 0;
const BUTTON: u8 = 1;
const MOTION: u8 = 2;
const WHEEL: u8 = 3;
const UNICODE: u8 = 4;

/// ABI v1. Key codes are Win32 virtual keys, buttons are 1 through 5.
/// Motion is relative. Wheel amounts retain signed Windows wheel units.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct Event {
    pub kind: u8,
    pub down: u8,
    pub code: u16,
    pub x: i32,
    pub y: i32,
}

impl Event {
    pub fn key(code: u16, down: bool) -> Self {
        Self {
            kind: KEY,
            code,
            down: u8::from(down),
            ..Default::default()
        }
    }
    pub fn button(code: u16, down: bool) -> Self {
        Self {
            kind: BUTTON,
            code,
            down: u8::from(down),
            ..Default::default()
        }
    }
    pub fn motion(x: i32, y: i32) -> Self {
        Self {
            kind: MOTION,
            x,
            y,
            ..Default::default()
        }
    }
    pub fn wheel(horizontal: i32, vertical: i32) -> Self {
        Self {
            kind: WHEEL,
            x: horizontal,
            y: vertical,
            ..Default::default()
        }
    }
    pub fn unicode(code_unit: u16, down: bool) -> Self {
        Self {
            kind: UNICODE,
            code: code_unit,
            down: u8::from(down),
            ..Default::default()
        }
    }

    fn count(self) -> Option<u32> {
        match self.kind {
            KEY | BUTTON if self.x == 0 && self.y == 0 && self.down <= 1 => {
                let end = if self.kind == KEY { 254 } else { 5 };
                (1..=end).contains(&self.code).then_some(1)
            }
            UNICODE if self.x == 0 && self.y == 0 && self.down <= 1 => Some(1),
            MOTION if self.code == 0 && self.down == 0 => Some(1),
            WHEEL if self.code == 0 && self.down == 0 => {
                Some(u32::from(self.x != 0) + u32::from(self.y != 0))
            }
            _ => None,
        }
    }
}

/// The v1 entry point borrows the event only during this synchronous call.
/// Return the number of OS events accepted. A two-axis wheel counts as two.
type Submit = unsafe extern "C" fn(*const Event) -> u32;
struct Loaded {
    submit: Submit,
    _library: libloading::Library,
}

#[derive(Default)]
pub struct Desktop(Option<Loaded>);

impl Desktop {
    pub fn selected() -> streaming_updates::Result<Self> {
        let provider = streaming_updates::open_recovering(&DESKTOP, |image| {
            // SAFETY: Only a signed image matching the pinned native publisher,
            // OS, architecture and ABI is eligible. Keep it loaded through release.
            unsafe {
                let lib = libloading::Library::new(image.path)?;
                let submit = *lib.get::<Submit>(b"streaming_desktop_input_v1")?;
                Ok(Self(Some(Loaded {
                    submit,
                    _library: lib,
                })))
            }
        })?;
        Ok(provider.unwrap_or_default())
    }

    pub fn send(&self, event: Event) -> io::Result<()> {
        let expected = event.count().ok_or(io::ErrorKind::InvalidInput)?;
        if expected == 0 {
            return Ok(());
        }
        let accepted = if event.kind == UNICODE {
            // Older desktop-input/1 DLLs predate UNICODE (kind 4); route UTF-16 text
            // directly through the bundled Windows SendInput path.
            #[cfg(windows)]
            {
                submit(&event)
            }
            #[cfg(not(windows))]
            return Err(io::ErrorKind::Unsupported.into());
        } else if let Some(loaded) = &self.0 {
            // SAFETY: The event remains aligned and live until submit returns.
            unsafe { (loaded.submit)(&event) }
        } else {
            #[cfg(windows)]
            {
                submit(&event)
            }
            #[cfg(not(windows))]
            return Err(io::ErrorKind::Unsupported.into());
        };
        if accepted == expected {
            Ok(())
        } else {
            // A partial send may already have affected the desktop. Never retry
            // via a different backend or credit a failed press to a viewer.
            Err(io::Error::other(format!(
                "Windows desktop accepted {accepted} of {expected} input events"
            )))
        }
    }
}

#[cfg(windows)]
use windows::Win32::UI::Input::KeyboardAndMouse::*;

#[cfg(windows)]
pub fn submit(event: &Event) -> u32 {
    let Some(count) = event.count() else { return 0 };
    if count == 0 {
        return 0;
    }
    let mut records = [INPUT::default(); 2];
    let down = event.down != 0;
    match event.kind {
        KEY => records[0] = keyboard(event.code, down),
        UNICODE => records[0] = unicode_key(event.code, down),
        BUTTON => {
            let (pressed, released, data) = match event.code {
                1 => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                2 => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                3 => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                4 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
                5 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
                _ => return 0,
            };
            records[0] = mouse(if down { pressed } else { released }, 0, 0, data);
        }
        MOTION => records[0] = mouse(MOUSEEVENTF_MOVE, event.x, event.y, 0),
        WHEEL => {
            if event.y != 0 {
                records[0] = mouse(MOUSEEVENTF_WHEEL, 0, 0, event.y as u32);
            }
            if event.x != 0 {
                records[usize::from(event.y != 0)] =
                    mouse(MOUSEEVENTF_HWHEEL, 0, 0, event.x as u32);
            }
        }
        _ => return 0,
    }
    // SAFETY: The initialized prefix has one INPUT per requested event and
    // stays borrowed until Windows returns its accepted count.
    let sent = unsafe {
        SendInput(
            &records[..count as usize],
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    if sent != 0 {
        return sent;
    }
    // Mirror Vibepollo's single desktop-sync retry (handles desktop transitions such as UAC).
    if sync_thread_desktop() {
        // SAFETY: Same initialized prefix and size as the first call.
        return unsafe {
            SendInput(
                &records[..count as usize],
                std::mem::size_of::<INPUT>() as i32,
            )
        };
    }
    0
}

#[cfg(windows)]
fn sync_thread_desktop() -> bool {
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_ACCESS_FLAGS, OpenInputDesktop, SetThreadDesktop,
    };
    // SAFETY: OpenInputDesktop returns an owned desktop handle closed on every path.
    unsafe {
        let Ok(desktop) = OpenInputDesktop(
            Default::default(),
            false,
            DESKTOP_ACCESS_FLAGS(0x01FF),
        ) else {
            return false;
        };
        let ok = SetThreadDesktop(desktop).is_ok();
        let _ = CloseDesktop(desktop);
        ok
    }
}

#[cfg(windows)]
fn unicode_key(scan: u16, pressed: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if !pressed {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

#[cfg(windows)]
fn keyboard(vk: u16, pressed: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS::default();
    if !pressed {
        flags |= KEYEVENTF_KEYUP;
    }
    // Use virtual keys so Windows applies the destination keyboard layout,
    // and populate hardware scancodes (matching Vibepollo) for DirectInput games.
    let scan = if matches!(vk, 0x13 | 0x5b | 0x5c) {
        0
    } else {
        // SAFETY: MapVirtualKeyW is a pure table lookup with no borrowed pointers.
        unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) as u16 }
    };
    // Navigation keys, right Ctrl/Alt, Win/Apps, and other E0 keys use extended form.
    if matches!(vk, 0x21..=0x28 | 0x2c..=0x2e | 0x5b..=0x5d | 0x6f | 0x90 | 0xa3 | 0xa5) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

#[cfg(windows)]
fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_event_validates_payload_and_counts_single_input() {
        let down = Event::unicode('A' as u16, true);
        let up = Event::unicode('A' as u16, false);
        assert_eq!(down.count(), Some(1));
        assert_eq!(up.count(), Some(1));
        let invalid = Event { x: 1, ..down };
        assert_eq!(invalid.count(), None);
        let invalid_down = Event { down: 2, ..down };
        assert_eq!(invalid_down.count(), None);
    }

    #[cfg(windows)]
    #[test]
    fn keyboard_sets_scancode_and_extended_flag_for_apps_key() {
        let a = keyboard(0x41, true);
        let apps = keyboard(0x5d, true);
        // SAFETY: Both INPUT values were just initialized with r#type == INPUT_KEYBOARD.
        unsafe {
            assert_ne!(a.Anonymous.ki.wScan, 0);
            assert_ne!(apps.Anonymous.ki.dwFlags & KEYEVENTF_EXTENDEDKEY, KEYBD_EVENT_FLAGS(0));
        }
    }
}
