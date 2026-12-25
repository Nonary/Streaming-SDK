//! Quartz posts into one login session. One seat owns that destination,
//! with independent held controls and wheel remainders per connection.
//! No virtual HID driver is bundled, so controller input is unsupported.
use super::Packet;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex, Weak};
use vibeshine_sdk::lifecycle::{CleanupFailure, CleanupResult, ResourceClaim, ResourceReuse};
use vibeshine_sdk::logging::{FailureAction, Logger, Warning};
use vibeshine_sdk::outcome::Decision;
use vibeshine_sdk::stream::{InputEvent, InputProvider, KeyboardText, ProviderResult};

#[cfg(target_os = "macos")]
mod quartz;
#[cfg(target_os = "macos")]
pub use quartz::{desktop_input_available, position_on_display};

#[cfg(test)]
mod tests;

pub(super) fn decode_text(bytes: &[u8]) -> Packet {
    match std::str::from_utf8(bytes).ok().and_then(KeyboardText::new) {
        Some(text) => Packet::Event(InputEvent::Text(text)),
        None => Packet::Invalid,
    }
}

/// Share one instance across all connections to the same desktop.
#[derive(Clone, Default)]
pub struct DesktopInput(Arc<Mutex<Weak<Mutex<Seat>>>>);

/// One session-scoped keyboard and mouse provider. Release it on cancellation,
/// disconnect or permission changes, before reusing the same member ID.
pub struct MacInput {
    seat: Option<Arc<Mutex<Seat>>>,
    member: String,
    held: BTreeSet<Control>,
    wheel: [i32; 2],
    reset: bool,
    skipped: Option<(&'static str, Decision)>,
    logger: Logger,
}

struct Seat {
    claim: Option<ResourceClaim>,
    members: BTreeSet<String>,
    presses: BTreeMap<Control, usize>,
    fenced: bool,
    device: Box<dyn Device>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Control {
    Key(u16),
    Button(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Control(Control, bool),
    Text(KeyboardText),
    Move(i32, i32),
    Wheel(i32, i32),
}

trait Device: Send {
    fn available(&self) -> bool;
    fn local_down(&self, control: Control) -> bool;
    fn post(&self, event: Event, flags: u64, drag: Option<u32>) -> io::Result<()>;
}

impl DesktopInput {
    /// Attach a distinct member. A missing Accessibility grant leaves video
    /// running and returns an explained degradation on each attempted input.
    #[cfg(target_os = "macos")]
    pub fn attach(&self, member: &str, logger: Logger) -> ProviderResult<MacInput> {
        self.attach_with(member, logger, "macOS desktop input", quartz::Quartz)
    }

    fn attach_with(
        &self,
        member: &str,
        logger: Logger,
        resource: &str,
        device: impl Device + 'static,
    ) -> ProviderResult<MacInput> {
        let mut route = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let seat = if let Some(existing) = route.upgrade() {
            existing
        } else {
            let claim = ResourceReuse::AfterRelease(resource.to_owned()).claim(&logger)?;
            let seat = Arc::new(Mutex::new(Seat {
                claim: Some(claim),
                members: BTreeSet::new(),
                presses: BTreeMap::new(),
                fenced: false,
                device: Box::new(device),
            }));
            *route = Arc::downgrade(&seat);
            seat
        };
        drop(route);
        {
            let mut state = seat.lock().unwrap_or_else(|e| e.into_inner());
            if state.fenced || !state.members.insert(member.to_owned()) {
                drop(state);
                let _ = logger.log_warning(
                    "macOS desktop input is still reserved",
                    "A live member or an unconfirmed release still owns the route",
                    "The input layer retries without disturbing connected devices",
                );
                return Err(io::Error::from(io::ErrorKind::ResourceBusy).into());
            }
        }
        Ok(MacInput {
            seat: Some(seat),
            member: member.to_owned(),
            held: BTreeSet::new(),
            wheel: [0; 2],
            reset: false,
            skipped: None,
            logger,
        })
    }
}

impl Seat {
    fn post(&self, event: Event) -> io::Result<()> {
        // Event posting is asynchronous. Derive the modifier mask and drag
        // button from accepted presses rather than sampling an older event.
        let mut flags = 0;
        let mut drag = None;
        for &control in self.presses.keys() {
            if event == Event::Control(control, false) {
                continue;
            }
            match control {
                Control::Key(key) => flags |= modifier(key),
                Control::Button(button) if drag.is_none() => drag = Some(button),
                _ => {}
            }
        }
        if let Event::Control(Control::Key(key), true) = event {
            flags |= modifier(key);
        }
        self.device.post(event, flags, drag)
    }

    fn release(&mut self, control: Control) -> io::Result<()> {
        let count = self
            .presses
            .get_mut(&control)
            .ok_or(io::ErrorKind::InvalidData)?;
        if *count > 1 {
            *count -= 1;
        } else {
            if !self.device.available() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            // A physical press made after the remote press now owns the key.
            if !self.device.local_down(control) {
                self.post(Event::Control(control, false))?;
            }
            self.presses.remove(&control);
        }
        Ok(())
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        if !self.fenced
            && self.members.is_empty()
            && self.presses.is_empty()
            && let Some(claim) = self.claim.take()
        {
            claim.confirm_release();
        }
    }
}

impl MacInput {
    fn inject(&mut self, event: InputEvent) -> io::Result<Option<&'static str>> {
        let route = self.seat.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        let mut seat = route.lock().unwrap_or_else(|e| e.into_inner());
        if !seat.device.available() {
            self.reset = true;
            self.wheel = [0; 2];
            return Ok(Some("macOS Accessibility permission is unavailable"));
        }
        if self.reset {
            // Key-up events may have been lost while access was revoked.
            // Retire only this member's old presses, never replay its input.
            while let Some(&control) = self.held.first() {
                seat.release(control)?;
                self.held.remove(&control);
            }
            self.reset = false;
        }
        let (control, pressed) = match event {
            InputEvent::Key { usage, pressed } => {
                let Some(code) = key_code(usage) else {
                    return Ok(Some("This keyboard usage has no macOS key mapping"));
                };
                (Control::Key(code), pressed)
            }
            InputEvent::PointerButton {
                usage: usage @ 1..=5,
                pressed,
            } => {
                // Moonlight uses left, middle, right and two side buttons.
                let button = [0, 2, 1, 3, 4][usize::from(usage - 1)];
                (Control::Button(button), pressed)
            }
            InputEvent::Text(text) => {
                // Quartz uses virtual key zero for committed Unicode text.
                let key = Control::Key(0);
                if seat.presses.contains_key(&key) || seat.device.local_down(key) {
                    return Ok(Some("The text event would release a held key"));
                }
                seat.post(Event::Text(text))?;
                return Ok(None);
            }
            InputEvent::PointerMove { dx, dy } => {
                seat.post(Event::Move(dx, dy))?;
                return Ok(None);
            }
            InputEvent::Scroll {
                horizontal,
                vertical,
            } => {
                let [x, y] = std::array::from_fn(|i| {
                    i64::from(self.wheel[i]) + i64::from([horizontal, vertical][i])
                });
                if x / 120 != 0 || y / 120 != 0 {
                    // Quartz wheel 1 is vertical, wheel 2 is positive left.
                    seat.post(Event::Wheel((y / 120) as i32, -(x / 120) as i32))?;
                }
                self.wheel = [(x % 120) as i32, (y % 120) as i32];
                return Ok(None);
            }
            _ => {
                return Ok(Some(
                    "The macOS desktop provider supports only keyboard and mouse input",
                ));
            }
        };
        if self.held.contains(&control) == pressed {
            return Ok(None);
        }
        if pressed {
            if let Some(count) = seat.presses.get_mut(&control) {
                *count += 1;
            } else {
                if seat.device.local_down(control) {
                    return Ok(Some("The control is already held on the local desktop"));
                }
                seat.post(Event::Control(control, true))?;
                seat.presses.insert(control, 1);
            }
            self.held.insert(control);
        } else {
            seat.release(control)?;
            self.held.remove(&control);
        }
        Ok(None)
    }
}

impl InputProvider for MacInput {
    fn apply(&mut self, event: InputEvent, decision: &mut Decision) -> ProviderResult<()> {
        match self.inject(event) {
            Ok(None) => {
                self.skipped = None;
                decision.fulfill(());
                Ok(())
            }
            Ok(Some(cause)) => {
                if let Some((last, prior)) = &self.skipped
                    && *last == cause
                {
                    *decision = prior.clone();
                    return Ok(());
                }
                *decision = Decision::explained(
                    &self.logger,
                    Warning::new(
                        "macOS desktop input unavailable",
                        cause,
                        "The host skips this event while the stream continues",
                    )
                    .for_operation("moonlight.input", FailureAction::Degrade),
                );
                self.skipped = Some((cause, decision.clone()));
                Ok(())
            }
            Err(error) => {
                *decision = Decision::explained(
                    &self.logger,
                    Warning::new(
                        "macOS desktop input failed",
                        &error.to_string(),
                        "The host could not submit this input to the desktop",
                    )
                    .for_operation("moonlight.input", FailureAction::FailOperation),
                );
                Err(error.into())
            }
        }
    }

