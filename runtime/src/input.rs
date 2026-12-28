//! Controller capture and report delivery are separate session-local providers.
#[cfg(test)]
use std::time::Duration;
use std::time::Instant;
use streaming_input::policy;
#[cfg(sdl_controllers)]
mod feedback;
#[cfg(sdl_controllers)]
pub(crate) mod haptics;
#[cfg(sdl_controllers)]
mod session_output;
#[cfg(sdl_controllers)]
pub(crate) use session_output::protocol_route;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[repr(C)]
pub struct Pad {
    buttons: u32,
    lt: u8,
    rt: u8,
    lx: i16,
    ly: i16,
    rx: i16,
    ry: i16,
}
pub use streaming_plugins::FaceMap;
/// Gamepad behavior for one session. Windows defaults to Xbox emulation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), derive(Default))]
pub struct ControllerOptions {
    /// Swap A/B and X/Y. Mutually exclusive with a signed or managed map.
    pub swap_face_buttons: bool,
    /// Force Xbox controller emulation for the default slot.
    pub force: bool,
    pub background: bool,
    pub mouse: bool,
}

#[cfg(windows)]
impl Default for ControllerOptions {
    fn default() -> Self {
        Self {
            swap_face_buttons: false,
            force: true,
            background: false,
            mouse: false,
        }
    }
}

impl ControllerOptions {
    pub fn parse(s: &str) -> Option<Self> {
        let p = s.split(',').collect::<Vec<_>>();
        let [swap, force, bg, mouse] = *p.as_slice() else {
            return None;
        };
        if p.iter().any(|v| !matches!(*v, "0" | "1")) {
            return None;
        }
        Some(Self {
            swap_face_buttons: swap == "1",
            force: force == "1",
            background: bg == "1",
            mouse: mouse == "1",
        })
    }
}

#[derive(Clone, Copy, Default)]
pub struct Intent {
    pub face_map: Option<FaceMap>,
    pub force: bool,
    native_slot: bool,
    pub background: bool,
    pub mouse: bool,
}
impl Intent {
    fn force_xbox(self) -> bool {
        self.force && !self.native_slot
    }

    #[cfg(test)]
    pub fn parse(s: &str) -> Option<Self> {
        ControllerOptions::parse(s).map(Into::into)
    }
}

impl From<ControllerOptions> for Intent {
    fn from(options: ControllerOptions) -> Self {
        Self {
            face_map: options.swap_face_buttons.then_some(FaceMap::SWAP),
            force: options.force,
            native_slot: false,
            background: options.background,
            mouse: options.mouse,
        }
    }
}

#[cfg(any(sdl_controllers, test))]
mod sdl;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Family {
    #[default]
    Unknown,
    Xbox,
    PlayStation,
    Nintendo,
    Steam,
}

// GameStream button flags and controller capability from Limelight.h.
const STANDARD_BUTTONS: u32 = 0xf3ff;
const DUAL_TOUCHPAD: u16 = 0x100;
const TOUCHPAD_CLICK: u32 = 0x10_0000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Contact {
    x: f32,
    y: f32,
    pressure: f32,
}

