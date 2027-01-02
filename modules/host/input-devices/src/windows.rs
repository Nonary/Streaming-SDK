#![allow(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex, Weak};

use streaming_host_sdk::lifecycle::{CleanupFailure, CleanupResult, ResourceClaim, ResourceReuse};
use streaming_host_sdk::logging::{FailureAction, Logger, Warning};
use streaming_host_sdk::outcome::Decision;
use streaming_host_sdk::stream::{InputEvent, InputProvider, ProviderResult};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use super::keys;
use streaming_host_device_output::desktop::{Desktop, Event};

// SendInput targets one desktop. The host owns its single SDK claim.
// Within that claim we track independent device presses. The last device
// to release a control emits the up event, including on provider cleanup.
#[derive(Clone, Default)]
pub struct DesktopInput(Arc<Mutex<Weak<Route>>>);

// All viewers of one desktop keep a single provider until the last control
// is released. A selected update can only take effect on the next route.
struct Route {
    output: Desktop,
    state: Mutex<Seat>,
}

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
    seat: Option<Arc<Route>>,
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
            let output = Desktop::selected().unwrap_or_else(|_| {
                let _ = logger.log_warning(
                    "Desktop input update unavailable",
                    "The selected Windows input module could not be verified or loaded",
                    "This desktop uses the bundled keyboard and mouse provider",
                );
                Desktop::default()
            });
            let seat = Arc::new(Route {
                output,
                state: Mutex::new(Seat {
                    claim: Some(claim),
                    members: BTreeSet::new(),
                    presses: BTreeMap::new(),
                    fenced: false,
                }),
            });
            *route = Arc::downgrade(&seat);
            seat
        };
        drop(route);
        {
            let mut state = seat.state.lock().unwrap_or_else(|e| e.into_inner());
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
            InputEvent::Text(text) => {
                // Mirror Vibepollo's UTF-16 KEYEVENTF_UNICODE injection: send all down events
                // followed by all up events so ASCII, Unicode, and emoji surrogate pairs work.
                let output = self.output()?;
                let (units, count) = utf16_units(text.as_str());
                for &unit in &units[..count] {
                    output.send(Event::unicode(unit, true))?;
                }
                for &unit in &units[..count] {
                    output.send(Event::unicode(unit, false))?;
                }
                Ok(None)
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
                self.output()?.send(Event::motion(dx, dy))?;
                Ok(None)
            }
            InputEvent::Scroll {
                horizontal,
                vertical,
            } => {
                self.output()?.send(Event::wheel(horizontal, vertical))?;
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

    fn output(&self) -> io::Result<&Desktop> {
        Ok(&self
            .seat
            .as_ref()
            .ok_or(io::ErrorKind::NotConnected)?
            .output)
    }

    fn set_held(&mut self, control: HeldInput, pressed: bool) -> io::Result<Option<&'static str>> {
        if self.held.contains(&control) == pressed {
            return Ok(None);
        }
        let route = self.seat.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        let mut seat = route.state.lock().unwrap_or_else(|e| e.into_inner());
        if pressed {
            if let Some(owners) = seat.presses.get_mut(&control) {
                *owners += 1;
            } else {
                // Never take ownership of a physically held local control.
                if unsafe { GetAsyncKeyState(i32::from(control.virtual_key().0)) } < 0 {
                    return Ok(Some("That key or button is already held on the desktop"));
                }
                route.output.send(control.event(true))?;
                seat.presses.insert(control, 1);
            }
            self.held.insert(control);
        } else {
            let owners = seat
                .presses
                .get_mut(&control)
                .ok_or(io::ErrorKind::InvalidData)?;
            if *owners == 1 {
                route.output.send(control.event(false))?;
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
        let mut state = seat.state.lock().unwrap_or_else(|e| e.into_inner());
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
            Self::Button(usage) => button(usage).unwrap(),
        }
    }

    fn event(self, pressed: bool) -> Event {
        match self {
            Self::Key(vk) => Event::key(vk, pressed),
            Self::Button(usage) => Event::button(usage, pressed),
        }
    }
}

fn virtual_key(usage: u16) -> Option<u16> {
    Some(match usage {
        224 => VK_LCONTROL.0,
        225 => VK_LSHIFT.0,
        226 => VK_LMENU.0,
        _ => u16::from(keys().iter().find(|&&(_, hid, _)| hid == usage)?.0),
    })
}

fn button(usage: u16) -> Option<VIRTUAL_KEY> {
    Some(match usage {
        1 => VK_LBUTTON,
        2 => VK_MBUTTON,
        3 => VK_RBUTTON,
        4 => VK_XBUTTON1,
        5 => VK_XBUTTON2,
        _ => return None,
    })
}

fn utf16_units(text: &str) -> ([u16; streaming_host_sdk::stream::KeyboardText::MAX_BYTES], usize) {
    let mut units = [0u16; streaming_host_sdk::stream::KeyboardText::MAX_BYTES];
    let mut count = 0;
    for unit in text.encode_utf16() {
        if count < units.len() {
            units[count] = unit;
            count += 1;
        }
    }
    (units, count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use streaming_host_sdk::outcome::Disposition;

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
                .state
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
        // Verify UTF-16 encoding covers ASCII, BMP, and surrogate pairs without typing on the live desktop.
        let (units, count) = utf16_units("aé🍎");
        assert_eq!(count, 4);
        assert_eq!(&units[..2], &['a' as u16, 'é' as u16]);
        assert!(input.held.is_empty());
        input.cleanup().unwrap();
        WindowsInput::open(logger).unwrap().cleanup().unwrap();
    }
}