    fn cleanup(&mut self) -> CleanupResult {
        let Some(route) = self.seat.take() else {
            return Ok(());
        };
        let mut seat = route.lock().unwrap_or_else(|e| e.into_inner());
        let mut failed = 0;
        for control in std::mem::take(&mut self.held) {
            if seat.release(control).is_err() {
                failed += 1;
            }
        }
        seat.members.remove(&self.member);
        if failed != 0 {
            seat.fenced = true;
            return Err(CleanupFailure::new(format!(
                "macOS could not submit {failed} held input releases"
            )));
        }
        Ok(())
    }
}

impl Drop for MacInput {
    fn drop(&mut self) {
        if self.cleanup().is_err() {
            let _ = self.logger.log_warning(
                "macOS desktop input cleanup incomplete",
                "Held input could not be released on the desktop",
                "The host keeps the device reserved to avoid conflicting input",
            );
        }
    }
}

// Physical USB HID page 7 to macOS virtual keys. The Mac owns the active
// layout. Unmapped keys (such as F21–F24) never alias a different control.
fn key_code(usage: u16) -> Option<u16> {
    let index = usize::from(usage);
    Some(match usage {
        4..=29 => [
            0, 11, 8, 2, 14, 3, 5, 4, 34, 38, 40, 37, 46, 45, 31, 35, 12, 15, 1, 17, 32, 9, 13, 7,
            16, 6,
        ][index - 4],
        30..=39 => [18, 19, 20, 21, 23, 22, 26, 28, 25, 29][index - 30],
        40..=49 => [36, 53, 51, 48, 49, 27, 24, 33, 30, 42][index - 40],
        51..=57 => [41, 39, 50, 43, 47, 44, 57][index - 51],
        58..=69 => [122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111][index - 58],
        73..=82 => [114, 115, 116, 117, 119, 121, 124, 123, 125, 126][index - 73],
        83..=88 => [71, 75, 67, 78, 69, 76][index - 83],
        89..=100 => [83, 84, 85, 86, 87, 88, 89, 91, 92, 82, 65, 10][index - 89],
        104..=111 => [105, 107, 113, 106, 64, 79, 80, 90][index - 104],
        224..=231 => [59, 56, 58, 55, 62, 60, 61, 54][index - 224],
        _ => return None,
    })
}

fn modifier(key: u16) -> u64 {
    match key {
        56 | 60 => 1 << 17, // Shift
        59 | 62 => 1 << 18, // Control
        58 | 61 => 1 << 19, // Option
        55 | 54 => 1 << 20, // Command
        _ => 0,
    }
}

fn display_axis(origin: f64, size: f64, position: u16) -> io::Result<f64> {
    if !origin.is_finite() || !size.is_finite() || size < 1.0 {
        return Err(io::ErrorKind::NotConnected.into());
    }
    Ok(origin + ((size - 1.0) * f64::from(position) / f64::from(u16::MAX)).round())
}
