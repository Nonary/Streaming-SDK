//! SDL2 is already shipped with the viewer. Use its mapped buttons (A/B/X/Y
//! are positional) and let the existing GameStream sink present player one.
use super::{Contact, Family, Pad, Sample, TOUCHPAD_CLICK, Touchpad};
use sdl2::sys::{self, SDL_GameControllerAxis as Axis, SDL_GameControllerButton as Button, SDL_GameControllerType as Type};
use std::{ffi::CStr, ptr::NonNull};

#[cfg(sdl_controllers)]
unsafe extern "C" {
    fn ml_pad_feedback_select(
        handle: *mut sys::SDL_GameController,
        is_dualsense: i32,
        capabilities: *mut u16,
        owner: *mut u64,
    );
    fn ml_pad_feedback_remove(handle: *mut sys::SDL_GameController);
    fn ml_pad_feedback_reset();
    fn ml_pad_motion_rate(kind: u8) -> u16;
}

struct Controller {
    id: sys::SDL_JoystickID,
    handle: NonNull<sys::SDL_GameController>,
    family: Family,
    label: &'static str,
    #[cfg(sdl_controllers)]
    sensors: [Sensor; 2],
}

#[cfg(sdl_controllers)]
#[derive(Default)]
struct Sensor {
    rate: u16,
    next: Option<std::time::Instant>,
    value: Option<[f32; 3]>,
}

#[cfg(sdl_controllers)]
impl Sensor {
    fn read(&mut self, handle: *mut sys::SDL_GameController, i: usize) -> Option<[f32; 3]> {
        use sys::{SDL_SensorType::*, SDL_bool::*};
        use std::time::{Duration, Instant};
        let kind = [SDL_SENSOR_ACCEL, SDL_SENSOR_GYRO][i];
        let rate = unsafe { ml_pad_motion_rate(i as u8 + 1) };
        if rate != self.rate {
            self.rate = rate;
            self.next = None;
            self.value = None;
        }
        if unsafe { sys::SDL_GameControllerHasSensor(handle, kind) } != SDL_TRUE {
            return None;
        }
        let enabled = unsafe { sys::SDL_GameControllerIsSensorEnabled(handle, kind) } == SDL_TRUE;
        if (rate != 0) != enabled {
            self.next = None;
            self.value = None;
            let enable = if rate != 0 { SDL_TRUE } else { SDL_FALSE };
            if unsafe { sys::SDL_GameControllerSetSensorEnabled(handle, kind, enable) } != 0 {
                return None;
            }
        }
        if rate == 0 {
            return None;
        }
        let now = Instant::now();
        if self.next.is_none_or(|time| now >= time) {
            // Match M6's millisecond decimation and axis units.
            self.next = Some(now + Duration::from_millis(1000u64.div_ceil(rate.into())));
            let mut value = [0.0f32; 3];
            if unsafe { sys::SDL_GameControllerGetSensorData(handle, kind, value.as_mut_ptr(), 3) } == 0 {
                self.value = Some(if i == 1 { value.map(f32::to_degrees) } else { value });
            }
        }
        self.value
    }
}

#[cfg(sdl_controllers)]
fn battery(level: sys::SDL_JoystickPowerLevel) -> Option<(u8, u8)> {
    use sys::SDL_JoystickPowerLevel::*;
    // M6's SDL2 mapping: there is no exact percentage, particularly on USB.
    Some(match level {
        SDL_JOYSTICK_POWER_UNKNOWN => (0, 255),
        SDL_JOYSTICK_POWER_WIRED => (3, 255),
        SDL_JOYSTICK_POWER_EMPTY => (2, 5),
        SDL_JOYSTICK_POWER_LOW => (2, 20),
        SDL_JOYSTICK_POWER_MEDIUM => (2, 50),
        SDL_JOYSTICK_POWER_FULL => (2, 90),
        _ => return None,
    })
}

const DUALSENSE: &str = "SDL DualSense";

