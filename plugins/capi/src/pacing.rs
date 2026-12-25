//! The context-free open in M7PacingV1 requires a separate stack owner.
use super::{Manager, Result, call, check, manager};
use manager::pacing::PacingPlugin;
use std::{
    ffi::c_void,
    ptr::{null, null_mut},
    thread::{self, ThreadId},
};

pub struct PluginPacing {
    owner: ThreadId,
    stack: PacingPlugin,
}

unsafe fn on_owner(p: *const PluginPacing) -> Result<()> {
    check(p, "invalid pacing stack")?;
    if unsafe { (*p).owner } != thread::current().id() {
        return Err("pacing stack used outside its owner thread".into());
    }
    Ok(())
}

/// # Safety
/// Pass a live manager backed only by trusted, ABI-compatible native packages.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_pacing_load(p: *mut Manager) -> *mut PluginPacing {
    call(null_mut(), || {
        let stack = unsafe { manager(p)?.pacing()? };
        Ok(Box::into_raw(Box::new(PluginPacing {
            owner: thread::current().id(),
            stack,
        })))
    })
}

/// # Safety
/// Borrow a live stack on its owner thread. Do not retain its table past free.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_pacing_table(p: *const PluginPacing) -> *const c_void {
    call(null(), || {
        unsafe { on_owner(p)? };
        Ok(unsafe { (*p).stack.table() })
    })
}

/// # Safety
/// On the owner thread return a live stack once after joining the HUD worker
/// and closing the policy, or pass NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_pacing_free(p: *mut PluginPacing) {
    call((), || {
        if !p.is_null() {
            unsafe { on_owner(p)? };
            drop(unsafe { Box::from_raw(p) });
        }
        Ok(())
    })
}
