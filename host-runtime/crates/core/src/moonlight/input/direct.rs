//! Screen contacts are distinct from controller touchpads. The SDK input
//! scope cancels this ordered helper before releasing its devices. A blocked
//! system call cannot delay video, keyboard or controller delivery.
use crate::client::pointer::{Contacts, Event, Output};
use crate::client::stream::Session;
use std::num::NonZeroUsize;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use streaming_host_sdk::{
    lifecycle::{Helper, ProviderContext},
    logging::Logger,
    outcome::report_violation,
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

pub(in crate::moonlight) fn available() -> bool {
    platform::available()
}

struct Queue {
    sender: Helper<(u64, Event)>,
    epoch: Arc<AtomicU64>,
}

#[derive(Default)]
pub(crate) struct Route {
    helper: Mutex<Option<Queue>>,
    warned: AtomicBool,
    #[cfg(any(windows, target_os = "macos"))]
    pub(in crate::moonlight) output: Mutex<Option<crate::capture::CaptureOutput>>,
}

impl Route {
    pub(in crate::moonlight) fn attach(&self, session: &Arc<Session>, context: &ProviderContext) {
        #[cfg(windows)]
        {
            let monitor = self
                .output
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            self.attach_with(session, context, move |logger| {
                platform::Desktop::new(logger, monitor.clone())
            });
        }
        #[cfg(target_os = "macos")]
        {
            let monitor = *self.output.lock().unwrap_or_else(|e| e.into_inner());
            self.attach_with(session, context, move |logger| {
                platform::Desktop::new(logger, monitor)
            });
        }
        #[cfg(target_os = "linux")]
        self.attach_with(session, context, platform::Desktop::new);
    }

    pub(in crate::moonlight) fn attach_with<D: Output + Send + 'static>(
        &self,
        session: &Arc<Session>,
        context: &ProviderContext,
        init: impl Fn(Logger) -> D + Send + 'static,
    ) {
        let owner = Arc::downgrade(session);
        let logger = context.logger().clone();
        let mut output = None;
        let mut contacts = Contacts::default();
        let epoch = Arc::new(AtomicU64::new(0));
        let active = epoch.clone();
        let work = move |(queued, event): (u64, Event),
                         token: &streaming_host_sdk::lifecycle::Cancellation| {
            if token.is_cancelled() {
                return;
            }
            if queued != active.load(Ordering::Acquire) {
                // An overflow may have lost a release. Drop only the
                // affected digitizers, and discard the older queued events.
                contacts = Contacts::default();
                output = None;
                return;
            }
            if !owner
                .upgrade()
                .is_some_and(|s| s.direct_allowed(event.permission()))
            {
                let _ = logger.log_warning(
                    "Queued Client pointer event expired",
                    "The client disconnected or no longer has permission for this device",
                    "The host skips this event without touching the desktop",
                );
                return;
            }
            let device = output.get_or_insert_with(|| init(logger.clone()));
            let completion = contacts.deliver(device, event, &logger);
            if let Err(cause) = completion.decision.check_result(completion.result.is_ok()) {
                report_violation(
                    &logger,
                    "client.pointer",
                    cause,
                    "The host skips this unconfirmed pointer operation without replaying it",
                );
            }
            if completion.result.is_err()
                && matches!(event,Event::Contact{phase,..} if phase.ends())
            {
                // If the OS did not acknowledge a release, retirement drops
                // held contacts. Never replay input against a replacement.
                contacts = Contacts::default();
                output = None;
                active.fetch_add(1, Ordering::AcqRel);
            }
        };
        let helper = context
            .spawn_helper(NonZeroUsize::new(128).unwrap(), work)
            .inspect_err(|_| {
                let _ = context.logger().log_warning(
                    "Client pointer input unavailable",
                    "The host could not start the optional pointer helper",
                    "The connection keeps its ordinary keyboard, mouse and controller routes",
                );
            })
            .ok()
            .map(|sender| Queue { sender, epoch });
        *self.helper.lock().unwrap_or_else(|e| e.into_inner()) = helper;
    }

    pub(in crate::moonlight) fn submit(
        &self,
        session: &Session,
        event: Event,
        logger: &Logger,
    ) -> bool {
        let cause = if !session.direct_allowed(event.permission()) {
            "This connection has no active grant for the requested pointer device"
        } else {
            let helper = self.helper.lock().unwrap_or_else(|e| e.into_inner());
            match helper.as_ref().map(|queue| {
                let epoch = queue.epoch.load(Ordering::Acquire);
                queue.sender.try_send((epoch, event)).inspect_err(|_| {
                    queue.epoch.fetch_add(1, Ordering::AcqRel);
                })
            }) {
                Some(Ok(())) => {
                    self.warned.store(false, Ordering::Release);
                    return true;
                }
                Some(Err(_)) => "The pointer queue stopped accepting events",
                None => "The pointer helper is unavailable",
            }
        };
        if !self.warned.swap(true, Ordering::AcqRel) {
            let _ = logger.log_warning(
                "Client pointer event skipped",
                cause,
                "The host skips this event while the stream continues",
            );
        }
        false
    }
}

#[cfg(any(windows, target_os = "linux"))]
fn converter(logger: &Logger) -> streaming_host_device_output::Pointer {
    streaming_host_device_output::Pointer::selected().unwrap_or_else(|_| {
        let _ = logger.log_warning(
            "Pointer provider update unavailable",
            "The selected host.input.pointer release could not be verified or loaded",
            "The session uses the bundled mouse, touch and pen conversion",
        );
        streaming_host_device_output::Pointer::default()
    })
}

/// Converters perform no writes. It is safe to replace a broken converter
/// before submission, never after a partial or unacknowledged OS write.
#[cfg(any(windows, target_os = "linux"))]
fn convert(
    provider: &mut streaming_host_device_output::Pointer,
    request: &streaming_host_device_output::Request,
    logger: &Logger,
) -> std::io::Result<streaming_host_device_output::platform::Response> {
    match provider.convert(request) {
        Err(_) if provider.is_updated() => {
            let _ = logger.log_warning(
                "Pointer conversion update rejected",
                "The selected converter did not produce a valid device record",
                "The current pointer helper switches to the bundled converter before delivery",
            );
            *provider = streaming_host_device_output::Pointer::default();
            provider.convert(request)
        }
        result => result,
    }
}
