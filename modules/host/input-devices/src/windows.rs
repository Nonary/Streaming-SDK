#![allow(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex, Weak};

use vibeshine_sdk::lifecycle::{CleanupFailure, CleanupResult, ResourceClaim, ResourceReuse};
use vibeshine_sdk::logging::{FailureAction, Logger, Warning};
use vibeshine_sdk::outcome::Decision;
use vibeshine_sdk::stream::{InputEvent, InputProvider, ProviderResult};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use super::KEYS;

// SendInput targets one desktop. The host owns its single SDK claim.
// Within that claim we track independent device presses. The last device
// to release a control emits the up event, including on provider cleanup.
#[derive(Clone, Default)]
pub struct DesktopInput(Arc<Mutex<Weak<Mutex<Seat>>>>);

struct Seat {
    claim: Option<ResourceClaim>,
    members: BTreeSet<String>,
    presses: BTreeMap<HeldInput, usize>,
    fenced: bool,
}

impl Drop for Seat {
    fn drop(&mut self) {
        if self.members.is_empty()
            && self.presses.is_empty()
            && !self.fenced
            && let Some(claim) = self.claim.take()
        {
            claim.confirm_release();
        }
    }
}

pub struct WindowsInput {
    held: BTreeSet<HeldInput>,
    seat: Option<Arc<Mutex<Seat>>>,
    member: String,
    logger: Logger,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum HeldInput {
    Key(u16),
    Button(u16),
}

impl DesktopInput {
    pub fn attach(&self, member: &str, logger: Logger) -> ProviderResult<WindowsInput> {
        let mut route = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let seat = if let Some(seat) = route.upgrade() {
            seat
        } else {
            let claim = ResourceReuse::AfterRelease("Windows Moonlight desktop input".into())
                .claim(&logger)?;
            let seat = Arc::new(Mutex::new(Seat {
                claim: Some(claim),
                members: BTreeSet::new(),
                presses: BTreeMap::new(),
                fenced: false,
            }));
            *route = Arc::downgrade(&seat);
            seat
        };
        drop(route);
        {
            let mut state = seat.lock().unwrap_or_else(|e| e.into_inner());
            if state.fenced || !state.members.insert(member.to_owned()) {
                let _ = logger.log_warning(
                    "Windows desktop input is still reserved",
                    "This device or an unconfirmed release still owns the route",
                    "The input layer retries without disturbing connected devices",
                );
                return Err(io::Error::from(io::ErrorKind::ResourceBusy).into());
            }
        }
        Ok(WindowsInput {
            held: BTreeSet::new(),
            seat: Some(seat),
            member: member.into(),
            logger,
        })
    }
}

impl WindowsInput {
    #[cfg(test)]
    fn open(logger: Logger) -> ProviderResult<Self> {
        DesktopInput::default().attach("single", logger)
    }

    fn inject(&mut self, event: InputEvent) -> io::Result<Option<&'static str>> {
        match event {
            InputEvent::Key { usage, pressed } => {
                let Some(vk) = virtual_key(usage) else {
                    return Ok(Some("The HID keyboard usage has no Windows key mapping"));
                };
                self.set_held(HeldInput::Key(vk), pressed)
            }
            InputEvent::PointerButton { usage, pressed } => {
                if button(usage).is_none() {
                    return Ok(Some(
                        "The Windows desktop route supports five mouse buttons",
                    ));
                }
                self.set_held(HeldInput::Button(usage), pressed)
            }
            InputEvent::PointerMove { dx, dy } => {
                send(&[mouse(MOUSEEVENTF_MOVE, dx, dy, 0)])?;
                Ok(None)
            }
            InputEvent::Scroll {
                horizontal,
                vertical,
            } => {
                let scroll = [
                    (MOUSEEVENTF_WHEEL, vertical),
                    (MOUSEEVENTF_HWHEEL, horizontal),
                ];
                let inputs = scroll
                    .into_iter()
                    .filter(|&(_, amount)| amount != 0)
                    .map(|(flag, amount)| mouse(flag, 0, 0, amount as u32))
                    .collect::<Vec<_>>();
                send(&inputs)?;
                Ok(None)
            }
            InputEvent::GamepadArrival { .. }
            | InputEvent::GamepadConnected { .. }
            | InputEvent::GamepadState { .. }
            | InputEvent::GamepadButton { .. }
            | InputEvent::GamepadAxis { .. }
            | InputEvent::GamepadTouch { .. }
            | InputEvent::GamepadMotion { .. }
            | InputEvent::GamepadBattery { .. } => {
                Ok(Some("No Windows virtual gamepad provider is available"))
            }
            _ => Ok(Some("The input event has no Windows desktop mapping")),
        }
    }

