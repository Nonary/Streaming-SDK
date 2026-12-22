//! Ordered, synchronous hooks for one SDK call. The host chooses which plugins
//! receive the call and registers them outermost first. A hook may observe,
//! transform or replace the operation. Forwarding consumes the continuation.
//!
//! Install this adapter inside the capture factory passed to the host. The
//! outer hook edits every returned frame. The inner hook can supply a frame
//! from another approved capture source or forward to the selected backend.
//!
//! ```
//! use vibeshine_sdk::stream::{CaptureHooks, CaptureProvider};
//!
//! fn compose<P: CaptureProvider>(
//!     provider: P,
//!     mut draw_cursor: impl FnMut(&mut P::Frame) + 'static,
//!     mut replacement: impl FnMut() -> Option<P::Frame> + 'static,
//! ) -> impl CaptureProvider<Frame = P::Frame> {
//!     let mut hooks = CaptureHooks::<P::Frame>::default();
//!     hooks.push(move |(), next, _decision| {
//!         let mut frame = next.call(())?;
//!         if let Some(frame) = &mut frame {
//!             draw_cursor(frame);
//!         }
//!         Ok(frame)
//!     });
//!     hooks.push(move |(), next, decision| match replacement() {
//!         Some(frame) => { *decision = vibeshine_sdk::outcome::Decision::fulfilled(); Ok(Some(frame)) },
//!         None => next.call(()),
//!     });
//!     hooks.wrap(provider)
//! }
//! ```
//!
//! For a complete backend replacement, return the replacement provider from
//! the layer factory. Its initialization and cleanup then belong to that
//! provider. Use `InputHooks` and `VideoHooks` to wrap input and encode calls.
//! Keep synchronous hooks bounded and register owned resources for cleanup
//! with the provider context during initialization.

/// The remaining handlers for this invocation. It can only be used during
/// the callback, on the calling thread and at most once.
pub struct Next<'a, I, O>(&'a mut dyn FnMut(I) -> O);

impl<'a, I, O> Next<'a, I, O> {
    pub(crate) fn new(call: &'a mut dyn FnMut(I) -> O) -> Self {
        Self(call)
    }

    pub fn call(self, input: I) -> O {
        (self.0)(input)
    }
}

use crate::outcome::{Decision, Disposition};

