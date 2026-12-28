//! FFmpeg decoder entry points. The caller supplies the matching frame metadata
//! and packet types from the SDK headers. A table lives for the entire process.
use libloading::Library;
use std::{
    ffi::{c_char, c_void},
    path::PathBuf,
    sync::OnceLock,
};
use streaming_updates::{Module, TARGET};
pub const MODULE: Module = Module {
    id: "client.decode",
    contract: "ml-ffmpeg/1",
    target: TARGET,
    bundled: env!("CARGO_PKG_VERSION"),
    limit: 32 << 20,
    validate: streaming_updates::library_format,
};

#[derive(Clone, Copy)]
pub struct Api<M, P> {
    pub open: unsafe extern "C" fn(*const c_char, i32, i32, u32, u32) -> *mut c_void,
    pub close: unsafe extern "C" fn(*mut c_void),
    pub reset: unsafe extern "C" fn(*mut c_void),
    pub counts: unsafe extern "C" fn(*const c_void, *mut u64, *mut u64),
    /// Matrix and range of the last picture. None in an older module.
    pub colour: Option<Colour>,
    pub failure: unsafe extern "C" fn(*mut c_void) -> *const c_char,
    pub send: unsafe extern "C" fn(*mut c_void, *const u8, i32, *const M) -> i32,
    pub receive:
        unsafe extern "C" fn(*mut c_void, *mut u8, i32, *mut M, *const P, usize, u32) -> i32,
}

pub type Colour = unsafe extern "C" fn(*const c_void, *mut i32, *mut i32);
type Clock = unsafe extern "C" fn() -> u64;
struct Active {
    path: PathBuf,
    clock: Clock,
    library: Library,
}

unsafe fn resolve<M, P>(lib: &Library) -> streaming_updates::Result<Api<M, P>> {
    // SAFETY: the signed target and contract select this C ABI.
    unsafe {
        Ok(Api {
            open: *lib.get(b"ml_decoder_open")?,
            close: *lib.get(b"ml_decoder_close")?,
            reset: *lib.get(b"ml_decoder_reset")?,
            counts: *lib.get(b"ml_decoder_surface_counts")?,
            colour: lib.get(b"ml_decoder_colour").ok().map(|f| *f),
            failure: *lib.get(b"ml_decoder_last_failure")?,
            send: *lib.get(b"ml_decoder_send")?,
            receive: *lib.get(b"ml_decoder_receive")?,
        })
    }
}

/// # Safety
/// The distribution trusts the pinned publisher for native code. M and P must
/// match M7FrameMeta and M7PyroPacket. All consumers must supply the same
/// process-lifetime monotonic clock. Restart to change a running selection.
pub unsafe fn updated<M, P>(
    clock: unsafe extern "C" fn() -> u64,
) -> streaming_updates::Result<Option<Api<M, P>>> {
    // The integrated player and standalone consumers can both select this
    // module. ml_decoder_init_v1 writes a non-atomic, library-global clock.
    static ACTIVE: OnceLock<Active> = OnceLock::new();
    let Some(selection) = streaming_updates::selected(&MODULE)? else {
        return Ok(None);
    };
    // SAFETY: verify all exports before initialization. The static owns the
    // winning library until process exit. Always return that library's table.
    unsafe {
        let active = if let Some(active) = ACTIVE.get() {
            active
        } else {
            let library = Library::new(&selection.path)?;
            let init = *library.get::<unsafe extern "C" fn(Clock)>(b"ml_decoder_init_v1")?;
            resolve::<M, P>(&library)?;
            ACTIVE.get_or_init(|| {
                init(clock);
                Active {
                    path: selection.path.clone(),
                    clock,
                    library,
                }
            })
        };
        if selection.path != active.path || !std::ptr::fn_addr_eq(clock, active.clock) {
            return Err("decoder selection or process clock changed, restart required".into());
        }
        Ok(Some(resolve(&active.library)?))
    }
}