    fn set_held(&mut self, control: HeldInput, pressed: bool) -> io::Result<Option<&'static str>> {
        if self.held.contains(&control) == pressed {
            return Ok(None);
        }
        let route = self.seat.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        let mut seat = route.lock().unwrap_or_else(|e| e.into_inner());
        if pressed {
            if let Some(owners) = seat.presses.get_mut(&control) {
                *owners += 1;
            } else {
                // Never take ownership of a physically held local control.
                if unsafe { GetAsyncKeyState(i32::from(control.virtual_key().0)) } < 0 {
                    return Ok(Some("That key or button is already held on the desktop"));
                }
                send(&[control.event(true)])?;
                seat.presses.insert(control, 1);
            }
            self.held.insert(control);
        } else {
            let owners = seat
                .presses
                .get_mut(&control)
                .ok_or(io::ErrorKind::InvalidData)?;
            if *owners == 1 {
                send(&[control.event(false)])?;
                seat.presses.remove(&control);
            } else {
                *owners -= 1;
            }
            self.held.remove(&control);
        }
        Ok(None)
    }
}

impl InputProvider for WindowsInput {
    fn apply(&mut self, event: InputEvent, decision: &mut Decision) -> ProviderResult<()> {
        match self.inject(event) {
            Ok(None) => {
                decision.fulfill(());
                Ok(())
            }
            Ok(Some(cause)) => {
                *decision = Decision::explained(
                    &self.logger,
                    Warning::new(
                        "Windows desktop input unavailable",
                        cause,
                        "This event was skipped and supported inputs remain available",
                    )
                    .for_operation("moonlight.input", FailureAction::Degrade),
                );
                Ok(())
            }
            Err(error) => {
                *decision = Decision::explained(
                    &self.logger,
                    Warning::new(
                        "Windows desktop input failed",
                        &error.to_string(),
                        "Windows did not accept all requested input events",
                    )
                    .for_operation("moonlight.input", FailureAction::FailOperation),
                );
                Err(error.into())
            }
        }
    }

    fn cleanup(&mut self) -> CleanupResult {
        let Some(seat) = self.seat.clone() else {
            return Ok(());
        };
        let mut failed = 0;
        for control in self.held.clone() {
            if self.set_held(control, false).is_err() {
                failed += 1;
            }
        }
        self.seat.take();
        let mut state = seat.lock().unwrap_or_else(|e| e.into_inner());
        state.members.remove(&self.member);
        if failed != 0 {
            state.fenced = true;
            return Err(CleanupFailure::new(format!(
                "Windows did not accept {failed} held input releases"
            )));
        }
        Ok(())
    }
}

impl HeldInput {
    fn virtual_key(self) -> VIRTUAL_KEY {
        match self {
            Self::Key(vk) => VIRTUAL_KEY(vk),
            Self::Button(usage) => button(usage).unwrap().0,
        }
    }

    fn event(self, pressed: bool) -> INPUT {
        match self {
            Self::Key(vk) => keyboard(vk, pressed),
            Self::Button(usage) => {
                let (_, down, up, data) = button(usage).unwrap();
                mouse(if pressed { down } else { up }, 0, 0, data)
            }
        }
    }
}

