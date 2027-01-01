//! Desktop-scoped Windows launch policy and one session-bound gamepad per client slot.
#![cfg(any(windows, test))]

mod accounts;
#[cfg(windows)]
mod hid;
#[cfg(windows)]
pub use accounts::{activate_seat_release, controller, hosted::helper as logon_helper};
#[cfg(windows)]
pub use accounts::{
    broker::{paired_status, worker_status},
    native::desktops,
};
mod pacing;
mod private;
#[cfg(windows)]
pub use pacing::{readiness as pacing_readiness, start as start_pacing};
pub use private::PrivatePads;
mod steam;
#[cfg(windows)]
pub use steam::handoff;
#[cfg(windows)]
mod linked;
#[cfg(windows)]
pub use linked::{offers_profiles, session_worker, worker_command};
mod registration;
mod seat;
pub mod viewer;
pub use registration::*;
#[cfg(windows)]
pub use seat::{run_seat, run_seat_for};
#[cfg(test)]
mod tests;
mod usbip;
mod vhci;
mod vhf;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{
    controller_inventory_available, native_worker_pads, private_pads, private_readiness,
    profile_capability, seat_capability, session_pads, vhf_available, vhf_readiness,
};

use std::{
    cell::RefCell,
    collections::BTreeMap,
    num::NonZeroUsize,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use streaming_host_gamepad_reports::{Report, output, snapshot::Snapshot};
use streaming_host_sdk::{
    lifecycle::{Cancellation, Helper, ProviderContext},
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
    session::{StreamHooks, StreamInfo},
    stream::{
        FeedbackHooks, GamepadCapabilities, GamepadEffect, GamepadFamily, GamepadFeedback,
        InputEvent, InputHooks, MotionSensor,
    },
};

pub const MODULE_ID: &str = "multiuser";

/// Both USB/IP modes require matching USB and HID session properties. Only the
/// explicit SDL profile accepts an existing shared handle during arrival.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Exclusive,
    Sdl,
    /// Session-bound Xbox Series controllers on the Vibeshine VHF driver.
    Vhf,
    /// One private player per locally configured Windows account.
    Private,
}

impl Mode {
    /// Private to the game process and its children. The model filter
    /// excludes unrelated hardware. Windows scopes identical pads by session
    /// during HID enumeration, which Raw Input does not reliably do.
    pub fn game_environment(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Exclusive | Self::Vhf | Self::Private => &[],
            Self::Sdl => &[
                ("SDL_JOYSTICK_HIDAPI", "1"),
                ("SDL_JOYSTICK_HIDAPI_PS5", "1"),
                ("SDL_GAMECONTROLLER_IGNORE_DEVICES_EXCEPT", "0x054c/0x0ce6"),
                ("SDL_JOYSTICK_RAWINPUT", "0"),
                ("SDL_JOYSTICK_WGI", "0"),
                ("SDL_JOYSTICK_GAMEINPUT", "0"),
                ("SDL_JOYSTICK_GAMEINPUT_RAW", "0"),
                ("SDL_JOYSTICK_DIRECTINPUT", "0"),
                ("SDL_DIRECTINPUT_ENABLED", "0"),
                ("SDL_XINPUT_ENABLED", "0"),
            ],
        }
    }
}

type Run = dyn Fn(&Link, &Cancellation) -> Result<(), Fault> + Send + Sync;
pub struct Multiuser(Mode, Arc<Run>);

#[cfg(windows)]
impl Multiuser {
    pub fn vhf() -> Self {
        Self(Mode::Vhf, Arc::new(windows::run_vhf))
    }

    pub fn new(
        mode: Mode,
        listen: impl Fn(
            &streaming_host_sdk::network::Purpose,
        ) -> streaming_host_sdk::network::NetworkResult<
            Box<dyn streaming_host_sdk::network::TcpServer>,
        > + Send
        + Sync
        + 'static,
    ) -> Self {
        if mode == Mode::Private {
            return Self(
                mode,
                Arc::new(|_, _| Err("The private controller has no configured account".into())),
            );
        }
        if mode == Mode::Vhf {
            return Self::vhf();
        }
        Self(
            mode,
            Arc::new(move |link, cancel| windows::run(link, cancel, mode, &listen)),
        )
    }
}

#[derive(Clone, Copy, Debug)]
struct Fault(&'static str, Option<u64>);

impl From<&'static str> for Fault {
    fn from(reason: &'static str) -> Self {
        Self(reason, None)
    }
}

fn degraded(logger: &Logger, fault: impl Into<Fault>, effect: &str) -> Decision {
    let fault = fault.into();
    let mut warning = Warning::new("Multiuser controller restricted", fault.0, effect)
        .for_operation("multiuser.gamepad", FailureAction::Degrade);
    warning.audit_id = fault.1;
    Decision::explained(logger, warning)
}

