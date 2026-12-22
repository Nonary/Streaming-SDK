//! Bound abandoned Windows adapter inventory queries to one worker per process.

use std::{
    sync::{Arc, Condvar, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

pub(super) struct SingleFlight {
    running: Mutex<bool>,
    finished: Condvar,
}

struct Permit(Arc<SingleFlight>);

impl Drop for Permit {
    fn drop(&mut self) {
        let mut running = self
            .0
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *running = false;
        self.0.finished.notify_all();
    }
}

impl SingleFlight {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            running: Mutex::new(false),
            finished: Condvar::new(),
        })
    }

    pub(super) fn run<T: Send + 'static>(
        self: &Arc<Self>,
        timeout: Duration,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, ()> {
        let started = Instant::now();
        let mut running = self
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        while *running {
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(());
            }
            (running, _) = self
                .finished
                .wait_timeout(running, remaining)
                .unwrap_or_else(|error| error.into_inner());
        }
        if timeout.saturating_sub(started.elapsed()).is_zero() {
            return Err(());
        }
        *running = true;
        drop(running);
        let permit = Permit(Arc::clone(self));
        let (send, receive) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("vibe-windows-adapters".into())
            .spawn(move || {
                let result = work();
                // No native query remains after this point. Release before
                // publishing the result so a completed lookup can be retried.
                drop(permit);
                let _ = send.send(result);
            })
            .map_err(|_| ())?;
        receive
            .recv_timeout(timeout.saturating_sub(started.elapsed()))
            .map_err(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Instant,
    };

    const LIMIT: Duration = Duration::from_secs(2);

    #[test]
    fn stalled_query_blocks_new_workers_until_it_really_returns() {
        let gate = SingleFlight::new();
        let worker_gate = gate.clone();
        let starts = Arc::new(AtomicUsize::new(0));
        let worker_starts = starts.clone();
        let (started_send, started_receive) = mpsc::channel();
        let (release_send, release_receive) = mpsc::channel();
        let first = thread::spawn(move || {
            worker_gate.run(Duration::from_millis(30), move || {
                worker_starts.fetch_add(1, Ordering::Relaxed);
                started_send.send(()).unwrap();
                release_receive.recv().unwrap();
                42
            })
        });
        started_receive.recv_timeout(LIMIT).unwrap();
        assert_eq!(first.join().unwrap(), Err(()));

        for _ in 0..100 {
            let starts = starts.clone();
            assert_eq!(
                gate.run(Duration::from_millis(1), move || starts
                    .fetch_add(1, Ordering::Relaxed)),
                Err(())
            );
        }
        assert_eq!(starts.load(Ordering::Relaxed), 1);
        release_send.send(()).unwrap();
        let deadline = Instant::now() + LIMIT;
        while *gate.running.lock().unwrap() {
            assert!(
                Instant::now() < deadline,
                "completed query did not release its permit"
            );
            thread::yield_now();
        }
        assert_eq!(gate.run(LIMIT, || 7), Ok(7));
    }

    #[test]
    fn panicked_query_releases_its_permit_and_leaves_no_result() {
        let gate = SingleFlight::new();
        assert_eq!(
            gate.run::<()>(LIMIT, || panic!("test lookup panic")),
            Err(())
        );
        assert_eq!(gate.run(LIMIT, || 3), Ok(3));
    }

    #[test]
    fn waiting_request_runs_after_healthy_query_finishes() {
        let gate = SingleFlight::new();
        let first_gate = gate.clone();
        let (started_send, started_receive) = mpsc::channel();
        let (release_send, release_receive) = mpsc::channel();
        let first = thread::spawn(move || {
            first_gate.run(LIMIT, move || {
                started_send.send(()).unwrap();
                release_receive.recv().unwrap();
                1
            })
        });
        started_receive.recv_timeout(LIMIT).unwrap();
        let second_gate = gate.clone();
        let (second_send, second_receive) = mpsc::channel();
        let second = thread::spawn(move || {
            second_send.send(second_gate.run(LIMIT, || 2)).unwrap();
        });
        assert!(
            second_receive
                .recv_timeout(Duration::from_millis(20))
                .is_err()
        );
        release_send.send(()).unwrap();
        assert_eq!(first.join().unwrap(), Ok(1));
        assert_eq!(second_receive.recv_timeout(LIMIT).unwrap(), Ok(2));
        second.join().unwrap();
    }
}