#[derive(Clone, Copy, Default)]
struct Touchpad {
    // SDL joystick instance ID, so switching pads cannot turn one pad's
    // held finger into a move from a different pad.
    device: i32,
    fingers: [Option<Contact>; 2],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Touch {
    Down(Contact),
    Move(Contact),
    Up(Contact),
}

#[derive(Clone, Copy)]
struct Attributes {
    len: u32,
    bytes: [u8; 256],
}

#[derive(Clone, Copy, Default)]
pub struct Feedback {
    caps: u16,
    buttons: u32,
    attributes: Option<Attributes>,
    details: Option<crate::plugins::native::extra::Details>,
    speaker_owner: u64,
    motion: [Option<[f32; 3]>; 2],
    battery: Option<(u8, u8)>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct IndexedPad {
    family: u8,
    battery_supported: bool,
    state: Pad,
    battery: Option<(u8, u8)>,
}
#[derive(Clone, Copy, Default)]
pub struct Sample {
    additional: [Option<IndexedPad>; 15],
    second: Option<Touchpad>,
    primary: Option<Pad>,
    family: Family,
    touchpad: Option<Touchpad>,
    feedback: Feedback,
    disconnect: bool,
    forward: bool,
}

impl Sample {
    fn contribute(&mut self, focused: bool, buttons: u32) {
        if focused && buttons != 0 {
            if self.primary.is_none() {
                self.family = Family::Xbox;
            }
            self.primary.get_or_insert_default().buttons |= buttons;
        }
    }
    fn add(&mut self, pad: Pad, family: Family, prefer: bool) {
        // Check each pad before focus suppression or remapping. Never combine
        // a chord across two devices or restrict it to the player-one pad.
        self.disconnect |= policy::disconnect(pad.buttons);
        if self.primary.is_none() || prefer {
            self.primary = Some(pad);
            self.family = family;
            self.touchpad = None;
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct LaunchPads {
    pub connected: u16,
    pub playstation: u16,
    pub haptics_pcm: bool,
}

#[cfg(any(sdl_controllers, test))]
impl Sample {
    fn launch(self, mut intent: Intent) -> (Intent, LaunchPads) {
        // A forced placeholder on the host is Xbox-compatible. Don't
        // reserve it in place of a PlayStation or Nintendo pad, even on resume.
        // Keep force for gcpersist and the final neutral report.
        intent.native_slot = matches!(
            self.family,
            Family::PlayStation | Family::Nintendo | Family::Steam
        );
        let mut pads = LaunchPads {
            connected: u16::from(intent.force || self.primary.is_some()),
            playstation: u16::from(self.family == Family::PlayStation),
            haptics_pcm: self.feedback.caps & stream_compat::controller::HapticsPcm::CAPABILITY
                != 0,
        };
        for (i, pad) in self.additional.iter().enumerate() {
            if let Some(pad) = pad {
                pads.connected |= 2 << i;
                if pad.family == 2 {
                    pads.playstation |= 2 << i;
                }
            }
        }
        (intent, pads)
    }
}

pub trait Source {
    fn sample(&mut self) -> Sample;
}
/// Only copied pad state crosses into the transport worker. SDL's
/// device list is also refreshed by SDL_PollEvent on the viewer thread.
#[cfg(any(sdl_controllers, test))]
#[derive(Clone, Default)]
pub struct PadFeed(std::sync::Arc<std::sync::Mutex<Sample>>);
#[cfg(any(sdl_controllers, test))]
impl PadFeed {
    fn new(initial: Sample) -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(initial)))
    }
    fn publish(&self, mut next: Sample) {
        let mut current = self.0.lock().expect("pad feed");
        next.disconnect |= current.disconnect;
        *current = next;
    }
}
#[cfg(any(sdl_controllers, test))]
impl Source for PadFeed {
    fn sample(&mut self) -> Sample {
        let mut current = self.0.lock().expect("pad feed");
        let sample = *current;
        current.disconnect = false;
        sample
    }
}
pub trait Sink {
    fn mouse(&mut self, _x: i16, _y: i16, _left: bool, _right: bool) {}
    fn arrive(&mut self, family: Family, touchpad: bool, feedback: Feedback) -> bool;
    fn motion(&mut self, _kind: u8, _value: [f32; 3]) -> bool {
        true
    }
    fn battery(&mut self, _state: u8, _percent: u8) -> bool {
        true
    }
    fn touch(&mut self, _finger: u32, _event: Touch) -> bool {
        true
    }
    fn surface(&mut self, index: u8, finger: u32, event: Touch) -> bool {
        index == 0 && self.touch(finger, event)
    }
    fn slots(&mut self, _pads: &[Option<IndexedPad>; 15], _forward: bool) {}
    fn report(&mut self, state: Pad, active: bool) -> bool;
}
pub struct Route<S, T> {
    source: S,
    sink: T,
    live: bool,
    last: Option<Pad>,
    announced_surfaces: u8,
    touchpad_click_announced: bool,
    surfaces: [Option<Touchpad>; 2],
    touch_failed: bool,
    last_motion: [Option<[f32; 3]>; 2],
    last_battery: Option<(u8, u8)>,
    failed: bool,
    intent: Intent,
    start: Option<Instant>,
    mouse_mode: bool,
    stats_held: bool,
    stats_toggle: bool,
}
impl<S: Source, T: Sink> Route<S, T> {
    pub fn new(source: S, sink: T) -> Self {
        Self {
            source,
            sink,
            live: false,
            last: None,
            announced_surfaces: 0,
            touchpad_click_announced: false,
            surfaces: [None; 2],
            touch_failed: false,
            last_motion: [None; 2],
            last_battery: None,
            failed: false,
            intent: Default::default(),
            start: None,
            mouse_mode: false,
            stats_held: false,
            stats_toggle: false,
        }
    }
    /// True means the session owner should disconnect locally, not quit the remote app.
    pub fn poll(&mut self) -> bool {
        self.poll_at(Instant::now())
    }
    fn poll_at(&mut self, now: Instant) -> bool {
        let sample = self.source.sample();
        if sample.disconnect {
            self.stop();
            return true;
        }
        let family = if self.intent.force_xbox() {
            Family::Xbox
        } else {
            sample.family
        };
        // Only the selected pad is routed to player one. Focus loss sends
        // neutral while keeping that player attached.
        let state = sample
            .primary
            .map(|p| if sample.forward { p } else { Pad::default() });
        let touchpad = sample.touchpad.filter(|_| !self.intent.force_xbox());
        let mut feedback = if self.intent.force_xbox() && sample.family == Family::PlayStation {
            Feedback::default()
        } else {
            sample.feedback
        };
        if family == Family::Steam && touchpad.is_some() && sample.second.is_some() {
            feedback.caps |= DUAL_TOUCHPAD;
        }
        let mut state = state;
        if let Some(p) = &mut state {
            if sample.forward {
                let buttons = p.buttons;
                if let Some(map) = self.intent.face_map {
                    p.buttons = map.apply(buttons);
                }
                let motion = policy::controller(policy::Frame {
                    held_ns: self.start.map_or(u64::MAX, |at| {
                        now.saturating_duration_since(at)
                            .as_nanos()
                            .min(u128::from(u64::MAX - 1)) as u64
                    }),
                    buttons,
                    mapped: p.buttons,
                    lx: p.lx,
                    ly: p.ly,
                    enabled: self.intent.mouse.into(),
                    mouse: self.mouse_mode.into(),
                });
                if motion.stats != 0 {
                    self.start = None;
                    self.stats_toggle |= !self.stats_held;
                    self.stats_held = true;
                    self.release_contacts();
                    self.sink.slots(&sample.additional, false);
                    self.last_motion = [None; 2];
                    self.update(Some(Pad::default()), family, touchpad.is_some(), feedback);
                    return false;
                }
                self.start = (motion.hold != 0).then_some(self.start.unwrap_or(now));
                if (motion.mouse != 0) != self.mouse_mode {
                    self.mouse_mode = motion.mouse != 0;
                    if !self.mouse_mode {
                        self.sink.mouse(0, 0, false, false);
                    }
                    println!(
                        "[input] controller mouse emulation {}",
                        if self.mouse_mode {
                            "enabled"
                        } else {
                            "disabled"
                        }
                    );
                }
                if self.mouse_mode {
                    self.sink
                        .mouse(motion.x, motion.y, motion.left != 0, motion.right != 0);
                    *p = Pad::default();
                }
            } else {
                // Never forward a new action or count a hold release on focus loss.
                self.start = None;
                if self.mouse_mode {
                    self.sink.mouse(0, 0, false, false);
                }
            }
        } else {
            self.release_mouse();
        }
        self.stats_held = false;
        // Once a game has seen player one, keep the same virtual device for
        // this stream. A physical reconnect should resume input, not make the
        // host remove and recreate the controller the game was using.
        if (self.live || self.intent.force_xbox()) && state.is_none() {
            state = Some(Pad::default());
        }
        self.update(state, family, touchpad.is_some(), feedback);
        let forwarding = self.announced_surfaces > 0
            && self.last.is_some()
            && sample.forward
            && !self.mouse_mode;
        self.update_touch(0, touchpad.filter(|_| forwarding));
        self.update_touch(
            1,
            sample
                .second
                .filter(|_| forwarding && self.announced_surfaces > 1),
        );
        if self.live {
            self.sink
                .slots(&sample.additional, sample.forward && !self.mouse_mode);
        }
        if self.live && self.last.is_some() {
            self.telemetry(feedback, sample.forward && !self.mouse_mode);
        }
        false
    }
    pub fn take_stats_toggle(&mut self) -> bool {
        std::mem::take(&mut self.stats_toggle)
    }
    fn update(
        &mut self,
        state: Option<Pad>,
        family: Family,
        touchpad: bool,
        mut feedback: Feedback,
    ) {
        let ok = match state {
            Some(mut p) => {
                // A DualSense may replace the handheld after player one
                // was announced, or its touch surface may appear later.
                let late_touch = touchpad
                    && (self.announced_surfaces == 0
                        || (family == Family::PlayStation && !self.touchpad_click_announced));
                if !self.live || late_touch {
                    // A mapped click can exist without finger tracking. Steam's
                    // two touch surfaces do not imply a Sony touchpad button.
                    if feedback.buttons == 0 {
                        feedback.buttons = STANDARD_BUTTONS;
                    }
                    if touchpad && family != Family::Steam {
                        feedback.buttons |= TOUCHPAD_CLICK;
                    }
                    if !self.sink.arrive(family, touchpad, feedback) {
                        self.warn();
                        return;
                    }
                    self.last = None;
                    self.live = true;
                    self.announced_surfaces = if touchpad {
                        1 + u8::from(feedback.caps & DUAL_TOUCHPAD != 0)
                    } else {
                        0
                    };
                    self.touchpad_click_announced = feedback.buttons & TOUCHPAD_CLICK != 0;
                }
                if !self.touchpad_click_announced {
                    p.buttons &= !TOUCHPAD_CLICK;
                }
                if self.last == Some(p) {
                    true
                } else if self.sink.report(p, true) {
                    self.last = Some(p);
                    true
                } else {
                    false
                }
            }
            None if self.live => {
                if self.sink.report(Pad::default(), false) {
                    self.last = None;
                    self.live = false;
                    true
                } else {
                    false
                }
            }
            None => true,
        };
        if ok { self.failed = false } else { self.warn() }
    }
    fn telemetry(&mut self, feedback: Feedback, forwarding: bool) {
        for (i, (old, new)) in self.last_motion.iter_mut().zip(feedback.motion).enumerate() {
            if let Some(value) = new.filter(|_| forwarding) {
                if *old != Some(value) && self.sink.motion(i as u8 + 1, value) {
                    *old = Some(value);
                }
            } else {
                *old = None;
            }
        }
        if let Some((state, percent)) = feedback.battery {
            if self.last_battery != feedback.battery && self.sink.battery(state, percent) {
                self.last_battery = feedback.battery;
            }
        } else {
            self.last_battery = None;
        }
    }
    fn release_contacts(&mut self) {
        for surface in 0..2 {
            self.update_touch(surface, None);
        }
    }
    fn update_touch(&mut self, surface: usize, next: Option<Touchpad>) {
        let release = self.surfaces[surface]
            .is_some_and(|old| next.is_none_or(|new| old.device != new.device));
        if release && !self.send_fingers(surface, [None; 2]) {
            return;
        }
        if release {
            self.surfaces[surface] = None;
        }
        if let Some(next) = next {
            self.surfaces[surface].get_or_insert_with(|| Touchpad {
                device: next.device,
                ..Default::default()
            });
            self.send_fingers(surface, next.fingers);
        }
    }
    fn send_fingers(&mut self, surface: usize, next: [Option<Contact>; 2]) -> bool {
        let Some(current) = self.surfaces[surface].as_mut() else {
            return true;
        };
        let mut ok = true;
        for (i, (previous, new)) in current.fingers.iter_mut().zip(next).enumerate() {
            let event = match (*previous, new) {
                (old, new) if old == new => continue,
                (None, Some(contact)) => Touch::Down(contact),
                (Some(_), Some(contact)) => Touch::Move(contact),
                (Some(contact), None) => Touch::Up(contact),
                (None, None) => continue,
            };
            if self.sink.surface(surface as u8, i as u32, event) {
                *previous = new;
            } else {
                ok = false;
            }
        }
        if !ok && !self.touch_failed {
            crate::incident::warn(
                "input.touch",
                "Controller touchpad update not delivered",
                "Transport did not accept a touch event",
                "Retrying while connected",
            );
        }
        self.touch_failed = !ok;
        ok
    }
    fn warn(&mut self) {
        if !self.failed {
            crate::incident::warn(
                "input.report",
                "Controller update not delivered",
                "Transport did not accept controller arrival or state",
                "Retrying while connected",
            );
            self.failed = true;
        }
    }
    fn release_mouse(&mut self) {
        if self.mouse_mode {
            self.sink.mouse(0, 0, false, false);
        }
        self.mouse_mode = false;
        self.start = None;
    }
    pub fn stop(&mut self) {
        self.release_mouse();
        self.release_contacts();
        self.sink.slots(&[None; 15], false);
        // A zero active mask asks the host to remove the device explicitly.
        // If persistence was requested at launch, just release held inputs
        // and let the host decide whether to retain the device at teardown.
        self.update(
            (self.live && self.intent.force).then_some(Pad::default()),
            Family::Unknown,
            false,
            Feedback::default(),
        );
    }
}
#[cfg(sdl_controllers)]
mod session_pads {
    use crate::session::extended::{self, input as ext_pad};
    fn set_state(p: &Pad, player: u8, mask: u16) -> bool {
        if extended::active() {
            ext_pad::state(
                player,
                mask,
                p.buttons,
                [p.lt, p.rt],
                [p.lx, p.ly, p.rx, p.ry],
            )
        } else {
            unsafe { ml_pad_send(p, player, mask) == 0 }
        }
    }
    fn set_battery(player: u8, state: u8, percent: u8) -> bool {
        if extended::active() {
            ext_pad::battery(player, state, percent)
        } else {
            unsafe { ml_pad_slot_battery(player, state, percent) == 0 }
        }
    }
    fn attach(player: u8, mask: u16, family: u8, battery: i32) -> bool {
        if extended::active() {
            ext_pad::arrive(
                player,
                mask,
                family,
                0xf3ff,
                if battery != 0 { 64 } else { 0 },
                0,
                None,
            )
        } else {
            unsafe { ml_pad_attach_slot(player, mask, family, battery) == 0 }
        }
    }
    use super::*;
    use crate::{
        control::Result,
        plugins::native::{Controller, Controllers, Factory, Instance},
    };
    unsafe extern "C" {
        #[cfg(windows)]
        fn ml_pad_is_foreground() -> i32;
        #[cfg(windows)]
        fn ml_pad_read(p: *mut Pad) -> u32;
        fn ml_pad_attribute_size(family: u8, caps: u16) -> i32;
        fn ml_pad_arrive(
            family: i32,
            touchpad: i32,
            output: u16,
            speaker_owner: u64,
            buttons: u32,
            attributes: *const u8,
            length: u32,
        ) -> i32;
        fn ml_pad_touch(surface: u8, event: u8, finger: u32, x: f32, y: f32, pressure: f32) -> i32;
        fn ml_pad_motion(kind: u8, x: f32, y: f32, z: f32) -> i32;
        fn ml_pad_attach_slot(player: u8, mask: u16, family: u8, battery: i32) -> i32;
        fn ml_pad_slot_battery(player: u8, state: u8, percent: u8) -> i32;
        fn ml_pad_send(p: *const Pad, player: u8, mask: u16) -> i32;
    }
    #[cfg(windows)]
    const XINPUT_SLOTS: usize = 4;
    #[cfg(windows)]
    #[derive(Default)]
    struct XInput {
        mask: u32,
        primary: usize,
    }
    #[cfg(windows)]
    crate::plugins::builtin!(XInput, "xinput", "XInput fallback", "controller-source/1");
    #[cfg(windows)]
    pub(crate) const XINPUT_MODULE: crate::plugins::Descriptor = XInput::MODULE;
    #[cfg(windows)]
    impl XInput {
        fn read(&mut self) -> Result<(Sample, Option<&'static str>)> {
            let mut pads = [Pad::default(); XINPUT_SLOTS];
            // SAFETY: exactly one writable Pad per XInput slot.
            let mask = unsafe { ml_pad_read(pads.as_mut_ptr()) };
            if mask == 0 {
                self.mask = 0;
                return Ok((Sample::default(), None));
            }
            if mask != self.mask {
                let mut request = b"xinput/1".to_vec();
                request.push(mask.try_into()?);
                let reply = crate::plugins::sdk_worker::Builtin::new(Self::MODULE.id)?
                    .request(&request, 1)?;
                let [index] = reply.as_slice() else {
                    return Err("invalid XInput worker response".into());
                };
                if usize::from(*index) >= XINPUT_SLOTS || mask & (1 << *index) == 0 {
                    return Err("XInput worker selected an unavailable slot".into());
                }
                self.primary = usize::from(*index);
                self.mask = mask;
            }
            let mut sample = Sample::default();
            for (i, pad) in pads.into_iter().enumerate() {
                if mask & (1 << i) != 0 {
                    sample.add(pad, Family::Xbox, i == self.primary);
                }
            }
            Ok((sample, Some("XInput")))
        }
    }
    crate::plugins::builtin!(
        sdl::Pads,
        "sdl-gamepad",
        "SDL mapped gamepads",
        "controller-source/1"
    );
    pub(crate) const SDL_MODULE: crate::plugins::Descriptor = sdl::Pads::MODULE;

