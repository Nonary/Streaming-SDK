//! Core Graphics event submission for a user-authorized GUI login session.
//! Keep all foreign pointers local. No accessibility requests, event taps,
//! keyboard listeners, pasteboard changes or helper processes are installed.
#![allow(unsafe_code)]

use super::{Control, Device, Event, display_axis};
use std::ffi::c_void;
use std::io;
use std::ptr::{NonNull, null_mut};

#[repr(C)]
#[derive(Clone, Copy)]
struct Point {
    x: f64,
    y: f64,
}

#[repr(C)]
struct Rect {
    origin: Point,
    size: Point,
}

type Raw = *mut c_void;
const HID_STATE: i32 = 1;
const SESSION_STATE: i32 = 0;
const SESSION_TAP: u32 = 1;
const LINE_UNITS: u32 = 1;
const CLICK_COUNT: u32 = 1;
const DELTA_X: u32 = 4;
const DELTA_Y: u32 = 5;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
    fn CGEventSourceButtonState(state: i32, button: u32) -> bool;
    fn CGEventSourceKeyState(state: i32, key: u16) -> bool;
    fn CGEventSourceFlagsState(state: i32) -> u64;
    fn CGEventCreate(source: Raw) -> Raw;
    fn CGEventCreateKeyboardEvent(source: Raw, key: u16, pressed: bool) -> Raw;
    fn CGEventKeyboardSetUnicodeString(event: Raw, len: usize, text: *const u16);
    fn CGEventCreateMouseEvent(source: Raw, kind: u32, position: Point, button: u32) -> Raw;
    fn CGEventCreateScrollWheelEvent2(
        source: Raw,
        units: u32,
        count: u32,
        first: i32,
        second: i32,
        third: i32,
    ) -> Raw;
    fn CGEventSetIntegerValueField(event: Raw, field: u32, value: i64);
    fn CGEventSetFlags(event: Raw, flags: u64);
    fn CGEventGetLocation(event: Raw) -> Point;
    fn CGEventPost(tap: u32, event: Raw);
    fn CGDisplayIsActive(display: u32) -> u32;
    fn CGDisplayBounds(display: u32) -> Rect;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(reference: Raw);
}

/// Preflight macOS Accessibility permission without triggering a prompt.
pub fn desktop_input_available() -> bool {
    // SAFETY: A read-only check with no pointer arguments.
    unsafe { CGPreflightPostEventAccess() }
}

fn check_access() -> io::Result<()> {
    if desktop_input_available() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "macOS Accessibility permission unavailable",
        ))
    }
}

// An owned object returned by a CGEventCreate* function.
struct Owned(NonNull<c_void>);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: Consume this object's unique create retain exactly once.
        unsafe { CFRelease(self.0.as_ptr()) }
    }
}

impl Owned {
    fn new(event: Raw) -> io::Result<Self> {
        NonNull::new(event)
            .map(Self)
            .ok_or_else(|| io::Error::other("Core Graphics could not create an input event"))
    }

    fn field(&self, field: u32, value: i64) {
        // SAFETY: The mutable event lives through the synchronous setter.
        unsafe { CGEventSetIntegerValueField(self.0.as_ptr(), field, value) }
    }

    fn post(&self, flags: u64) {
        // SAFETY: CGEventPost copies the live event to the login session.
        // This API provides no acknowledgment from the destination app.
        unsafe {
            CGEventSetFlags(self.0.as_ptr(), flags);
            CGEventPost(SESSION_TAP, self.0.as_ptr());
        }
    }

    fn key(code: u16, pressed: bool) -> io::Result<Self> {
        // SAFETY: A null source asks Quartz to use the default event source.
        Self::new(unsafe { CGEventCreateKeyboardEvent(null_mut(), code, pressed) })
    }

    fn text(utf16: &[u16], pressed: bool) -> io::Result<Self> {
        let event = Self::key(0, pressed)?;
        // SAFETY: Core Graphics copies precisely this many UTF-16 code units.
        unsafe { CGEventKeyboardSetUnicodeString(event.0.as_ptr(), utf16.len(), utf16.as_ptr()) };
        Ok(event)
    }

    fn mouse(kind: u32, position: Point, button: u32) -> io::Result<Self> {
        // SAFETY: The point is passed by value in Quartz desktop coordinates.
        Self::new(unsafe { CGEventCreateMouseEvent(null_mut(), kind, position, button) })
    }

    fn motion(position: Point, dx: i64, dy: i64, drag: Option<u32>) -> io::Result<Self> {
        let (kind, button) = match drag {
            None => (5, 0),    // mouse moved
            Some(0) => (6, 0), // left dragged
            Some(1) => (7, 1), // right dragged
            Some(other) => (27, other),
        };
        let event = Self::mouse(kind, position, button)?;
        event.field(DELTA_X, dx);
        event.field(DELTA_Y, dy);
        Ok(event)
    }

    fn click(button: u32, pressed: bool, position: Point) -> io::Result<Self> {
        let down = match button {
            0 => 1, // left
            1 => 3, // right
            _ => 25,
        };
        let event = Self::mouse(down + u32::from(!pressed), position, button)?;
        event.field(CLICK_COUNT, 1);
        Ok(event)
    }

