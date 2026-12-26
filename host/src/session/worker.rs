//! Serve the same session callbacks from a signed provider. Use a custom
//! [`Router`] with [`PREPARE`] and [`EVENT`] for other versions or operations.
use super::{EVENT, PREPARE, SessionHooks};
use crate::{
    interfaces::{InterfaceError, worker::Router},
    lifecycle::ProviderContext,
    logging::{FailureAction, Warning},
    outcome::Decision,
};
use std::{cell::RefCell, io, rc::Rc};

/// The verified built-in Moonlight identity on the interface broker.
pub const MOONLIGHT: &str = "builtin:moonlight";

fn authorize(
    caller: &str,
    context: &ProviderContext,
    decision: &mut Decision,
) -> Result<(), InterfaceError> {
    if caller == MOONLIGHT {
        return Ok(());
    }
    *decision = Decision::explained(
        context.logger(),
        Warning::new(
            "Session callback refused",
            "Only the built-in Moonlight host can report session changes",
            "The provider ignores this request. Other sessions are unaffected.",
        )
        .for_operation("session.caller", FailureAction::FailOperation),
    );
    Err(InterfaceError::Denied)
}

/// Publish `prepare` and `event` on the given v1.0 interface. An operator
/// selects either or both as hook participants. A forwarded call must still
/// originate from the Moonlight host. Cleanup runs once on normal retirement.
pub fn publish(interface: &'static str, hooks: impl SessionHooks) -> io::Result<()> {
    let mut router = Router::new(interface, 1, 0);
    let state = Rc::new(RefCell::new(hooks));
    let prepare = state.clone();
    router
        .add_with_context(
            PREPARE.method(interface, 1, 0, "prepare"),
            move |caller, info, context, decision| {
                authorize(caller, context, decision)?;
                prepare
                    .borrow_mut()
                    .prepare(&info, context, decision)
                    .map_err(|_| InterfaceError::ProviderFailed)
            },
        )
        .map_err(io::Error::other)?;
    let event = state.clone();
    router
        .add_with_context(
            EVENT.method(interface, 1, 0, "event"),
            move |caller, info, context, decision| {
                authorize(caller, context, decision)?;
                event
                    .borrow_mut()
                    .event(&info, context, decision)
                    .map_err(|_| InterfaceError::ProviderFailed)
            },
        )
        .map_err(io::Error::other)?;
    router.publish_with_context(move |context| {
        context.defer_cleanup(move || state.borrow_mut().cleanup());
        Ok(())
    })
}

/// Publish one cosmetic RGB plan without requesting a frame or a device.
/// The operator selects this operation in the session.frame_plan.v1 hook.
/// The host independently checks the approval at dispatch.
pub fn publish_frame_plan(
    interface: &'static str,
    mut plan: impl FnMut(
        &super::StreamInfo,
        &ProviderContext,
        &mut Decision,
    ) -> Result<super::ColorMatrix, InterfaceError>
    + 'static,
) -> io::Result<()> {
    let mut router = Router::new(interface, 1, 0);
    router
        .add_with_context(
            super::FRAME_PLAN.method(interface, 1, 0, "plan"),
            move |caller, info, context, decision| {
                authorize(caller, context, decision)?;
                plan(&info, context, decision)
            },
        )
        .map_err(io::Error::other)?;
    router.publish()
}

/// Register a session processing method on an existing signed worker.
/// Use a method from [super::processing]. Register only the operations your
/// plugin supports. Return `decision.fulfill(Ok(None))` to abstain.
pub fn add_plan<'a, T: serde::Serialize>(
    router: &mut Router<'a>,
    method: crate::interfaces::Method<super::StreamInfo, Option<T>>,
    mut plan: impl FnMut(
        &super::StreamInfo,
        &ProviderContext,
        &mut Decision,
    ) -> Result<Option<T>, InterfaceError>
    + 'a,
) -> Result<(), InterfaceError> {
    router.add_with_context(method, move |caller, stream, context, decision| {
        authorize(caller, context, decision)?;
        plan(&stream, context, decision)
    })
}