    enum Devices {
        Virtual,
        Local(Option<sdl::Pads>),
        Package(Instance<Controllers>),
    }
    pub type AttributeSize = fn(u8, u16) -> i32;
    pub fn gamestream_attributes(family: u8, caps: u16) -> i32 {
        unsafe { ml_pad_attribute_size(family, caps) }
    }
    pub struct LocalPads {
        attributes: Option<AttributeSize>,
        #[cfg(windows)]
        xinput: XInput,
        devices: Devices,
        background: bool,
        focused: bool,
        forwarding: Option<bool>,
        selected: Option<&'static str>,
        battery_failed: bool,
    }
    impl LocalPads {
        fn new(
            background: bool,
            factory: Option<Factory<Controllers>>,
            attributes: Option<AttributeSize>,
            synthetic: bool,
        ) -> Result<Self> {
            let devices = match factory {
                _ if synthetic => Devices::Virtual,
                Some(factory) => Devices::Package(factory.controllers()?),
                None => Devices::Local(
                    sdl::Pads::open()
                        .map_err(|error| {
                            let outcome = if cfg!(windows) {
                                "Using XInput fallback"
                            } else {
                                "Gamepad input unavailable"
                            };
                            crate::incident::warn(
                                "input.sdl",
                                "SDL gamepad capture did not start",
                                error,
                                outcome,
                            );
                        })
                        .ok(),
                ),
            };
            Ok(Self {
                #[cfg(windows)]
                xinput: XInput::default(),
                devices,
                attributes,
                background,
                focused: false,
                forwarding: None,
                selected: None,
                battery_failed: false,
            })
        }
        fn read(&mut self) -> Result<(Sample, Option<&'static str>)> {
            let result = match &mut self.devices {
                Devices::Virtual => {
                    return Ok((
                        Sample {
                            primary: Some(Pad::default()),
                            family: Family::PlayStation,
                            ..Default::default()
                        },
                        Some("synthetic haptics controller"),
                    ));
                }
                Devices::Local(mapped) => mapped
                    .as_mut()
                    .map(sdl::Pads::read)
                    .transpose()?
                    .unwrap_or_default(),
                Devices::Package(source) => {
                    let mut devices = [Controller::default(); 16];
                    let n = source.controllers(&mut devices)?;
                    let mut sample = Sample::default();
                    for (index, pad) in devices[..n].iter().enumerate() {
                        let family = match pad.family {
                            0 => Family::Unknown,
                            1 => Family::Xbox,
                            2 => Family::PlayStation,
                            3 => Family::Nintendo,
                            4 => Family::Steam,
                            _ => return Err("invalid controller family from provider".into()),
                        };
                        // The session still owns the disconnect chord, focus
                        // suppression, face mapping, arrival and release.
                        sample.add(pad.state, family, false);
                        if index > 0 && source.attached(index as u8)? {
                            sample.additional[index - 1] = Some(IndexedPad {
                                family: pad.family as u8,
                                state: pad.state,
                                battery_supported: source.has_indexed_battery(),
                                // A failed reading never detaches the device.
                                battery: source.battery_at(index as u8).unwrap_or_default(),
                            });
                        }
                    }
                    if n != 0 && source.reports_battery() {
                        // Only the host maps source capabilities to Limelight.h.
                        sample.feedback.caps |= 0x40; // LI_CCAP_BATTERY_STATE
                        match source.battery() {
                            Ok(reading) => {
                                self.battery_failed = false;
                                sample.feedback.battery = reading;
                            }
                            Err(error) if !self.battery_failed => {
                                self.battery_failed = true;
                                crate::incident::warn(
                                    "input.battery",
                                    "Controller battery update skipped",
                                    error,
                                    "Gamepad input continues while battery reporting retries",
                                );
                            }
                            Err(_) => {}
                        }
                    }
                    if n != 0
                        && let Some(d) = source.details()?
                    {
                        let size = self
                            .attributes
                            .map_or(0, |size| size(devices[0].family as u8, d.capabilities));
                        if size < 0 {
                            return Err(
                                "unsupported controller capabilities for this family".into()
                            );
                        }
                        if size > 0 {
                            let mut attr = Attributes {
                                len: size as u32,
                                bytes: [0; 256],
                            };
                            let out = attr
                                .bytes
                                .get_mut(..size as usize)
                                .ok_or("oversized device attributes")?;
                            source.attributes(0, out)?;
                            sample.feedback.attributes = Some(attr);
                        }
                        sample.feedback.caps |= d.capabilities;
                        sample.feedback.buttons = d.buttons;
                        sample.feedback.details = Some(d);
                        if d.capabilities & 0x108 == 0x108
                            && let Some(s) = source.surface()?
                        {
                            sample.second = Some(Touchpad {
                                device: d.device as i32,
                                fingers: std::array::from_fn(|i| {
                                    let [x, y, pressure] = s.contact[i];
                                    (s.fingers & (1 << i) != 0).then_some(Contact {
                                        x,
                                        y,
                                        pressure,
                                    })
                                }),
                            });
                        }
                        if d.capabilities & 8 != 0 {
                            sample.touchpad = Some(Touchpad {
                                device: d.device as i32,
                                fingers: std::array::from_fn(|i| {
                                    let [x, y, pressure] = d.contact[i];
                                    (d.fingers & (1 << i) != 0).then_some(Contact {
                                        x,
                                        y,
                                        pressure,
                                    })
                                }),
                            });
                        }
                        sample.feedback.motion = std::array::from_fn(|i| {
                            (d.motion & (1 << i) != 0 && d.capabilities & (0x10 << i) != 0)
                                .then_some(d.sensor[i])
                        });
                    }
                    return Ok((sample, (n != 0).then_some("package controller")));
                }
            };
            #[cfg(windows)]
            if result.1.is_none() {
                // Don't read both backends when SDL has mapped pads: they may
                // describe the same controller. XInput is a compatibility fallback.
                return self.xinput.read();
            }
            Ok(result)
        }
        fn sample(&mut self) -> Result<Sample> {
            let (mut sample, selected) = self.read()?;
            if selected != self.selected {
                println!(
                    "[input] player one source: {}",
                    selected.unwrap_or("no local gamepad")
                );
                self.selected = selected;
            }
            if let Devices::Local(Some(pads)) = &mut self.devices {
                sample.feedback = pads.feedback();
            }
            // A separate OS viewer window can own focus on Windows; keep the
            // process-wide foreground check alongside the SDL window flag.
            #[cfg(windows)]
            let focused = unsafe { ml_pad_is_foreground() != 0 };
            #[cfg(not(windows))]
            let focused = self.focused;
            sample.forward = self.background || focused;
            if self.forwarding != Some(sample.forward) {
                self.forwarding = Some(sample.forward);
                println!(
                    "[input] gamepad forwarding {} (foreground: {focused}, background input: {})",
                    if sample.forward { "enabled" } else { "paused" },
                    self.background
                );
            }
            Ok(sample)
        }
    }

