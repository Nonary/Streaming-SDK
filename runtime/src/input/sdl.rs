//! SDL is already shipped with the viewer. Use its mapped buttons, with the face
//! buttons by label, and let the existing GameStream sink present player one.
use super::{Contact, Family, Pad, Sample, TOUCHPAD_CLICK, Touchpad};
use sdl3::sys::{gamepad::*, hints::*, init::*, joystick::*, power::*, sensor::*};
use std::ptr::NonNull;
use streaming_input::sdl::{SdlGamepad, SdlModel};

#[cfg(sdl_controllers)]
unsafe extern "C" {
    fn ml_pad_feedback_select(
        handle: *mut SDL_Gamepad,
        is_dualsense: i32,
        capabilities: *mut u16,
        owner: *mut u64,
    );
    fn ml_pad_feedback_remove(handle: *mut SDL_Gamepad);
    fn ml_pad_feedback_reset();
    fn ml_pad_motion_rate(kind: u8) -> u16;
}

#[cfg(target_os = "linux")]
mod deck_poll;
#[cfg(target_os = "linux")]
mod linux_touch;

struct Controller {
    #[cfg(target_os = "linux")]
    raw_touch: Option<linux_touch::Reader>,
    #[cfg(target_os = "linux")]
    retry_touch: Option<std::time::Instant>,
    id: SDL_JoystickID,
    handle: NonNull<SDL_Gamepad>,
    model: SdlModel,
    faces: [SDL_GamepadButton; 4],
    #[cfg(sdl_controllers)]
    supported_buttons: u32,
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
    fn read(&mut self, handle: *mut SDL_Gamepad, i: usize) -> Option<[f32; 3]> {
        use std::time::{Duration, Instant};
        let kind = [SDL_SENSOR_ACCEL, SDL_SENSOR_GYRO][i];
        let rate = unsafe { ml_pad_motion_rate(i as u8 + 1) };
        if rate != self.rate {
            self.rate = rate;
            self.next = None;
            self.value = None;
        }
        if !unsafe { SDL_GamepadHasSensor(handle, kind) } {
            return None;
        }
        let enabled = unsafe { SDL_GamepadSensorEnabled(handle, kind) };
        if (rate != 0) != enabled {
            self.next = None;
            self.value = None;
            if !unsafe { SDL_SetGamepadSensorEnabled(handle, kind, rate != 0) } {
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
            if unsafe { SDL_GetGamepadSensorData(handle, kind, value.as_mut_ptr(), 3) } {
                self.value = Some(if i == 1 {
                    value.map(f32::to_degrees)
                } else {
                    value
                });
            }
        }
        self.value
    }
}

#[cfg(sdl_controllers)]
fn battery(state: SDL_PowerState, percent: i32) -> (u8, u8) {
    // M6's coarse levels: many pads report no exact percentage.
    match (state, percent) {
        (SDL_POWERSTATE_NO_BATTERY | SDL_POWERSTATE_CHARGING | SDL_POWERSTATE_CHARGED, _) => {
            (3, 255)
        }
        (SDL_POWERSTATE_ON_BATTERY, 0..=5) => (2, 5),
        (SDL_POWERSTATE_ON_BATTERY, 6..=20) => (2, 20),
        (SDL_POWERSTATE_ON_BATTERY, 21..=70) => (2, 50),
        (SDL_POWERSTATE_ON_BATTERY, 71..) => (2, 90),
        _ => (0, 255),
    }
}

const DUALSENSE: &str = "SDL DualSense";

fn identity(model: SdlModel) -> (Family, &'static str) {
    use SdlModel::*;
    match model {
        Xbox360 | XboxOne | XboxSeries => (Family::Xbox, "SDL Xbox"),
        DualShock3 => (Family::PlayStation, "SDL DualShock 3"),
        DualShock4 => (Family::PlayStation, "SDL DualShock 4"),
        DualSense => (Family::PlayStation, DUALSENSE),
        SwitchPro => (Family::Nintendo, "SDL Switch Pro"),
        JoyCon => (Family::Nintendo, "SDL Joy-Con"),
        Steam => (Family::Steam, "SDL Steam Controller"),
        Unknown => (Family::Unknown, "SDL mapped gamepad"),
    }
}

// These indices define the order of physical positions in sdl-gamepad/1.
// Only SDL owns the devices. The worker selects a primary and maps controls
// from anonymous controller classes whenever the topology changes.
const BUTTONS: [SDL_GamepadButton; 15] = [
    SDL_GAMEPAD_BUTTON_SOUTH,
    SDL_GAMEPAD_BUTTON_EAST,
    SDL_GAMEPAD_BUTTON_WEST,
    SDL_GAMEPAD_BUTTON_NORTH,
    SDL_GAMEPAD_BUTTON_BACK,
    SDL_GAMEPAD_BUTTON_START,
    SDL_GAMEPAD_BUTTON_LEFT_STICK,
    SDL_GAMEPAD_BUTTON_RIGHT_STICK,
    SDL_GAMEPAD_BUTTON_LEFT_SHOULDER,
    SDL_GAMEPAD_BUTTON_RIGHT_SHOULDER,
    SDL_GAMEPAD_BUTTON_DPAD_UP,
    SDL_GAMEPAD_BUTTON_DPAD_DOWN,
    SDL_GAMEPAD_BUTTON_DPAD_LEFT,
    SDL_GAMEPAD_BUTTON_DPAD_RIGHT,
    SDL_GAMEPAD_BUTTON_TOUCHPAD,
];

struct Mapping {
    classes: Vec<u8>,
    primary: usize,
    invert: u8,
    buttons: [u32; BUTTONS.len()],
    triggers: Vec<u16>,
}

impl Mapping {
    const LENGTH: usize = 5 + BUTTONS.len() + 255 * 2;

