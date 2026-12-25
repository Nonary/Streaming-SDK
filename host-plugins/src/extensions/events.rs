//! One bounded mailbox per listener. Neither provider code nor a blocking
//! send runs under a session lock. All plans share one slice of PLAY time.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use vibeshine::{
    plugin_cleanup::worker_logger,
    stream_layers::{LayerError, SessionLayer},
};
use vibeshine_sdk::{
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
    session::{Phase, SessionEvent, SessionHooks, StreamInfo, StreamPlan},
};

const PREPARE_BUDGET: Duration = Duration::from_millis(100);

#[derive(Default, Clone)]
pub(super) struct Listeners {
    active: Arc<Vec<Listener>>,
    #[cfg(target_os = "linux")]
    pub(super) monitor: Option<crate::interfaces::SessionMonitor>,
}

#[derive(Clone)]
struct Listener {
    layer: Arc<SessionLayer>,
    logger: Logger,
}

fn warn(logger: &Logger, reason: &'static str) {
    let _ = logger.log_warning(
        "A session hook could not complete",
        reason,
        "The host skips this contribution or notification and continues the stream lifecycle",
    );
}

impl Listeners {
    pub(super) fn add(&mut self, hooks: impl SessionHooks, logger: &Logger) -> bool {
        let logger = worker_logger(logger);
        match SessionLayer::start_with_context(logger.clone(), move |_| Ok(hooks)) {
            Ok(layer) => {
                Arc::make_mut(&mut self.active).push(Listener {
                    layer: Arc::new(layer),
                    logger,
                });
                true
            }
            Err(_) => {
                warn(&logger, "The host could not start this session listener");
                false
            }
        }
    }

    pub(super) fn send(&self, event: SessionEvent) {
        #[cfg(target_os = "linux")]
        if event.phase != Phase::Preparing
            && let Some(monitor) = &self.monitor
        {
            monitor.record(event);
        }
        for listener in self.active.iter() {
            if let Err(error) = listener.layer.notify(event) {
                listener.unavailable(error);
            }
        }
    }

    pub(super) fn needs_watch(&self) -> bool {
        // A client graph may read CURRENT without subscribing to events.
        #[cfg(target_os = "linux")]
        if self.monitor.is_some() {
            return true;
        }
        !self.active.is_empty()
    }

    pub(super) fn prepare(&self, info: StreamInfo, until: Instant) -> (StreamPlan, Watch) {
        #[cfg(target_os = "linux")]
        if let Some(monitor) = &self.monitor {
            monitor.record(SessionEvent {
                stream: info,
                phase: Phase::Preparing,
            });
        }
        let now = Instant::now();
        let deadline = now + PREPARE_BUDGET;
        let mut replies = Vec::with_capacity(self.active.len());
        for listener in self.active.iter() {
            if deadline >= until {
                // Never spend the last part of a nearly expired launch on
                // optional preferences. Still deliver lifecycle notifications.
                warn(
                    &listener.logger,
                    "Too little PLAY time remains to request a session plan",
                );
                continue;
            }
            match listener.layer.prepare(info, deadline) {
                Ok(receipt) => replies.push((listener, receipt)),
                Err(error) => listener.unavailable(error),
            }
        }
        let mut watch = Watch(Some(Subscription {
            info,
            listeners: self.clone(),
            phase: Phase::Preparing,
        }));
        watch.notify(Phase::Preparing);
        let mut result = StreamPlan::default();
        for (listener, receive) in replies {
            match receive.wait_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(plan) => {
                    let _ = merge(&mut result, plan, &listener.logger, None);
                }
                Err(error) => listener.unavailable(error),
            }
        }
        (result, watch)
    }
}

impl Listener {
    fn unavailable(&self, error: LayerError) {
        warn(
            &self.logger,
            match error {
                LayerError::Busy(_) => "The session listener queue is full",
                LayerError::TimedOut(_) => "The session plan missed the shared PLAY hook deadline",
                LayerError::Provider(..) => "The listener failed to confirm a session plan",
                _ => "The session listener is unavailable",
            },
        );
    }
}

/// Preserve the first correction for the aggregate reply and warn for
/// every field. Earlier valid contributions retain their own priority.
pub(super) fn merge(
    plan: &mut StreamPlan,
    next: StreamPlan,
    logger: &Logger,
    audit_id: Option<u64>,
) -> Option<Decision> {
    let mut correction = None;
    plan.merge(next, |cause| {
        let mut warning = Warning::new(
            "Ignored an invalid session preference",
            cause,
            "The host keeps the valid fields and can use another suggestion for this setting.",
        )
        .for_operation("session.prepare", FailureAction::Degrade);
        warning.audit_id = audit_id;
        let decision = Decision::explained(logger, warning);
        correction.get_or_insert(decision);
    });
    correction
}

/// One generation's lifecycle. Keep this handle through pauses. Dropping
/// it before activation, or before a resume connects, reports an abort.
/// Otherwise drop reports the end unless a newer generation took over.
#[derive(Default)]
pub struct Watch(Option<Subscription>);

struct Subscription {
    info: StreamInfo,
    listeners: Listeners,
    phase: Phase,
}

impl Watch {
    /// The retained session ID, or None for an inert watch.
    pub fn session_id(&self) -> Option<u64> {
        self.0.as_ref().map(|s| s.info.session_id)
    }

    fn notify(&mut self, phase: Phase) {
        if let Some(subscription) = self.0.as_mut() {
            subscription.phase = phase;
            let event = SessionEvent {
                stream: subscription.info,
                phase,
            };
            subscription.listeners.send(event);
        }
    }

    /// Report that the host activated its providers.
    pub fn activate(&mut self) {
        self.notify(Phase::Activated);
    }

    /// Report that the peer connected to this generation.
    pub fn connected(&mut self) {
        self.notify(Phase::Connected);
    }

    /// Retain the session while its transport is disconnected.
    pub fn pause(&mut self) {
        self.notify(Phase::Paused);
    }

    /// Disarm the paused watch after a newer generation connects.
    pub fn reattach(&mut self) {
        // The new generation now owns the final release notification.
        self.0.take();
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(subscription) = &self.0 {
            let aborted = subscription.phase == Phase::Preparing
                || (subscription.info.resuming && subscription.phase == Phase::Activated);
            self.notify(if aborted {
                Phase::Aborted
            } else {
                Phase::Ended
            });
        }
    }
}