fn virtual_key(usage: u16) -> Option<u16> {
    Some(match usage {
        224 => VK_LCONTROL.0,
        225 => VK_LSHIFT.0,
        226 => VK_LMENU.0,
        _ => u16::from(KEYS.iter().find(|&&(_, hid, _)| hid == usage)?.0),
    })
}

fn button(usage: u16) -> Option<(VIRTUAL_KEY, MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS, u32)> {
    Some(match usage {
        1 => (VK_LBUTTON, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
        2 => (VK_MBUTTON, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
        3 => (VK_RBUTTON, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
        4 => (VK_XBUTTON1, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
        5 => (VK_XBUTTON2, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
        _ => return None,
    })
}

fn keyboard(vk: u16, pressed: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS::default();
    if !pressed {
        flags |= KEYEVENTF_KEYUP;
    }
    // Use virtual keys so Windows applies the destination keyboard layout.
    // Navigation keys, right Ctrl/Alt, and the other E0 keys use extended form.
    if matches!(vk, 0x21..=0x28 | 0x2c..=0x2e | 0x5b..=0x5c | 0x6f | 0x90 | 0xa3 | 0xa5) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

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

fn send(inputs: &[INPUT]) -> io::Result<()> {
    if inputs.is_empty() {
        return Ok(());
    }
    let count = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if count as usize == inputs.len() {
        Ok(())
    } else {
        // SendInput can reject input without reporting a specific cause.
        Err(io::Error::other(format!(
            "SendInput accepted {count} of {} events on the interactive desktop",
            inputs.len()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::outcome::Disposition;

    #[test]
    #[ignore = "requires a disposable interactive Windows desktop"]
    fn apollo_two_viewers_release_their_own_presses() {
        let desktop = DesktopInput::default();
        let logger = Logger::new(|_| Ok(()));
        let mut first = desktop.attach("first", logger.clone()).unwrap();
        let mut second = desktop.attach("second", logger.clone()).unwrap();
        assert!(desktop.attach("first", logger.clone()).is_err());
        assert!(WindowsInput::open(logger.clone()).is_err());
        let control = HeldInput::Key(VK_F19.0);
        for device in [&mut first, &mut second] {
            assert!(device.set_held(control, true).unwrap().is_none());
            assert!(device.set_held(control, true).unwrap().is_none());
        }
        let owners = |input: &WindowsInput| {
            input
                .seat
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .presses
                .get(&control)
                .copied()
                .unwrap_or(0)
        };
        assert_eq!(owners(&first), 2);
        first.cleanup().unwrap();
        assert_eq!(owners(&second), 1);
        let mut replacement = desktop.attach("first", logger.clone()).unwrap();
        replacement.set_held(control, false).unwrap();
        assert_eq!(owners(&second), 1);
        replacement.cleanup().unwrap();
        assert!(WindowsInput::open(logger.clone()).is_err());
        second.cleanup().unwrap();
        WindowsInput::open(logger).unwrap().cleanup().unwrap();
    }

    #[test]
    fn windows_input_degrades_gamepad_and_releases_only_its_own_controls() {
        let logger = Logger::new(|_| Ok(()));
        let mut input = WindowsInput::open(logger.clone()).unwrap();
        assert!(WindowsInput::open(logger.clone()).is_err());

        let mut decision = Decision::default();
        input
            .apply(InputEvent::GamepadArrival { pad: 0 }, &mut decision)
            .unwrap();
        assert_eq!(
            decision.disposition(),
            Disposition::Changed(FailureAction::Degrade)
        );
        assert!(decision.explanation().is_some());

        // A release with no earlier press is acknowledged and emits no Win32 input.
        input
            .apply(
                InputEvent::Key {
                    usage: 4,
                    pressed: false,
                },
                &mut decision,
            )
            .unwrap();
        assert_eq!(decision.disposition(), Disposition::Fulfilled);
        assert!(input.held.is_empty());
        input.cleanup().unwrap();
        WindowsInput::open(logger).unwrap().cleanup().unwrap();
    }
}