    fn decode(classes: Vec<u8>, reply: &[u8]) -> Option<Self> {
        if reply.len() != Self::LENGTH {
            return None;
        }
        let primary = u32::from_le_bytes(reply[..4].try_into().ok()?) as usize;
        let invert = reply[4];
        if primary >= classes.len() || invert & !0xf != 0 {
            return None;
        }
        let (positions, edges) = reply[5..].split_at(BUTTONS.len());
        let mut buttons = [0u32; BUTTONS.len()];
        for (mask, &bit) in buttons.iter_mut().zip(positions) {
            *mask = 1u32.checked_shl(bit.into())?;
        }
        // Require a bijection and keep the physical disconnect chord local.
        // A map must not move Start, Back or either shoulder to another key.
        if buttons.iter().fold(0, |all, bit| all | bit)
            != (super::STANDARD_BUTTONS | TOUCHPAD_CLICK)
            || buttons[4..6] != [0x0020, 0x0010]
            || buttons[8..10] != [0x0100, 0x0200]
        {
            return None;
        }
        let triggers: Vec<_> = edges
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect();
        if triggers[0] == 0
            || triggers[254] > i16::MAX as u16
            || triggers.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return None;
        }
        Some(Self {
            classes,
            primary,
            invert,
            buttons,
            triggers,
        })
    }

    fn apply(&self, sample: SdlGamepad) -> Pad {
        // Preserve SDK mappings for paddles and miscellaneous buttons that
        // are outside the worker's fixed vocabulary.
        let mut buttons = sample.moonlight().buttons & !(super::STANDARD_BUTTONS | TOUCHPAD_CLICK);
        for (button, bit) in BUTTONS.into_iter().zip(self.buttons) {
            if sample.buttons & (1 << button.0) != 0 {
                buttons |= bit;
            }
        }
        let [lx, ly, rx, ry, lt, rt] = sample.axes;
        Pad {
            buttons,
            lt: self.trigger(lt),
            rt: self.trigger(rt),
            lx: self.stick(0, lx),
            ly: self.stick(1, ly),
            rx: self.stick(2, rx),
            ry: self.stick(3, ry),
        }
    }

    fn trigger(&self, value: i16) -> u8 {
        self.triggers
            .partition_point(|edge| *edge <= value.max(0) as u16) as u8
    }

    fn stick(&self, axis: u8, value: i16) -> i16 {
        if self.invert & (1 << axis) != 0 {
            value.saturating_neg()
        } else {
            value
        }
    }
}

// Use the same selection for capability discovery and polling. Guide is local
// to the viewer. Applications using SdlGamepad directly can still forward it.
fn mapped_buttons(
    faces: [SDL_GamepadButton; 4],
    mut include: impl FnMut(SDL_GamepadButton) -> bool,
) -> u32 {
    let mut bits = 0;
    for button in BUTTONS.into_iter().chain([
        SDL_GAMEPAD_BUTTON_MISC1,
        SDL_GAMEPAD_BUTTON_RIGHT_PADDLE1,
        SDL_GAMEPAD_BUTTON_LEFT_PADDLE1,
        SDL_GAMEPAD_BUTTON_RIGHT_PADDLE2,
        SDL_GAMEPAD_BUTTON_LEFT_PADDLE2,
    ]) {
        if include(button) {
            let sent = faces.get(button.0 as usize).unwrap_or(&button);
            bits |= 1 << sent.0;
        }
    }
    bits
}

