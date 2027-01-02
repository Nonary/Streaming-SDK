//! Keep the driver file on one bounded SDK worker across pause and resume.
//! Each stream gets its own gate. Parking closes it before releasing input,
//! so a late operation cannot touch the next stream's devices.
use super::{Driver, GamepadFeedback, InputEvent, Pads, Preference};
use std::{
    cell::RefCell,
    io,
    rc::Rc,
    sync::{Arc, Mutex},
};
use streaming_host_sdk::{
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
};
use streaming_host_services::{
    plugin_cleanup::worker_logger,
    retained_gamepad::{Backend, Retained, Route},
};

#[derive(Clone)]
pub(crate) struct PlayerOne {
    preference: Preference,
    worker: Arc<Mutex<Option<Retained>>>,
}
impl PlayerOne {
    pub(crate) fn new(preference: Preference) -> Self {
        Self {
            preference,
            worker: Default::default(),
        }
    }
}
#[derive(Clone)]
pub(crate) struct PlayerOneRoute {
    route: Route,
    preference: Preference,
}
impl PlayerOneRoute {
    #[cfg(windows)]
    pub(crate) fn open(pad: PlayerOne, logger: &Logger) -> Option<Self> {
        let diagnostics = logger.clone();
        Self::open_with(pad, logger, move || super::native::connect(&diagnostics))
    }

    pub(super) fn open_with(
        pad: PlayerOne,
        logger: &Logger,
        open: impl Fn() -> io::Result<Driver> + Send + 'static,
    ) -> Option<Self> {
        let preference = pad.preference;
        let retained = pad.worker.lock().unwrap_or_else(|e| e.into_inner()).take();
        let worker = if let Some(worker) = retained {
            worker
        } else {
            let worker = Retained::start(logger, move |context| {
                let mut pads = Pads::new(preference, context.logger().clone(), open);
                pads.retain_first = true;
                let pads = Rc::new(RefCell::new(pads));
                let cleanup = pads.clone();
                context.defer_cleanup(move || cleanup.borrow_mut().close());
                Ok(Vhf(pads))
            });
            let Ok(worker) = worker else {
                let _ = worker_logger(logger).log_warning(
                    "Persistent player one unavailable",
                    "The host could not start the controller worker",
                    "The session can still connect ordinary controllers on demand",
                );
                return None;
            };
            worker
        };
        Some(Self {
            route: worker.attach(logger),
            preference,
        })
    }
    pub(super) fn apply(&self, event: InputEvent) -> Decision {
        self.route.apply(event)
    }
    pub(super) fn feedback(&self, decision: &mut Decision) -> Vec<GamepadFeedback> {
        self.route.feedback(decision)
    }
    pub(crate) fn park(&self) -> Option<PlayerOne> {
        Some(PlayerOne {
            preference: self.preference,
            worker: Arc::new(Mutex::new(self.route.park()?.0)),
        })
    }
}

struct Vhf(Rc<RefCell<Pads>>);
impl Backend for Vhf {
    fn attach(&mut self) -> Decision {
        let mut pads = self.0.borrow_mut();
        // Ordinary VHF pads coalesce output. Discard feedback
        // written by the game while no client owned the route.
        let mut flush = Decision::fulfilled();
        if pads.slots.contains_key(&0) {
            let _ = pads.feedback(&mut flush);
        }
        let mut decision = pads.apply(0, InputEvent::GamepadArrival { pad: 0 });
        if decision == Decision::fulfilled() && flush != Decision::fulfilled() {
            decision = Decision::explained(
                &pads.logger,
                Warning::new(
                    "Player one reconnected with a new device",
                    "The retained controller did not acknowledge a feedback check on resume",
                    "The replacement accepts controller input but the game may need to reselect it",
                )
                .for_operation("client.gamepad", FailureAction::UseFallback),
            );
        }
        decision
    }
    fn apply(&mut self, event: InputEvent) -> Decision {
        self.0
            .borrow_mut()
            .apply(event.controller_slot().unwrap(), event)
    }
    fn feedback(&mut self, decision: &mut Decision) -> Vec<GamepadFeedback> {
        self.0.borrow_mut().feedback(decision)
    }
    fn park(&mut self) -> Decision {
        let mut pads = self.0.borrow_mut();

        // A secondary controller belongs only to this stream.
        while let Some(&pad) = pads.slots.keys().next_back().filter(|&&id| id != 0) {
            let _ = pads.remove(pad);
        }
        let decision = if pads.neutralize_first().is_err() {
            let _ = pads.remove(0);
            Decision::explained(
                &pads.logger,
                Warning::new(
                    "Player one could not release held input",
                    "The VHF driver rejected the neutral controller report",
                    "The failed device is retired. A fresh controller can open on resume",
                )
                .for_operation("client.gamepad", FailureAction::Degrade),
            )
        } else {
            Decision::fulfilled()
        };
        pads.pending.clear();
        pads.skipped.clear();
        decision
    }
}
