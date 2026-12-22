//! Optional session callbacks share the same supervision, cancellation,
//! outcome checks and resource claims as the media providers.
use super::{LayerError, ObservedSuccess, Pending, Reply, Worker, checked_operation};
use std::time::{Duration, Instant};
use vibeshine_sdk::{
    lifecycle::ProviderContext,
    logging::Logger,
    session::{SessionEvent, SessionHooks, StreamInfo, StreamPlan},
    stream::ProviderResult,
};

enum Message {
    Plan(StreamInfo, Instant, Reply<StreamPlan>),
    Event(SessionEvent, Reply<()>),
}

/// One FIFO per listener. Closing intake cancels helpers immediately and
/// supervises retirement off the thread that released the last handle.
pub struct SessionLayer(Worker<Message>);

impl SessionLayer {
    pub fn start_with_context<S: SessionHooks>(
        logger: Logger,
        init: impl FnOnce(ProviderContext) -> ProviderResult<S> + Send + 'static,
    ) -> Result<Self, LayerError> {
        let mut worker = Worker::start_bounded(
            "session",
            32,
            logger.clone(),
            Some(Duration::from_millis(250)),
            move |context| init(context.clone()).map(|hooks| (hooks, context)),
            |(hooks, _)| hooks.cleanup(),
            move |(hooks, context), message| match message {
                Message::Plan(info, deadline, reply) => {
                    let result = if Instant::now() >= deadline {
                        Err(LayerError::TimedOut("session.prepare"))
                    } else {
                        checked_operation(
                            &logger,
                            "session.prepare",
                            |_| ObservedSuccess::Acknowledged,
                            |decision| hooks.prepare(&info, context, decision),
                        )
                        .map_err(|error| LayerError::Provider("session.prepare", error))
                    };
                    // A late result must not win when an earlier listener
                    // consumed the shared wait budget.
                    let result = if result.is_ok() && Instant::now() >= deadline {
                        Err(LayerError::TimedOut("session.prepare"))
                    } else {
                        result
                    };
                    let _ = reply.send(result);
                }
                Message::Event(event, reply) => {
                    let result = checked_operation(
                        &logger,
                        "session.event",
                        |_| ObservedSuccess::Acknowledged,
                        |decision| hooks.event(&event, context, decision),
                    )
                    .map_err(|error| LayerError::Provider("session.event", error));
                    let _ = reply.send(result);
                }
            },
        )?;
        worker.async_retirement = true;
        Ok(Self(worker))
    }

    /// Queue a plan request without waiting for capacity. Results finishing
    /// after the caller's deadline are ignored even if already in flight.
    pub fn prepare(
        &self,
        stream: StreamInfo,
        deadline: Instant,
    ) -> Result<Pending<StreamPlan>, LayerError> {
        self.0.submit(
            "session.prepare",
            deadline.saturating_duration_since(Instant::now()),
            |reply| Message::Plan(stream, deadline, reply),
        )
    }

    /// Queue a notification. Dropping the receipt leaves delivery running.
    pub fn notify(&self, event: SessionEvent) -> Result<Pending<()>, LayerError> {
        self.0
            .submit("session.event", Duration::from_secs(1), |reply| {
                Message::Event(event, reply)
            })
    }
}