/// What to send for the south, east, west and north button. SDL 3 reports the
/// position, but a host expects A for the button that says A, which is the east
/// one on a Nintendo pad. SDL 2 did this itself, unless its hint was off.
fn faces(label: impl Fn(SDL_GamepadButton) -> SDL_GamepadButtonLabel) -> [SDL_GamepadButton; 4] {
    [BUTTONS[0], BUTTONS[1], BUTTONS[2], BUTTONS[3]].map(|button| match label(button) {
        SDL_GAMEPAD_BUTTON_LABEL_A => SDL_GAMEPAD_BUTTON_SOUTH,
        SDL_GAMEPAD_BUTTON_LABEL_B => SDL_GAMEPAD_BUTTON_EAST,
        SDL_GAMEPAD_BUTTON_LABEL_X => SDL_GAMEPAD_BUTTON_WEST,
        SDL_GAMEPAD_BUTTON_LABEL_Y => SDL_GAMEPAD_BUTTON_NORTH,
        _ => button,
    })
}

impl Controller {
    fn class(&self) -> u8 {
        match self.model {
            SdlModel::DualSense => 3,
            SdlModel::DualShock3 | SdlModel::DualShock4 => 1,
            // Steam and Nintendo pads have the same selection priority.
            SdlModel::SwitchPro | SdlModel::JoyCon | SdlModel::Steam => 2,
            _ => 0,
        }
    }
    fn read(&self, map: &Mapping) -> Pad {
        let handle = self.handle.as_ptr();
        let mut sample = SdlGamepad::default();
        // SAFETY: the handle remains open and SDL's joystick lock keeps the sample coherent.
        sample.buttons = mapped_buttons(self.faces, |button| unsafe {
            SDL_GetGamepadButton(handle, button)
        });
        let axis = |a| unsafe { SDL_GetGamepadAxis(handle, a) };
        sample.axes = [
            axis(SDL_GAMEPAD_AXIS_LEFTX),
            axis(SDL_GAMEPAD_AXIS_LEFTY),
            axis(SDL_GAMEPAD_AXIS_RIGHTX),
            axis(SDL_GAMEPAD_AXIS_RIGHTY),
            axis(SDL_GAMEPAD_AXIS_LEFT_TRIGGER),
            axis(SDL_GAMEPAD_AXIS_RIGHT_TRIGGER),
        ];
        map.apply(sample)
    }
    fn touchpad(&self, index: i32) -> Option<Touchpad> {
        let handle = self.handle.as_ptr();
        if unsafe { SDL_GetNumGamepadTouchpads(handle) } <= index {
            return None;
        }
        let count = unsafe { SDL_GetNumGamepadTouchpadFingers(handle, index) };
        if count <= 0 {
            return None;
        }
        let fingers = std::array::from_fn(|i| {
            if i as i32 >= count {
                return None;
            }
            let mut down = false;
            let mut contact = Contact {
                x: 0.0,
                y: 0.0,
                pressure: 0.0,
            };
            let read = unsafe {
                SDL_GetGamepadTouchpadFinger(
                    handle,
                    index,
                    i as i32,
                    &mut down,
                    &mut contact.x,
                    &mut contact.y,
                    &mut contact.pressure,
                )
            };
            (read && down).then_some(contact)
        });
        Some(Touchpad {
            device: self.id.0 as i32,
            fingers,
        })
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        // SAFETY: close exactly the reference obtained in SDL_OpenGamepad.
        unsafe {
            #[cfg(sdl_controllers)]
            ml_pad_feedback_remove(self.handle.as_ptr());
            SDL_CloseGamepad(self.handle.as_ptr());
        }
    }
}

struct JoystickLock;
impl JoystickLock {
    fn acquire() -> Self {
        unsafe { SDL_LockJoysticks() };
        Self
    }
}
impl Drop for JoystickLock {
    fn drop(&mut self) {
        unsafe { SDL_UnlockJoysticks() };
    }
}

/// Instance IDs of the attached devices with a gamepad mapping.
fn gamepads() -> Vec<SDL_JoystickID> {
    let mut count = 0;
    // SAFETY: SDL returns an array of count IDs, or NULL, for us to free.
    unsafe {
        let ids = SDL_GetGamepads(&mut count);
        if ids.is_null() {
            return Vec::new();
        }
        let list = std::slice::from_raw_parts(ids, count as usize).to_vec();
        sdl3::sys::stdinc::SDL_free(ids.cast());
        list
    }
}

