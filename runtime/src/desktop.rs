//! Session-scoped desktop capture. Only an active connection accepts reports;
//! the connection owner releases its held state before stopping the provider.
#[cfg(any(windows, test))]
mod hosted;
pub(crate) mod provider;
use crate::plugins::native::extra::LocalFeedback;
use crate::plugins::{
    native::{Desktop, Plugins},
    packaged::{KEYS, MOUSE, TOUCH, key_claim},
};
#[cfg(all(test, any(windows, target_os = "linux")))]
use sdl3::mouse::MouseButton;
use sdl3::{
    event::{Event, WindowEvent},
    keyboard::{Keycode, Mod, Scancode},
    video::{FullscreenType, Window},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Instant,
};
use streaming_input::policy;
#[derive(Clone, Copy, Default)]
pub struct Intent {
    pub absolute: bool,
    pub swap: bool,
    pub reverse: bool,
    pub grab: u8,
    pub trackpad: bool,
}
impl Intent {
    pub fn parse(s: &str) -> Option<Self> {
        let v = s
            .split(',')
            .map(str::parse::<u8>)
            .collect::<std::result::Result<Vec<_>, _>>()
            .ok()?;
        let [absolute, swap, reverse, grab, trackpad] = *v.as_slice() else {
            return None;
        };
        if [absolute, swap, reverse, trackpad].iter().any(|n| *n > 1) || grab > 2 {
            return None;
        }
        Some(Self {
            absolute: absolute != 0,
            swap: swap != 0,
            reverse: reverse != 0,
            grab,
            trackpad: trackpad != 0,
        })
    }
}
#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Message<'a> {
    Key {
        code: u8,
        down: bool,
        modifiers: i8,
    },
    Button {
        button: u8,
        down: bool,
    },
    Move {
        x: i16,
        y: i16,
    },
    Position {
        x: i16,
        y: i16,
        width: i16,
        height: i16,
    },
    Scroll {
        x: i8,
        y: i8,
    },
    Text {
        text: &'a str,
    },
    Contact {
        pen: bool,
        phase: u8,
        id: u32,
        x: f32,
        y: f32,
        pressure: f32,
        major: f32,
        minor: f32,
        rotation: u16,
        tool: u8,
        buttons: u8,
        tilt: u8,
    },
}
struct Output {
    send: Box<dyn Fn(Message<'_>) -> bool + Send + Sync>,
    contacts: fn() -> bool,
}
impl Output {
    fn key(&self, code: u8, down: bool, modifiers: i8) -> bool {
        (self.send)(Message::Key {
            code,
            down,
            modifiers,
        })
    }
    fn button(&self, button: u8, down: bool) -> bool {
        (self.send)(Message::Button { button, down })
    }
    fn relative(&self, x: i16, y: i16) {
        (self.send)(Message::Move { x, y });
    }
}
struct Held {
    output: Output,
    contacts: [bool; 2],
    keys: BTreeSet<u8>,
    buttons: BTreeSet<u8>,
}
impl Held {
    fn transition(set: &mut BTreeSet<u8>, code: u8, down: bool, send: impl FnOnce() -> bool) {
        if set.contains(&code) != down && send() {
            if down {
                set.insert(code);
            } else {
                set.remove(&code);
            }
        }
    }
    fn release(&mut self) {
        self.cancel_contacts();
        self.keys.retain(|&k| !self.output.key(k, false, 0));
        self.buttons.retain(|&b| !self.output.button(b, false));
    }
}
struct State {
    active: bool,
    feedback: Option<(Instant, LocalFeedback)>,
    #[cfg(windows)]
    hosted_pointer: Option<[u8; 8]>,
    held: Held,
}
#[derive(Clone)]
pub struct Link(Arc<Mutex<State>>);
pub struct Live(Link);
impl Drop for Live {
    fn drop(&mut self) {
        if let Ok(mut s) = self.0.0.lock() {
            s.held.release();
            s.active = false;
            s.feedback = None;
        }
    }
}
impl Link {
    pub(crate) fn new(
        send: impl Fn(Message<'_>) -> bool + Send + Sync + 'static,
        contacts: fn() -> bool,
    ) -> Self {
        Self(Arc::new(Mutex::new(State {
            active: false,
            feedback: None,
            #[cfg(windows)]
            hosted_pointer: None,
            held: Held {
                output: Output {
                    send: Box::new(send),
                    contacts,
                },
                contacts: [false; 2],
                keys: Default::default(),
                buttons: Default::default(),
            },
        })))
    }
    // This hint comes from the authenticated launch, never a saved user
    // preference. Keep it scoped to the link and out of public DesktopOptions.
    #[cfg(windows)]
    pub(crate) fn set_hosted(&self, id: Option<[u8; 8]>) {
        self.0.lock().expect("input state").hosted_pointer = id;
    }

    pub fn open(&self) -> Live {
        self.0.lock().expect("input state").active = true;
        Live(self.clone())
    }
    pub(crate) fn live(&self) -> bool {
        self.0.lock().is_ok_and(|s| s.active)
    }
    // One request per session, shared by desktop mappers, native audio sinks
    // and stream-io. The viewer rechecks input focus and pulse age on delivery.
    pub(crate) fn offer_feedback(&self, pulse: LocalFeedback) -> bool {
        if (1..=250).contains(&pulse.duration_ms)
            && let Ok(mut state) = self.0.lock()
            && state.active
        {
            state.feedback = Some((Instant::now(), pulse));
            true
        } else {
            false
        }
    }
    #[cfg(any(sdl_controllers, test))]
    pub(crate) fn take_feedback(&self) -> Option<(Instant, LocalFeedback)> {
        self.0.lock().ok()?.feedback.take()
    }
    fn use_active(&self, f: impl FnOnce(&mut Held)) {
        if let Ok(mut s) = self.0.lock()
            && s.active
        {
            f(&mut s.held)
        }
    }
}
/// Key maps, plugin events and saved bindings keep SDL 2's number and name for
/// each key. SDL 3 moved the media and system keys. None is a new SDL 3 key.
fn classic(sc: Scancode) -> Option<(u32, &'static str)> {
    use Scancode::*;
    let n = sc as u32;
    Some(match sc {
        MediaNextTrack => (258, "AudioNext"),
        MediaPreviousTrack => (259, "AudioPrev"),
        MediaStop => (260, "AudioStop"),
        MediaPlayPause | MediaPlay => (261, "AudioPlay"),
        MediaSelect => (263, "MediaSelect"),
        AcSearch | AcHome | AcBack | AcForward | AcStop | AcRefresh | AcBookmarks => {
            (n - AcSearch as u32 + 268, sc.name())
        }
        MediaEject => (281, "Eject"),
        Sleep => (282, "Sleep"),
        MediaRewind => (285, "AudioRewind"),
        MediaFastForward => (286, "AudioFastForward"),
        _ if (Sleep as u32..SoftLeft as u32).contains(&n) => return None,
        _ => (n, sc.name()),
    })
}
pub(crate) fn show_cursor(on: bool) {
    use sdl3::sys::mouse::*;
    // SAFETY: called on the thread that owns the SDL video subsystem.
    unsafe {
        if on {
            SDL_ShowCursor()
        } else {
            SDL_HideCursor()
        }
    };
}
fn mods(m: Mod) -> i8 {
    i8::from(m.intersects(Mod::LSHIFTMOD | Mod::RSHIFTMOD))
        | i8::from(m.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD)) << 1
        | i8::from(m.intersects(Mod::LALTMOD | Mod::RALTMOD)) << 2
        | i8::from(m.intersects(Mod::LGUIMOD | Mod::RGUIMOD)) << 3
}
/// Something held down. Whoever got the press also gets its end.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Press {
    Key(i32),
    Button(u32),
    Finger(u64),
}
/// M7_INPUT_* in media_provider.h.
const WATCH: u32 = 1 << 4;
const LAYER: u32 = 1 << 5;
/// A visible draw plugin that wants input, by the name it shares with its
/// input half. Area is normalized to the window.
#[derive(Clone, Default, PartialEq, Debug)]
pub(crate) struct Panel {
    pub name: String,
    pub area: [f32; 4],
    pub pointer: bool,
    pub focus: bool,
}
pub struct Capture {
    link: Link,
    w: Window,
    p: Intent,
    #[cfg(windows)]
    pointer_mode: Option<hosted::PointerMode>,
    builtin: Option<provider::Mapping>,
    mappers: Plugins<Desktop>,
    pads: BTreeMap<String, u32>, // each mapper's share of pad_buttons
    panels: Vec<Panel>,          // topmost first
    pressed: BTreeMap<Press, Option<String>>, // the panel that took it, if any
    pub(crate) clicked: Option<String>, // a panel to bring to the front
    mapping_failed: bool,
    viewport: provider::Viewport,
    local: u16,
    pub(crate) pad_buttons: u32,
    enabled: bool,
    acquired: bool,
    suspended: bool,
    region: bool,
    cursor: bool,
    ignore: BTreeSet<i32>,
    finger: Option<(i64, bool)>,
    rest: (f32, f32), // relative motion not yet reported, below one unit
}
crate::plugins::builtin!(Capture, "sdl-desktop", "Desktop input", "desktop-input/1");