    #[derive(Default)]
    pub struct Network {
        mouse: [bool; 2],
        mask: u16,
        slots: [Option<IndexedPad>; 15],
    }
    impl Sink for Network {
        fn mouse(&mut self, x: i16, y: i16, left: bool, right: bool) {
            if extended::active() {
                use crate::desktop::Message;
                if x != 0 || y != 0 {
                    extended::desktop(Message::Move { x, y });
                }
                for (i, down) in [left, right].into_iter().enumerate() {
                    if self.mouse[i] != down
                        && extended::desktop(Message::Button {
                            button: if i == 0 { 1 } else { 3 },
                            down,
                        })
                    {
                        self.mouse[i] = down;
                    }
                }
                return;
            }
            unsafe extern "C" {
                fn LiSendMouseMoveEvent(x: i16, y: i16) -> i32;
                fn LiSendMouseButtonEvent(action: i8, button: i32) -> i32;
            }
            if x != 0 || y != 0 {
                unsafe { LiSendMouseMoveEvent(x, y) };
            }
            for (i, pressed) in [left, right].into_iter().enumerate() {
                if self.mouse[i] != pressed
                    && unsafe {
                        LiSendMouseButtonEvent(
                            if pressed { 7 } else { 8 },
                            if i == 0 { 1 } else { 3 },
                        )
                    } == 0
                {
                    self.mouse[i] = pressed;
                }
            }
        }