fn identity(kind: Type, vendor: u16, product: u16) -> (Family, &'static str) {
    use Type::*;
    // Some SDL builds expose a generic mapping for these Sony devices.
    if vendor == 0x054c && matches!(product, 0x0ce6 | 0x0df2) {
        return (Family::PlayStation, DUALSENSE);
    }
    match kind {
        SDL_CONTROLLER_TYPE_XBOX360 | SDL_CONTROLLER_TYPE_XBOXONE => (Family::Xbox, "SDL Xbox"),
        SDL_CONTROLLER_TYPE_PS3 => (Family::PlayStation, "SDL DualShock 3"),
        SDL_CONTROLLER_TYPE_PS4 => (Family::PlayStation, "SDL DualShock 4"),
        SDL_CONTROLLER_TYPE_PS5 => (Family::PlayStation, DUALSENSE),
        SDL_CONTROLLER_TYPE_NINTENDO_SWITCH_PRO => (Family::Nintendo, "SDL Switch Pro"),
        SDL_CONTROLLER_TYPE_NINTENDO_SWITCH_JOYCON_LEFT
        | SDL_CONTROLLER_TYPE_NINTENDO_SWITCH_JOYCON_RIGHT
        | SDL_CONTROLLER_TYPE_NINTENDO_SWITCH_JOYCON_PAIR => (Family::Nintendo, "SDL Joy-Con"),
        _ => (Family::Unknown, "SDL mapped gamepad"),
    }
}

impl Controller {
    fn read(&self) -> Pad {
        const BUTTONS: [(Button, u32); 15] = [
            (Button::SDL_CONTROLLER_BUTTON_DPAD_UP, 0x0001),
            (Button::SDL_CONTROLLER_BUTTON_DPAD_DOWN, 0x0002),
            (Button::SDL_CONTROLLER_BUTTON_DPAD_LEFT, 0x0004),
            (Button::SDL_CONTROLLER_BUTTON_DPAD_RIGHT, 0x0008),
            (Button::SDL_CONTROLLER_BUTTON_START, 0x0010),
            (Button::SDL_CONTROLLER_BUTTON_BACK, 0x0020),
            (Button::SDL_CONTROLLER_BUTTON_LEFTSTICK, 0x0040),
            (Button::SDL_CONTROLLER_BUTTON_RIGHTSTICK, 0x0080),
            (Button::SDL_CONTROLLER_BUTTON_LEFTSHOULDER, 0x0100),
            (Button::SDL_CONTROLLER_BUTTON_RIGHTSHOULDER, 0x0200),
            (Button::SDL_CONTROLLER_BUTTON_A, 0x1000),
            (Button::SDL_CONTROLLER_BUTTON_B, 0x2000),
            (Button::SDL_CONTROLLER_BUTTON_X, 0x4000),
            (Button::SDL_CONTROLLER_BUTTON_Y, 0x8000),
            (Button::SDL_CONTROLLER_BUTTON_TOUCHPAD, TOUCHPAD_CLICK),
        ];
        let mut buttons = 0;
        let handle = self.handle.as_ptr();
        // SAFETY: the handle is owned by this controller and remains open
        // throughout the sample. SDL's joystick lock keeps the sample coherent.
        for (button, bit) in BUTTONS {
            if unsafe { sys::SDL_GameControllerGetButton(handle, button) } != 0 {
                buttons |= bit;
            }
        }
        let axis = |a| unsafe { sys::SDL_GameControllerGetAxis(handle, a) };
        let trigger = |a| ((i32::from(axis(a)).max(0) * 255 + 16383) / 32767) as u8;
        Pad {
            buttons,
            lt: trigger(Axis::SDL_CONTROLLER_AXIS_TRIGGERLEFT),
            rt: trigger(Axis::SDL_CONTROLLER_AXIS_TRIGGERRIGHT),
            lx: axis(Axis::SDL_CONTROLLER_AXIS_LEFTX),
            ly: axis(Axis::SDL_CONTROLLER_AXIS_LEFTY).saturating_neg(),
            rx: axis(Axis::SDL_CONTROLLER_AXIS_RIGHTX),
            ry: axis(Axis::SDL_CONTROLLER_AXIS_RIGHTY).saturating_neg(),
        }
    }
    fn touchpad(&self) -> Option<Touchpad> {
        let handle = self.handle.as_ptr();
        // Sony pads have one touch surface with up to two simultaneous fingers.
        if self.family != Family::PlayStation
            || unsafe { sys::SDL_GameControllerGetNumTouchpads(handle) } <= 0
        {
            return None;
        }
        let count = unsafe { sys::SDL_GameControllerGetNumTouchpadFingers(handle, 0) };
        let fingers = std::array::from_fn(|i| {
            if i as i32 >= count {
                return None;
            }
            let mut down = 0;
            let mut contact = Contact { x: 0.0, y: 0.0, pressure: 0.0 };
            let result = unsafe {
                sys::SDL_GameControllerGetTouchpadFinger(
                    handle, 0, i as i32, &mut down,
                    &mut contact.x, &mut contact.y, &mut contact.pressure,
                )
            };
            (result == 0 && down != 0).then_some(contact)
        });
        Some(Touchpad { device: self.id, fingers })
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        // SAFETY: close exactly the reference obtained in SDL_GameControllerOpen.
        unsafe {
            #[cfg(sdl_controllers)]
            ml_pad_feedback_remove(self.handle.as_ptr());
            sys::SDL_GameControllerClose(self.handle.as_ptr());
        }
    }
}