// Neither a client slot nor a process-local StreamInfo ID identifies a Windows
// desktop. Each attachment has its own mailbox, even after a fast replug.
struct Link {
    mode: Mode,
    pad: u8,
    logger: Logger,
    retired: AtomicBool,
    state: Mutex<State>,
}

struct State {
    phase: Phase,
    wake: Option<std::thread::Thread>,
    report: Report,
    snapshot: Snapshot,
    caps: GamepadCapabilities,
    feedback: Vec<GamepadEffect>,
    sensors: bool,
    limited: Option<Decision>,
}

enum Phase {
    Attaching(Decision),
    Live,
    Failed(Decision),
}

impl Link {
    fn new(mode: Mode, pad: u8, logger: Logger) -> Self {
        let pending = degraded(
            &logger,
            "The controller is awaiting Windows session verification",
            "The controller stays neutral until its device ownership is confirmed",
        );
        Self {
            mode,
            pad,
            logger,
            retired: AtomicBool::new(false),
            state: Mutex::new(State {
                phase: Phase::Attaching(pending),
                wake: None,
                report: Report::default(),
                snapshot: Snapshot::default(),
                caps: GamepadCapabilities {
                    rumble: true,
                    ..Default::default()
                },
                feedback: Vec::new(),
                sensors: false,
                limited: None,
            }),
        }
    }

    fn stopped(&self, cancel: &Cancellation) -> bool {
        cancel.is_cancelled() || self.retired.load(Ordering::Acquire)
    }

    fn fail(&self, fault: Fault) {
        let decision = degraded(
            &self.logger,
            fault,
            "This controller is disconnected. Reconnect the controller to retry. Desktop input and other controllers continue",
        );
        let mut state = self.state.lock().unwrap();
        state.feedback.clear();
        state.phase = Phase::Failed(decision);
    }

    fn deliver(&self, event: InputEvent) -> Decision {
        let mut state = self.state.lock().unwrap();
        if let Phase::Failed(why) = &state.phase {
            return why.clone();
        }
        let supported = match event {
            InputEvent::GamepadArrival { .. } => true,
            InputEvent::GamepadConnected {
                family,
                capabilities,
                ..
            } => {
                state.caps = capabilities;
                if matches!(self.mode, Mode::Vhf | Mode::Private) {
                    matches!(family, GamepadFamily::Xbox | GamepadFamily::Unknown)
                        && !capabilities.pcm_haptics
                } else {
                    state.sensors = true;
                    matches!(family, GamepadFamily::PlayStation | GamepadFamily::Unknown)
                        && !capabilities.pcm_haptics
                }
            }
            InputEvent::GamepadTouch { .. }
            | InputEvent::GamepadMotion { .. }
            | InputEvent::GamepadBattery { .. }
                if matches!(self.mode, Mode::Vhf | Mode::Private) =>
            {
                false
            }
            InputEvent::GamepadTouch {
                contact,
                phase,
                x,
                y,
                ..
            } => state.report.touch(contact, phase, x, y),
            InputEvent::GamepadMotion { sensor, sample, .. } => {
                state.report.motion(sensor, sample);
                true
            }
            InputEvent::GamepadBattery {
                status, percent, ..
            } => state.report.battery(status, percent),
            _ => match state.snapshot.updated(event) {
                Ok(Some(snapshot)) => {
                    state.snapshot = snapshot;
                    if let Some(worker) = &state.wake {
                        worker.unpark();
                    }
                    if !matches!(self.mode, Mode::Vhf | Mode::Private) {
                        state.report.state(snapshot);
                    }
                    snapshot.buttons & !0x0030_f7ff == 0
                }
                _ => false,
            },
        };
        if !supported {
            if let Some(why) = &state.limited {
                return why.clone();
            }
            drop(state);
            let why = degraded(
                &self.logger,
                "The selected multiuser controller does not support the requested model or feature",
                if matches!(self.mode, Mode::Vhf | Mode::Private) {
                    "The controller uses Xbox Series controls and skips unsupported inputs"
                } else {
                    "The controller uses wired DualSense controls without USB audio or unsupported inputs"
                },
            );
            self.state.lock().unwrap().limited = Some(why.clone());
            return why;
        }
        match &state.phase {
            Phase::Live => Decision::fulfilled(),
            Phase::Attaching(why) | Phase::Failed(why) => why.clone(),
        }
    }

