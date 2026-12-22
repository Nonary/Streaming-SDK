//! Dedicated workers for one session's SDK providers. The trusted session
//! owner supplies the factories after selecting a compatible capture/video pair.
use crate::plugin_cleanup::{CLEANUP_GRACE, FAILURE_LOG_GRACE, warn_within, worker_logger};
use std::any::Any;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, Thread, ThreadId};
use std::time::Duration;
use vibeshine_sdk::lifecycle::{CleanupResult, ProviderContext, ProviderScope, ProviderStop};
use vibeshine_sdk::logging::Logger;
use vibeshine_sdk::trace::{self, Activity, Outcome, Trace};

mod service;
pub use service::{ServiceLayer, ServiceSlot};
mod session;
pub use session::SessionLayer;

const INSPECTION_BUDGET: Duration = Duration::from_secs(1);

fn warn_dispatch_panic(lifetime: &ProviderScope) {
    let ctx = lifetime.context();
    let draining = ctx.cancellation().is_cancelled();
    lifetime.stop_handle().cancel();
    if draining {
        warn_within(
            ctx.logger(),
            "An accepted operation panicked while the layer was draining",
            "Could not drain provider work",
            "Remaining requests are interrupted. Provider cleanup continues.",
            FAILURE_LOG_GRACE,
        );
    } else {
        let _ = worker_logger(ctx.logger()).log_warning(
            "A layer provider stopped processing requests",
            "The provider panicked while handling an operation",
            "Pending requests are interrupted. The host can select another provider.",
        );
    }
}

struct Scheduled<T> {
    activity: Activity,
    message: T,
}

impl<T> Scheduled<T> {
    fn reject(self, outcome: Outcome) -> T {
        self.activity.finish(outcome);
        self.message
    }
}
use vibeshine_sdk::stream::{
    CaptureProvider, GamepadFeedback, InputEvent, InputProvider, ProviderError, ProviderResult,
    VideoProvider,
};

#[derive(Debug)]
pub enum LayerError {
    /// The request was never accepted and can be submitted later.
    Busy(&'static str),
    Unavailable(&'static str),
    /// An accepted operation lost its worker before returning a result.
    Interrupted,
    TimedOut(&'static str),
    Provider(&'static str, ProviderError),
    Spawn(&'static str, std::io::Error),
}

impl fmt::Display for LayerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy(name) => write!(f, "{name} queue is full"),
            Self::Unavailable(name) => write!(f, "{name} worker is unavailable"),
            Self::Interrupted => write!(f, "worker exited before completing the operation"),
            Self::TimedOut(name) => write!(f, "{name} worker exceeded its deadline"),
            Self::Provider(name, err) => write!(f, "{name} provider: {err}"),
            Self::Spawn(name, err) => write!(f, "starting {name} worker: {err}"),
        }
    }
}
impl std::error::Error for LayerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Provider(_, err) => Some(err.as_ref()),
            Self::Spawn(_, err) => Some(err),
            _ => None,
        }
    }
}

pub(crate) struct Reply<T> {
    sender: Option<Sender<Result<T, LayerError>>>,
    wake: Option<Thread>,
}

impl<T> Reply<T> {
    fn channel(wake: Option<Thread>) -> (Self, Pending<T>) {
        let (sender, result) = mpsc::channel();
        (
            Self {
                sender: Some(sender),
                wake,
            },
            Pending(result),
        )
    }

    pub(crate) fn send(
        mut self,
        result: Result<T, LayerError>,
    ) -> Result<(), mpsc::SendError<Result<T, LayerError>>> {
        if result.is_err() {
            trace::observe_outcome(Outcome::Failed);
        }
        self.sender.take().unwrap().send(result)
    }
}

impl<T> Drop for Reply<T> {
    fn drop(&mut self) {
        // Publish a completed result or disconnect the channel before waking
        // the consumer, including when a worker unwinds with a request in hand.
        drop(self.sender.take());
        if let Some(waiter) = &self.wake {
            waiter.unpark();
        }
    }
}

/// One accepted operation. Dropping the receipt leaves the operation running.
#[must_use]
pub struct Pending<T>(Receiver<Result<T, LayerError>>);

impl<T> Pending<T> {
    pub fn wait(self) -> Result<T, LayerError> {
        self.0.recv().map_err(|_| LayerError::Interrupted)?
    }