        fn arrive(&mut self, family: Family, touchpad: bool, feedback: Feedback) -> bool {
            // Keep the values in sync with LI_CTYPE_* in Limelight.h.
            let wire = match family {
                Family::Unknown => 0,
                Family::Xbox => 1,
                Family::PlayStation => 2,
                Family::Nintendo => 3,
                Family::Steam => 4,
            };
            let buttons = feedback.buttons;
            let (attributes, length) = feedback
                .attributes
                .as_ref()
                .map_or((std::ptr::null(), 0), |v| (v.bytes.as_ptr(), v.len));
            if extended::active() {
                let caps = feedback.caps | if touchpad { 8 } else { 0 };
                let descriptor = feedback
                    .attributes
                    .as_ref()
                    .and_then(|a| a.bytes.get(..a.len as usize));
                return ext_pad::arrive(
                    0,
                    self.mask | 1,
                    wire as u8,
                    buttons,
                    caps,
                    feedback.speaker_owner,
                    descriptor,
                );
            }
            let sent = unsafe {
                ml_pad_arrive(
                    wire,
                    touchpad.into(),
                    feedback.caps,
                    feedback.speaker_owner,
                    buttons,
                    attributes,
                    length,
                )
            } == 0;
            if sent {
                println!(
                    "[input] player one announced as {family:?} (touchpad: {touchpad}, output caps: {:#06x})",
                    feedback.caps
                );
            }
            sent
        }
        fn motion(&mut self, kind: u8, [x, y, z]: [f32; 3]) -> bool {
            if extended::active() {
                return ext_pad::motion(kind, [x, y, z]);
            }
            unsafe { ml_pad_motion(kind, x, y, z) == 0 }
        }
        fn battery(&mut self, state: u8, percent: u8) -> bool {
            set_battery(0, state, percent)
        }
        fn surface(&mut self, surface: u8, finger: u32, event: Touch) -> bool {
            // LI_TOUCH_EVENT_DOWN, UP and MOVE in Limelight.h.
            let (kind, contact, pressure) = match event {
                Touch::Down(c) => (1, c, c.pressure),
                Touch::Up(c) => (2, c, 0.0),
                Touch::Move(c) => (3, c, c.pressure),
            };
            if extended::active() {
                return ext_pad::touch(surface, kind, finger, [contact.x, contact.y, pressure]);
            }
            unsafe { ml_pad_touch(surface, kind, finger, contact.x, contact.y, pressure) == 0 }
        }
        fn slots(&mut self, pads: &[Option<IndexedPad>; 15], forward: bool) {
            for (i, (previous, pad)) in self.slots.iter_mut().zip(pads).enumerate() {
                let player = (i + 1) as u8;
                let bit = 1u16 << player;
                // Remove or replace one destination without detaching its peers.
                if previous.is_some_and(|old| pad.is_none_or(|p| p.family != old.family)) {
                    if !set_state(&Pad::default(), player, self.mask & !bit) {
                        continue;
                    }
                    self.mask &= !bit;
                    *previous = None;
                }
                let Some(pad) = pad else { continue };
                if previous.is_none() {
                    let battery = pad.battery_supported.into();
                    if !attach(player, self.mask | bit, pad.family, battery) {
                        continue;
                    }
                    self.mask |= bit;
                }
                let state = if forward { pad.state } else { Pad::default() };
                let old = previous.get_or_insert_with(|| IndexedPad {
                    family: pad.family,
                    battery_supported: pad.battery_supported,
                    ..Default::default()
                });
                if old.state != state && set_state(&state, player, self.mask) {
                    old.state = state;
                }
                if let Some((state, percent)) = pad.battery {
                    if old.battery != pad.battery && set_battery(player, state, percent) {
                        old.battery = pad.battery;
                    }
                } else {
                    old.battery = None;
                }
            }
        }
        fn report(&mut self, p: Pad, active: bool) -> bool {
            self.mask = if active { self.mask | 1 } else { 0 };
            set_state(&p, 0, self.mask)
        }
    }
    pub fn status() -> Result<Option<&'static str>> {
        let factory = Factory::<Controllers>::select(&mut crate::plugins::preferences())?;
        Ok(
            LocalPads::new(true, factory, Some(gamestream_attributes), false)?
                .read()?
                .1,
        )
    }
    pub struct Capture {
        pads: LocalPads,
        feed: PadFeed,
        haptics: Option<haptics::Endpoint>,
    }
    impl Capture {
        pub fn open(
            intent: Intent,
            focused: bool,
            factory: Option<Factory<Controllers>>,
            attributes: Option<AttributeSize>,
            output: Option<haptics::HapticsOutput>,
        ) -> Result<(Self, PadFeed, Intent, LaunchPads)> {
            policy::prepare();
            let synthetic = output
                .as_ref()
                .is_some_and(haptics::HapticsOutput::synthetic);
            let mut pads = LocalPads::new(intent.background, factory, attributes, synthetic)?;
            pads.focused = focused;
            let mut initial = pads.sample()?;
            let haptics = output
                .map(|o| haptics::Endpoint::attach(o, &mut initial))
                .transpose()?;
            if let Devices::Package(p) = &mut pads.devices {
                feedback::select(
                    initial
                        .feedback
                        .details
                        .filter(|_| focused)
                        .map(|v| (v.device, v.capabilities)),
                    p,
                );
            }
            let (intent, launch_pads) = initial.launch(intent);
            let feed = PadFeed::new(initial);
            Ok((
                Self {
                    pads,
                    feed: feed.clone(),
                    haptics,
                },
                feed,
                intent,
                launch_pads,
            ))
        }
        pub fn refresh(&mut self, focused: bool, buttons: u32) -> Result<()> {
            self.pads.focused = focused;
            let mut sample = self.pads.sample()?;
            sample.contribute(focused, buttons);
            if let Some(output) = &mut self.haptics {
                if sample.family == Family::PlayStation {
                    sample.feedback.caps |= stream_compat::controller::HapticsPcm::CAPABILITY;
                }
                output.drain();
            }
            if let Devices::Package(p) = &mut self.pads.devices {
                feedback::select(
                    sample
                        .feedback
                        .details
                        .filter(|_| focused)
                        .map(|v| (v.device, v.capabilities)),
                    p,
                );
            }
            self.feed.publish(sample);
            Ok(())
        }
        pub fn feedback_ready(&self) -> bool {
            !matches!(&self.pads.devices, Devices::Local(Some(pads)) if pads.updating())
        }
        pub fn local_feedback(
            &mut self,
            at: Instant,
            r: crate::plugins::native::extra::LocalFeedback,
        ) {
            if !self.pads.focused {
                return;
            }
            let provider = match &mut self.pads.devices {
                Devices::Package(p) => Some(p),
                Devices::Virtual => return,
                Devices::Local(_) => None,
            };
            feedback::local(provider, at, r.low, r.high, r.duration_ms)
        }
    }
    impl Drop for Capture {
        fn drop(&mut self) {
            if let Devices::Package(p) = &mut self.pads.devices {
                feedback::retire(p);
            }
        }
    }
    pub fn route(intent: Intent, feed: PadFeed) -> Route<PadFeed, Network> {
        let mut r = Route::new(feed, Network::default());
        r.intent = intent;
        r
    }
}
#[cfg(sdl_controllers)]
pub(crate) use session_pads::SDL_MODULE;
#[cfg(windows)]
pub(crate) use session_pads::XINPUT_MODULE;
#[cfg(sdl_controllers)]
pub use session_pads::{AttributeSize, Capture, gamestream_attributes, route, status};
#[cfg(test)]
mod tests {
    use super::*;
    struct Source1(Option<Pad>);
    impl Source for Source1 {
        fn sample(&mut self) -> Sample {
            let mut sample = Sample {
                forward: true,
                ..Sample::default()
            };
            if let Some(pad) = self.0 {
                sample.add(pad, Family::Xbox, false);
            }
            sample
        }
    }
    #[derive(Default)]
    struct Recorder(Vec<(Pad, bool)>, Vec<Family>, bool);
    impl Sink for Recorder {
        fn arrive(&mut self, family: Family, _touchpad: bool, _feedback: Feedback) -> bool {
            self.1.push(family);
            true
        }
        fn report(&mut self, s: Pad, a: bool) -> bool {
            if std::mem::take(&mut self.2) {
                return false;
            }
            self.0.push((s, a));
            true
        }
    }
    #[test]
    fn worker_reads_latest_pad_state_and_retains_a_short_disconnect_chord() {
        let feed = PadFeed::new(Sample::default());
        let mut worker = feed.clone();
        feed.publish(Sample {
            disconnect: true,
            ..Default::default()
        });
        let pad = Pad {
            buttons: 0x1000,
            ..Default::default()
        };
        feed.publish(Sample {
            primary: Some(pad),
            forward: true,
            ..Default::default()
        });
        std::thread::spawn(move || {
            let sample = worker.sample();
            assert_eq!(sample.primary, Some(pad));
            assert!(sample.forward && sample.disconnect);
            assert!(!worker.sample().disconnect);
        })
        .join()
        .unwrap();
    }

