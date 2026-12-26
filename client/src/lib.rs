//! In-process hooks for submitting an owned frame to the next presenter.
#![forbid(unsafe_code)]

#[path = "../../launch.rs"]
pub mod launch;
pub mod actions;

/// Acceptance records a handoff. Display feedback belongs to the presenter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Submission {
    Accepted,
    Skipped,
}

/// A hook owns this frame and has one opportunity to pass it downstream.
/// Its synchronous return propagates the operation outcome to the caller.
///
/// ```compile_fail
/// use tsuki_sdk::{PresentHook, Submission};
/// struct Twice;
/// impl PresentHook<u8, ()> for Twice {
///     fn submit(&mut self, frame: u8, next: impl FnOnce(u8) -> Result<Submission, ()>)
///         -> Result<Submission, ()> {
///         next(frame)?;
///         next(frame)
///     }
/// }
/// ```
pub trait PresentHook<Frame, Error> {
    fn submit(
        &mut self,
        frame: Frame,
        next: impl FnOnce(Frame) -> Result<Submission, Error>,
    ) -> Result<Submission, Error>;
}

/// The outermost hook runs first. Each wrapper may decorate or replace this
/// operation. The caller retains ownership of session startup and shutdown.
pub fn with_present_hook<Frame, Error>(
    mut downstream: impl FnMut(Frame) -> Result<Submission, Error>,
    mut hook: impl PresentHook<Frame, Error>,
) -> impl FnMut(Frame) -> Result<Submission, Error> {
    move |frame| hook.submit(frame, &mut downstream)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tag(char);

    impl PresentHook<String, &'static str> for Tag {
        fn submit(
            &mut self,
            mut frame: String,
            next: impl FnOnce(String) -> Result<Submission, &'static str>,
        ) -> Result<Submission, &'static str> {
            frame.push(self.0);
            next(frame)
        }
    }

    #[test]
    fn nested_hooks_forward_in_order_and_preserve_the_presenter_error() {
        let sink = |frame: String| {
            assert_eq!(frame, "AB");
            Err("surface lost")
        };
        let mut submit = with_present_hook(with_present_hook(sink, Tag('B')), Tag('A'));
        assert_eq!(submit(String::new()), Err("surface lost"));
    }
}

pub mod timing_feed;

/// GitHub dependencies and per-operation ownership.
#[path = "../../plugins.rs"]
pub mod plugins;
