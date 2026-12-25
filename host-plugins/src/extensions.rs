//! Optional session planning and provider hooks for an existing stream host.
//!
//! Register trusted factories once, then call [`Extensions::begin`] with the
//! negotiated [`StreamInfo`] for each attempt. Install the resulting [`Bindings`]
//! on the host's own providers and keep [`Watch`] for the session lifetime.
//! The host owns the transport, authorization, provider selection and teardown.
//! Hook failures do not veto a stream.
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::Instant;
use vibeshine_sdk::{
    audio::AudioHooks,
    encoder::EncoderHooks,
    lifecycle::ProviderContext,
    logging::Logger,
    session::{
        ApplicationPhase, Phase, SessionEvent, SessionHooks, StreamHooks, StreamInfo, StreamPlan,
    },
    stream::{FeedbackHooks, InputHooks},
};
#[cfg(any(
    target_os = "linux",
    windows,
    target_os = "macos",
    target_os = "android"
))]
use vibeshine_sdk::{session::CaptureFrame, stream::CaptureHooks};

mod events;
#[cfg(target_os = "linux")]
mod graph;
use events::Listeners;
pub use events::Watch;
#[cfg(target_os = "linux")]
pub use graph::SessionPlugins;

/// A clone shares existing listeners. Subsequent registrations only affect
/// the modified copy and streams it starts from then on.
#[derive(Clone, Default)]
pub struct Extensions {
    native: Arc<Vec<Arc<dyn StreamHooks>>>,
    listeners: Listeners,
}

impl Extensions {
    /// Register a trusted factory. Earlier registrations wrap later ones.
    pub fn add_stream_hooks(&mut self, hooks: impl StreamHooks) {
        Arc::make_mut(&mut self.native).push(Arc::new(hooks));
    }

    /// Start a bounded mailbox for a listener. Returns false and logs a
    /// warning if the listener could not start. Other listeners remain active.
    pub fn add_session_hooks(&mut self, hooks: impl SessionHooks, logger: &Logger) -> bool {
        self.listeners.add(hooks, logger)
    }

    /// No factories, listeners or session monitor need this stream's metadata.
    pub fn is_empty(&self) -> bool {
        self.native.is_empty() && !self.listeners.needs_watch()
    }

    /// Freeze the negotiated metadata and hook set for one launch or resume.
    /// Supply a unique generation and reuse the session ID on resume. Call
    /// outside session locks. All listeners share a 100 ms planning budget.
    /// If that budget would reach the launch deadline, skip planning and
    /// still notify listeners. Empty registries return inert handles.
    #[must_use = "retain the watch until this stream generation has finished"]
    pub fn begin(&self, info: StreamInfo, deadline: Instant) -> (Bindings, Watch) {
        if self.is_empty() {
            return Default::default();
        }
        let (plan, watch) = self.listeners.prepare(info, deadline);
        let bound = Bound {
            info,
            native: self.native.clone(),
            listeners: self.listeners.clone(),
            plan,
        };
        (
            Bindings {
                bound: Some(Arc::new(bound)),
            },
            watch,
        )
    }
}

/// Immutable per-attempt hooks. Reopening a provider builds a fresh local
/// stack using its new scope, without rerunning session planning.
#[derive(Clone, Default)]
pub struct Bindings {
    bound: Option<Arc<Bound>>,
}

struct Bound {
    listeners: Listeners,
    info: StreamInfo,
    native: Arc<Vec<Arc<dyn StreamHooks>>>,
    plan: StreamPlan,
}

impl Bindings {
    /// The host-supplied request for this attempt, if any hooks were active.
    pub fn info(&self) -> Option<&StreamInfo> {
        Some(&self.bound.as_ref()?.info)
    }

    /// Merged, validated preferences. The host retains final policy decisions.
    pub fn plan(&self) -> Option<&StreamPlan> {
        Some(&self.bound.as_ref()?.plan)
    }

