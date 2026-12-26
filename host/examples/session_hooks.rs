//! Sign this worker as example.controller. Configure prepare and event
//! under session.prepare.v1 and session.event.v1. Grant private_state for the
//! optional counter and vibeshine.session/current for planning. Edit the
//! profile in the Plugins page. Each PLAY reads one committed snapshot.
#[cfg(any(target_os = "linux", windows))]
use vibeshine_sdk::{
    lifecycle::ProviderContext,
    logging::{FailureAction, Warning},
    outcome::Decision,
    session::{CURRENT, Phase, SessionEvent, SessionHooks, StreamInfo, StreamPlan},
    settings::{Field, FieldKind, Reader, Schema, worker},
    state::{JsonState, worker::private},
    stream::ProviderResult,
};

#[cfg(any(target_os = "linux", windows))]
struct ControllerProfile(Option<Reader>);

#[cfg(any(target_os = "linux", windows))]
impl SessionHooks for ControllerProfile {
    fn prepare(
        &mut self,
        stream: &StreamInfo,
        context: &ProviderContext,
        decision: &mut Decision,
    ) -> ProviderResult<StreamPlan> {
        let mut plan = StreamPlan::default();
        if stream.controller {
            let current = private().ok().and_then(|host| CURRENT.call(host, &()).ok());
            if current
                .and_then(|snapshot| snapshot.active)
                .is_none_or(|event| event.stream != *stream)
            {
                *decision = Decision::explained(
                    context.logger(),
                    Warning::new(
                        "The controller profile could not confirm the current stream",
                        "The host snapshot is unavailable or identifies a different PLAY attempt",
                        "This plugin leaves controller behavior unchanged.",
                    )
                    .for_operation("session.prepare", FailureAction::Degrade),
                );
                return Ok(plan);
            }
            let profile = self.0.as_ref().and_then(|reader| {
                reader
                    .snapshot()
                    .and_then(|snapshot| snapshot.decode::<StreamPlan>())
                    .ok()
            });
            let Some(profile) = profile else {
                *decision = Decision::explained(
                    context.logger(),
                    Warning::new(
                        "Could not apply the saved controller profile",
                        "The settings snapshot is unavailable or incompatible with this worker",
                        "This plugin leaves controller behavior unchanged.",
                    )
                    .for_operation("session.prepare", FailureAction::Degrade),
                );
                return Ok(plan);
            };
            plan = profile;
            if !stream.haptics_pcm {
                plan.haptics_percent = None;
            }
        }
        decision.fulfill(Ok(plan))
    }

    fn event(
        &mut self,
        event: &SessionEvent,
        context: &ProviderContext,
        decision: &mut Decision,
    ) -> ProviderResult<()> {
        if event.phase == Phase::Connected
            && private()
                .and_then(|state| {
                    state.update_json("connections", 2, |count: Option<u64>| {
                        Ok(count.unwrap_or_default().saturating_add(1))
                    })
                })
                .is_err()
        {
            *decision = Decision::explained(
                context.logger(),
                Warning::new(
                    "Could not confirm the connection count",
                    "The private counter is unavailable, invalid or still contested",
                    "The count may be stale. The controller profile remains active.",
                )
                .for_operation("session.event", FailureAction::Degrade),
            );
            return Ok(());
        }
        decision.fulfill(Ok(()))
    }
}

#[cfg(any(target_os = "linux", windows))]
pub fn main() -> std::io::Result<()> {
    let settings = Schema::from_fields(
        "Controller profile",
        [
            Field::integer("rumble_percent", "Rumble (%)", 70, 0..=100),
            Field::integer("haptics_percent", "PCM haptics (%)", 60, 0..=100),
            Field::integer("stick_deadzone", "Stick deadzone", 2400, 0..=32767)
                .with_description("Changes take effect on the next launch or resume."),
            Field::new(
                "invert_right_y",
                "Invert right stick Y",
                FieldKind::Boolean { default: false },
            ),
        ],
    )
    .and_then(worker::register)
    .inspect_err(|error| {
        let _ = vibeshine_sdk::logging::worker::logger().log_warning(
            "Could not publish the controller profile",
            &error.to_string(),
            "This worker will count connections without changing controller behavior.",
        );
    })
    .ok()
    .map(|()| worker::reader());
    vibeshine_sdk::session::worker::publish("example.controller", ControllerProfile(settings))
}

#[cfg(not(any(target_os = "linux", windows)))]
fn main() {
    eprintln!("This example requires the Linux or Windows signed worker host.");
}