    fn wheel(vertical: i32, horizontal: i32) -> io::Result<Self> {
        // SAFETY: Two axes in line units, with the unused third axis zeroed.
        Self::new(unsafe {
            CGEventCreateScrollWheelEvent2(null_mut(), LINE_UNITS, 2, vertical, horizontal, 0)
        })
    }
}

fn cursor() -> io::Result<Point> {
    // SAFETY: A new snapshot has a valid location until we release it.
    let current = Owned::new(unsafe { CGEventCreate(null_mut()) })?;
    Ok(unsafe { CGEventGetLocation(current.0.as_ptr()) })
}

/// Move the mouse within an active display using normalized, inclusive u16
/// coordinates. The host must still verify that this display belongs to the
/// live client and is the same one selected when it admitted the stream.
pub fn position_on_display(display_id: u32, x: u16, y: u16) -> io::Result<()> {
    check_access()?;
    // SAFETY: The display queries accept numeric IDs and return values by copy.
    if display_id == 0 || unsafe { CGDisplayIsActive(display_id) } == 0 {
        return Err(io::ErrorKind::NotConnected.into());
    }
    let bounds = unsafe { CGDisplayBounds(display_id) };
    let target = Point {
        x: display_axis(bounds.origin.x, bounds.size.x, x)?,
        y: display_axis(bounds.origin.y, bounds.size.y, y)?,
    };
    let current = cursor()?;
    // SAFETY: Query only the current flags and five supported mouse buttons.
    let drag = (0..5).find(|&button| unsafe { CGEventSourceButtonState(SESSION_STATE, button) });
    let flags = unsafe { CGEventSourceFlagsState(SESSION_STATE) };
    Owned::motion(
        target,
        (target.x - current.x).round() as i64,
        (target.y - current.y).round() as i64,
        drag,
    )?
    .post(flags);
    Ok(())
}

pub(super) struct Quartz;

impl Device for Quartz {
    fn available(&self) -> bool {
        desktop_input_available()
    }

    fn local_down(&self, control: Control) -> bool {
        // SAFETY: Only check the control requested. Hardware state excludes
        // software events posted downstream at the session tap.
        unsafe {
            match control {
                Control::Key(key) => CGEventSourceKeyState(HID_STATE, key),
                Control::Button(button) => CGEventSourceButtonState(HID_STATE, button),
            }
        }
    }

    fn post(&self, event: Event, flags: u64, drag: Option<u32>) -> io::Result<()> {
        let event = match event {
            Event::Control(Control::Key(key), pressed) => Owned::key(key, pressed)?,
            Event::Control(Control::Button(button), pressed) => {
                Owned::click(button, pressed, cursor()?)?
            }
            Event::Move(dx, dy) => {
                let current = cursor()?;
                let next = Point {
                    x: current.x + f64::from(dx),
                    y: current.y + f64::from(dy),
                };
                Owned::motion(next, i64::from(dx), i64::from(dy), drag)?
            }
            Event::Text(text) => {
                // Build both halves before posting either. A text commit
                // carries no shortcut modifiers and never uses the clipboard.
                let utf16 = text.as_str().encode_utf16().collect::<Vec<_>>();
                let down = Owned::text(&utf16, true)?;
                let up = Owned::text(&utf16, false)?;
                down.post(0);
                up.post(0);
                return Ok(());
            }
            Event::Wheel(vertical, horizontal) => Owned::wheel(vertical, horizontal)?,
        };
        // SAFETY: Preserve modifiers held locally alongside remote ones.
        event.post(flags | unsafe { CGEventSourceFlagsState(HID_STATE) });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" {
        fn CGEventGetIntegerValueField(event: Raw, field: u32) -> i64;
        fn CGEventGetType(event: Raw) -> u32;
        fn CGEventKeyboardGetUnicodeString(
            event: Raw,
            capacity: usize,
            len: *mut usize,
            text: *mut u16,
        );
    }

    #[test]
    fn quartz_events_round_trip_without_posting_to_the_session() {
        let point = Point { x: 40.0, y: 30.0 };
        let drag = Owned::motion(point, -9, 13, Some(1)).unwrap();
        let click = Owned::click(2, false, point).unwrap();
        let wheel = Owned::wheel(-1, 3).unwrap();
        let value: Vec<_> = "A🍎π".encode_utf16().collect();
        let text = Owned::text(&value, true).unwrap();
        let mut copy = [0u16; 32];
        let mut len = 0;
        // SAFETY: All created objects stay alive and the output array has
        // capacity for the requested number of UTF-16 units.
        unsafe {
            assert_eq!(CGEventGetType(drag.0.as_ptr()), 7);
            assert_eq!(CGEventGetIntegerValueField(drag.0.as_ptr(), DELTA_X), -9);
            assert_eq!(CGEventGetIntegerValueField(drag.0.as_ptr(), DELTA_Y), 13);
            assert_eq!(CGEventGetType(click.0.as_ptr()), 26);
            assert_eq!(CGEventGetIntegerValueField(click.0.as_ptr(), 3), 2);
            assert_eq!(CGEventGetIntegerValueField(wheel.0.as_ptr(), 11), -1);
            assert_eq!(CGEventGetIntegerValueField(wheel.0.as_ptr(), 12), 3);
            CGEventKeyboardGetUnicodeString(
                text.0.as_ptr(),
                copy.len(),
                &mut len,
                copy.as_mut_ptr(),
            );
        }
        assert_eq!(&copy[..len], value.as_slice());
    }
}
