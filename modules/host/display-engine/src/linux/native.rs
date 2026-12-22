//! Synchronous FFI into the v2 engine. Only the two connector-scoped KScreen
//! callbacks cross the boundary. The worker retains the broker lease.

#![allow(unsafe_code)]

use super::{Applied, Failure, Layout, Request, Stop, compositor};
use std::{
    ffi::{c_int, c_void},
    panic::{AssertUnwindSafe, catch_unwind},
    time::Instant,
};

type Callback = extern "C" fn(*mut c_void) -> c_int;

unsafe extern "C" {
    fn vibeshine_display_engine_v2_prepare(
        context: *mut c_void,
        apply: Callback,
        verify: Callback,
        connector: u32,
        width: u32,
        height: u32,
        refresh_millihz: u32,
        timeout_ms: u32,
    ) -> c_int;
}

type Apply<'a> = dyn FnMut(Request, &Stop<'_>) -> Result<Applied, Failure> + 'a;
type Verify<'a> = dyn FnMut(Request, Layout, &Stop<'_>) -> Result<(), Failure> + 'a;

struct Transaction<'a, 'b> {
    request: Request,
    stop: &'a Stop<'b>,
    failure: Option<Failure>,
    applied: Option<Applied>,
    apply: &'a mut Apply<'a>,
    verify: &'a mut Verify<'a>,
}

pub(super) fn prepare(
    request: Request,
    stop: &Stop<'_>,
    layout: Layout,
    disabled: &mut compositor::DisabledOutputs,
    hdr: Option<bool>,
    color_restore: &mut compositor::ColorRestore,
) -> Result<Applied, Failure> {
    run(
        request,
        stop,
        &mut |request, stop| compositor::apply(request, stop, layout, disabled, hdr, color_restore),
        &mut |selected, layout, stop| compositor::verify(selected, stop, true, layout, hdr),
    )
}

fn run(
    request: Request,
    stop: &Stop<'_>,
    apply_mode: &mut Apply<'_>,
    verify_mode: &mut Verify<'_>,
) -> Result<Applied, Failure> {
    stop.check()?;
    let mut transaction = Transaction {
        request,
        stop,
        failure: None,
        applied: None,
        apply: apply_mode,
        verify: verify_mode,
    };
    let timeout = stop.deadline.saturating_duration_since(Instant::now());
    // The C++ entry point is synchronous and invokes the callbacks on this
    // thread. It catches C++ exceptions and never stores the context pointer.
    let status = unsafe {
        vibeshine_display_engine_v2_prepare(
            (&raw mut transaction).cast(),
            apply,
            verify,
            request.connector,
            request.mode.width,
            request.mode.height,
            request.mode.refresh_millihz,
            timeout.as_millis().try_into().unwrap_or(u32::MAX),
        )
    };
    if status == 0 {
        return transaction.applied.ok_or(Failure::Unverified);
    }
    stop.check()?;
    Err(transaction.failure.unwrap_or(if status == 2 {
        Failure::Unverified
    } else {
        Failure::Worker
    }))
}

extern "C" fn apply(context: *mut c_void) -> c_int {
    execute(context, |transaction| {
        transaction.applied = Some((transaction.apply)(transaction.request, transaction.stop)?);
        Ok(())
    })
}

extern "C" fn verify(context: *mut c_void) -> c_int {
    execute(context, |transaction| {
        let applied = transaction.applied.ok_or(Failure::Unverified)?;
        let request = Request {
            mode: applied.mode,
            ..transaction.request
        };
        (transaction.verify)(request, applied.layout, transaction.stop)
    })
}

fn execute(
    context: *mut c_void,
    operation: impl FnOnce(&mut Transaction<'_, '_>) -> Result<(), Failure>,
) -> c_int {
    // The engine receives only the pointer constructed by run above.
    // Callbacks are serialized and borrow it only for the duration of a call.
    let transaction = unsafe { &mut *context.cast::<Transaction<'_, '_>>() };
    match catch_unwind(AssertUnwindSafe(|| operation(transaction))) {
        Ok(Ok(())) => 0,
        Ok(Err(cause)) => {
            transaction.failure = Some(cause);
            1
        }
        Err(_) => {
            transaction.failure = Some(Failure::Worker);
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Mode;
    use std::{cell::Cell, sync::mpsc, time::Duration};

    #[test]
    fn v2_requires_two_independent_observations_after_apply() {
        let (_alive, stop) = mpsc::channel();
        let stop = Stop {
            stop: &stop,
            desktop: &super::super::Desktop::Inherited,
            deadline: Instant::now() + Duration::from_secs(3),
        };
        let request = Request {
            connector: 8,
            card: None,
            mode: Mode {
                width: 1280,
                height: 720,
                refresh_millihz: 116_000,
            },
        };
        let applied = Applied {
            mode: Mode {
                refresh_millihz: 120_000,
                ..request.mode
            },
            layout: Layout::PreservePeer,
        };
        let calls = Cell::new(0);
        let result = run(
            request,
            &stop,
            &mut |observed, _| {
                assert_eq!(observed, request);
                assert_eq!(calls.replace(1), 0);
                Ok(applied)
            },
            &mut |observed, layout, _| {
                assert_eq!(layout, applied.layout);
                assert_eq!(
                    observed,
                    Request {
                        mode: applied.mode,
                        ..request
                    }
                );
                let index = calls.get();
                calls.set(index + 1);
                if index == 1 {
                    Ok(())
                } else {
                    Err(Failure::Unverified)
                }
            },
        );
        assert_eq!(result, Err(Failure::Unverified));
        assert_eq!(calls.get(), 3);

        let calls = Cell::new(0);
        assert_eq!(
            run(
                request,
                &stop,
                &mut |_, _| Ok(applied),
                &mut |observed, layout, _| {
                    assert_eq!(layout, applied.layout);
                    assert_eq!(observed.mode, applied.mode);
                    calls.set(calls.get() + 1);
                    Ok(())
                }
            ),
            Ok(applied)
        );
        assert_eq!(calls.get(), 2);
    }
}