    fn effects(&self, out: &mut Vec<GamepadFeedback>, decision: &mut Decision) {
        let mut state = self.state.lock().unwrap();
        match &state.phase {
            Phase::Attaching(_) => return,
            Phase::Failed(why) => {
                *decision = why.clone();
                return;
            }
            Phase::Live => {}
        }
        if std::mem::take(&mut state.sensors) {
            for (enabled, sensor) in [
                (state.caps.gyroscope, MotionSensor::Gyroscope),
                (state.caps.accelerometer, MotionSensor::Accelerometer),
            ] {
                if enabled {
                    out.push(GamepadFeedback {
                        pad: self.pad,
                        effect: GamepadEffect::MotionRate { sensor, hz: 100 },
                    });
                }
            }
        }
        out.extend(state.feedback.drain(..).map(|effect| GamepadFeedback {
            pad: self.pad,
            effect,
        }));
    }
}

struct Slot {
    // Reuse one bounded helper per slot across hotplug. A retiring job
    // cannot dequeue its replacement until its own transport has closed.
    worker: Helper<Arc<Link>>,
    link: Option<Arc<Link>>,
}

impl Slot {
    fn disconnect(&mut self) {
        if let Some(link) = self.link.take() {
            link.retired.store(true, Ordering::Release);
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.disconnect();
    }
}

#[derive(Default)]
struct Pads(BTreeMap<u8, Slot>);

impl Pads {
    fn apply(
        &mut self,
        context: &ProviderContext,
        plugin: &Multiuser,
        pad: u8,
        event: InputEvent,
    ) -> Decision {
        let logger = context.logger();
        if plugin.0 == Mode::Private && pad != 0 {
            return degraded(
                logger,
                "Only the first controller belongs to this account",
                "Other slots stay disconnected and cannot control player one",
            );
        }
        if pad >= 16 || context.cancellation().is_cancelled() {
            return degraded(
                logger,
                "The slot is invalid or the input worker is retiring",
                "The event cannot open a controller",
            );
        }
        if let InputEvent::GamepadState { active_mask, .. } = event
            && active_mask & (1 << pad) == 0
        {
            // Independent ENet channels can deliver other slots' masks late.
            if let Some(slot) = self.0.get_mut(&pad) {
                slot.disconnect();
            }
            return Decision::fulfilled();
        }
        if let std::collections::btree_map::Entry::Vacant(entry) = self.0.entry(pad) {
            let run = plugin.1.clone();
            let worker = context.spawn_helper(NonZeroUsize::MIN, move |link: Arc<Link>, cancel| {
                if link.stopped(cancel) {
                    return;
                }
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&link, cancel)));
                if !link.stopped(cancel) {
                    link.fail(match result {
                        Ok(Err(fault)) => fault,
                        _ => "The controller transport stopped unexpectedly".into(),
                    });
                }
            });
            let Ok(worker) = worker else {
                return degraded(
                    logger,
                    "The controller worker could not start",
                    "The host skips this controller event and leaves other input available",
                );
            };
            entry.insert(Slot { worker, link: None });
        }
        let slot = self.0.get_mut(&pad).unwrap();
        if let Some(link) = &slot.link {
            // Repeated reports from a failed device must not cause a loop
            // of PnP arrivals on the shared host. Wait for a real replug.
            return link.deliver(event);
        }
        let link = Arc::new(Link::new(plugin.0, pad, logger.clone()));
        let decision = link.deliver(event);
        if slot.worker.try_send(link.clone()).is_err() {
            return degraded(
                logger,
                "The previous attachment is still retiring",
                "The event was skipped. The next controller report can retry",
            );
        }
        slot.link = Some(link);
        decision
    }
}

impl StreamHooks for Multiuser {
    fn input(
        &self,
        _: &StreamInfo,
        context: &ProviderContext,
        input: &mut InputHooks,
        feedback: &mut FeedbackHooks,
    ) {
        let pads = Rc::new(RefCell::new(Pads::default()));
        let cleanup = pads.clone();
        context.defer_cleanup(move || {
            cleanup.borrow_mut().0.clear();
            Ok(())
        });
        let target = pads.clone();
        let plugin = Self(self.0, self.1.clone());
        let ctx = context.clone();
        input.push_named(MODULE_ID, move |event, next, decision| {
            let Some(pad) = event.controller_slot() else {
                return next.call(event);
            };
            *decision = target.borrow_mut().apply(&ctx, &plugin, pad, event);
            Ok(())
        });
        let cancel = context.cancellation();
        feedback.push_named(MODULE_ID, move |(), _, decision| {
            let mut out = Vec::new();
            *decision = Decision::fulfilled();
            if !cancel.is_cancelled() {
                for slot in pads.borrow().0.values() {
                    if let Some(link) = &slot.link {
                        link.effects(&mut out, decision);
                    }
                }
            }
            Ok(out)
        });
    }
}