    #[derive(Default)]
    struct TouchRecorder {
        arrival: Vec<(Family, bool)>,
        caps: u16,
        buttons: u32,
        events: Vec<(u32, Touch)>,
        second: Vec<(u32, Touch)>,
        reports: Vec<(Pad, bool)>,
        motion: Vec<(u8, [f32; 3])>,
        battery: Vec<(u8, u8)>,
        fail_next_touch: bool,
    }
    impl Sink for TouchRecorder {
        fn arrive(&mut self, family: Family, touchpad: bool, feedback: Feedback) -> bool {
            self.caps = feedback.caps;
            self.buttons = feedback.buttons;
            self.arrival.push((family, touchpad));
            true
        }
        fn report(&mut self, state: Pad, active: bool) -> bool {
            self.reports.push((state, active));
            true
        }
        fn motion(&mut self, kind: u8, value: [f32; 3]) -> bool {
            assert!(!self.reports.is_empty());
            self.motion.push((kind, value));
            true
        }
        fn battery(&mut self, state: u8, percent: u8) -> bool {
            assert!(!self.reports.is_empty());
            self.battery.push((state, percent));
            true
        }
        fn surface(&mut self, index: u8, finger: u32, event: Touch) -> bool {
            if index == 0 {
                return self.touch(finger, event);
            }
            assert_eq!(index, 1);
            self.second.push((finger, event));
            true
        }
        fn touch(&mut self, finger: u32, event: Touch) -> bool {
            assert!(!self.arrival.is_empty() && !self.reports.is_empty());
            if std::mem::take(&mut self.fail_next_touch) {
                return false;
            }
            self.events.push((finger, event));
            true
        }
    }

    #[cfg(any(target_os = "linux", all(windows, target_env = "gnu")))]
    #[test]
    fn package_controller_battery_uses_existing_route_and_recovers_after_invalid_readings() {
        use crate::plugins::native::{Controllers, Factory};
        use std::{fs, process::Command};

        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("controller-source.json"), r#"{
            "id":"core.controller-source.test","name":"Fixture","contract":"controller-source/1",
            "settings":[{"key":"test","kind":"choice","label":"Test","choices":["✓","other"],"default":"✓"}]
        }"#).unwrap();
        let mut cc = Command::new(if cfg!(windows) { "gcc" } else { "cc" });
        if !cfg!(windows) {
            cc.args(["-fPIC", "-pthread"]);
        }
        let name = format!(
            "core.controller-source.test.{}",
            std::env::consts::DLL_EXTENSION
        );
        assert!(
            cc.current_dir(env!("CARGO_MANIFEST_DIR"))
                .args([
                    "-std=c11",
                    "-shared",
                    "-Inative",
                    r#"-DSLOT="controller-source""#,
                    "native/tests/media_provider.c",
                    "-o"
                ])
                .arg(root.path().join(name))
                .status()
                .unwrap()
                .success()
        );

        let factory = Factory::<Controllers>::fixture(root.path()).unwrap();
        let intent = Intent {
            background: true,
            ..Default::default()
        };
        let (mut capture, feed, _, _) = Capture::open(
            intent,
            true,
            Some(factory),
            Some(gamestream_attributes),
            None,
        )
        .unwrap();
        assert_eq!(feed.clone().sample().feedback.caps, 0x40);
        let mut route = Route::new(feed, TouchRecorder::default());
        route.poll();
        // The fixture repeats the reading, returns two out-of-range values,
        // omits a sample and fails once. No bad data can replace pad state.
        for _ in 2..=6 {
            capture.refresh(true, 0).unwrap();
            route.poll();
            assert_eq!(route.sink.battery, [(2, 70)]);
            assert_eq!(route.sink.reports.len(), 1);
            assert_eq!(route.sink.reports[0].0.buttons, 0x1000);
        }
        for _ in 7..=8 {
            capture.refresh(true, 0).unwrap();
            route.poll();
        }
        assert_eq!(route.sink.battery, [(2, 70), (3, 255), (5, 100)]);
        assert_eq!(route.sink.arrival, [(Family::Xbox, false)]);
    }

    #[test]
    fn second_surface_releases_independently_and_virtual_buttons_preserve_physical_state() {
        let finger = Contact {
            x: 0.1,
            y: 0.3,
            pressure: 0.5,
        };
        let mut sample = Sample {
            primary: Some(Pad {
                buttons: 0x2000,
                ..Default::default()
            }),
            family: Family::Steam,
            forward: true,
            touchpad: Some(Touchpad {
                device: 10,
                fingers: [Some(finger), None],
            }),
            second: Some(Touchpad {
                device: 10,
                fingers: [None, Some(finger)],
            }),
            ..Sample::default()
        };
        sample.additional[2] = Some(IndexedPad {
            family: 2,
            ..Default::default()
        });
        let (_, launch) = sample.launch(Default::default());
        assert_eq!((launch.connected, launch.playstation), (9, 8));
        let mut mixed = sample;
        mixed.contribute(true, 0x1000);
        let feed = PadFeed::new(mixed);
        let mut route = Route::new(feed.clone(), TouchRecorder::default());
        route.poll();
        assert_eq!(route.sink.arrival, [(Family::Steam, true)]);
        assert_eq!(route.sink.caps & DUAL_TOUCHPAD, DUAL_TOUCHPAD);
        assert_eq!(route.sink.buttons, STANDARD_BUTTONS);
        assert_eq!(route.sink.reports.last().unwrap().0.buttons, 0x3000);
        sample.second = None;
        sample.contribute(false, 0x1000);
        feed.publish(sample);
        route.poll();
        assert_eq!(route.sink.reports.last().unwrap().0.buttons, 0x2000);
        assert_eq!(
            route.sink.second,
            [(1, Touch::Down(finger)), (1, Touch::Up(finger))]
        );
        assert_eq!(route.sink.events, [(0, Touch::Down(finger))]);
        route.stop();
        assert_eq!(route.sink.events.last(), Some(&(0, Touch::Up(finger))));
    }

    #[test]
    fn motion_is_focus_gated_and_battery_changes_are_routed_once() {
        let still = [0.0, 0.0, 9.8];
        let moving = [1.0, 0.0, 9.8];
        let mut sample = Sample {
            primary: Some(Pad::default()),
            forward: true,
            feedback: Feedback {
                motion: [Some(still), None],
                battery: Some((2, 50)),
                ..Default::default()
            },
            ..Default::default()
        };
        let feed = PadFeed::new(sample);
        let mut route = Route::new(feed.clone(), TouchRecorder::default());
        route.poll();
        route.poll();
        sample.forward = false;
        sample.feedback.motion[0] = Some(moving);
        sample.feedback.battery = Some((2, 20));
        feed.publish(sample);
        route.poll();
        assert_eq!(route.sink.motion, [(1, still)]);
        assert_eq!(route.sink.battery, [(2, 50), (2, 20)]);
        sample.forward = true;
        feed.publish(sample);
        route.poll();
        assert_eq!(route.sink.motion, [(1, still), (1, moving)]);
    }

