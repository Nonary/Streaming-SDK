use super::*;
use std::{fs::File, thread};

const FORMAT: Format = Format {
    width: 256,
    height: 256,
};

fn until() -> Instant {
    Instant::now() + Duration::from_secs(2)
}

#[test]
fn stalled_or_mismatched_open_never_receives_frames() {
    let (host, _worker) = UnixStream::pair().unwrap();
    let deadline = Instant::now() + Duration::from_millis(20);
    assert_eq!(
        Client::open(host, FORMAT, deadline).err().unwrap().kind(),
        io::ErrorKind::TimedOut
    );
    for bad_version in [false, true] {
        let (host, worker) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            let media = Media::new(worker).unwrap();
            let mut hello = media.receive::<Open>(0, 0, until()).unwrap().metadata;
            if bad_version {
                hello.protocol = "unknown".into()
            } else {
                hello.format.width += 1
            }
            media.send(&hello, &[], &[], 0, until()).unwrap();
        });
        assert!(Client::open(host, FORMAT, until()).is_err());
        worker.join().unwrap();
    }
}

#[test]
fn invalid_dimensions_and_non_fence_descriptors_are_refused() {
    for width in [0, 8193, u32::MAX] {
        assert!(Format { width, ..FORMAT }.validate().is_err());
    }
    let ordinary = File::open("/dev/null").unwrap();
    assert!(completed(ordinary.as_fd(), until()).is_err());
}

#[test]
fn stale_lease_and_missing_or_unexpected_release_fences_cannot_settle_a_request() {
    let logger = Logger::new(|_| Err(io::ErrorKind::BrokenPipe.into()));
    for (lease, delivered, fds) in [(4, true, 1), (5, true, 0), (5, false, 1), (5, true, 2)] {
        let reply = Reply {
            lease,
            outcome: Completion {
                result: delivered,
                decision: Decision::fulfilled(),
            },
        };
        assert!(confirm(5, reply, fds, &logger).is_err());
    }
}

#[cfg(feature = "lifecycle-tests")]
#[test]
fn only_a_consistent_reply_can_complete_even_when_diagnostics_fail() {
    use crate::outcome::contract::{Effect, Scenario, verify};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    verify(|scenario| {
        let diagnosed = Arc::new(AtomicBool::new(false));
        let observed = diagnosed.clone();
        let logger = Logger::new(move |record| {
            if record.reason.contains("violated") {
                observed.store(true, Ordering::Release);
            }
            Err(io::ErrorKind::BrokenPipe.into())
        });
        let issue = |action| {
            Decision::explained(
                &logger,
                Warning::new(
                    "Processor test",
                    "The selected operation is unavailable",
                    "The host will assess the resulting image.",
                )
                .for_operation("frame.process", action)
                .with_audit_id(17),
            )
        };
        let (result, decision) = match scenario {
            Scenario::Idle => return (Effect::Idle, false), // No submission or reply at idle.
            Scenario::Fulfilled | Scenario::Recovery => (true, Decision::fulfilled()),
            Scenario::Failed => (false, issue(FailureAction::FailOperation)),
            Scenario::ExplainedFallback => (true, issue(FailureAction::UseFallback)),
            Scenario::ContradictoryDisposition => (true, issue(FailureAction::FailOperation)),
            Scenario::Unanswered | Scenario::UnexplainedFallback => (true, Decision::default()),
        };
        let reply = Reply {
            lease: 5,
            outcome: Completion { result, decision },
        };
        let effect = match confirm(5, reply, usize::from(result), &logger) {
            Err(_) => Effect::Failed,
            Ok(reply) => {
                if let Some(w) = reply.decision.explanation() {
                    assert_eq!(w.audit_id, Some(17));
                }
                if !reply.result {
                    Effect::Failed
                } else if reply.decision.explanation().is_some() {
                    Effect::Fallback
                } else {
                    Effect::Delivered
                }
            }
        };
        (effect, diagnosed.load(Ordering::Acquire))
    });
}

#[test]
fn partial_start_and_eof_release_on_the_provider_thread() {
    use std::sync::{Arc, Mutex};
    struct Empty(Arc<Mutex<Vec<u8>>>);
    impl Processor for Empty {
        fn process(&mut self, _: Frame<'_>, _: &mut Decision) -> io::Result<OwnedFd> {
            panic!("no valid pair of leases was supplied")
        }
        fn cleanup(&mut self) -> CleanupResult {
            self.0.lock().unwrap().push(1);
            Err(crate::lifecycle::CleanupFailure::new("test release"))
        }
    }
    for partial in [false, true] {
        let events = Arc::new(Mutex::new(vec![]));
        let observed = events.clone();
        let (host, worker) = UnixStream::pair().unwrap();
        let task = thread::spawn(move || {
            let sink = Logger::new(|_| Err(io::ErrorKind::BrokenPipe.into()));
            serve_channel(Media::new(worker).unwrap(), &sink, |_, context| {
                let thread = thread::current().id();
                let cleanup = observed.clone();
                context.defer_cleanup(move || {
                    assert_eq!(thread::current().id(), thread);
                    cleanup.lock().unwrap().push(2);
                    Ok(())
                });
                if partial {
                    return Err(io::Error::other("partial"));
                }
                Ok(Empty(observed))
            })
        });
        let client = Client::open(host, FORMAT, until());
        assert_eq!(client.is_err(), partial);
        drop(client);
        let result = task.join().unwrap();
        if partial {
            assert_eq!(result.unwrap_err().to_string(), "partial");
            assert_eq!(*events.lock().unwrap(), [2]);
        } else {
            result.unwrap();
            assert_eq!(*events.lock().unwrap(), [1, 2]);
        }
    }
}