    /// Poll an accepted operation without consuming a pending receipt.
    pub fn try_wait(&self) -> Option<Result<T, LayerError>> {
        match self.0.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(LayerError::Interrupted)),
        }
    }

    pub fn wait_timeout(self, timeout: Duration) -> Result<T, LayerError> {
        self.0.recv_timeout(timeout).map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => LayerError::TimedOut("operation"),
            mpsc::RecvTimeoutError::Disconnected => LayerError::Interrupted,
        })?
    }
}

/// Cancellation of a startup attempt, including cancellation before its
/// provider scope has been registered by the worker thread.
#[derive(Clone, Default)]
pub struct AudioStartupCancel(Arc<Mutex<(bool, Option<ProviderStop>)>>);
impl AudioStartupCancel {
    pub fn cancel(&self) {
        let mut state = self.0.lock().unwrap();
        state.0 = true;
        if let Some(stop) = &state.1 {
            stop.cancel();
        }
    }
    fn register(&self, stop: ProviderStop) {
        let mut state = self.0.lock().unwrap();
        if state.0 {
            stop.cancel();
        }
        state.1 = Some(stop);
    }
}

pub(crate) struct Worker<T> {
    name: &'static str,
    sender: Option<SyncSender<Scheduled<T>>>,
    trace: Trace,
    owner: ThreadId,
    finished: Option<Mutex<Receiver<()>>>,
    expired: Arc<AtomicBool>,
    stop: ProviderStop,
    logger: Logger,
    async_retirement: bool,
}

