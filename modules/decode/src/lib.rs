//! FFmpeg decoder entry points. The caller supplies the matching frame metadata
//! and packet types from the SDK headers. A table lives for the entire process.
use std::ffi::{c_char, c_void};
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
    pub failure: unsafe extern "C" fn(*mut c_void) -> *const c_char,
    pub send: unsafe extern "C" fn(*mut c_void, *const u8, i32, *const M) -> i32,
    pub receive:
        unsafe extern "C" fn(*mut c_void, *mut u8, i32, *mut M, *const P, usize, u32) -> i32,
}
/// # Safety
/// The distribution trusts the pinned publisher for native code. M and P must
/// match M7FrameMeta and M7PyroPacket. Supply the app's monotonic clock and
/// call once before any use of the returned functions.
pub unsafe fn updated<M, P>(
    clock: unsafe extern "C" fn() -> u64,
) -> streaming_updates::Result<Option<Api<M, P>>> {
    let Some(selection) = streaming_updates::selected(&MODULE)? else {
        return Ok(None);
    };
    // SAFETY: the signed target and contract select this C ABI. Resolve the
    // entire table before publishing it, with no cross-library handle sharing.
    unsafe {
        let lib = libloading::Library::new(&selection.path)?;
        let init =
            lib.get::<unsafe extern "C" fn(unsafe extern "C" fn() -> u64)>(b"ml_decoder_init_v1")?;
        let api = Api {
            open: *lib.get(b"ml_decoder_open")?,
            close: *lib.get(b"ml_decoder_close")?,
            reset: *lib.get(b"ml_decoder_reset")?,
            counts: *lib.get(b"ml_decoder_surface_counts")?,
            failure: *lib.get(b"ml_decoder_last_failure")?,
            send: *lib.get(b"ml_decoder_send")?,
            receive: *lib.get(b"ml_decoder_receive")?,
        };
        init(clock);
        // Keep code mapped until process exit, including during shutdown.
        std::mem::forget(lib);
        Ok(Some(api))
    }
}
