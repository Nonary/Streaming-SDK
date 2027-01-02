//! Exercise the signed Admin worker with a host-assigned display.
#[path = "display_deferred.rs"]
pub mod deferred;
use streaming_host_sdk::{
    Worker,
    interfaces::{
        InterfaceError, Method, Services,
        display::{ID, Lease, PREPARE, RELEASE},
        worker::{CallId, Router},
    },
    privileges::{EffectiveGrants, Level},
    state::worker::private,
};
type Error = Box<dyn std::error::Error + Send + Sync>;

pub const OPEN: Method<(), Lease> = Method::new("fixture.seat", 1, 0, "open");
pub const CLOSE: Method<Lease, bool> = Method::new("fixture.seat", 1, 0, "close");

pub const EXIT_IDLE: Method<(), ()> = Method::new("fixture.seat", 1, 0, "exit_idle");

pub fn worker(grants: EffectiveGrants) -> Result<(), Error> {
    if grants.level() == Level::User {
        return Worker::run_with_context(|host, _, decision| -> Result<(), Error> {
            assert_eq!(PREPARE.call(host, &()), Err(InterfaceError::Denied));
            let lease = OPEN.call(host, &())?;
            assert!(lease.0 > 0);
            assert_eq!(RELEASE.call(host, &lease), Err(InterfaceError::Denied));
            assert!(CLOSE.call(host, &lease)?);
            deferred::exercise(host)?;
            decision.fulfill(Ok(()))
        });
    }
    assert_eq!(grants.level(), Level::Admin);
    if !grants.allows(ID, 1, RELEASE.operation) {
        Worker::run_with_context(|host, _, decision| -> Result<(), Error> {
            let lease = PREPARE.call(host, &())?;
            assert!(!RELEASE.available(host)?);
            assert_eq!(RELEASE.call(host, &lease), Err(InterfaceError::Denied));
            // The broker must retire this lease on consumer completion.
            decision.fulfill(Ok(()))
        })?;
        return Ok(());
    }
    let host = private()?;
    let mut router = Router::new(OPEN.interface, 1, 0);
    deferred::register(&mut router)?;
    let mut previous = None;
    router.add_with_context(OPEN, move |caller, (), ctx, decision| {
        let id = CallId::current().unwrap();
        // Synchronous delegation alone must never allow deferred execution.
        assert!(matches!(
            PREPARE.defer(host, &()),
            Err(InterfaceError::Denied)
        ));
        if let Some(old) = previous.replace(id) {
            assert_eq!(
                old.run(|| PREPARE.call(host, &())),
                Err(InterfaceError::Denied)
            );
        }
        if caller == "builtin:fixture.viewer" {
            assert_eq!(PREPARE.available(host), Err(InterfaceError::Denied));
            assert_eq!(PREPARE.call(host, &()), Err(InterfaceError::Denied));
            return Ok(decision.fulfill(Lease(0)));
        }
        assert_eq!(
            std::thread::spawn(move || PREPARE.call(host, &()))
                .join()
                .unwrap(),
            Err(InterfaceError::Denied)
        );
        let (ready, reply) = std::sync::mpsc::channel();
        let helper = ctx
            .spawn_helper(std::num::NonZeroUsize::MIN, move |(), _| {
                ready.send(PREPARE.available(host)).unwrap();
            })
            .unwrap();
        helper.try_send(()).unwrap();
        assert!(
            reply
                .recv_timeout(std::time::Duration::from_secs(1))
                .unwrap()?
        );
        assert_eq!(RELEASE.available(host), Ok(false));
        assert_eq!(
            host.invoke(
                &PREPARE.requirement(),
                PREPARE.operation,
                r#"{"connector":2}"#
            ),
            Err(InterfaceError::InvalidPayload)
        );
        let reply = PREPARE.call_reported(host, &()).inspect_err(|_error| {
            *decision = streaming_host_sdk::outcome::Decision::explained(
                ctx.logger(),
                streaming_host_sdk::logging::Warning::new(
                    "Display preparation interrupted",
                    "The broker did not confirm acquisition",
                    "The fixture leaves the assigned display with its owner",
                )
                .for_operation(
                    "open",
                    streaming_host_sdk::logging::FailureAction::FailOperation,
                ),
            );
        })?;
        *decision = reply.decision;
        let lease = reply.result?;
        assert_eq!(PREPARE.call(host, &()), Err(InterfaceError::Busy));
        Ok(lease)
    })?;
    router.add(CLOSE, move |_, lease, decision| {
        let ok = match RELEASE.call(host, &lease) {
            Ok(()) => true,
            Err(InterfaceError::Denied) => false,
            Err(error) => return Err(error),
        };
        Ok(decision.fulfill(ok))
    })?;
    // Leave the graph published and a lease open. The host must notice
    // process death even when there is no later RPC, revoke or graph drop.
    router.add(EXIT_IDLE, |_, (), decision| {
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(250));
            std::process::exit(0);
        });
        decision.fulfill(Ok(()))
    })?;
    router.publish()?;
    Ok(())
}