/// One call on one provider instance. Callbacks may own thread-affine state.
/// Dispatch moves inputs and outputs without cloning or serializing them.
pub type Hooks<I, O> = HookStack<dyn FnMut(I, Next<'_, I, O>, &mut Decision) -> O>;

/// The same dispatch and outcome rules for providers that can move between
/// threads. Callbacks still run one at a time, on the calling thread.
pub type SendHooks<I, O> = HookStack<dyn FnMut(I, Next<'_, I, O>, &mut Decision) -> O + Send>;

/// Storage shared by [`Hooks`] and [`SendHooks`].
pub struct HookStack<H: ?Sized> {
    handlers: Vec<(crate::trace::Trace, Box<H>)>,
}

impl<H: ?Sized> Default for HookStack<H> {
    fn default() -> Self {
        Self {
            handlers: Vec::new(),
        }
    }
}

impl<I, O> Hooks<I, O> {
    /// Append a handler inside previously registered handlers.
    pub fn push(&mut self, handler: impl FnMut(I, Next<'_, I, O>, &mut Decision) -> O + 'static) {
        self.handlers
            .push((crate::trace::Trace::default(), Box::new(handler)));
    }

    /// Register a hook with the identity selected by the host.
    pub fn push_named(
        &mut self,
        plugin: &str,
        handler: impl FnMut(I, Next<'_, I, O>, &mut Decision) -> O + 'static,
    ) {
        self.handlers
            .push((crate::trace::Trace::bind(plugin), Box::new(handler)));
    }
    /// Observe the input by reference and always continue with the same value.
    pub fn before(&mut self, mut inspect: impl FnMut(&I) + 'static) {
        self.push(move |input, next, _| {
            inspect(&input);
            next.call(input)
        });
    }

    /// Observe the provider or inner group's result without replacing it.
    pub fn after(&mut self, mut inspect: impl FnMut(&O) + 'static) {
        self.push(move |input, next, _| {
            let result = next.call(input);
            inspect(&result);
            result
        });
    }

    pub fn run<K: PartialEq + Copy>(
        &mut self,
        input: I,
        decision: &mut Decision,
        observe: fn(&O) -> K,
        provider: impl FnMut(I, &mut Decision) -> O,
    ) -> O {
        self.dispatch_stack(input, decision, observe, provider)
    }
}

impl<I, O> SendHooks<I, O> {
    /// Append a transferable handler inside previously registered handlers.
    pub fn push(
        &mut self,
        handler: impl FnMut(I, Next<'_, I, O>, &mut Decision) -> O + Send + 'static,
    ) {
        self.handlers
            .push((crate::trace::Trace::default(), Box::new(handler)));
    }

    pub fn push_named(
        &mut self,
        plugin: &str,
        handler: impl FnMut(I, Next<'_, I, O>, &mut Decision) -> O + Send + 'static,
    ) {
        self.handlers
            .push((crate::trace::Trace::bind(plugin), Box::new(handler)));
    }
    /// Observe the input by reference and always continue with the same value.
    pub fn before(&mut self, mut inspect: impl FnMut(&I) + Send + 'static) {
        self.push(move |input, next, _| {
            inspect(&input);
            next.call(input)
        });
    }

    /// Observe the provider or inner group's result without replacing it.
    pub fn after(&mut self, mut inspect: impl FnMut(&O) + Send + 'static) {
        self.push(move |input, next, _| {
            let result = next.call(input);
            inspect(&result);
            result
        });
    }

    pub fn run<K: PartialEq + Copy>(
        &mut self,
        input: I,
        decision: &mut Decision,
        observe: fn(&O) -> K,
        provider: impl FnMut(I, &mut Decision) -> O,
    ) -> O {
        self.dispatch_stack(input, decision, observe, provider)
    }
}

impl<H: ?Sized> HookStack<H> {
    /// Install a prepared group inside existing handlers. The outermost
    /// handler observes the reply last.
    pub fn append(&mut self, group: Self) {
        self.handlers.extend(group.handlers);
    }

    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }

    pub fn len(&self) -> usize {
        self.handlers.len()
    }

    fn dispatch_stack<I, O, K: PartialEq + Copy>(
        &mut self,
        input: I,
        decision: &mut Decision,
        observe: fn(&O) -> K,
        mut provider: impl FnMut(I, &mut Decision) -> O,
    ) -> O
    where
        H: FnMut(I, Next<'_, I, O>, &mut Decision) -> O,
    {
        fn dispatch<
            I,
            O,
            K: PartialEq + Copy,
            H: ?Sized + FnMut(I, Next<'_, I, O>, &mut Decision) -> O,
        >(
            handlers: &mut [(crate::trace::Trace, Box<H>)],
            input: I,
            decision: &mut Decision,
            observe: fn(&O) -> K,
            provider: &mut dyn FnMut(I, &mut Decision) -> O,
            provider_trace: &crate::trace::Trace,
        ) -> O {
            let Some(((trace, handler), rest)) = handlers.split_first_mut() else {
                let activity =
                    provider_trace.action("provider.call", std::time::Duration::from_secs(1));
                let _scope = activity.enter();
                let result = provider(input, decision);
                activity.finish(crate::trace::Outcome::Completed);
                return result;
            };
            let activity = trace.hook();
            let _scope = activity.enter();
            let mut downstream = Decision::default();
            let mut observed = None;
            let next = &mut |input| {
                activity.mark("continuation.start");
                let result = dispatch(
                    rest,
                    input,
                    &mut downstream,
                    observe,
                    provider,
                    provider_trace,
                );
                activity.mark("continuation.complete");
                observed = Some(observe(&result));
                result
            };
            let result = handler(input, Next::new(next), decision);
            if let Some(before) = observed {
                let same = before == observe(&result);
                match decision.disposition() {
                    Disposition::Pending if same => *decision = downstream,
                    Disposition::Fulfilled
                        if !same || downstream.disposition() != Disposition::Fulfilled =>
                    {
                        // A bare success cannot erase a changed or unanswered downstream outcome.
                        *decision = Decision::default();
                    }
                    _ => {}
                }
            }
            activity.finish(crate::trace::Outcome::Completed);
            result
        }
        if self.handlers.is_empty() {
            return provider(input, decision);
        }
        dispatch(
            &mut self.handlers,
            input,
            decision,
            observe,
            &mut provider,
            &crate::trace::current_trace(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::{FailureAction, Logger, Warning};

    #[test]
    fn forwarding_preserves_the_cause_and_recovery_requires_its_own_decision() {
        let downstream = Decision::with_explanation(
            Warning::new(
                "Device offline",
                "Primary disconnected",
                "The request failed.",
            )
            .for_operation("device.read", FailureAction::FailOperation)
            .with_audit_id(17),
        );
        let mut hooks = Hooks::<(), bool>::default();
        hooks.push(|input, next, _| next.call(input));
        let invoke = |hooks: &mut Hooks<(), bool>| {
            crate::outcome::Completion::run(|decision| {
                hooks.run(
                    (),
                    decision,
                    |ok| *ok,
                    |(), decision| {
                        *decision = downstream.clone();
                        false
                    },
                )
            })
        };
        let reply = invoke(&mut hooks);
        assert_eq!(reply.decision.explanation().unwrap().audit_id, Some(17));

        let mut silent = Hooks::default();
        silent.push(|input, next, decision| {
            next.call(input);
            decision.fulfill(true)
        });
        assert!(invoke(&mut silent).decision.validate().is_err());

        let mut recovered = Hooks::default();
        recovered.push(|input, next, decision| {
            if next.call(input) {
                return true;
            }
            *decision = Decision::explained(
                &Logger::new(|_| Err(std::io::ErrorKind::BrokenPipe.into())),
                Warning::new(
                    "Primary offline",
                    "Secondary serves the request",
                    "The caller receives the alternate result.",
                )
                .for_operation("wrapper.read", FailureAction::UseFallback)
                .with_audit_id(23),
            );
            true
        });
        let reply = invoke(&mut recovered);
        assert!(reply.result);
        assert_eq!(reply.decision.explanation().unwrap().audit_id, Some(23));
    }
}
