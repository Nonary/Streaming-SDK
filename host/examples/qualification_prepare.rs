//! Headless fixture for the mixed-authority test. The host signs this image
//! independently for each role. No device, network or desktop access is needed.
#[cfg(any(target_os = "linux", windows))]
mod example {
    use std::io;
    use vibeshine_sdk::{
        lifecycle::ProviderContext,
        logging::{FailureAction, Warning},
        outcome::Decision,
        privileges::{EffectiveGrants, Level, NativeApproval},
        session::{CURRENT, SessionHooks, StreamInfo, StreamPlan, worker::publish},
        state::worker::private,
        stream::ProviderResult,
    };

    struct Fixture(Level);

    impl SessionHooks for Fixture {
        fn prepare(
            &mut self,
            stream: &StreamInfo,
            context: &ProviderContext,
            decision: &mut Decision,
        ) -> ProviderResult<StreamPlan> {
            // Only the separate resume probe reads a host service. Timed
            // calls have exactly the same request, work and reply on all routes.
            let mut plan = StreamPlan {
                stick_deadzone: Some(2400),
                ..Default::default()
            };
            if stream.resuming && self.0 == Level::Admin {
                let active = private()
                    .ok()
                    .and_then(|s| CURRENT.call(s, &()).ok())
                    .and_then(|s| s.active);
                if active.is_none_or(|event| event.stream != *stream) {
                    *decision = Decision::explained(
                        context.logger(),
                        Warning::new(
                            "Could not verify the qualification session",
                            "The approved host snapshot was missing or stale",
                            "The Admin probe leaves the controller unchanged.",
                        )
                        .for_operation("session.prepare", FailureAction::FailOperation),
                    );
                    return Err("missing matching session snapshot".into());
                }
                plan.rumble_percent = Some(70);
            }
            decision.fulfill(Ok(plan))
        }
    }

    pub fn run() -> io::Result<()> {
        let grants = EffectiveGrants::from_env().map_err(io::Error::other)?;
        let native = NativeApproval::from_env().map_err(io::Error::other)?;
        let (id, level) = match (grants, native) {
            (Some(g), None) if g.level() == Level::User && g.operations().is_empty() => {
                ("fixture.user", Level::User)
            }
            (Some(g), None)
                if g.level() == Level::Admin
                    && g.operations().len() == 1
                    && g.allows(CURRENT.interface, CURRENT.major, CURRENT.operation) =>
            {
                ("fixture.admin", Level::Admin)
            }
            (None, Some(g))
                if g.owner().ends_with(":fixture.root") && g.operations().is_empty() =>
            {
                ("fixture.root", Level::Root)
            }
            _ => {
                let _ = vibeshine_sdk::logging::worker::logger().log_warning(
                    "Unexpected qualification approval",
                    "The role or granted operations do not match this fixture",
                    "The worker will exit before publishing an interface.",
                );
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        };
        publish(id, Fixture(level))
    }
}

#[cfg(any(target_os = "linux", windows))]
fn main() -> std::io::Result<()> {
    example::run()
}

#[cfg(not(any(target_os = "linux", windows)))]
fn main() {}
