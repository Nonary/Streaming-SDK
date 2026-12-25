//! C interface to the host plugin manager. See include/streaming_host_plugins.h.
#![deny(unsafe_op_in_unsafe_fn)]

mod operation;
mod updates;

use manager::{Manager, sdk::settings::Error as SettingsError};
use std::{
    cell::RefCell,
    ffi::{CStr, CString, c_char},
    fmt::Display,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    ptr::null_mut,
};

struct Failure(&'static CStr, String);
type Result<T> = std::result::Result<T, Failure>;

impl From<SettingsError> for Failure {
    fn from(error: SettingsError) -> Self {
        use SettingsError::*;
        let code = match error {
            InvalidSchema => c"invalid_schema",
            InvalidValue => c"invalid_value",
            AlreadyRegistered => c"already_registered",
            UnknownPlugin => c"unknown_plugin",
            Conflict => c"conflict",
            LimitExceeded => c"limit_exceeded",
            Unavailable => c"unavailable",
        };
        Self(code, error.to_string())
    }
}

fn failed(error: impl Display) -> Failure {
    Failure(c"failed", error.to_string())
}

fn invalid(reason: &str) -> Failure {
    Failure(c"invalid_argument", reason.into())
}

thread_local! {
    static LAST_ERROR: RefCell<(&'static CStr, CString)> = RefCell::new((c"", CString::default()));
}

// Successful calls, including destructors, preserve the last failure.
fn call<T>(failure: T, run: impl FnOnce() -> Result<T>) -> T {
    let Failure(code, message) = match catch_unwind(AssertUnwindSafe(run)) {
        Ok(Ok(value)) => return value,
        Ok(Err(error)) => error,
        Err(_) => failed("host plugin manager panicked"),
    };
    let _ = LAST_ERROR.try_with(|slot| {
        *slot.borrow_mut() = (
            code,
            CString::new(message).unwrap_or_else(|_| c"host plugin error".into()),
        );
    });
    failure
}

#[unsafe(no_mangle)]
pub extern "C" fn streaming_host_plugins_error_code() -> *const c_char {
    LAST_ERROR
        .try_with(|slot| slot.borrow().0.as_ptr())
        .unwrap_or(c"failed".as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn streaming_host_plugins_error() -> *const c_char {
    LAST_ERROR
        .try_with(|slot| slot.borrow().1.as_ptr())
        .unwrap_or(c"".as_ptr())
}

unsafe fn text<'a>(p: *const c_char) -> Result<&'a str> {
    if p.is_null() {
        return Err(invalid("missing string"));
    }
    unsafe { CStr::from_ptr(p) }
        .to_str()
        .map_err(|_| invalid("expected UTF-8"))
}

unsafe fn document<'a>(p: *const c_char) -> Result<&'a str> {
    let json = unsafe { text(p)? };
    if json.len() > manager::sdk::state::MAX_VALUE_BYTES {
        return Err(SettingsError::LimitExceeded.into());
    }
    Ok(json)
}

unsafe fn handle<'a, T>(p: *const T) -> Result<&'a T> {
    if p.is_null() || !p.is_aligned() {
        return Err(invalid("invalid host plugin handle"));
    }
    Ok(unsafe { &*p })
}

fn reply(encoded: serde_json::Result<Vec<u8>>) -> Result<*mut c_char> {
    Ok(CString::new(encoded.map_err(failed)?)
        .map_err(failed)?
        .into_raw())
}

/// # Safety
/// Provide a NUL-terminated UTF-8 path to a host-owned database.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_open(database_path: *const c_char) -> *mut Manager {
    call(null_mut(), || {
        let path = unsafe { text(database_path)? };
        if path.is_empty() {
            return Err(invalid("missing database path"));
        }
        let manager = Manager::open(Path::new(path)).map_err(failed)?;
        Ok(Box::into_raw(Box::new(manager)))
    })
}

/// # Safety
/// Transfer an idle handle from open exactly once or pass NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_destroy(p: *mut Manager) {
    unsafe { destroy(p) }
}

unsafe fn destroy<T>(p: *mut T) {
    call((), || {
        if !p.is_null() {
            if !p.is_aligned() {
                return Err(invalid("invalid host plugin handle"));
            }
            drop(unsafe { Box::from_raw(p) });
        }
        Ok(())
    })
}

/// # Safety
/// Supply a live handle and NUL-terminated strings for a trusted linked plugin.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_register_builtin(
    p: *const Manager,
    id: *const c_char,
    schema_json: *const c_char,
) -> i32 {
    call(-1, || {
        let manager = unsafe { handle(p)? };
        let schema = serde_json::from_str(unsafe { document(schema_json)? })
            .map_err(|_| SettingsError::InvalidSchema)?;
        manager.register_builtin(unsafe { text(id)? }, schema)?;
        Ok(0)
    })
}

/// # Safety
/// Supply a live handle for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_catalog(p: *const Manager) -> *mut c_char {
    call(null_mut(), || {
        let manager = unsafe { handle(p)? };
        reply(serde_json::to_vec(&manager.catalog()?))
    })
}

/// # Safety
/// Supply a live handle and NUL-terminated ID.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_entry(
    p: *const Manager,
    id: *const c_char,
) -> *mut c_char {
    call(null_mut(), || {
        let manager = unsafe { handle(p)? };
        let entry = manager.entry(unsafe { text(id)? })?;
        reply(serde_json::to_vec(&entry))
    })
}

/// # Safety
/// Supply a live handle and NUL-terminated ID.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_snapshot(
    p: *const Manager,
    id: *const c_char,
) -> *mut c_char {
    call(null_mut(), || {
        let manager = unsafe { handle(p)? };
        let snapshot = manager.snapshot(unsafe { text(id)? })?;
        reply(serde_json::to_vec(&snapshot))
    })
}

/// # Safety
/// Supply a live handle and NUL-terminated ID and values object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_save(
    p: *const Manager,
    id: *const c_char,
    revision: u64,
    values_json: *const c_char,
) -> *mut c_char {
    call(null_mut(), || {
        let manager = unsafe { handle(p)? };
        let values = serde_json::from_str(unsafe { document(values_json)? })
            .map_err(|_| SettingsError::InvalidValue)?;
        let entry = manager.save(unsafe { text(id)? }, revision, values)?;
        reply(serde_json::to_vec(&entry))
    })
}

/// # Safety
/// Supply a live handle and NUL-terminated ID.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_set_enabled(
    p: *const Manager,
    id: *const c_char,
    revision: u64,
    enabled: i32,
) -> *mut c_char {
    call(null_mut(), || {
        if !matches!(enabled, 0 | 1) {
            return Err(invalid("enabled must be 0 or 1"));
        }
        let manager = unsafe { handle(p)? };
        let entry = manager.set_enabled(unsafe { text(id)? }, revision, enabled == 1)?;
        reply(serde_json::to_vec(&entry))
    })
}

/// # Safety
/// Return an unmodified owned JSON reply exactly once or pass NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_free(reply: *mut c_char) {
    call((), || {
        if !reply.is_null() {
            drop(unsafe { CString::from_raw(reply) });
        }
        Ok(())
    })
}