    #[test]
    fn mapped_click_and_paddles_work_without_touch_tracking() {
        let buttons = TOUCHPAD_CLICK | 0x21_0000;
        let mut sample = Sample {
            primary: Some(Pad {
                buttons,
                ..Default::default()
            }),
            family: Family::PlayStation,
            feedback: Feedback {
                buttons: STANDARD_BUTTONS | buttons,
                ..Default::default()
            },
            forward: true,
            ..Default::default()
        };
        sample.contribute(true, 0x1000);
        let mut route = Route::new(PadFeed::new(sample), TouchRecorder::default());
        route.intent.face_map = Some(FaceMap::SWAP);
        route.poll();
        assert_eq!(route.sink.arrival, [(Family::PlayStation, false)]);
        assert_eq!(route.sink.buttons, STANDARD_BUTTONS | buttons);
        assert_eq!(route.sink.reports[0].0.buttons, buttons | 0x2000);
        assert!(route.sink.events.is_empty());
    }

    #[test]
    fn switching_pads_does_not_add_unannounced_touch_controls() {
        let contact = Contact {
            x: 0.3,
            y: 0.4,
            pressure: 0.5,
        };
        let surface = Touchpad {
            device: 9,
            fingers: [Some(contact), None],
        };
        let mut sample = Sample {
            primary: Some(Pad::default()),
            family: Family::Steam,
            forward: true,
            touchpad: Some(surface),
            ..Default::default()
        };
        let feed = PadFeed::new(sample);
        let mut route = Route::new(feed.clone(), TouchRecorder::default());
        route.poll();
        sample.primary.as_mut().unwrap().buttons = TOUCHPAD_CLICK | 0x1000;
        sample.feedback.buttons = STANDARD_BUTTONS | TOUCHPAD_CLICK;
        sample.second = Some(surface);
        feed.publish(sample);
        route.poll();
        assert_eq!(route.sink.events, [(0, Touch::Down(contact))]);
        assert!(route.sink.second.is_empty());
        assert_eq!(route.sink.reports.last().unwrap().0.buttons, 0x1000);
    }

    #[test]
    fn dualsense_replaces_a_steam_pad_with_touch_but_no_click() {
        let mut sample = Sample {
            primary: Some(Pad::default()),
            family: Family::Steam,
            touchpad: Some(Touchpad {
                device: 1,
                fingers: [None, None],
            }),
            forward: true,
            ..Default::default()
        };
        let feed = PadFeed::new(sample);
        let mut route = Route::new(feed.clone(), TouchRecorder::default());
        route.poll();
        sample.family = Family::PlayStation;
        sample.touchpad.as_mut().unwrap().device = 2;
        sample.primary.as_mut().unwrap().buttons = TOUCHPAD_CLICK;
        feed.publish(sample);
        route.poll();
        route.poll();
        assert_eq!(
            route.sink.arrival,
            [(Family::Steam, true), (Family::PlayStation, true)]
        );
        assert_eq!(route.sink.reports.last().unwrap().0.buttons, TOUCHPAD_CLICK);
    }

    #[test]
    fn late_touchpad_announces_before_first_click() {
        let mut sample = Sample {
            primary: Some(Pad::default()),
            family: Family::PlayStation,
            forward: true,
            ..Default::default()
        };
        let feed = PadFeed::new(sample);
        let mut route = Route::new(feed.clone(), TouchRecorder::default());
        route.poll();
        sample.primary.as_mut().unwrap().buttons = TOUCHPAD_CLICK;
        sample.touchpad = Some(Touchpad {
            device: 1,
            fingers: [None, None],
        });
        feed.publish(sample);
        route.poll();
        route.poll();
        assert_eq!(
            route.sink.arrival,
            [(Family::PlayStation, false), (Family::PlayStation, true)]
        );
        assert_eq!(route.sink.reports.last().unwrap().0.buttons, TOUCHPAD_CLICK);
    }

    #[test]
    fn touchpad_forwards_click_and_two_fingers_and_releases_on_focus_loss() {
        let a = Contact {
            x: 0.1,
            y: 0.2,
            pressure: 1.0,
        };
        let b = Contact { x: 0.4, ..a };
        let c = Contact { y: 0.7, ..b };
        let pad = Pad {
            buttons: TOUCHPAD_CLICK | 0x1000,
            ..Default::default()
        };
        let mut sample = Sample {
            primary: Some(pad),
            family: Family::PlayStation,
            forward: true,
            touchpad: Some(Touchpad {
                device: 1,
                fingers: [Some(a), None],
            }),
            ..Default::default()
        };
        let feed = PadFeed::new(sample);
        let mut route = Route::new(feed.clone(), TouchRecorder::default());
        route.intent.face_map = Some(FaceMap::SWAP);
        route.poll();
        route.poll(); // Unchanged contacts and buttons are not resent.
        sample.touchpad.as_mut().unwrap().fingers = [Some(b), Some(c)];
        feed.publish(sample);
        route.poll();
        sample.forward = false;
        feed.publish(sample);
        route.poll();
        route.stop();
        assert_eq!(route.sink.arrival, [(Family::PlayStation, true)]);
        assert_eq!(
            route.sink.events,
            [
                (0, Touch::Down(a)),
                (0, Touch::Move(b)),
                (1, Touch::Down(c)),
                (0, Touch::Up(b)),
                (1, Touch::Up(c)),
            ]
        );
        assert_eq!(
            route.sink.reports,
            [
                (
                    Pad {
                        buttons: TOUCHPAD_CLICK | 0x2000,
                        ..pad
                    },
                    true
                ),
                (Pad::default(), true),
                (Pad::default(), false),
            ]
        );
    }

    #[test]
    fn touchpad_retries_release_before_reusing_finger_ids_on_pad_switch() {
        let contact = Contact {
            x: 0.5,
            y: 0.5,
            pressure: 1.0,
        };
        let mut sample = Sample {
            primary: Some(Pad::default()),
            family: Family::PlayStation,
            forward: true,
            touchpad: Some(Touchpad {
                device: 1,
                fingers: [Some(contact), None],
            }),
            ..Default::default()
        };
        let feed = PadFeed::new(sample);
        let mut route = Route::new(feed.clone(), TouchRecorder::default());
        route.poll();
        sample.touchpad.as_mut().unwrap().device = 2;
        feed.publish(sample);
        route.sink.fail_next_touch = true;
        route.poll();
        assert_eq!(route.sink.events, [(0, Touch::Down(contact))]);
        route.poll();
        route.stop();
        assert_eq!(route.sink.arrival, [(Family::PlayStation, true)]);
        assert_eq!(
            route.sink.events,
            [
                (0, Touch::Down(contact)),
                (0, Touch::Up(contact)),
                (0, Touch::Down(contact)),
                (0, Touch::Up(contact)),
            ]
        );
    }

