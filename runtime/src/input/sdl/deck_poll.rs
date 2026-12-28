//! SDL periodically sends synchronous USB reports to the built-in Deck pad,
//! even with an external pad selected. Only the joystick update moves to a
//! worker. The event thread still owns every handle, sample and effect.
use super::Sample;
use sdl3::sys::{gamepad::SDL_UpdateGamepads, hints::*};
use std::{
    ffi::{CStr, CString},
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    thread,
    time::Duration,
};

pub(super) struct Poll {
    request: Option<SyncSender<()>>,
    completed: Receiver<()>,
    worker: Option<thread::JoinHandle<()>>,
    old_hint: Option<CString>,
    pub(super) pending: bool,
    pub(super) previous: (Sample, Option<&'static str>),
}

impl Poll {
    pub(super) fn open() -> Option<Self> {
        Self::start(|| unsafe { SDL_UpdateGamepads() })
    }

    fn start(mut update: impl FnMut() + Send + 'static) -> Option<Self> {
        let (request, requests) = mpsc::sync_channel(1);
        let (done, completed) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("deck-pad-poll".into())
            .spawn(move || {
                while requests.recv().is_ok() {
                    update();
                    if done.send(()).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        // Otherwise SDL_PumpEvents can run the same blocking update on the
        // viewer. Respect a higher-priority hint and keep synchronous polling.
        let hint = SDL_HINT_AUTO_UPDATE_JOYSTICKS;
        let old_hint = unsafe {
            let old = SDL_GetHint(hint);
            let previous = (!old.is_null()).then(|| CStr::from_ptr(old).to_owned());
            if !SDL_SetHint(hint, c"0".as_ptr()) {
                drop(request);
                let _ = worker.join();
                return None;
            }
            previous
        };
        eprintln!("[input] Steam Deck controller updates on a separate thread");
        Some(Self {
            request: Some(request),
            completed,
            worker: Some(worker),
            old_hint,
            pending: false,
            previous: Default::default(),
        })
    }

    pub(super) fn ready(&mut self) -> Option<bool> {
        // Keep one request in flight. On a normal poll consume fresh input
        // this iteration. During a USB wait never acquire SDL's joystick lock.
        let wait = if self.pending {
            Duration::ZERO
        } else {
            self.request.as_ref()?.send(()).ok()?;
            self.pending = true;
            Duration::from_micros(100)
        };
        match self.completed.recv_timeout(wait) {
            Ok(()) => {
                self.pending = false;
                Some(true)
            }
            Err(RecvTimeoutError::Timeout) => Some(false),
            Err(RecvTimeoutError::Disconnected) => None,
        }
    }
}

#[cfg(test)]
pub(super) fn check_stalled_update(pads: &mut super::Pads) {
    let (started, wait) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let mut first = true;
    let mut poll = Poll::start(move || {
        if first {
            first = false;
            let _lock = super::JoystickLock::acquire();
            started.send(()).unwrap();
            held.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        unsafe { SDL_UpdateGamepads() };
    })
    .unwrap();
    poll.previous.0.feedback.caps = 42;
    poll.previous.1 = Some("previous");
    pads.poll = Some(poll);
    assert_eq!(pads.read().unwrap().1, Some("previous"));
    wait.recv_timeout(Duration::from_secs(2)).unwrap();
    // Simulate the next viewer iteration while the USB request owns SDL's lock.
    unsafe { sdl3::sys::events::SDL_PumpEvents() };
    assert!(pads.updating());
    assert_eq!(pads.read().unwrap().1, Some("previous"));
    assert_eq!(pads.feedback().caps, 42);
    release.send(()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while pads.read_matching(|_| false).unwrap().1 == Some("previous") {
        assert!(std::time::Instant::now() < deadline);
        thread::yield_now();
    }
    assert!(!pads.updating());
    drop(pads.poll.take());
}

impl Drop for Poll {
    fn drop(&mut self) {
        drop(self.request.take());
        let _ = self.worker.take().unwrap().join();
        let hint = SDL_HINT_AUTO_UPDATE_JOYSTICKS;
        unsafe {
            if let Some(value) = &self.old_hint {
                SDL_SetHint(hint, value.as_ptr());
            } else {
                SDL_ResetHint(hint);
            }
        }
    }
}