    fn install<H: Default>(
        &self,
        context: &ProviderContext,
        configure: impl Fn(&dyn StreamHooks, &StreamInfo, &ProviderContext, &mut H),
        mut append: impl FnMut(H),
    ) {
        let Some(bound) = &self.bound else { return };
        for factory in bound.native.iter() {
            // Do not publish a partially constructed group. The provider
            // scope still owns all registered cleanup steps.
            let result = catch_unwind(AssertUnwindSafe(|| {
                let mut group = H::default();
                configure(factory.as_ref(), &bound.info, context, &mut group);
                group
            }));
            match result {
                Ok(group) => append(group),
                Err(_) => {
                    let _ = context.logger().log_warning(
                        "A stream hook group could not be installed",
                        "The trusted hook factory panicked during initialization",
                        "The provider continues with the other configured hooks",
                    );
                }
            }
        }
    }

    /// Attach resources to the application's own scope. Report state changes
    /// with the returned callback. Consecutive duplicate phases are ignored.
    pub fn application(&self, context: &ProviderContext) -> impl FnMut(ApplicationPhase) + '_ {
        self.install(
            context,
            |factory, info, context, _: &mut ()| factory.application(info, context),
            |()| {},
        );
        let mut last = None;
        move |phase| {
            if let Some(bound) = &self.bound
                && last != Some(phase)
            {
                last = Some(phase);
                bound.listeners.send(SessionEvent {
                    stream: bound.info,
                    phase: Phase::Application(phase),
                });
            }
        }
    }

    /// Build capture hooks for the platform's [`CaptureFrame`] type.
    #[cfg(any(
        target_os = "linux",
        windows,
        target_os = "macos",
        target_os = "android"
    ))]
    pub fn capture(&self, context: &ProviderContext) -> CaptureHooks<CaptureFrame> {
        let mut hooks = CaptureHooks::default();
        self.install(
            context,
            |f, s, c, h| f.capture(s, c, h),
            |group| hooks.append(group),
        );
        hooks
    }

    /// First valid encoder preference, if present.
    pub fn prefer_encoder(&self) -> Option<&str> {
        self.plan()?.prefer_encoder.as_deref()
    }

    /// Build the encoder stack for a new or reopened provider.
    pub fn encoder(&self, context: &ProviderContext) -> EncoderHooks {
        let mut hooks = EncoderHooks::default();
        self.install(
            context,
            |f, s, c, h| f.encoder(s, c, h),
            |group| hooks.append(group),
        );
        hooks
    }

    /// Build the audio stack for a new or reopened provider.
    pub fn audio(&self, context: &ProviderContext) -> AudioHooks {
        let mut hooks = AudioHooks::default();
        self.install(
            context,
            |f, s, c, h| f.audio(s, c, h),
            |group| hooks.append(group),
        );
        hooks
    }

    /// Apply the negotiated controller preferences and append native hooks.
    /// The host must enforce its input permissions at the provider boundary.
    pub fn input(&self, context: &ProviderContext) -> (InputHooks, FeedbackHooks) {
        let mut input = InputHooks::default();
        let mut feedback = FeedbackHooks::default();
        if let Some(bound) = &self.bound
            && bound.info.controller
        {
            let plan = &bound.plan;
            let deadzone = plan.stick_deadzone.unwrap_or_default();
            let left = plan.invert_left_y.unwrap_or_default();
            let right = plan.invert_right_y.unwrap_or_default();
            if deadzone != 0 || left || right {
                input.push(move |mut event, next, _| {
                    event.adjust_sticks(deadzone, left, right);
                    next.call(event)
                });
            }
            let rumble = plan.rumble_percent.unwrap_or(100);
            let pcm = plan.haptics_percent.unwrap_or(100);
            if rumble < 100 || pcm < 100 {
                feedback.push(move |(), next, _| {
                    let mut messages = next.call(())?;
                    for message in &mut messages {
                        message.effect.attenuate(rumble, pcm);
                    }
                    Ok(messages)
                });
            }
        }
        self.install(
            context,
            |f, s, c, (i, r)| f.input(s, c, i, r),
            |(apply, poll)| {
                input.append(apply);
                feedback.append(poll);
            },
        );
        (input, feedback)
    }
}

#[cfg(test)]
mod tests;