impl<T: Send + 'static> Worker<T> {
    fn start<B>(
        name: &'static str,
        capacity: usize,
        logger: Logger,
        init: impl FnOnce(ProviderContext) -> ProviderResult<B> + Send + 'static,
        cleanup: impl FnOnce(&mut B) -> CleanupResult + Send + 'static,
        handle: impl FnMut(&mut B, T) + Send + 'static,
    ) -> Result<Self, LayerError> {
        Self::start_bounded(name, capacity, logger, None, init, cleanup, handle)
    }

    pub(crate) fn start_bounded<B>(
        name: &'static str,
        capacity: usize,
        logger: Logger,
        startup_timeout: Option<Duration>,
        init: impl FnOnce(ProviderContext) -> ProviderResult<B> + Send + 'static,
        cleanup: impl FnOnce(&mut B) -> CleanupResult + Send + 'static,
        handle: impl FnMut(&mut B, T) + Send + 'static,
    ) -> Result<Self, LayerError> {
        Self::start_registered(
            name,
            capacity,
            logger,
            startup_timeout,
            None,
            init,
            cleanup,
            handle,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_registered<B>(
        name: &'static str,
        capacity: usize,
        logger: Logger,
        startup_timeout: Option<Duration>,
        startup_cancel: Option<AudioStartupCancel>,
        init: impl FnOnce(ProviderContext) -> ProviderResult<B> + Send + 'static,
        cleanup: impl FnOnce(&mut B) -> CleanupResult + Send + 'static,
        mut handle: impl FnMut(&mut B, T) + Send + 'static,
    ) -> Result<Self, LayerError> {
        let (sender, queue) = mpsc::sync_channel::<Scheduled<T>>(capacity);
        let trace = Trace::bind(logger.owner().unwrap_or(name));
        let worker_trace = trace.clone();
        let (registered, stop_handle) = mpsc::channel();
        let (ready, startup) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        let expired = Arc::new(AtomicBool::new(false));
        let abandon_queue = expired.clone();
        let log = logger.clone();
        let worker_log = logger.clone();
        let worker = thread::Builder::new()
            .name(format!("vibe-{name}"))
            .spawn(move || {
                // Keep even provider destructors off the lifecycle caller. Send completion
                // only after the dispatch closure (which can own another layer) is dropped.
                let run = move || {
                    let mut lifetime = ProviderScope::new(log);
                    if let Some(cancel) = startup_cancel {
                        cancel.register(lifetime.stop_handle());
                    }
                    if registered.send(lifetime.stop_handle()).is_err() {
                        return;
                    }
                    let starting =
                        worker_trace.action(name, startup_timeout.unwrap_or(INSPECTION_BUDGET));
                    let startup_scope = starting.enter();
                    let initialized = catch_unwind(AssertUnwindSafe(|| {
                        let context = lifetime.context();
                        if context.cancellation().is_cancelled() {
                            return Err(std::io::Error::other("provider startup cancelled").into());
                        }
                        init(context)
                    }))
                    .map_err(|_| LayerError::Unavailable(name))
                    .and_then(|result| result.map_err(|error| LayerError::Provider(name, error)));
                    starting.result(&initialized);
                    drop(startup_scope);
                    let mut backend = match initialized {
                        Ok(backend) => backend,
                        Err(error) => {
                            let _ = ready.send(Err(error));
                            let retiring = worker_trace.action("provider.rollback", CLEANUP_GRACE);
                            let _scope = retiring.enter();
                            lifetime.finish();
                            lifetime.drop_owner(handle);
                            retiring.finish(Outcome::Completed);
                            return;
                        }
                    };
                    lifetime.started();
                    let accepted = ready.send(Ok(())).is_ok();
                    let dispatched = catch_unwind(AssertUnwindSafe(|| {
                        if accepted {
                            for Scheduled { activity, message } in queue {
                                if abandon_queue.load(Ordering::Acquire) {
                                    activity.finish(Outcome::Discarded);
                                    break;
                                }
                                let scope = activity.enter();
                                handle(&mut backend, message);
                                activity.finish(scope.outcome());
                            }
                        }
                    }));
                    if dispatched.is_err() {
                        warn_dispatch_panic(&lifetime);
                    }
                    let retiring = worker_trace.action("provider.cleanup", CLEANUP_GRACE);
                    let _scope = retiring.enter();
                    lifetime.finish_with(|| cleanup(&mut backend));
                    // Drop explicitly here, before releasing any downstream layer.
                    lifetime.drop_owner(backend);
                    lifetime.drop_owner(handle);
                    retiring.finish(Outcome::Completed);
                };
                if catch_unwind(AssertUnwindSafe(run)).is_err() {
                    warn_within(
                        &worker_log,
                        "A resource destructor panicked",
                        "Provider resources could not be fully released",
                        "The host continues teardown and may start another provider.",
                        FAILURE_LOG_GRACE,
                    );
                }
                let _ = done.send(());
            })
            .map_err(|err| LayerError::Spawn(name, err))?;
        let stop = stop_handle
            .recv()
            .map_err(|_| LayerError::Unavailable(name))?;
        let worker = Self {
            name,
            sender: Some(sender),
            trace,
            owner: worker.thread().id(),
            finished: Some(Mutex::new(finished)),
            expired,
            stop,
            logger,
            async_retirement: false,
        };
        match startup_timeout {
            Some(timeout) => Pending(startup).wait_timeout(timeout),
            None => Pending(startup).wait(),
        }?;
        Ok(worker)
    }

    fn schedule(&self, operation: &'static str, budget: Duration, message: T) -> Scheduled<T> {
        Scheduled {
            activity: self.trace.action(operation, budget),
            message,
        }
    }

    fn forward(&self, operation: &'static str, budget: Duration, message: T) -> Result<(), T> {
        self.sender
            .as_ref()
            .unwrap()
            .send(self.schedule(operation, budget, message))
            .map_err(|error| error.0.reject(Outcome::Failed))
    }

    fn try_forward(
        &self,
        operation: &'static str,
        budget: Duration,
        message: T,
    ) -> Result<(), (LayerError, T)> {
        self.sender
            .as_ref()
            .unwrap()
            .try_send(self.schedule(operation, budget, message))
            .map_err(|error| match error {
                TrySendError::Full(message) => {
                    (LayerError::Busy(self.name), message.reject(Outcome::Busy))
                }
                TrySendError::Disconnected(message) => (
                    LayerError::Unavailable(self.name),
                    message.reject(Outcome::Failed),
                ),
            })
    }

    fn submit<R>(
        &self,
        operation: &'static str,
        budget: Duration,
        message: impl FnOnce(Reply<R>) -> T,
    ) -> Result<Pending<R>, LayerError> {
        self.submit_with_wake(operation, budget, None, message)
    }

    fn submit_with_wake<R>(
        &self,
        operation: &'static str,
        budget: Duration,
        wake: Option<Thread>,
        message: impl FnOnce(Reply<R>) -> T,
    ) -> Result<Pending<R>, LayerError> {
        let (reply, result) = Reply::channel(wake);
        self.try_forward(operation, budget, message(reply))
            .map_err(|(error, _)| error)?;
        Ok(result)
    }

    pub(crate) fn dispatch<R>(
        &self,
        operation: &'static str,
        budget: Duration,
        message: impl FnOnce(Reply<R>) -> T,
    ) -> Result<Pending<R>, LayerError> {
        let (reply, result) = Reply::channel(None);
        self.forward(operation, budget, message(reply))
            .map_err(|_| LayerError::Unavailable(self.name))?;
        Ok(result)
    }
}

impl<T> Drop for Worker<T> {
    fn drop(&mut self) {
        self.sender.take();
        self.stop.cancel();
        let finished = self.finished.take().unwrap().into_inner().unwrap();
        let expired = self.expired.clone();
        let logger = self.logger.clone();
        let supervise = move || {
            if matches!(
                finished.recv_timeout(CLEANUP_GRACE),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                expired.store(true, Ordering::Release);
                warn_within(
                    &logger,
                    "The layer did not finish work and release resources within its shutdown deadline",
                    "Provider cleanup exceeded its deadline",
                    "The old instance finishes separately. Stream closure and new startup may proceed.",
                    Duration::ZERO,
                );
            }
        };
        if self.async_retirement || self.owner == thread::current().id() {
            // Supervise retirement independently when requested or when a callback
            // releases the last handle on the provider thread.
            let _ = thread::Builder::new()
                .name("vibe-retirement".into())
                .spawn(supervise);
        } else {
            supervise();
        }
    }
}

/// One bounded audio request at a time with provider retirement on its worker.
pub struct AudioLayer(Worker<(Duration, Reply<Option<vibeshine_sdk::audio::AudioPacket>>)>);
impl AudioLayer {
    pub fn start_with_context<A: vibeshine_sdk::audio::AudioStream>(
        logger: Logger,
        init: impl FnOnce(ProviderContext) -> ProviderResult<A> + Send + 'static,
    ) -> Result<Self, LayerError> {
        Self::start(logger, init, Some(Duration::from_millis(250)), None)
    }

    /// Wait for initialization on a caller-owned background thread. A stalled
    /// initialization stays associated with one attempt until it finishes.
    pub fn start_on_background_thread<A: vibeshine_sdk::audio::AudioStream>(
        logger: Logger,
        init: impl FnOnce(ProviderContext) -> ProviderResult<A> + Send + 'static,
        cancel: AudioStartupCancel,
    ) -> Result<Self, LayerError> {
        Self::start(logger, init, None, Some(cancel))
    }

    fn start<A: vibeshine_sdk::audio::AudioStream>(
        logger: Logger,
        init: impl FnOnce(ProviderContext) -> ProviderResult<A> + Send + 'static,
        timeout: Option<Duration>,
        cancel: Option<AudioStartupCancel>,
    ) -> Result<Self, LayerError> {
        let worker = Worker::start_registered(
            "audio",
            1,
            logger.clone(),
            timeout,
            cancel,
            init,
            |provider| A::cleanup(provider),
            move |provider,
                  (timeout, reply): (
                Duration,
                Reply<Option<vibeshine_sdk::audio::AudioPacket>>,
            )| {
                let result = checked_operation(
                    &logger,
                    "audio.capture",
                    ObservedSuccess::frame,
                    |decision| provider.next_packet(timeout, decision).map_err(Into::into),
                )
                .map_err(|error| LayerError::Provider("audio", error));
                let _ = reply.send(result);
            },
        )?;
        Ok(Self(worker))
    }
    /// Cancel intake immediately and supervise cleanup without blocking the caller.
    pub fn retire_async(mut self) {
        self.0.expired.store(true, Ordering::Release);
        self.0.async_retirement = true;
    }

    pub fn request_packet(
        &self,
        timeout: Duration,
    ) -> Result<Pending<Option<vibeshine_sdk::audio::AudioPacket>>, LayerError> {
        self.0.submit(
            "audio.capture",
            timeout.max(Duration::from_millis(8)),
            |reply| (timeout, reply),
        )
    }
}

/// Applies accepted events in FIFO order. On stop the layer drains its queue
/// within the cleanup grace period and releases its backend on the owner thread.
pub struct InputLayer(Worker<InputMessage>);

enum InputMessage {
    Apply(InputEvent, Reply<()>),
    Feedback(Reply<Vec<GamepadFeedback>>),
}

#[derive(PartialEq, Eq)]
enum ObservedSuccess {
    Acknowledged,
    NoOutput,
    TransferredOutput,
}

impl ObservedSuccess {
    fn frame<T>(output: &Option<T>) -> Self {
        match output {
            Some(_) => Self::TransferredOutput,
            None => Self::NoOutput,
        }
    }
}

fn checked_operation<T>(
    logger: &Logger,
    operation: &'static str,
    observe: impl FnOnce(&T) -> ObservedSuccess,
    call: impl FnOnce(&mut vibeshine_sdk::outcome::Decision) -> ProviderResult<T>,
) -> ProviderResult<T> {
    use vibeshine_sdk::outcome::{Completion, Violation, report_violation};
    let reply = Completion::run(call);
    let observed = reply.result.as_ref().ok().map(observe);
    let checked = if observed == Some(ObservedSuccess::NoOutput) {
        // A wrapper can deliberately drop this frame and recover for the next one.
        trace::observe_outcome(Outcome::Idle);
        reply.decision.validate()
    } else {
        reply.decision.check_result(reply.result.is_ok())
    };
    if let Err(reason) = checked {
        let confirmed = observed == Some(ObservedSuccess::TransferredOutput);
        let effect = if confirmed {
            "The host keeps the supplied output."
        } else if reply.result.is_err() {
            "The original provider error is returned."
        } else {
            "The host cannot confirm that this request completed."
        };
        report_violation(logger, operation, reason, effect);
        if reply.result.is_ok() && !confirmed {
            return Err(Violation(reason).into());
        }
    }
    reply.result
}

impl InputLayer {
    pub fn start<I: InputProvider>(
        init: impl FnOnce() -> ProviderResult<I> + Send + 'static,
    ) -> Result<Self, LayerError> {
        Self::start_with_context(Logger::stderr("input"), move |_| init())
    }

    pub fn start_with_context<I: InputProvider>(
        logger: Logger,
        init: impl FnOnce(ProviderContext) -> ProviderResult<I> + Send + 'static,
    ) -> Result<Self, LayerError> {
        let worker = Worker::start(
            "input",
            32,
            logger.clone(),
            init,
            |provider| I::cleanup(provider),
            move |input, message| match message {
                InputMessage::Apply(event, reply) => {
                    let result = checked_operation(
                        &logger,
                        "input.apply",
                        |_| ObservedSuccess::Acknowledged,
                        |decision| input.apply(event, decision),
                    )
                    .map_err(|err| LayerError::Provider("input", err));
                    let _ = reply.send(result);
                }
                InputMessage::Feedback(reply) => {
                    let result = checked_operation::<Vec<GamepadFeedback>>(
                        &logger,
                        "input.feedback",
                        |batch| {
                            if batch.is_empty() {
                                ObservedSuccess::Acknowledged
                            } else {
                                ObservedSuccess::TransferredOutput
                            }
                        },
                        |decision| input.poll_feedback(decision),
                    )
                    .map_err(|err| LayerError::Provider("input", err));
                    let _ = reply.send(result);
                }
            },
        )?;
        Ok(Self(worker))
    }

    /// On Busy retain the event and retry in order, especially key/button releases.
    pub fn submit(&self, event: InputEvent) -> Result<Pending<()>, LayerError> {
        self.0
            .submit("input.apply", Duration::from_millis(8), |reply| {
                InputMessage::Apply(event, reply)
            })
    }

    pub fn poll_feedback(&self) -> Result<Pending<Vec<GamepadFeedback>>, LayerError> {
        self.0
            .submit("input.feedback", INSPECTION_BUDGET, InputMessage::Feedback)
    }
}

type VideoInvocation = Box<dyn FnOnce(&mut dyn Any) + Send>;

enum VideoMessage<Frame, Output> {
    Encode(Frame, Reply<Option<Output>>, Sender<()>),
    Invoke(VideoInvocation),
}

/// A session's encoder. A capture layer retains the worker while it can still
/// hand off frames. The last owner starts bounded retirement.
pub struct VideoLayer<Frame, Output>(Arc<Worker<VideoMessage<Frame, Output>>>);

impl<Frame: Send + 'static, Output: Send + 'static> VideoLayer<Frame, Output> {
    pub fn start<V: VideoProvider<Frame, Output = Output> + 'static>(
        init: impl FnOnce() -> ProviderResult<V> + Send + 'static,
    ) -> Result<Self, LayerError> {
        Self::start_with_context(Logger::stderr("video"), move |_| init())
    }

    pub fn start_with_context<V: VideoProvider<Frame, Output = Output> + 'static>(
        logger: Logger,
        init: impl FnOnce(ProviderContext) -> ProviderResult<V> + Send + 'static,
    ) -> Result<Self, LayerError> {
        let worker = Worker::start(
            "video",
            // One bounded pending message lets deadline-sensitive polling
            // obtain its receipt without waiting for a running operation.
            1,
            logger.clone(),
            init,
            |provider| V::cleanup(provider),
            move |video, message| match message {
                VideoMessage::Encode(frame, reply, accepted) => {
                    // Preserve frame handoff backpressure: the sender waits
                    // for the worker to take the frame, not merely its queue.
                    let _ = accepted.send(());
                    let result = checked_operation(
                        &logger,
                        "video.encode",
                        ObservedSuccess::frame,
                        |decision| video.encode(frame, decision),
                    )
                    .map_err(|err| LayerError::Provider("video", err));
                    let _ = reply.send(result);
                }
                VideoMessage::Invoke(invoke) => invoke(video),
            },
        )?;
        Ok(Self(Arc::new(worker)))
    }

    /// Hand an owned frame to the encoder, waiting until it can accept it.
    /// Encoding completes asynchronously on the video thread.
    pub fn encode(&self, frame: Frame) -> Result<Pending<Option<Output>>, LayerError> {
        let (reply, result) = Reply::channel(None);
        let (accepted, acceptance) = mpsc::channel();
        self.0
            .forward(
                "video.encode",
                INSPECTION_BUDGET,
                VideoMessage::Encode(frame, reply, accepted),
            )
            .map_err(|_| LayerError::Unavailable("video"))?;
        acceptance
            .recv()
            .map_err(|_| LayerError::Unavailable("video"))?;
        Ok(result)
    }

    /// Submit without waiting for the worker. On failure the caller retains
    /// the unaccepted frame and may retry it before its deadline.
    pub fn try_encode(&self, frame: Frame) -> Result<Pending<Option<Output>>, (LayerError, Frame)> {
        self.try_encode_with_wake(frame, None)
    }

    /// Submit and unpark the waiter once the result is ready.
    pub fn try_encode_and_wake(
        &self,
        frame: Frame,
        waiter: &Thread,
    ) -> Result<Pending<Option<Output>>, (LayerError, Frame)> {
        self.try_encode_with_wake(frame, Some(waiter.clone()))
    }

    fn try_encode_with_wake(
        &self,
        frame: Frame,
        wake: Option<Thread>,
    ) -> Result<Pending<Option<Output>>, (LayerError, Frame)> {
        let (reply, result) = Reply::channel(wake);
        let (accepted, _) = mpsc::channel();
        match self.0.try_forward(
            "video.encode",
            INSPECTION_BUDGET,
            VideoMessage::Encode(frame, reply, accepted),
        ) {
            Ok(()) => Ok(result),
            Err((error, VideoMessage::Encode(frame, _, _))) => Err((error, frame)),
            Err(_) => unreachable!("only video frames are sent here"),
        }
    }

    pub(crate) fn invoke<V: 'static, R: Send + 'static>(
        &self,
        operation: &'static str,
        call: impl FnOnce(&mut V) -> Result<R, LayerError> + Send + 'static,
    ) -> Result<Pending<R>, LayerError> {
        self.0.dispatch(operation, INSPECTION_BUDGET, |reply| {
            VideoMessage::Invoke(Box::new(move |provider| {
                let result = provider
                    .downcast_mut::<V>()
                    .ok_or(LayerError::Unavailable("video"))
                    .and_then(call);
                let _ = reply.send(result);
            }))
        })
    }

    pub(crate) fn try_invoke<V: 'static, R: Send + 'static>(
        &self,
        operation: &'static str,
        call: impl FnOnce(&mut V) -> Result<R, LayerError> + Send + 'static,
    ) -> Result<Pending<R>, LayerError> {
        self.0.submit(operation, INSPECTION_BUDGET, |reply| {
            VideoMessage::Invoke(Box::new(move |provider| {
                let result = provider
                    .downcast_mut::<V>()
                    .ok_or(LayerError::Unavailable("video"))
                    .and_then(call);
                let _ = reply.send(result);
            }))
        })
    }
}

