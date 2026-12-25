//! Adapters for existing typed SDK providers.

use super::*;
use std::{cell::RefCell, rc::Rc};
use vibeshine_sdk::{
    lifecycle::CleanupResult,
    stream::{CaptureProvider, VideoProvider},
};

// The callback and cleanup both live on the provider's thread. Register
// cleanup last so it runs after helper exit but before earlier acquisitions
// are unwound, including when another factory fails or the callback panics.
fn owned<P: 'static>(
    context: &ProviderContext,
    provider: P,
    cleanup: fn(&mut P) -> CleanupResult,
) -> Rc<RefCell<P>> {
    let provider = Rc::new(RefCell::new(provider));
    let release = provider.clone();
    context.defer_cleanup(move || cleanup(&mut release.borrow_mut()));
    provider
}

/// Use an existing capture provider in an owner or replacement factory.
/// The SDK runs the provider's cleanup on the opening thread.
pub fn capture<P: CaptureProvider + 'static>(
    context: &ProviderContext,
    provider: P,
) -> impl FnMut(&mut (), &mut Decision) -> ProviderResult<Option<P::Frame>> + use<P> {
    let provider = owned(context, provider, P::cleanup);
    move |_, decision| provider.borrow_mut().capture(decision)
}

/// Use an existing video provider in an owner or replacement factory.
/// Take the input exactly once, preserving the frame's native ownership.
pub fn video<F, P: VideoProvider<F> + 'static>(
    context: &ProviderContext,
    provider: P,
) -> impl FnMut(&mut Option<F>, &mut Decision) -> ProviderResult<Option<P::Output>> + use<F, P> {
    let provider = owned(context, provider, P::cleanup);
    move |frame, decision| {
        let frame = frame.take().ok_or("missing video input")?;
        provider.borrow_mut().encode(frame, decision)
    }
}

impl<T: ?Sized, R> Active<'_, T, R> {
    /// Forward the decision and the provider's original error to an existing
    /// SDK caller. Use `call` if the host also needs the failing plugin ID.
    pub fn call_reported(&mut self, item: &mut T, decision: &mut Decision) -> ProviderResult<R> {
        match self.call(item) {
            Ok(completion) => {
                *decision = completion.decision;
                Ok(completion.result)
            }
            Err(failure) => {
                *decision = failure.decision;
                Err(failure.cause)
            }
        }
    }
}

impl<F: Send + 'static> Operation<(), Option<F>> {
    /// Open for use in a capture worker. The owner factory is never evaluated
    /// when the operator selected another implementation.
    pub fn open_capture<P: CaptureProvider<Frame = F> + 'static>(
        &self,
        owner: impl FnOnce(&ProviderContext) -> ProviderResult<P>,
    ) -> Result<Active<'static, (), Option<F>>, Failure> {
        self.open_capture_for(&(), owner)
    }
}

impl<F: Send + 'static, S> Operation<(), Option<F>, S> {
    /// Open a typed provider with the host's session value available to the factories.
    pub fn open_capture_for<P: CaptureProvider<Frame = F> + 'static>(
        &self,
        session: &S,
        owner: impl FnOnce(&ProviderContext) -> ProviderResult<P>,
    ) -> Result<Active<'static, (), Option<F>>, Failure> {
        let mut active = self.open_for(session, |context| Ok(capture(context, owner(context)?)))?;
        active.delivered = Option::is_some;
        Ok(active)
    }
}

impl<F: Send + 'static> CaptureProvider for Active<'_, (), Option<F>> {
    type Frame = F;

    fn capture(&mut self, decision: &mut Decision) -> ProviderResult<Option<F>> {
        self.call_reported(&mut (), decision)
    }

    fn cleanup(&mut self) -> CleanupResult {
        self.close();
        Ok(())
    }
}

impl<F: 'static, O: Send + 'static> Operation<Option<F>, Option<O>> {
    /// Open for use in a video worker. Decorators receive a mutable option
    /// so they can inspect or replace the frame before passing ownership on.
    pub fn open_video<P: VideoProvider<F, Output = O> + 'static>(
        &self,
        owner: impl FnOnce(&ProviderContext) -> ProviderResult<P>,
    ) -> Result<Active<'static, Option<F>, Option<O>>, Failure> {
        self.open_video_for(&(), owner)
    }
}

impl<F: 'static, O: Send + 'static, S> Operation<Option<F>, Option<O>, S> {
    /// Open a typed provider with the host's session value available to the factories.
    pub fn open_video_for<P: VideoProvider<F, Output = O> + 'static>(
        &self,
        session: &S,
        owner: impl FnOnce(&ProviderContext) -> ProviderResult<P>,
    ) -> Result<Active<'static, Option<F>, Option<O>>, Failure> {
        let mut active = self.open_for(session, |context| Ok(video(context, owner(context)?)))?;
        active.delivered = Option::is_some;
        Ok(active)
    }
}

impl<F, O: Send + 'static> VideoProvider<F> for Active<'_, Option<F>, Option<O>> {
    type Output = O;

    fn encode(&mut self, frame: F, decision: &mut Decision) -> ProviderResult<Option<O>> {
        self.call_reported(&mut Some(frame), decision)
    }

    fn cleanup(&mut self) -> CleanupResult {
        self.close();
        Ok(())
    }
}

#[cfg(test)]
mod tests;