struct JoystickLock;
impl JoystickLock {
    fn acquire() -> Self {
        unsafe { sys::SDL_LockJoysticks() };
        Self
    }
}
impl Drop for JoystickLock {
    fn drop(&mut self) {
        unsafe { sys::SDL_UnlockJoysticks() };
    }
}

pub struct Pads {
    controllers: Vec<Controller>,
    #[cfg(sdl_controllers)]
    selected: Option<sys::SDL_JoystickID>,
}
impl Pads {
    pub fn open() -> Result<Self, String> {
        // SDL's Android joystick driver calls Java during initialization.
        // SDL_SetMainReady alone does not provide a JVM in a native process.
        #[cfg(target_os = "android")]
        if !crate::android::has_jvm() {
            return Err("Android gamepad capture requires SDL initialized by a JVM".into());
        }
        // The viewer opens, polls and drops these handles on its SDL event
        // thread; the transport worker receives only plain sampled state.
        // Still read physical state in the background for the local chord.
        unsafe {
            sys::SDL_SetHint(
                sys::SDL_HINT_JOYSTICK_ALLOW_BACKGROUND_EVENTS
                    .as_ptr()
                    .cast(),
                c"1".as_ptr(),
            );
            // DualSense over Bluetooth needs enhanced reports for touch.
            // Set the SDL2 hint (also understood by SDL2-compat) before opening pads.
            sys::SDL_SetHint(sys::SDL_HINT_JOYSTICK_HIDAPI_PS4_RUMBLE.as_ptr().cast(), c"1".as_ptr());
            sys::SDL_SetHint(sys::SDL_HINT_JOYSTICK_HIDAPI_PS5_RUMBLE.as_ptr().cast(), c"1".as_ptr());
            sys::SDL_SetHint(c"SDL_JOYSTICK_ENHANCED_REPORTS".as_ptr(), c"1".as_ptr());
            if sys::SDL_InitSubSystem(sys::SDL_INIT_GAMECONTROLLER) != 0 {
                return Err(CStr::from_ptr(sys::SDL_GetError())
                    .to_string_lossy()
                    .into_owned());
            }
            // Don't disable the entire joystick/gamepad event groups: SDL2
            // maps that to SDL3's flags, including device add/remove events.
            // The viewer drains events; polling below still reads the state.
        }
        Ok(Self { controllers: Vec::new(), #[cfg(sdl_controllers)] selected: None })
    }

    pub fn read(&mut self) -> (Sample, Option<&'static str>) {
        self.read_matching(|_| true)
    }

    fn read_matching(
        &mut self,
        matches: impl Fn(sys::SDL_JoystickID) -> bool,
    ) -> (Sample, Option<&'static str>) {
        // SAFETY: the subsystem is live; update cached state and discover
        // hotplug explicitly. Lock device indexes across enumeration and open.
        unsafe { sys::SDL_GameControllerUpdate() };
        let lock = JoystickLock::acquire();
        // Retiring feedback can join the PCM worker, which may be using SDL.
        let retired: Vec<_> = self.controllers.extract_if(.., |pad| unsafe {
            sys::SDL_GameControllerGetAttached(pad.handle.as_ptr()) != sys::SDL_bool::SDL_TRUE
        }).collect();
        for index in 0..unsafe { sys::SDL_NumJoysticks() } {
            let id = unsafe { sys::SDL_JoystickGetDeviceInstanceID(index) };
            if id < 0
                || !matches(id)
                || self.controllers.iter().any(|pad| pad.id == id)
                || unsafe { sys::SDL_IsGameController(index) != sys::SDL_bool::SDL_TRUE }
            {
                continue;
            }
            if let Some(handle) = NonNull::new(unsafe { sys::SDL_GameControllerOpen(index) }) {
                let (family, label) = unsafe {
                    identity(
                        sys::SDL_GameControllerGetType(handle.as_ptr()),
                        sys::SDL_GameControllerGetVendor(handle.as_ptr()),
                        sys::SDL_GameControllerGetProduct(handle.as_ptr()),
                    )
                };
                self.controllers.push(Controller {
                    id, handle, family, label,
                    #[cfg(sdl_controllers)]
                    sensors: Default::default(),
                });
            }
        }
        let mut sample = Sample::default();
        // Prefer identifiable PlayStation/Nintendo pads over an idle
        // built-in Xbox-style pad. Keep the first pad within each tier.
        let mut selected = None;
        #[cfg(sdl_controllers)]
        { self.selected = None; }
        let mut priority = 0;
        for pad in &self.controllers {
            let rank = match pad.family {
                Family::PlayStation if pad.label == DUALSENSE => 3,
                Family::PlayStation | Family::Nintendo => 2,
                _ => 1,
            };
            let prefer = rank > priority;
            sample.add(pad.read(), pad.family, prefer);
            if selected.is_none() || prefer {
                sample.touchpad = pad.touchpad();
                selected = Some(pad.label);
                #[cfg(sdl_controllers)]
                { self.selected = Some(pad.id); }
                priority = rank;
            }
        }
        drop(lock);
        drop(retired);
        (sample, selected)
    }

    #[cfg(sdl_controllers)]
    pub fn feedback(&mut self) -> super::Feedback {
        let selected = self.controllers.iter_mut().find(|pad| Some(pad.id) == self.selected);
        let (handle, dualsense) = selected.as_ref().map_or((std::ptr::null_mut(), false), |pad| {
            (pad.handle.as_ptr(), pad.label == DUALSENSE)
        });
        let mut result = super::Feedback::default();
        // The viewer alone owns the handle. Never open endpoints while holding
        // the joystick lock (the PCM backend may call back into SDL).
        unsafe {
            ml_pad_feedback_select(handle, dualsense.into(), &mut result.caps, &mut result.speaker_owner);
        }
        if let Some(pad) = selected {
            result.motion = std::array::from_fn(|i| pad.sensors[i].read(handle, i));
            result.battery = battery(unsafe {
                sys::SDL_JoystickCurrentPowerLevel(sys::SDL_GameControllerGetJoystick(handle))
            });
        }
        result
    }
}

impl Drop for Pads {
    fn drop(&mut self) {
        #[cfg(sdl_controllers)]
        unsafe { ml_pad_feedback_reset() };
        self.controllers.clear();
        unsafe { sys::SDL_QuitSubSystem(sys::SDL_INIT_GAMECONTROLLER) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct VirtualPad {
        id: sys::SDL_JoystickID,
        handle: *mut sys::SDL_Joystick,
    }

    impl VirtualPad {
        fn attach(dualsense: bool) -> Self {
            // SDL requires the descriptor to be zeroed before setting fields.
            let mut desc: sys::SDL_VirtualJoystickDesc = unsafe { std::mem::zeroed() };
            desc.version = sys::SDL_VIRTUAL_JOYSTICK_DESC_VERSION as u16;
            desc.type_ = sys::SDL_JoystickType::SDL_JOYSTICK_TYPE_GAMECONTROLLER as u16;
            desc.naxes = Axis::SDL_CONTROLLER_AXIS_MAX as u16;
            desc.nbuttons = Button::SDL_CONTROLLER_BUTTON_MAX as u16;
            desc.name = if dualsense {
                c"Fixture DualSense"
            } else {
                c"Fixture handheld"
            }
            .as_ptr();
            if dualsense {
                desc.vendor_id = 0x054c;
                desc.product_id = 0x0ce6;
            }
            let _lock = JoystickLock::acquire();
            let index = unsafe { sys::SDL_JoystickAttachVirtualEx(&desc) };
            assert!(index >= 0);
            let handle = unsafe { sys::SDL_JoystickOpen(index) };
            assert!(!handle.is_null());
            Self {
                id: unsafe { sys::SDL_JoystickInstanceID(handle) },
                handle,
            }
        }

        fn press(&self, button: Button) {
            assert_eq!(
                unsafe { sys::SDL_JoystickSetVirtualButton(self.handle, button as i32, 1) },
                0
            );
        }

        fn axis(&self, axis: Axis, value: i16) {
            assert_eq!(
                unsafe { sys::SDL_JoystickSetVirtualAxis(self.handle, axis as i32, value) },
                0
            );
        }
    }

    impl Drop for VirtualPad {
        fn drop(&mut self) {
            let _lock = JoystickLock::acquire();
            let index = (0..unsafe { sys::SDL_NumJoysticks() })
                .find(|&i| unsafe { sys::SDL_JoystickGetDeviceInstanceID(i) } == self.id);
            unsafe {
                sys::SDL_JoystickClose(self.handle);
                if let Some(index) = index {
                    sys::SDL_JoystickDetachVirtual(index);
                }
            }
        }
    }

    #[cfg(sdl_controllers)]
    #[test]
    fn battery_states_match_m6() {
        use sys::SDL_JoystickPowerLevel::*;
        assert_eq!(battery(SDL_JOYSTICK_POWER_UNKNOWN), Some((0, 255)));
        assert_eq!(battery(SDL_JOYSTICK_POWER_WIRED), Some((3, 255)));
        assert_eq!(battery(SDL_JOYSTICK_POWER_EMPTY), Some((2, 5)));
        assert_eq!(battery(SDL_JOYSTICK_POWER_LOW), Some((2, 20)));
        assert_eq!(battery(SDL_JOYSTICK_POWER_MEDIUM), Some((2, 50)));
        assert_eq!(battery(SDL_JOYSTICK_POWER_FULL), Some((2, 90)));
    }

    #[test]
    fn identifies_supported_families_and_does_not_guess_unknown_pads() {
        use Type::*;
        let cases = [
            (SDL_CONTROLLER_TYPE_XBOX360, Family::Xbox, "SDL Xbox"),
            (SDL_CONTROLLER_TYPE_XBOXONE, Family::Xbox, "SDL Xbox"),
            (SDL_CONTROLLER_TYPE_PS3, Family::PlayStation, "SDL DualShock 3"),
            (SDL_CONTROLLER_TYPE_PS4, Family::PlayStation, "SDL DualShock 4"),
            (SDL_CONTROLLER_TYPE_PS5, Family::PlayStation, DUALSENSE),
            (SDL_CONTROLLER_TYPE_NINTENDO_SWITCH_PRO, Family::Nintendo, "SDL Switch Pro"),
            (SDL_CONTROLLER_TYPE_NINTENDO_SWITCH_JOYCON_LEFT, Family::Nintendo, "SDL Joy-Con"),
            (SDL_CONTROLLER_TYPE_NINTENDO_SWITCH_JOYCON_RIGHT, Family::Nintendo, "SDL Joy-Con"),
            (SDL_CONTROLLER_TYPE_NINTENDO_SWITCH_JOYCON_PAIR, Family::Nintendo, "SDL Joy-Con"),
            (SDL_CONTROLLER_TYPE_UNKNOWN, Family::Unknown, "SDL mapped gamepad"),
        ];
        for (kind, family, label) in cases {
            assert_eq!(identity(kind, 0, 0), (family, label));
        }
        assert_eq!(identity(SDL_CONTROLLER_TYPE_UNKNOWN, 0x054c, 0x0ce6), (Family::PlayStation, DUALSENSE));
    }

    #[cfg(target_os = "android")]
    #[test]
    fn android_controller_capture_respects_jvm_availability() {
        use crate::input::{Capture, Source};
        if crate::android::has_jvm() {
            return maps_dualsense_and_switches_player_one_on_hotplug();
        }
        assert!(matches!(Pads::open(), Err(reason) if reason.contains("JVM")));
        // Desktop mappings can still supply virtual buttons without a local pad.
        let (mut capture, mut feed, _, launch) =
            Capture::open(Default::default(), true, None, None).unwrap();
        assert_eq!(launch.connected, 0);
        capture.refresh(true, 0x1000).unwrap();
        assert_eq!(feed.sample().primary.unwrap().buttons, 0x1000);
        capture.refresh(true, 0).unwrap();
        assert!(feed.sample().primary.is_none());
    }

    #[cfg_attr(not(target_os = "android"), test)]
    fn maps_dualsense_and_switches_player_one_on_hotplug() {
        let mut capture = Pads::open().unwrap();
        let handheld = VirtualPad::attach(false);
        handheld.press(Button::SDL_CONTROLLER_BUTTON_B);
        let (sample, label) = capture.read_matching(|id| id == handheld.id);
        assert_eq!(label, Some("SDL mapped gamepad"));
        assert_eq!(sample.primary.unwrap().buttons, 0x2000);

        let dualsense = VirtualPad::attach(true);
        let dualsense_id = dualsense.id;
        let handheld_id = handheld.id;
        let matches = |id| id == handheld_id || id == dualsense_id;
        assert_eq!(capture.read_matching(matches).1, Some("SDL DualSense"));
        dualsense.press(Button::SDL_CONTROLLER_BUTTON_A);
        dualsense.press(Button::SDL_CONTROLLER_BUTTON_DPAD_UP);
        dualsense.axis(Axis::SDL_CONTROLLER_AXIS_LEFTX, -12000);
        dualsense.axis(Axis::SDL_CONTROLLER_AXIS_LEFTY, i16::MIN);
        dualsense.axis(Axis::SDL_CONTROLLER_AXIS_RIGHTX, 23000);
        dualsense.axis(Axis::SDL_CONTROLLER_AXIS_RIGHTY, 30000);
        dualsense.axis(Axis::SDL_CONTROLLER_AXIS_TRIGGERLEFT, 0); // halfway on virtual raw axis
        dualsense.axis(Axis::SDL_CONTROLLER_AXIS_TRIGGERRIGHT, i16::MAX);
        let (sample, label) = capture.read_matching(matches);
        assert_eq!(label, Some("SDL DualSense"));
        assert_eq!(
            sample.primary,
            Some(Pad {
                buttons: 0x1001,
                lt: 127,
                rt: 255,
                lx: -12000,
                ly: 32767,
                rx: 23000,
                ry: -30000,
            })
        );
        assert_eq!(sample.family, Family::PlayStation);
        assert!(!sample.disconnect);

        for button in [
            Button::SDL_CONTROLLER_BUTTON_START,
            Button::SDL_CONTROLLER_BUTTON_BACK,
            Button::SDL_CONTROLLER_BUTTON_LEFTSHOULDER,
            Button::SDL_CONTROLLER_BUTTON_RIGHTSHOULDER,
        ] {
            handheld.press(button);
        }
        assert!(capture.read_matching(matches).0.disconnect); // non-primary pad
        drop(dualsense);
        let (sample, label) = capture.read_matching(matches);
        assert_eq!(label, Some("SDL mapped gamepad"));
        assert_eq!(sample.primary.unwrap().buttons, 0x2330);
        assert_eq!(sample.family, Family::Unknown);
        drop(handheld);
        // No attached handles remain, even after SDL reindexes the devices.
        assert!(capture.read_matching(matches).0.primary.is_none());

        let reconnected = VirtualPad::attach(true);
        assert_ne!(reconnected.id, dualsense_id);
        reconnected.press(Button::SDL_CONTROLLER_BUTTON_Y);
        let (sample, label) = capture.read_matching(|id| id == reconnected.id);
        assert_eq!(label, Some("SDL DualSense"));
        assert_eq!(sample.primary.unwrap().buttons, 0x8000);
    }
}
