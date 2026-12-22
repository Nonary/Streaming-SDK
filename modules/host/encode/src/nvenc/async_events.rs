//! Thread-owned Win32 events for one NVENC picture buffer and its EOS command.
use super::bindings::{NV_ENC_EVENT_PARAMS, PNVENCREGISTERASYNCEVENT, PNVENCUNREGISTERASYNCEVENT};
use super::{Api, Error, Kind, Result, check, required};
use std::{
    ffi::c_void,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use vibeshine_sdk::lifecycle::Cancellation;

const WAIT_SIGNALED: u32 = 0;
const WAIT_TIMEOUT: u32 = 258;
const WAIT_FAILED: u32 = u32::MAX;
const WAIT_SLICE: Duration = Duration::from_millis(8);
const COMPLETION_BUDGET: Duration = Duration::from_millis(100);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateEventW(
        attributes: *mut c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> RawHandle;
    fn WaitForSingleObject(handle: RawHandle, milliseconds: u32) -> u32;
    fn GetLastError() -> u32;
    #[cfg(test)]
    fn SetEvent(handle: RawHandle) -> i32;
}

pub(super) struct Events {
    pub(super) picture: Completion,
    pub(super) flush: Completion,
}

impl Events {
    pub(super) fn new() -> Result<Self> {
        Ok(Self {
            picture: Completion::new("picture")?,
            flush: Completion::new("flush")?,
        })
    }

    pub(super) fn register(
        &mut self,
        encoder: *mut c_void,
        api: Api,
        register: PNVENCREGISTERASYNCEVENT,
    ) -> Result<()> {
        let register = required(register)?;
        for event in [&mut self.picture, &mut self.flush] {
            let mut params = event.params(api);
            // Keep even a partially registered handle alive until session retirement.
            event.registration_attempted = true;
            // SAFETY: both handles belong to this initialized session's owner thread.
            check(
                unsafe { register(encoder, &mut params) },
                "NVENC could not register its Windows completion event",
            )?;
        }
        Ok(())
    }

    pub(super) fn unregister(
        &self,
        encoder: *mut c_void,
        api: Api,
        unregister: PNVENCUNREGISTERASYNCEVENT,
        warn: impl Fn(&Error),
    ) {
        for event in [&self.flush, &self.picture] {
            if event.registration_attempted {
                let result = required(unregister).and_then(|unregister| {
                    // SAFETY: the session owns this event and its submitted work has settled.
                    check(
                        unsafe { unregister(encoder, &mut event.params(api)) },
                        "NVENC could not unregister its Windows completion event",
                    )
                });
                if let Err(error) = result {
                    warn(&error);
                }
            }
        }
    }
}

pub(super) struct Completion {
    handle: OwnedHandle,
    name: &'static str,
    registration_attempted: bool,
    signaled: bool,
}

impl Completion {
    fn new(name: &'static str) -> Result<Self> {
        // SAFETY: this creates an unnamed, initially unsignaled auto-reset event.
        let handle = unsafe { CreateEventW(null_mut(), 0, 0, null()) };
        if handle.is_null() {
            // SAFETY: immediately capture the calling thread's CreateEventW error.
            let error = unsafe { GetLastError() };
            return Err(Error::new(
                Kind::Unavailable,
                format!("Windows could not create the NVENC {name} event (error {error})"),
            ));
        }
        Ok(Self {
            // SAFETY: CreateEventW returned a new handle with no other owner.
            handle: unsafe { OwnedHandle::from_raw_handle(handle) },
            name,
            registration_attempted: false,
            signaled: false,
        })
    }

    fn params(&self, api: Api) -> NV_ENC_EVENT_PARAMS {
        NV_ENC_EVENT_PARAMS {
            version: api.event(),
            completionEvent: self.handle.as_raw_handle(),
            ..Default::default()
        }
    }

    pub(super) fn arm(&mut self) -> RawHandle {
        self.signaled = false;
        self.handle.as_raw_handle()
    }

    pub(super) fn wait(&mut self, cancel: Option<&Cancellation>) -> Result<()> {
        self.wait_for(COMPLETION_BUDGET, cancel)
    }

    fn wait_for(&mut self, budget: Duration, cancel: Option<&Cancellation>) -> Result<()> {
        let deadline = Instant::now() + budget;
        while !self.signaled {
            if cancel.is_some_and(Cancellation::is_cancelled) {
                return Err(Error::new(
                    Kind::Interrupted,
                    format!(
                        "NVENC {0} wait was canceled during provider retirement",
                        self.name
                    ),
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let milliseconds = remaining.min(WAIT_SLICE).as_millis() as u32;
            let milliseconds = milliseconds.max(u32::from(!remaining.is_zero()));
            // SAFETY: the event remains owned for the whole call and wait is bounded.
            let outcome = unsafe { WaitForSingleObject(self.handle.as_raw_handle(), milliseconds) };
            let last_error = if outcome == WAIT_FAILED {
                // SAFETY: capture the thread-local error before invoking another platform API.
                Some(unsafe { GetLastError() })
            } else {
                None
            };
            match outcome {
                WAIT_SIGNALED => self.signaled = true,
                WAIT_TIMEOUT if Instant::now() < deadline => (),
                WAIT_TIMEOUT => {
                    return Err(Error::new(
                        Kind::Unavailable,
                        format!(
                            "NVENC {0} completion timed out after {1} ms",
                            self.name,
                            budget.as_millis()
                        ),
                    ));
                }
                status => {
                    let details = last_error.map_or_else(
                        || format!("wait result {status:#x}"),
                        |error| format!("Win32 error {error}"),
                    );
                    return Err(Error::new(
                        Kind::Failed,
                        format!("NVENC {0} completion wait failed ({details})", self.name),
                    ));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::lifecycle::ProviderScope;
    use vibeshine_sdk::logging::Logger;

    #[test]
    fn picture_completion_is_preserved_until_rearmed() {
        let mut events = Events::new().unwrap();
        let picture = events.picture.arm();
        events.flush.arm();
        // SAFETY: picture is an open event owned by events.
        assert_ne!(unsafe { SetEvent(picture) }, 0);
        events.picture.wait_for(Duration::ZERO, None).unwrap();
        events.picture.wait_for(Duration::ZERO, None).unwrap();
        assert_eq!(
            events
                .flush
                .wait_for(Duration::ZERO, None)
                .unwrap_err()
                .kind(),
            Kind::Unavailable,
        );
        events.picture.arm();
        assert_eq!(
            events
                .picture
                .wait_for(Duration::ZERO, None)
                .unwrap_err()
                .kind(),
            Kind::Unavailable,
        );
    }

    #[test]
    fn canceled_picture_wait_leaves_completion_for_retirement() {
        let scope = ProviderScope::new(Logger::stderr("nvenc-event-test"));
        let mut events = Events::new().unwrap();
        let picture = events.picture.arm();
        scope.stop_handle().cancel();
        let cancel = scope.context().cancellation();
        // SAFETY: picture is an open event owned by events.
        assert_ne!(unsafe { SetEvent(picture) }, 0);
        assert_eq!(
            events
                .picture
                .wait_for(Duration::ZERO, Some(&cancel))
                .unwrap_err()
                .kind(),
            Kind::Interrupted,
        );
        events.picture.wait_for(Duration::ZERO, None).unwrap();
    }
}