    #[test]
    fn mapped_report_preserves_axes_and_non_face_buttons() {
        let p = Pad {
            buttons: 0x5011,
            lx: -123,
            rt: 211,
            ..Default::default()
        };
        let mut r = Route::new(Source1(Some(p)), Recorder::default());
        r.intent.face_map = FaceMap::parse(&[3, 1, 0, 2]);
        assert!(!r.poll());
        r.stop();
        assert_eq!(
            r.sink.0,
            [
                (
                    Pad {
                        buttons: 0x9011,
                        ..p
                    },
                    true
                ),
                (Pad::default(), false)
            ]
        );
    }
    #[test]
    fn disconnect_chord_releases_prior_state_without_forwarding_chord() {
        let p = Pad {
            buttons: 0x30,
            ..Default::default()
        };
        let mut route = Route::new(Source1(Some(p)), Recorder::default());
        assert!(!route.poll());
        route.source.0 = Some(Pad {
            buttons: 0x330,
            ..p
        });
        assert!(route.poll());
        assert_eq!(route.sink.0, [(p, true), (Pad::default(), false)]);
    }
    #[test]
    fn disconnect_checks_each_pad_even_when_host_forwarding_is_suppressed() {
        struct TwoPads([Pad; 2], bool);
        impl Source for TwoPads {
            fn sample(&mut self) -> Sample {
                let mut sample = Sample {
                    forward: self.1,
                    ..Sample::default()
                };
                for pad in self.0 {
                    sample.add(pad, Family::Xbox, false);
                }
                sample
            }
        }
        let pad = |buttons| Pad {
            buttons,
            ..Pad::default()
        };
        let mut route = Route::new(TwoPads([pad(0x30), pad(0x300)], true), Recorder::default());
        assert!(!route.poll()); // Half the chord on each pad doesn't count.
        route.source.1 = false;
        assert!(!route.poll()); // Focus loss neutralizes player one.
        route.source.0[1] = pad(0x330);
        assert!(route.poll()); // Complete chord on the non-primary pad.
        assert_eq!(
            route.sink.0,
            [
                (pad(0x30), true),
                (Pad::default(), true),
                (Pad::default(), false),
            ]
        );
    }
    #[test]
    fn stats_chord_is_local_and_edge_triggered() {
        let chord = Some(Pad {
            buttons: 0x4320,
            ..Default::default()
        });
        let mut route = Route::new(Source1(chord), Recorder::default());
        assert!(!route.poll());
        assert!(route.take_stats_toggle());
        route.poll();
        assert!(!route.take_stats_toggle());
        assert_eq!(route.sink.0, [(Pad::default(), true)]);
        route.source.0 = None;
        route.poll();
        route.source.0 = chord;
        route.poll();
        assert!(route.take_stats_toggle());
    }
    #[test]
    fn start_is_forwarded_and_mouse_mode_only_switches_on_long_release() {
        let start = Pad {
            buttons: 0x10,
            ..Pad::default()
        };
        let neutral = Pad::default();
        let mut route = Route::new(Source1(Some(start)), Recorder::default());
        route.intent.mouse = true;
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);

        route.poll_at(at(0));
        assert_eq!(route.sink.0, [(start, true)]);
        route.source.0 = Some(neutral);
        route.poll_at(at(700));
        assert!(!route.mouse_mode);
        assert_eq!(route.sink.0, [(start, true), (neutral, true)]);

        route.source.0 = Some(start);
        route.poll_at(at(900));
        route.poll_at(at(1700));
        assert!(!route.mouse_mode);
        assert_eq!(route.sink.0.last(), Some(&(start, true)));
        route.source.0 = Some(neutral);
        route.poll_at(at(1710));
        assert!(route.mouse_mode);
        assert_eq!(route.sink.0.last(), Some(&(neutral, true)));

        let a = Pad {
            buttons: 0x1000,
            ..Pad::default()
        };
        route.source.0 = Some(a);
        route.poll_at(at(1750));
        assert_eq!(route.sink.0.last(), Some(&(neutral, true)));
        route.source.0 = Some(start);
        route.poll_at(at(1800));
        route.source.0 = Some(a);
        route.poll_at(at(2560));
        assert!(!route.mouse_mode);
        assert_eq!(route.sink.0.last(), Some(&(a, true)));
    }

    #[test]
    fn losing_focus_does_not_count_as_releasing_a_long_start_press() {
        let start = Pad {
            buttons: 0x10,
            ..Pad::default()
        };
        let feed = PadFeed::new(Sample {
            primary: Some(start),
            forward: true,
            ..Default::default()
        });
        let mut route = Route::new(feed.clone(), Recorder::default());
        route.intent.mouse = true;
        let now = Instant::now();
        route.poll_at(now);
        feed.publish(Sample {
            primary: Some(start),
            forward: false,
            ..Default::default()
        });
        route.poll_at(now + Duration::from_secs(1));
        assert!(!route.mouse_mode);
        assert_eq!(route.sink.0, [(start, true), (Pad::default(), true)]);
    }

    #[test]
    fn connected_native_families_bypass_forced_xbox_and_keep_their_slot() {
        let start = Intent::parse("0,1,0,0").unwrap();
        let (empty_intent, empty_pads) = Sample::default().launch(start);
        assert!(empty_intent.force);
        assert_eq!((empty_pads.connected, empty_pads.playstation), (1, 0));

        let pad = Pad {
            buttons: 0x1000,
            ..Pad::default()
        };
        let mut sample = Sample {
            forward: true,
            ..Sample::default()
        };
        sample.add(pad, Family::Xbox, false);
        let (xbox_intent, xbox_pads) = sample.launch(start);
        assert!(xbox_intent.force);
        assert_eq!((xbox_pads.connected, xbox_pads.playstation), (1, 0));
        for (family, psmap) in [(Family::PlayStation, 1), (Family::Nintendo, 0)] {
            sample.add(pad, family, true);
            let (intent, pads) = sample.launch(start);
            assert!(intent.force);
            assert!(!intent.force_xbox());
            assert_eq!((pads.connected, pads.playstation), (1, psmap));

            let feed = PadFeed::new(sample);
            let mut route = Route::new(feed.clone(), Recorder::default());
            route.intent = intent;
            route.poll();
            feed.publish(Sample::default());
            route.poll();
            feed.publish(sample);
            route.poll();
            assert_eq!(route.sink.1, [family]);
            assert_eq!(
                route.sink.0,
                [(pad, true), (Pad::default(), true), (pad, true)]
            );
            route.stop();
            assert_eq!(route.sink.0.last(), Some(&(Pad::default(), true)));

            let (ordinary, _) = sample.launch(Intent::default());
            let mut route = Route::new(feed, Recorder::default());
            route.intent = ordinary;
            route.poll();
            route.stop();
            assert_eq!(route.sink.0, [(pad, true), (Pad::default(), false)]);
        }
    }

    #[test]
    fn forced_player_one_stays_attached_through_focus_loss_and_hotplug() {
        let pressed = Pad {
            buttons: 0x1000,
            ..Default::default()
        };
        let mut route = Route::new(Source1(None), Recorder::default());
        route.intent = Intent::parse("0,1,0,0").unwrap();
        route.poll(); // No local pad at startup.
        route.source.0 = Some(pressed);
        route.poll(); // Pad connects and sends a button.
        route.source.0 = Some(Pad::default());
        route.poll(); // Unfocused: the source sends neutral, not detach.
        route.source.0 = None;
        route.poll(); // Actual unplug: player one stays attached in force mode.
        route.source.0 = Some(pressed);
        route.poll(); // No new arrival on replug.
        route.stop();
        assert_eq!(route.sink.1, [Family::Xbox]);
        assert_eq!(
            route.sink.0,
            [
                (Pad::default(), true),
                (pressed, true),
                (Pad::default(), true),
                (pressed, true),
                (Pad::default(), true),
            ]
        );
    }
    #[test]
    fn late_player_one_reconnects_to_the_same_slot_without_force() {
        let p = Pad {
            buttons: 0x1000,
            rt: 222,
            ly: -23456,
            ..Default::default()
        };
        let mut r = Route::new(Source1(None), Recorder::default());
        r.poll();
        assert!(r.sink.1.is_empty()); // Don't create a controller before one is seen.
        r.source.0 = Some(p);
        r.sink.2 = true;
        r.poll(); // First state report fails and will be retried.
        r.poll();
        r.source.0 = None;
        r.sink.2 = true;
        r.poll(); // A failed neutral report is also retried.
        r.poll();
        r.poll();
        r.source.0 = Some(p);
        r.poll();
        r.stop();
        r.stop();
        assert_eq!(
            r.sink.0,
            [
                (p, true),
                (Pad::default(), true),
                (p, true),
                (Pad::default(), false)
            ]
        );
        assert_eq!(r.sink.1, [Family::Xbox]);
    }
}