pub struct Pads {
    controllers: Vec<Controller>,
    mapping: Option<Mapping>,
    #[cfg(target_os = "linux")]
    poll: Option<deck_poll::Poll>,
    #[cfg(sdl_controllers)]
    selected: Option<SDL_JoystickID>,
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
            SDL_SetHint(SDL_HINT_JOYSTICK_ALLOW_BACKGROUND_EVENTS, c"1".as_ptr());
            // DualSense over Bluetooth needs enhanced reports for touch.
            // Set the hint before opening pads.
            SDL_SetHint(SDL_HINT_JOYSTICK_ENHANCED_REPORTS, c"1".as_ptr());
            // Respect application hints and environment overrides. Mobile
            // apps decide when to request Bluetooth access themselves.
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            SDL_SetHintWithPriority(
                SDL_HINT_JOYSTICK_HIDAPI_STEAM,
                c"1".as_ptr(),
                SDL_HINT_DEFAULT,
            );
            if !SDL_InitSubSystem(SDL_INIT_GAMEPAD) {
                return Err(sdl3::get_error().to_string());
            }
            // Don't disable the entire joystick/gamepad event groups: those
            // flags also cover device add/remove events.
            // The viewer drains events; polling below still reads the state.
        }
        Ok(Self {
            controllers: Vec::new(),
            mapping: None,
            #[cfg(target_os = "linux")]
            poll: None,
            #[cfg(sdl_controllers)]
            selected: None,
        })
    }

    pub fn read(&mut self) -> crate::control::Result<(Sample, Option<&'static str>)> {
        self.read_matching(|_| true)
    }

    pub(super) fn updating(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(poll) = &self.poll {
            return poll.pending;
        }
        false
    }

    fn read_matching(
        &mut self,
        matches: impl Fn(SDL_JoystickID) -> bool,
    ) -> crate::control::Result<(Sample, Option<&'static str>)> {
        // SAFETY: the subsystem is live; update cached state and discover
        // hotplug explicitly. Lock the device list across enumeration and open.
        #[cfg(target_os = "linux")]
        if let Some(poll) = &mut self.poll {
            match poll.ready() {
                Some(false) => return Ok(poll.previous),
                Some(true) => (),
                None => self.poll = None,
            }
        }
        #[cfg(target_os = "linux")]
        if self.poll.is_none() {
            unsafe { SDL_UpdateGamepads() };
        }
        #[cfg(not(target_os = "linux"))]
        unsafe {
            SDL_UpdateGamepads()
        };
        let mut lock = JoystickLock::acquire();
        // Retiring feedback can join the PCM worker, which may be using SDL.
        let retired: Vec<_> = self
            .controllers
            .extract_if(.., |pad| unsafe {
                !SDL_GamepadConnected(pad.handle.as_ptr())
            })
            .collect();
        for id in gamepads() {
            if !matches(id) || self.controllers.iter().any(|pad| pad.id == id) {
                continue;
            }
            if let Some(handle) = NonNull::new(unsafe { SDL_OpenGamepad(id) }) {
                #[cfg(target_os = "linux")]
                if self.poll.is_none()
                    && unsafe {
                        SDL_GetGamepadVendor(handle.as_ptr()) == 0x28de
                            && SDL_GetGamepadProduct(handle.as_ptr()) == 0x1205
                    }
                {
                    self.poll = deck_poll::Poll::open();
                }
                let model = unsafe {
                    SdlModel::from_sdl3(
                        SDL_GetGamepadType(handle.as_ptr()).0,
                        SDL_GetGamepadVendor(handle.as_ptr()),
                        SDL_GetGamepadProduct(handle.as_ptr()),
                    )
                };
                // SDL 3 no longer acts on the hint, but still reads it.
                let labels = unsafe {
                    SDL_GetHintBoolean(c"SDL_GAMECONTROLLER_USE_BUTTON_LABELS".as_ptr(), true)
                };
                let faces = faces(|button| {
                    if labels {
                        // SAFETY: the handle was opened above.
                        unsafe { SDL_GetGamepadButtonLabel(handle.as_ptr(), button) }
                    } else {
                        SDL_GAMEPAD_BUTTON_LABEL_UNKNOWN
                    }
                });
                // Keep the standard buttons available for desktop mappings.
                // Query optional controls once, while opening the device.
                #[cfg(sdl_controllers)]
                let supported_buttons = SdlGamepad {
                    buttons: mapped_buttons(faces, |button| unsafe {
                        SDL_GamepadHasButton(handle.as_ptr(), button)
                    }),
                    ..Default::default()
                }
                .moonlight()
                .buttons
                    | super::STANDARD_BUTTONS;
                self.controllers.push(Controller {
                    id,
                    handle,
                    #[cfg(target_os = "linux")]
                    raw_touch: None,
                    #[cfg(target_os = "linux")]
                    retry_touch: None,
                    model,
                    faces,
                    #[cfg(sdl_controllers)]
                    supported_buttons,
                    #[cfg(sdl_controllers)]
                    sensors: Default::default(),
                });
            }
        }
        if self.controllers.is_empty() {
            self.mapping = None;
        } else if self.mapping.as_ref().is_none_or(|map| {
            !self
                .controllers
                .iter()
                .map(Controller::class)
                .eq(map.classes.iter().copied())
        }) {
            // Never block the SDL event and audio threads while starting a
            // worker. The open handles remain owned by this event thread.
            drop(lock);
            let classes: Vec<_> = self.controllers.iter().map(Controller::class).collect();
            let mut request = b"sdl-gamepad/1".to_vec();
            request.extend_from_slice(&classes);
            let response = crate::plugins::sdk_worker::Builtin::new(Self::MODULE.id)?
                .request(&request, Mapping::LENGTH)?;
            self.mapping = Some(
                Mapping::decode(classes, &response)
                    .ok_or("invalid SDL gamepad mapping from worker")?,
            );
            lock = JoystickLock::acquire();
        }

        let mut sample = Sample::default();
        let mut selected = None;
        #[cfg(sdl_controllers)]
        {
            self.selected = None;
        }
        if let Some(map) = &self.mapping {
            for (index, pad) in self.controllers.iter_mut().enumerate() {
                let (family, label) = identity(pad.model);
                sample.add(pad.read(map), family, index == map.primary);
                if index != map.primary {
                    continue;
                }
                sample.touchpad = match family {
                    Family::PlayStation | Family::Steam => pad.touchpad(0),
                    _ => None,
                };
                sample.second = if family == Family::Steam && sample.touchpad.is_some() {
                    pad.touchpad(1)
                } else {
                    None
                };
                #[cfg(target_os = "linux")]
                if pad.model == SdlModel::DualSense {
                    // evdev can appear before its sibling hidraw node is readable.
                    let now = std::time::Instant::now();
                    if pad.raw_touch.is_none()
                        && sample.touchpad.is_none()
                        && pad.retry_touch.is_none_or(|next| now >= next)
                    {
                        pad.raw_touch = linux_touch::Reader::open(pad.handle);
                        if pad.raw_touch.is_none() && pad.retry_touch.is_none() {
                            eprintln!(
                                "[input] DualSense touch unavailable, retrying while connected"
                            );
                        }
                        pad.retry_touch = Some(now + std::time::Duration::from_secs(1));
                    }
                    if let Some(reader) = &mut pad.raw_touch {
                        if let Some((click, surface)) = reader.sample(pad.id.0 as i32) {
                            sample.touchpad = Some(surface);
                            if click {
                                sample.primary.get_or_insert_default().buttons |= TOUCHPAD_CLICK;
                            }
                        } else {
                            pad.raw_touch = None;
                            pad.retry_touch = None;
                        }
                    }
                }
                selected = Some(label);
                #[cfg(sdl_controllers)]
                {
                    self.selected = Some(pad.id);
                }
            }
        }
        drop(lock);
        drop(retired);
        #[cfg(target_os = "linux")]
        if let Some(poll) = &mut self.poll {
            poll.previous = (sample, selected);
        }
        Ok((sample, selected))
    }

    #[cfg(sdl_controllers)]
    pub fn feedback(&mut self) -> super::Feedback {
        #[cfg(target_os = "linux")]
        if let Some(poll) = &self.poll
            && poll.pending
        {
            return poll.previous.0.feedback;
        }
        let selected = self
            .controllers
            .iter_mut()
            .find(|pad| Some(pad.id) == self.selected);
        let (handle, dualsense) = selected
            .as_ref()
            .map_or((std::ptr::null_mut(), false), |pad| {
                (pad.handle.as_ptr(), pad.model == SdlModel::DualSense)
            });
        let mut result = super::Feedback::default();
        // The viewer alone owns the handle. Never open endpoints while holding
        // the joystick lock (the PCM backend may call back into SDL).
        unsafe {
            ml_pad_feedback_select(
                handle,
                dualsense.into(),
                &mut result.caps,
                &mut result.speaker_owner,
            );
        }
        if let Some(pad) = selected {
            result.buttons = pad.supported_buttons;
            result.motion = std::array::from_fn(|i| pad.sensors[i].read(handle, i));
            let mut percent = -1;
            let state = unsafe { SDL_GetGamepadPowerInfo(handle, &mut percent) };
            result.battery = Some(battery(state, percent));
        }
        #[cfg(target_os = "linux")]
        if let Some(poll) = &mut self.poll {
            poll.previous.0.feedback = result;
        }
        result
    }
}