/// Use the same SDK outcome check during first-picture qualification and
/// live capture. The caller must own this provider on the current thread.
pub fn capture_frame<C: CaptureProvider>(
    logger: &Logger,
    provider: &mut C,
) -> ProviderResult<Option<C::Frame>> {
    checked_operation(
        logger,
        "capture.frame",
        ObservedSuccess::frame,
        |decision| provider.capture(decision),
    )
}

/// Acquires a frame at the caller's cadence and hands it off in order.
/// Provider operations must return in bounded time, even on an idle desktop.
/// Dropping the layer requests a drain and bounds the wait for cleanup.
pub struct CaptureLayer<Output>(Worker<Reply<Option<Output>>>);

impl<Output: Send + 'static> CaptureLayer<Output> {
    pub fn start<C: CaptureProvider>(
        init: impl FnOnce() -> ProviderResult<C> + Send + 'static,
        video: &VideoLayer<C::Frame, Output>,
    ) -> Result<Self, LayerError> {
        Self::start_with_context(Logger::stderr("capture"), move |_| init(), video)
    }

    pub fn start_with_context<C: CaptureProvider>(
        logger: Logger,
        init: impl FnOnce(ProviderContext) -> ProviderResult<C> + Send + 'static,
        video: &VideoLayer<C::Frame, Output>,
    ) -> Result<Self, LayerError> {
        Self::start_with_context_mapped(logger, init, video, |frame| frame)
    }

    /// Convert the capture frame inside its worker before transferring ownership.
    pub fn start_with_context_mapped<C: CaptureProvider, F: Send + 'static>(
        logger: Logger,
        init: impl FnOnce(ProviderContext) -> ProviderResult<C> + Send + 'static,
        video: &VideoLayer<F, Output>,
        map: impl FnMut(C::Frame) -> F + Send + 'static,
    ) -> Result<Self, LayerError> {
        Self::start_with_context_mapped_bounded(logger, None, init, video, map)
    }

    /// Bound provider preparation on a media thread. A provider that returns
    /// late retires inside the worker and cannot replace a running capture.
    pub fn start_with_context_mapped_bounded<C: CaptureProvider, F: Send + 'static>(
        logger: Logger,
        startup_timeout: Option<Duration>,
        init: impl FnOnce(ProviderContext) -> ProviderResult<C> + Send + 'static,
        video: &VideoLayer<F, Output>,
        mut map: impl FnMut(C::Frame) -> F + Send + 'static,
    ) -> Result<Self, LayerError> {
        let video = video.0.clone();
        let capture = Worker::start_bounded(
            "capture",
            1,
            logger.clone(),
            startup_timeout,
            init,
            |provider| C::cleanup(provider),
            move |capture, reply: Reply<Option<Output>>| match capture_frame(&logger, capture) {
                Ok(Some(frame)) => {
                    let (accepted, acceptance) = mpsc::channel();
                    match video.forward(
                        "video.encode",
                        INSPECTION_BUDGET,
                        VideoMessage::Encode(map(frame), reply, accepted),
                    ) {
                        Ok(()) => {
                            // Keep capture's one-frame handoff backpressure.
                            // If the worker exits, the result sender is dropped.
                            let _ = acceptance.recv();
                        }
                        Err(err) => {
                            if let VideoMessage::Encode(_, reply, _) = err {
                                let _ = reply.send(Err(LayerError::Unavailable("video")));
                            }
                        }
                    }
                }
                Ok(None) => {
                    let _ = reply.send(Ok(None));
                }
                Err(err) => {
                    let _ = reply.send(Err(LayerError::Provider("capture", err)));
                }
            },
        )?;
        Ok(Self(capture))
    }

    /// Returns Busy if another capture request is already queued. None at
    /// completion means capture or encode had no output for this tick.
    pub fn request_frame(&self) -> Result<Pending<Option<Output>>, LayerError> {
        self.0
            .submit("capture.frame", INSPECTION_BUDGET, |reply| reply)
    }

    /// Arm acquisition and unpark the waiter when the frame handoff completes.
    pub fn request_frame_and_wake(
        &self,
        waiter: &Thread,
    ) -> Result<Pending<Option<Output>>, LayerError> {
        self.0.submit_with_wake(
            "capture.frame",
            INSPECTION_BUDGET,
            Some(waiter.clone()),
            |reply| reply,
        )
    }
}
