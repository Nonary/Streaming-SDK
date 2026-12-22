//! Supervise a single trusted, potentially thread-affine service. Identity,
//! grants and validation of the reply belong to the calling host adapter.
use super::{LayerError, Reply, Worker, worker_logger};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use vibeshine_sdk::{lifecycle::ProviderContext, logging::Logger, stream::ProviderResult};

/// Stays with the accepted request even if its caller stops waiting. No
/// overlapping call can queue behind a stalled or recursive invocation.
#[derive(Default)]
struct Availability {
    busy: Mutex<bool>,
    ready: Condvar,
}
struct InFlight(Arc<Availability>);
impl Drop for InFlight {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.0.ready.notify_one();
    }
}

/// Admission to a single non-reentrant endpoint. A caller can wait before
/// entering a provider or any of its layers, without replaying a call that
/// already began. Use a separate slot per provider.
#[derive(Default)]
pub struct ServiceSlot(Arc<Availability>);

impl ServiceSlot {
    /// Keep this lease until the synchronous operation returns.
    pub fn wait_until(&self, deadline: Instant) -> Result<impl Drop, LayerError> {
        self.acquire(deadline, true)
    }

    fn acquire(&self, deadline: Instant, wait: bool) -> Result<InFlight, LayerError> {
        let mut busy = self.0.busy.lock().unwrap_or_else(|e| e.into_inner());
        while *busy {
            if !wait {
                return Err(LayerError::Busy("interface.invoke"));
            }
            let budget = deadline.saturating_duration_since(Instant::now());
            if budget.is_zero() {
                return Err(LayerError::Busy("interface.invoke"));
            }
            (busy, _) = self
                .0
                .ready
                .wait_timeout(busy, budget)
                .unwrap_or_else(|e| e.into_inner());
        }
        let budget = deadline.saturating_duration_since(Instant::now());
        if budget.is_zero() {
            self.0.ready.notify_one();
            return Err(LayerError::TimedOut("interface.invoke"));
        }
        *busy = true;
        drop(busy);
        Ok(InFlight(self.0.clone()))
    }
}

struct Message<I, O> {
    request: I,
    deadline: Instant,
    claim: InFlight,
    reply: Reply<O>,
}

/// A single-call mailbox for an already authorized service. The handler
/// returns the adapter's complete, checked response including its decision.
/// A successful exchange alone says nothing about operation success.
pub struct ServiceLayer<I, O> {
    worker: Worker<Message<I, O>>,
    active: ServiceSlot,
}

impl<I: Send + 'static, O: Send + 'static> ServiceLayer<I, O> {
    pub fn start_with_context<F>(
        logger: &Logger,
        init: impl FnOnce(ProviderContext) -> ProviderResult<F> + Send + 'static,
    ) -> Result<Self, LayerError>
    where
        F: FnMut(I) -> O + 'static,
    {
        let worker = Worker::start_bounded(
            "interface",
            1,
            worker_logger(logger),
            Some(Duration::from_secs(5)),
            init,
            |_| Ok(()),
            |handler, message: Message<I, O>| {
                let result = if Instant::now() >= message.deadline {
                    Err(LayerError::TimedOut("interface.invoke"))
                } else {
                    let response = handler(message.request);
                    if Instant::now() >= message.deadline {
                        Err(LayerError::TimedOut("interface.invoke"))
                    } else {
                        Ok(response)
                    }
                };
                drop(message.claim);
                let _ = message.reply.send(result);
            },
        )?;
        Ok(Self {
            worker,
            active: ServiceSlot::default(),
        })
    }

    /// A timed out call may have executed. A late result cannot reach a
    /// different caller. This instance stays busy until the handler returns.
    pub fn invoke(&self, request: I, deadline: Instant) -> Result<O, LayerError> {
        let claim = self.active.acquire(deadline, false)?;
        self.submit(request, deadline, claim)
    }

    /// For bounded request threads only. Wait for a free slot *before*
    /// submitting. There is still no worker queue and no accepted effect is
    /// retried. Use invoke for nested calls and all latency-critical paths.
    pub fn invoke_when_ready(&self, request: I, deadline: Instant) -> Result<O, LayerError> {
        self.reserve_until(deadline)?(request)
    }

    /// Wait for the slot without submitting work. The host can revalidate
    /// the caller immediately before invoking this single-use permit. Dropping
    /// it releases the slot. Waiting, validation and execution share a deadline.
    pub fn reserve_until(
        &self,
        deadline: Instant,
    ) -> Result<impl FnOnce(I) -> Result<O, LayerError> + '_, LayerError> {
        let claim = self.active.acquire(deadline, true)?;
        Ok(move |request| self.submit(request, deadline, claim))
    }

    fn submit(&self, request: I, deadline: Instant, claim: InFlight) -> Result<O, LayerError> {
        let budget = deadline.saturating_duration_since(Instant::now());
        if budget.is_zero() {
            return Err(LayerError::TimedOut("interface.invoke"));
        }
        let receipt = self
            .worker
            .submit("interface.invoke", budget, |reply| Message {
                request,
                deadline,
                claim,
                reply,
            })?;
        receipt.wait_timeout(deadline.saturating_duration_since(Instant::now()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread};

    #[test]
    fn waiters_share_one_slot_without_replaying_or_receiving_a_late_result() {
        let (sent, calls) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let service = ServiceLayer::start_with_context(&Logger::new(|_| Ok(())), move |_| {
            Ok(move |request: u32| {
                sent.send(request).unwrap();
                if request == 1 {
                    blocked.recv_timeout(Duration::from_secs(3)).unwrap();
                }
                request * 2
            })
        })
        .unwrap();
        let deadline = || Instant::now() + Duration::from_secs(2);
        thread::scope(|scope| {
            let first =
                scope.spawn(|| service.invoke(1, Instant::now() + Duration::from_millis(200)));
            assert_eq!(calls.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
            assert!(matches!(
                service.invoke(2, deadline()),
                Err(LayerError::Busy(_))
            ));
            assert!(matches!(
                service.invoke_when_ready(3, Instant::now() + Duration::from_millis(10)),
                Err(LayerError::Busy(_))
            ));
            assert!(matches!(
                first.join().unwrap(),
                Err(LayerError::TimedOut(_))
            ));
            assert!(matches!(
                service.invoke(4, deadline()),
                Err(LayerError::Busy(_))
            ));
            let waiting = scope.spawn(|| service.invoke_when_ready(5, deadline()));
            assert!(calls.try_recv().is_err());
            release.send(()).unwrap();
            assert_eq!(waiting.join().unwrap().unwrap(), 10);
        });
        // Revocation after waiting must release the reservation without
        // sending an invocation. A subsequent request can still proceed.
        let permit = service.reserve_until(deadline()).unwrap();
        assert!(matches!(
            service.invoke(9, deadline()),
            Err(LayerError::Busy(_))
        ));
        drop(permit);
        assert_eq!(service.invoke_when_ready(6, deadline()).unwrap(), 12);
        assert!(matches!(
            service.invoke_when_ready(7, Instant::now()),
            Err(LayerError::TimedOut(_))
        ));
        assert_eq!(calls.try_iter().collect::<Vec<_>>(), [5, 6]);
    }
}
