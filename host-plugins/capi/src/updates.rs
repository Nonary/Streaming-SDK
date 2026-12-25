//! C handles for the SDK local update queue and verified bundle selection.
use super::{Failure, Manager, call, destroy, failed, handle, invalid, reply, text};
use manager::{
    queue::{Action, Inventory, Mode, PackageUpdates},
    sdk::state::StateError,
    updates::Package,
};
use std::{ffi::c_char, path::Path, ptr::null_mut};

impl From<StateError> for Failure {
    fn from(error: StateError) -> Self {
        let code = match error {
            StateError::Conflict => c"conflict",
            StateError::InvalidValue => c"invalid_value",
            StateError::InvalidKey => c"invalid_argument",
            StateError::LimitExceeded => c"limit_exceeded",
            StateError::Unavailable => c"unavailable",
        };
        Self(code, error.to_string())
    }
}

impl From<manager::Error> for Failure {
    fn from(error: manager::Error) -> Self {
        match error.downcast_ref::<StateError>() {
            Some(state) => Self::from(*state),
            None => failed(error),
        }
    }
}

/// # Safety
/// Provide a live manager and a NUL-terminated path to a trusted host inventory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_updates_open(
    p: *const Manager,
    config: *const c_char,
) -> *mut PackageUpdates {
    call(null_mut(), || {
        let manager = unsafe { handle(p)? };
        let inventory = Inventory::from_config(Path::new(unsafe { text(config)? }))?;
        Ok(Box::into_raw(Box::new(manager.updates(inventory)?)))
    })
}

/// # Safety
/// Supply a live queue for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_updates_status(
    p: *const PackageUpdates,
) -> *mut c_char {
    call(null_mut(), || {
        let queue = unsafe { handle(p)? };
        reply(serde_json::to_vec(&queue.status()?))
    })
}

/// # Safety
/// Supply a live queue, NUL-terminated action and a NUL-terminated ID or NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_updates_request(
    p: *const PackageUpdates,
    action: *const c_char,
    id: *const c_char,
) -> *mut c_char {
    call(null_mut(), || {
        let queue = unsafe { handle(p)? };
        let action = match unsafe { text(action)? } {
            "check" => Action::Check,
            "download" => Action::Download,
            "install" => Action::Install,
            _ => return Err(invalid("unknown update action")),
        };
        let id = if id.is_null() {
            None
        } else {
            Some(unsafe { text(id)? })
        };
        reply(serde_json::to_vec(&queue.request(action, id)?))
    })
}

/// # Safety
/// Supply a live queue and a NUL-terminated policy mode.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_updates_set_mode(
    p: *const PackageUpdates,
    revision: u64,
    mode: *const c_char,
) -> *mut c_char {
    call(null_mut(), || {
        let queue = unsafe { handle(p)? };
        let mode = match unsafe { text(mode)? } {
            "off" => Mode::Off,
            "check" => Mode::Check,
            "download" => Mode::Download,
            "install" => Mode::Install,
            _ => return Err(invalid("unknown update mode")),
        };
        reply(serde_json::to_vec(&queue.save(revision, mode)?))
    })
}

/// # Safety
/// Supply a live queue for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_updates_tick(
    p: *const PackageUpdates,
) -> *mut c_char {
    call(null_mut(), || {
        let queue = unsafe { handle(p)? };
        queue.tick();
        reply(serde_json::to_vec(&queue.status()?))
    })
}

/// # Safety
/// Transfer an idle queue exactly once or pass NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_updates_destroy(p: *mut PackageUpdates) {
    unsafe { destroy(p) }
}

/// # Safety
/// Supply NUL-terminated strings from trusted deployment configuration.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_installed_bundle(
    id: *const c_char,
    config: *const c_char,
) -> *mut c_char {
    call(null_mut(), || {
        let package =
            Package::bundle_named(unsafe { text(id)? }, Path::new(unsafe { text(config)? }))?;
        reply(serde_json::to_vec(&package.installed_bundle()?))
    })
}