impl Drop for Pads {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        drop(self.poll.take());
        #[cfg(sdl_controllers)]
        unsafe {
            ml_pad_feedback_reset()
        };
        self.controllers.clear();
        unsafe { SDL_QuitSubSystem(SDL_INIT_GAMEPAD) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_broker_rejects_invalid_worker_mappings() {
        let good = crate::plugins::sdk_worker::Builtin::new("core.sdl-gamepad")
            .unwrap()
            .request(b"sdl-gamepad/1\x00\x03", Mapping::LENGTH)
            .unwrap();
        let decode = |bytes: &[u8]| Mapping::decode(vec![0, 3], bytes);
        let map = decode(&good).unwrap();
        assert_eq!(map.primary, 1);
        assert_eq!(map.trigger(-1), 0);
        assert_eq!(map.trigger(32767), 255);
        assert_eq!(map.stick(1, i16::MIN), i16::MAX);
        for raw in [i16::MIN, -1, 0, 1, i16::MAX] {
            let pressed = SdlGamepad {
                axes: [raw; 6],
                ..Default::default()
            };
            let state = map.apply(pressed);
            let expected = pressed.moonlight();
            assert_eq!([state.lx, state.ly, state.rx, state.ry], expected.sticks);
            assert_eq!([state.lt, state.rt], expected.triggers);
        }
        assert!(decode(&good[1..]).is_none());
        let mut changed_chord = good.clone();
        changed_chord.swap(5, 5 + 4); // A exchanged with Back
        assert!(decode(&changed_chord).is_none());
        for (field, invalid) in [
            (0, 2),
            (4, 16),
            (5, 32),
            (5, good[6]),
            (20, 0),
            (22, 1),
            (Mapping::LENGTH - 1, 255),
        ] {
            let mut reply = good.clone();
            reply[field] = invalid;
            assert!(decode(&reply).is_none(), "field {field}");
        }
    }

    struct VirtualPad {
        id: SDL_JoystickID,
        handle: *mut SDL_Joystick,
    }

    impl VirtualPad {
        fn attach(dualsense: bool) -> Self {
            if dualsense {
                Self::with_ids(0x054c, 0x0ce6)
            } else {
                Self::with_ids(0, 0)
            }
        }

        fn with_ids(vendor: u16, product: u16) -> Self {
            let mut desc = SDL_VirtualJoystickDesc::new();
            desc.r#type = SDL_JOYSTICK_TYPE_GAMEPAD.0 as u16;
            desc.naxes = SDL_GAMEPAD_AXIS_COUNT.0 as u16;
            desc.nbuttons = SDL_GAMEPAD_BUTTON_COUNT.0 as u16;
            desc.name = if vendor == 0x054c {
                c"Fixture DualSense"
            } else {
                c"Fixture handheld"
            }
            .as_ptr();
            desc.vendor_id = vendor;
            desc.product_id = product;
            let _lock = JoystickLock::acquire();
            let id = unsafe { SDL_AttachVirtualJoystick(&desc) };
            assert!(id.0 != 0);
            let handle = unsafe { SDL_OpenJoystick(id) };
            assert!(!handle.is_null());
            Self { id, handle }
        }

        fn press(&self, button: SDL_GamepadButton) {
            assert!(unsafe { SDL_SetJoystickVirtualButton(self.handle, button.0, true) });
        }

        fn axis(&self, axis: SDL_GamepadAxis, value: i16) {
            assert!(unsafe { SDL_SetJoystickVirtualAxis(self.handle, axis.0, value) });
        }
    }

    impl Drop for VirtualPad {
        fn drop(&mut self) {
            let _lock = JoystickLock::acquire();
            unsafe {
                SDL_CloseJoystick(self.handle);
                SDL_DetachVirtualJoystick(self.id);
            }
        }
    }

    #[cfg(sdl_controllers)]
    #[test]
    fn battery_states_match_m6() {
        assert_eq!(battery(SDL_POWERSTATE_UNKNOWN, -1), (0, 255));
        assert_eq!(battery(SDL_POWERSTATE_ERROR, -1), (0, 255));
        assert_eq!(battery(SDL_POWERSTATE_ON_BATTERY, -1), (0, 255));
        for wired in [
            SDL_POWERSTATE_NO_BATTERY,
            SDL_POWERSTATE_CHARGING,
            SDL_POWERSTATE_CHARGED,
        ] {
            assert_eq!(battery(wired, 40), (3, 255));
        }
        for (percent, level) in [
            (0, 5),
            (5, 5),
            (6, 20),
            (20, 20),
            (21, 50),
            (70, 50),
            (71, 90),
            (100, 90),
        ] {
            assert_eq!(battery(SDL_POWERSTATE_ON_BATTERY, percent), (2, level));
        }
    }

    #[test]
    fn identifies_supported_families_and_does_not_guess_unknown_pads() {
        let cases = [
            (SDL_GAMEPAD_TYPE_XBOX360, Family::Xbox, "SDL Xbox"),
            (SDL_GAMEPAD_TYPE_XBOXONE, Family::Xbox, "SDL Xbox"),
            (SDL_GAMEPAD_TYPE_PS3, Family::PlayStation, "SDL DualShock 3"),
            (SDL_GAMEPAD_TYPE_PS4, Family::PlayStation, "SDL DualShock 4"),
            (SDL_GAMEPAD_TYPE_PS5, Family::PlayStation, DUALSENSE),
            (
                SDL_GAMEPAD_TYPE_NINTENDO_SWITCH_PRO,
                Family::Nintendo,
                "SDL Switch Pro",
            ),
            (
                SDL_GAMEPAD_TYPE_NINTENDO_SWITCH_JOYCON_LEFT,
                Family::Nintendo,
                "SDL Joy-Con",
            ),
            (
                SDL_GAMEPAD_TYPE_NINTENDO_SWITCH_JOYCON_RIGHT,
                Family::Nintendo,
                "SDL Joy-Con",
            ),
            (
                SDL_GAMEPAD_TYPE_NINTENDO_SWITCH_JOYCON_PAIR,
                Family::Nintendo,
                "SDL Joy-Con",
            ),
            (
                SDL_GAMEPAD_TYPE_UNKNOWN,
                Family::Unknown,
                "SDL mapped gamepad",
            ),
        ];
        for (kind, family, label) in cases {
            assert_eq!(identity(SdlModel::from_sdl3(kind.0, 0, 0)), (family, label));
        }
        assert_eq!(
            identity(SdlModel::from_sdl3(0, 0x054c, 0x0ce6)),
            (Family::PlayStation, DUALSENSE)
        );
        assert_eq!(
            identity(SdlModel::from_sdl3(0, 0x28de, 0x1302)),
            (Family::Steam, "SDL Steam Controller")
        );
    }

    #[test]
    fn face_buttons_are_sent_by_label() {
        use SDL_GamepadType as Type;
        const A: u32 = 0x1000;
        const B: u32 = 0x2000;
        const X: u32 = 0x4000;
        const Y: u32 = 0x8000;
        // South, east, west, north.
        for (kind, expected) in [
            (Type::XBOXONE, [A, B, X, Y]),
            (Type::PS5, [A, B, X, Y]),
            (Type::NINTENDO_SWITCH_PRO, [B, A, Y, X]),
            (Type::NINTENDO_SWITCH_JOYCON_PAIR, [B, A, Y, X]),
            (Type::GAMECUBE, [A, X, B, Y]),
        ] {
            // SAFETY: a lookup in a static table.
            let faces = faces(|b| unsafe { SDL_GetGamepadButtonLabelForType(kind, b) });
            for (button, expected) in BUTTONS.into_iter().zip(expected) {
                let sample = SdlGamepad {
                    buttons: mapped_buttons(faces, |b| b == button),
                    ..Default::default()
                };
                assert_eq!(sample.moonlight().buttons, expected, "{kind:?} {button:?}");
            }
        }
    }

    #[test]
    fn viewer_maps_extended_controls_and_reserves_guide() {
        let reply = crate::plugins::sdk_worker::Builtin::new("core.sdl-gamepad")
            .unwrap()
            .request(b"sdl-gamepad/1\x00", Mapping::LENGTH)
            .unwrap();
        let map = Mapping::decode(vec![0], &reply).unwrap();
        for (button, expected) in [
            (SDL_GAMEPAD_BUTTON_GUIDE, 0),
            (SDL_GAMEPAD_BUTTON_MISC1, 0x20_0000),
            (SDL_GAMEPAD_BUTTON_RIGHT_PADDLE1, 0x01_0000),
            (SDL_GAMEPAD_BUTTON_LEFT_PADDLE1, 0x02_0000),
            (SDL_GAMEPAD_BUTTON_RIGHT_PADDLE2, 0x04_0000),
            (SDL_GAMEPAD_BUTTON_LEFT_PADDLE2, 0x08_0000),
            (SDL_GAMEPAD_BUTTON_TOUCHPAD, 0x10_0000),
        ] {
            let sample = SdlGamepad {
                buttons: mapped_buttons(faces(|_| SDL_GAMEPAD_BUTTON_LABEL_UNKNOWN), |b| {
                    b == button
                }),
                ..Default::default()
            };
            assert_eq!(sample.moonlight().buttons, expected);
            assert_eq!(map.apply(sample).buttons, expected);
        }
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
            Capture::open(Default::default(), true, None, None, None).unwrap();
        assert_eq!(launch.connected, 0);
        capture.refresh(true, 0x1000).unwrap();
        assert_eq!(feed.sample().primary.unwrap().buttons, 0x1000);
        capture.refresh(true, 0).unwrap();
        assert!(feed.sample().primary.is_none());
    }

    #[cfg_attr(not(target_os = "android"), test)]
    fn maps_dualsense_and_switches_player_one_on_hotplug() {
        let mut capture = Pads::open().unwrap();
        #[cfg(target_os = "linux")]
        deck_poll::check_stalled_update(&mut capture);
        let handheld = VirtualPad::attach(false);
        handheld.press(SDL_GAMEPAD_BUTTON_EAST);
        let (sample, label) = capture.read_matching(|id| id == handheld.id).unwrap();
        assert_eq!(label, Some("SDL mapped gamepad"));
        assert_eq!(sample.primary.unwrap().buttons, 0x2000);

        let dualsense = VirtualPad::attach(true);
        let dualsense_id = dualsense.id;
        let handheld_id = handheld.id;
        let matches = |id| id == handheld_id || id == dualsense_id;
        assert_eq!(
            capture.read_matching(matches).unwrap().1,
            Some("SDL DualSense")
        );
        dualsense.press(SDL_GAMEPAD_BUTTON_SOUTH);
        dualsense.press(SDL_GAMEPAD_BUTTON_DPAD_UP);
        dualsense.axis(SDL_GAMEPAD_AXIS_LEFTX, -12000);
        dualsense.axis(SDL_GAMEPAD_AXIS_LEFTY, i16::MIN);
        dualsense.axis(SDL_GAMEPAD_AXIS_RIGHTX, 23000);
        dualsense.axis(SDL_GAMEPAD_AXIS_RIGHTY, 30000);
        dualsense.axis(SDL_GAMEPAD_AXIS_LEFT_TRIGGER, 0); // halfway on virtual raw axis
        dualsense.axis(SDL_GAMEPAD_AXIS_RIGHT_TRIGGER, i16::MAX);
        let (sample, label) = capture.read_matching(matches).unwrap();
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
            SDL_GAMEPAD_BUTTON_START,
            SDL_GAMEPAD_BUTTON_BACK,
            SDL_GAMEPAD_BUTTON_LEFT_SHOULDER,
            SDL_GAMEPAD_BUTTON_RIGHT_SHOULDER,
        ] {
            handheld.press(button);
        }
        assert!(capture.read_matching(matches).unwrap().0.disconnect); // non-primary pad
        drop(dualsense);
        let (sample, label) = capture.read_matching(matches).unwrap();
        assert_eq!(label, Some("SDL mapped gamepad"));
        assert_eq!(sample.primary.unwrap().buttons, 0x2330);
        assert_eq!(sample.family, Family::Unknown);
        drop(handheld);
        // No attached handles remain, even after SDL updates its device list.
        assert!(capture.read_matching(matches).unwrap().0.primary.is_none());

        let reconnected = VirtualPad::attach(true);
        assert_ne!(reconnected.id, dualsense_id);
        reconnected.press(SDL_GAMEPAD_BUTTON_NORTH);
        let (sample, label) = capture.read_matching(|id| id == reconnected.id).unwrap();
        assert_eq!(label, Some("SDL DualSense"));
        assert_eq!(sample.primary.unwrap().buttons, 0x8000);
        #[cfg(target_os = "linux")]
        {
            assert!(capture.poll.is_none());
            let deck = VirtualPad::with_ids(0x28de, 0x1205);
            let reconnected_id = reconnected.id;
            let matches = |id| id == deck.id || id == reconnected_id;
            assert_eq!(capture.read_matching(matches).unwrap().1, Some(DUALSENSE));
            assert!(capture.poll.is_some());
            drop(reconnected);
            deck.press(SDL_GAMEPAD_BUTTON_SOUTH);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let (sample, name) = capture.read_matching(matches).unwrap();
                if name != Some(DUALSENSE) {
                    assert_eq!(sample.primary.unwrap().buttons, 0x1000);
                    break;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
        }
    }
}