impl Capture {
    pub fn new(link: Link, w: Window, p: Intent, mappers: Plugins<Desktop>) -> Self {
        // Resolve the session map before starting playback. No worker startup
        // or synchronous IPC belongs on the viewer's event path.
        let builtin = provider::Mapping::load(p)
            .inspect_err(|error| crate::incident::warn(
                "desktop.map",
                "Desktop input mapping failed",
                error,
                "Desktop capture disabled for this session. Local disconnect shortcuts still work.",
            ))
            .ok();
        #[cfg(windows)]
        let hosted_pointer = link.0.lock().expect("input state").hosted_pointer;
        Self {
            mappers,
            #[cfg(windows)]
            pointer_mode: hosted_pointer.and_then(hosted::PointerMode::open),
            mapping_failed: builtin.is_none(),
            builtin,
            pads: Default::default(),
            panels: vec![],
            pressed: Default::default(),
            clicked: None,
            viewport: Default::default(),
            local: 0,
            pad_buttons: 0,
            link,
            w,
            p,
            enabled: true,
            acquired: false,
            suspended: false,
            region: false,
            cursor: false,
            ignore: Default::default(),
            finger: None,
            rest: (0., 0.),
        }
    }
    fn release(&mut self) {
        self.link.use_active(Held::release);
        if self.acquired {
            self.mappers.reset();
            self.relative(false);
            show_cursor(true);
            self.w.set_mouse_grab(false);
            self.w.set_keyboard_grab(false);
            self.acquired = false;
        }
        self.local = 0;
        self.pads.clear();
        self.pad_buttons = 0;
        self.pressed.clear();
        self.finger = None;
        self.rest = (0., 0.);
    }
    /// Returns whether the pointer is now relative.
    fn relative(&self, on: bool) -> bool {
        use sdl3::sys::mouse::*;
        // SAFETY: the capture holds a live window on the video thread.
        unsafe {
            SDL_SetWindowRelativeMouseMode(self.w.raw(), on);
            SDL_GetWindowRelativeMouseMode(self.w.raw())
        }
    }
    fn grab(&mut self) {
        let captured = self.relative(!self.p.absolute);
        // Some mobile SDL drivers cannot capture a relative pointer. Keep
        // mapper coordinates and position reports in the actual pointer mode.
        if cfg!(any(target_os = "android", target_os = "macos")) && !self.p.absolute && !captured {
            self.p.absolute = true;
        }
        show_cursor(self.p.absolute && self.cursor);
        self.w.set_mouse_grab(self.region || !self.p.absolute);
        self.w.set_keyboard_grab(
            self.p.grab == 2
                || self.p.grab == 1 && self.w.fullscreen_state() != FullscreenType::Off,
        );
        self.acquired = true;
    }
    pub(crate) fn input_focused(&self) -> bool {
        !self.suspended && self.w.has_input_focus()
    }
    pub fn sync(&mut self) {
        let acquire =
            self.enabled && !self.mapping_failed && self.link.live() && self.input_focused();
        #[cfg(windows)]
        if acquire && let Some(mode) = self.pointer_mode.as_ref() {
            let position = mode.position(self.w.size());
            let absolute = position.is_some();
            if absolute != self.p.absolute {
                self.p.absolute = absolute;
                // Reconfigure SDL without releasing held buttons, keys or panels.
                if self.acquired {
                    self.grab();
                    // SDL restores the old cursor when it leaves raw mode.
                    // Replay the first absolute move through normal SDL mapping.
                    if let Some((x, y)) = position {
                        // SAFETY: the window is live and this is its event thread.
                        unsafe {
                            sdl3::sys::mouse::SDL_WarpMouseInWindow(
                                self.w.raw(),
                                x as f32,
                                y as f32,
                            );
                        }
                    }
                }
                println!("[input] Hosted pointer mode changed, absolute={absolute}");
            }
        }
        if acquire && !self.acquired {
            self.grab()
        } else if !acquire && self.acquired {
            self.release()
        }
        for i in self.mappers.running().collect::<Vec<_>>() {
            // One failed mapper releases capture, which ends the round.
            if self.acquired && self.mappers[i].extended() {
                self.map_extended(i, None, 0);
            }
            if self.acquired
                && let Some(pulse) = self.mappers[i].local_feedback()
            {
                self.link.offer_feedback(pulse);
            }
        }
    }
    /// Offer an event to one mapper. True if it goes no further.
    fn offer(&mut self, i: usize, e: &Event, why: u32) -> bool {
        if self.mappers[i].extended() {
            return self.map_extended(i, Some(e), why);
        }
        if !self.acquired || !self.link.live() || !self.input_focused() {
            return true;
        }
        let mapper = &mut self.mappers[i];
        let mut batch = [provider::Report::default(); 4];
        match provider::translate(e, self.w.size(), self.p, &mut batch, |event, out| {
            event.flags |= why;
            mapper.desktop(event, out)
        }) {
            Ok(Some(reports)) if why != WATCH => {
                reports.iter().for_each(|report| self.forward(report));
                true
            }
            Ok(_) => false, // the mapping explicitly delegated this event
            Err(error) => {
                self.mapper_failed(i, error);
                true
            }
        }
    }
    /// Others go on only if they cover what it did. Otherwise raw input would
    /// reach the host in place of the mapped one.
    fn mapper_failed(&mut self, i: usize, error: impl std::fmt::Display) {
        self.release();
        let error = format!("{}: {error}", self.mappers[i].id());
        self.mapping_failed = !self.mappers.turn_off(i);
        crate::incident::warn(
            "desktop.map",
            "Desktop input mapping failed",
            error,
            if self.mapping_failed {
                "Desktop capture released for this session. Local disconnect shortcuts still work."
            } else {
                "This plugin is off for the session. The others continue."
            },
        );
    }
    /// Watchers, then the panel under the pointer, then whoever claimed it.
    fn map(&mut self, e: &Event) -> bool {
        for i in self
            .mappers
            .running()
            .filter(|i| self.mappers[*i].watches())
            .collect::<Vec<_>>()
        {
            if self.offer(i, e, WATCH) {
                return true;
            }
        }
        if let Some(name) = self.panel(e) {
            let half = self
                .mappers
                .running()
                .find(|i| self.mappers[*i].name() == name);
            if half.is_some_and(|i| self.offer(i, e, LAYER)) {
                return true;
            }
        }
        let key;
        let claims: &[&str] = match e {
            Event::KeyDown {
                scancode: Some(s), ..
            }
            | Event::KeyUp {
                scancode: Some(s), ..
            } => {
                key = key_claim(classic(*s).map_or("", |c| c.1));
                &[&key, KEYS]
            }
            Event::MouseButtonDown { .. }
            | Event::MouseButtonUp { .. }
            | Event::MouseMotion { .. }
            | Event::MouseWheel { .. } => &[MOUSE],
            Event::FingerDown { .. } | Event::FingerUp { .. } | Event::FingerMotion { .. } => {
                &[TOUCH]
            }
            _ => &[],
        };
        let asked: Vec<_> = claims.iter().flat_map(|c| self.mappers.chain(c)).collect();
        for (n, i) in asked.iter().enumerate() {
            // One plugin can hold both the key and the keyboard.
            if !asked[..n].contains(i) && self.offer(*i, e, 0) {
                return true;
            }
        }
        false
    }
    /// The panel this event belongs to. A press and all that follows stay
    /// together, so neither a panel nor the host is left with a stuck button.
    fn panel(&mut self, e: &Event) -> Option<String> {
        use Event::*;
        let size = self.w.size();
        let at = |x: f32, y: f32| {
            self.panels.iter().find(|p| {
                let [px, py, w, h] = p.area;
                p.pointer && x >= px && y >= py && x < px + w && y < py + h
            })
        };
        let focus = || self.panels.iter().find(|p| p.focus);
        // Relative motion has no position, so only an open panel can take it.
        let mouse = |x: f32, y: f32| {
            if self.p.absolute {
                at(x / size.0.max(1) as f32, y / size.1.max(1) as f32)
            } else {
                focus()
            }
        };
        let name = |p: Option<&Panel>| p.map(|p| p.name.clone());
        let begin = |pressed: &mut BTreeMap<_, _>, what, p: Option<String>| {
            pressed.insert(what, p.clone());
            p
        };
        let dragging = self
            .pressed
            .iter()
            .find(|(p, _)| matches!(p, Press::Button(_)))
            .map(|(_, to)| to.clone());
        match *e {
            KeyDown {
                scancode: Some(s),
                repeat,
                ..
            } => match self.pressed.get(&Press::Key(s as i32)) {
                Some(to) if repeat => to.clone(),
                _ => {
                    let p = name(focus());
                    begin(&mut self.pressed, Press::Key(s as i32), p)
                }
            },
            KeyUp {
                scancode: Some(s), ..
            } => self.pressed.remove(&Press::Key(s as i32)).flatten(),
            MouseButtonDown {
                which,
                mouse_btn,
                x,
                y,
                ..
            } if which != u32::MAX => {
                let p = dragging.unwrap_or_else(|| name(mouse(x, y)));
                self.clicked = p.clone().or(self.clicked.take());
                begin(&mut self.pressed, Press::Button(mouse_btn as u32), p)
            }
            MouseButtonUp {
                which, mouse_btn, ..
            } if which != u32::MAX => self
                .pressed
                .remove(&Press::Button(mouse_btn as u32))
                .flatten(),
            MouseMotion { which, x, y, .. } if which != u32::MAX => {
                dragging.unwrap_or_else(|| name(mouse(x, y)))
            }
            MouseWheel {
                mouse_x, mouse_y, ..
            } => dragging.unwrap_or_else(|| name(mouse(mouse_x, mouse_y))),
            FingerDown {
                finger_id, x, y, ..
            } => {
                let p = name(at(x, y));
                self.clicked = p.clone().or(self.clicked.take());
                begin(&mut self.pressed, Press::Finger(finger_id), p)
            }
            FingerMotion { finger_id, .. } => self
                .pressed
                .get(&Press::Finger(finger_id))
                .cloned()
                .flatten(),
            FingerUp { finger_id, .. } => self.pressed.remove(&Press::Finger(finger_id)).flatten(),
            _ => None,
        }
    }
    pub(crate) fn panels(&mut self, panels: &[Panel]) {
        if self.panels != panels {
            self.panels = panels.to_vec();
        }
    }
    fn position(&self, x: i32, y: i32) {
        let (w, h) = self.w.size();
        if w == 0 || h == 0 {
            return;
        }
        let (x, y) = if self.viewport != provider::Viewport::default() {
            let (nx, ny) = self.viewport.point(x, y, w, h);
            ((nx * w as f32) as i32, (ny * h as f32) as i32)
        } else {
            (x, y)
        };
        let (w, hgt) = (w.min(32767) as i16, h.min(32767) as i16);
        self.link.use_active(|h| {
            (h.output.send)(Message::Position {
                x: x.clamp(0, i32::from(w) - 1) as i16,
                y: y.clamp(0, i32::from(hgt) - 1) as i16,
                width: w,
                height: hgt,
            });
        });
    }
    fn click(&self, b: u8, d: bool) {
        self.link
            .use_active(|s| Held::transition(&mut s.buttons, b, d, || s.output.button(b, d)))
    }
    fn scroll(&self, x: i32, y: i32) {
        self.link.use_active(|h| {
            (h.output.send)(Message::Scroll {
                x: x.clamp(-127, 127) as i8,
                y: y.clamp(-127, 127) as i8,
            });
        });
    }
    fn shortcut(&mut self, k: Keycode) {
        match k {
            Keycode::Z => {
                self.enabled = !self.enabled;
                self.release()
            }
            Keycode::X => {
                self.release();
                let on = self.w.fullscreen_state() == FullscreenType::Off;
                // Come back as a desktop-sized window, not in an exclusive mode.
                let mode = if on {
                    self.w.set_display_mode(None)
                } else {
                    Ok(())
                };
                if let Err(e) = mode.and_then(|()| self.w.set_fullscreen(on)) {
                    crate::incident::warn(
                        "input.window-mode",
                        "Window mode change failed",
                        e,
                        "Previous mode retained",
                    )
                }
                self.w.sync();
            }
            Keycode::D => {
                self.release();
                self.w.minimize();
            }
            Keycode::M => {
                #[cfg(windows)]
                {
                    self.pointer_mode = None;
                }
                self.release();
                self.p.absolute = !self.p.absolute
            }
            Keycode::C => {
                if self.p.absolute {
                    self.cursor = !self.cursor;
                    self.release()
                }
            }
            Keycode::L => {
                self.region = !self.region;
                self.release()
            }
            Keycode::K => {
                self.p.grab = if self.w.keyboard_grab() { 0 } else { 2 };
                self.release()
            }
            Keycode::V if self.acquired => {
                if let Ok(text) = self.w.subsystem().clipboard().clipboard_text()
                    && streaming_redirection::client::allows_paste(&text)
                {
                    self.link.use_active(|h| {
                        (h.output.send)(Message::Text { text: &text });
                    });
                }
            }
            _ => (),
        }
    }
    /// SDL reports fractions of a unit. Reports are whole, so carry the rest,
    /// but not that of touches or of motion that is not ours to report.
    fn whole(&mut self, e: &Event) -> Option<Event> {
        let mut e = e.clone();
        let Event::MouseMotion {
            which,
            x,
            y,
            xrel,
            yrel,
            ..
        } = &mut e
        else {
            return None;
        };
        let carry = self.acquired && *which != u32::MAX; // SDL_TOUCH_MOUSEID
        (*x, *y) = (x.trunc(), y.trunc());
        for (rel, rest) in [(xrel, &mut self.rest.0), (yrel, &mut self.rest.1)] {
            let sum = if carry { *rel + *rest } else { *rel };
            *rel = sum.trunc();
            if carry {
                *rest = sum - *rel;
            }
        }
        Some(e)
    }
    // Returns true only for locally consumed events. The session owner handles Q/E/F/S.
    pub fn event(&mut self, e: &Event) -> bool {
        use Event::*;
        let whole = self.whole(e);
        let e = whole.as_ref().unwrap_or(e);
        match *e {
            // SDL can leave the window focused across an activity pause.
            AppWillEnterBackground { .. } | AppDidEnterBackground { .. } => {
                self.suspended = true;
                self.release();
                self.ignore.clear();
                return false;
            }
            AppDidEnterForeground { .. } => {
                self.suspended = false;
                self.sync();
                return false;
            }
            Window {
                win_event: WindowEvent::FocusLost,
                ..
            } => {
                self.release();
                self.ignore.clear();
                return false;
            }
            KeyUp {
                scancode: Some(s), ..
            } if self.ignore.remove(&(s as i32)) => return true,
            KeyDown {
                keycode: Some(k),
                scancode: Some(s),
                keymod,
                repeat,
                ..
            } if self.link.live() && self.input_focused() && mods(keymod) & 7 == 7 => {
                let session = matches!(k, Keycode::Q | Keycode::E | Keycode::F | Keycode::S);
                let action = if session {
                    None
                } else if let Some(action) =
                    policy::shortcut(k as i32).and_then(|v| Keycode::from_u32(v.into()))
                {
                    Some(action)
                } else {
                    return false;
                };
                self.ignore.insert(s as i32);
                if repeat {
                    return true;
                }
                self.link.use_active(Held::release);
                let Some(action) = action else { return false };
                self.shortcut(action);
                self.sync();
                return true;
            }
            _ => (),
        }
        if !self.acquired
            || matches!(
                e,
                KeyDown {
                    keycode: Some(Keycode::F3),
                    ..
                } | KeyUp {
                    keycode: Some(Keycode::F3),
                    ..
                }
            )
        {
            return false;
        }
        if self.map(e) {
            return true;
        }
        self.map_builtin(e)
    }
}
fn short(n: i32) -> i16 {
    n.clamp(i16::MIN.into(), i16::MAX.into()) as i16
}
impl Drop for Capture {
    fn drop(&mut self) {
        self.release();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn presses_release_once_and_failed_report_is_retried() {
        let mut keys = BTreeSet::new();
        let mut log = Vec::new();
        for (down, ok) in [
            (true, false),
            (true, true),
            (true, true),
            (false, true),
            (false, true),
        ] {
            Held::transition(&mut keys, 65, down, || {
                log.push(down);
                ok
            });
        }
        assert_eq!(log, [true, true, false]);
        assert!(keys.is_empty());
        assert_eq!(
            streaming_input::vk(classic(Scancode::A).unwrap().0),
            Some(65)
        );
    }
    /// Saved bindings hold these names, whatever SDL calls the key today.
    #[test]
    fn keys_keep_the_names_saved_bindings_use() {
        let listed: BTreeSet<_> = include_str!("../../plugins/src/plugins/scancodes.txt")
            .lines()
            .collect();
        let named: BTreeSet<_> = (4..=290)
            .filter_map(Scancode::from_i32)
            .filter_map(classic)
            .map(|(_, name)| name)
            .filter(|name| !name.is_empty())
            .collect();
        assert_eq!(named.difference(&listed).collect::<Vec<_>>(), [&""; 0]);
        assert_eq!(classic(Scancode::MediaPlayPause), Some((261, "AudioPlay")));
        assert_eq!(classic(Scancode::AcBookmarks), Some((274, "AC Bookmarks")));
        assert_eq!(classic(Scancode::AcSave), None);
    }
    #[cfg(target_os = "linux")]
    fn mapper(
        root: &std::path::Path,
        name: &str,
        claims: &[&str],
        supports: &str,
        [b, c, other]: [i32; 3],
    ) {
        let mut binding = serde_json::json!({"id":format!("core.desktop-input.{name}"), "name":name,
            "version":"1.0.0", "contract":"desktop-input/1", "claims":claims});
        if !supports.is_empty() {
            binding["supports"] = serde_json::json!({supports:"^1"});
        }
        std::fs::write(
            root.join(format!("desktop-input.{name}.json")),
            binding.to_string(),
        )
        .unwrap();
        assert!(
            std::process::Command::new("cc")
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .args([
                    "-std=c11",
                    "-fPIC",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-shared",
                    "native/tests/desktop_router.c"
                ])
                .args([
                    format!("-DNAME=\"{name}\""),
                    format!("-DLOG=\"{}/log\"", root.display())
                ])
                .args([
                    format!("-DKEY_B={b}"),
                    format!("-DKEY_C={c}"),
                    format!("-DOTHER={other}"),
                    "-o".into()
                ])
                .arg(root.join(format!("core.desktop-input.{name}.so")))
                .status()
                .unwrap()
                .success()
        );
    }

    /// Who gets which input, with a real window from SDL's dummy driver.
    #[cfg(target_os = "linux")]
    #[test]
    fn input_goes_to_the_panel_under_it_and_then_to_whoever_claimed_it() {
        use crate::plugins::{native::Factories, packaged::Slot};
        const RUN: &str = "M7_TEST_INPUT_ROUTING";
        if std::env::var_os(RUN).is_none() {
            assert!(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "desktop::tests::input_goes_to_the_panel_under_it_and_then_to_whoever_claimed_it", "--nocapture"])
                .env(RUN, "1").env("SDL_VIDEODRIVER", "dummy").status().unwrap().success());
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (consume, one_report, pass, fail) = (0, 1, -2, -1);
        mapper(root, "watch", &[], "", [consume; 3]);
        mapper(root, "menu", &["input.key.F8"], "", [consume; 3]);
        mapper(root, "layout", &[KEYS], "", [one_report, fail, one_report]);
        mapper(
            root,
            "macro",
            &[KEYS],
            "core.desktop-input.layout",
            [consume, fail, pass],
        );
        mapper(root, "mouse", &[MOUSE], "", [pass; 3]);

        let sdl = sdl3::init().unwrap();
        let window = sdl
            .video()
            .unwrap()
            .window("input", 400, 400)
            .build()
            .unwrap();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = sent.clone();
        let link = Link::new(
            move |m| {
                log.lock().unwrap().push(serde_json::to_string(&m).unwrap());
                true
            },
            || false,
        );
        let live = link.open();
        let mappers =
            Factories::<Desktop>::load(Slot::Desktop, Slot::Desktop.arranged(root, &[]).unwrap())
                .unwrap()
                .desktop()
                .unwrap();
        let mut c = Capture::new(
            link,
            window,
            Intent {
                absolute: true,
                ..Default::default()
            },
            mappers,
        );
        c.sync();
        assert!(c.acquired);

        let key = |s: Scancode, down: bool| {
            let (timestamp, window_id, keycode, scancode, keymod, repeat) = (
                0,
                1,
                Keycode::from_scancode(s, Mod::NOMOD, false),
                Some(s),
                Mod::NOMOD,
                false,
            );
            if down {
                Event::KeyDown {
                    timestamp,
                    window_id,
                    keycode,
                    scancode,
                    keymod,
                    repeat,
                    which: 1,
                    raw: 0,
                }
            } else {
                Event::KeyUp {
                    timestamp,
                    window_id,
                    keycode,
                    scancode,
                    keymod,
                    repeat,
                    which: 1,
                    raw: 0,
                }
            }
        };
        let button = |x: f32, down: bool| {
            let (timestamp, window_id, which, mouse_btn, clicks, y) =
                (0, 1, 1, MouseButton::Left, 1, 200.);
            if down {
                Event::MouseButtonDown {
                    timestamp,
                    window_id,
                    which,
                    mouse_btn,
                    clicks,
                    x,
                    y,
                }
            } else {
                Event::MouseButtonUp {
                    timestamp,
                    window_id,
                    which,
                    mouse_btn,
                    clicks,
                    x,
                    y,
                }
            }
        };
        let motion = |x: f32| Event::MouseMotion {
            timestamp: 0,
            window_id: 1,
            which: 1,
            mousestate: sdl3::mouse::MouseState::from_sdl_state(0),
            x,
            y: 200.,
            xrel: 1.,
            yrel: 0.,
        };
        // Who saw the event, and how many reports the host got.
        let send = |c: &mut Capture, e: Event| {
            let _ = std::fs::remove_file(root.join("log"));
            sent.lock().unwrap().clear();
            assert!(c.event(&e));
            let seen = std::fs::read_to_string(root.join("log")).unwrap_or_default();
            (seen.trim_end().to_string(), sent.lock().unwrap().len())
        };
        let check = |c: &mut Capture, e: Event, who: &str, reports: usize| {
            let what = format!("{e:?}");
            assert_eq!(send(c, e), (who.to_string(), reports), "{what}");
        };

        // The macro plugin supports the layout plugin, so it comes first. What
        // it passes on goes to the layout, and what it takes ends there.
        check(&mut c, key(Scancode::A, true), "watch? macro layout", 1);
        check(&mut c, key(Scancode::A, false), "watch? macro layout", 1);
        check(&mut c, key(Scancode::B, true), "watch? macro", 0);
        // One key wins over the whole keyboard.
        check(&mut c, key(Scancode::F8, true), "watch? menu", 0);
        check(&mut c, key(Scancode::F8, false), "watch? menu", 0);
        // Passed on by everyone, so the host gets the plain click.
        check(&mut c, button(200., true), "watch? mouse", 1);
        check(&mut c, button(200., false), "watch? mouse", 1);
        assert!(c.clicked.is_none());

        // Mobile lifecycle events can arrive with no window focus change.
        check(&mut c, button(200., true), "watch? mouse", 1);
        c.event(&Event::AppWillEnterBackground { timestamp: 1 });
        c.event(&Event::AppDidEnterBackground { timestamp: 2 });
        c.sync();
        assert!(!c.acquired && !c.input_focused());
        assert!(!c.event(&button(200., true)));
        assert_eq!(sent.lock().unwrap().len(), 2); // press and one release
        c.event(&Event::AppDidEnterForeground { timestamp: 3 });
        assert!(c.acquired && c.input_focused());

        // An open menu takes the keys, and the clicks inside it.
        check(&mut c, key(Scancode::D, true), "watch? macro layout", 1);
        let open = [Panel {
            name: ".menu".into(),
            area: [0.25, 0.25, 0.5, 0.5],
            pointer: true,
            focus: true,
        }];
        c.panels(&open);
        check(&mut c, key(Scancode::A, true), "watch? menu!", 0);
        // Not the end of a press that began before it, or the key would stick.
        check(&mut c, key(Scancode::D, false), "watch? macro layout", 1);
        check(&mut c, motion(200.), "watch? menu!", 0);
        check(&mut c, motion(20.), "watch? mouse", 1);
        check(&mut c, button(200., true), "watch? menu!", 0);
        assert_eq!(c.clicked.take().as_deref(), Some(".menu"));
        check(&mut c, motion(20.), "watch? menu!", 0); // still dragging
        check(&mut c, button(20., false), "watch? menu!", 0);
        check(&mut c, button(20., true), "watch? mouse", 1);
        check(&mut c, motion(200.), "watch? mouse", 1);
        check(&mut c, button(200., false), "watch? mouse", 1);
        assert!(c.clicked.is_none());
        // Closed again before the key came up.
        c.panels(&[]);
        check(&mut c, key(Scancode::A, false), "watch? menu!", 0);

        // The front one fails. The one it supports takes over.
        check(&mut c, key(Scancode::C, true), "watch? macro", 0);
        assert!(!c.mapping_failed && !c.acquired);
        c.sync();
        check(&mut c, key(Scancode::B, true), "watch? layout", 1);
        // Nobody is left who maps the keyboard. The plain keys must not reach
        // the host in its place.
        check(&mut c, key(Scancode::C, true), "watch? layout", 1); // the end of B
        c.sync();
        assert!(c.mapping_failed && !c.acquired && !c.event(&key(Scancode::A, true)));
        drop(live);
    }
    #[test]
    fn local_feedback_is_bounded_and_owned_by_the_active_link() {
        let link = Link::new(|_| true, || false);
        let pulse = LocalFeedback {
            low: 7,
            high: 9,
            duration_ms: 50,
        };
        assert!(!link.offer_feedback(pulse));
        let guard = link.open();
        assert!(!link.offer_feedback(LocalFeedback {
            duration_ms: 251,
            ..pulse
        }));
        assert!(link.offer_feedback(pulse));
        assert!(link.offer_feedback(LocalFeedback { low: 11, ..pulse }));
        assert_eq!(link.take_feedback().unwrap().1.low, 11);
        assert!(link.take_feedback().is_none());
        assert!(link.offer_feedback(pulse));
        drop(guard);
        let _guard = link.open();
        assert!(link.take_feedback().is_none());
    }
    #[test]
    fn stopped_link_never_accepts_reports() {
        let l = Link::new(|_| true, || false);
        let mut count = 0;
        l.use_active(|_| count += 1);
        let live = l.open();
        l.use_active(|_| count += 1);
        drop(live);
        l.use_active(|_| count += 1);
        assert_eq!(count, 1)
    }
}
