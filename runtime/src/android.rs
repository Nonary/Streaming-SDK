//! Android lifecycle glue for a client started by SDLActivity.
use crate::{Application, ApplicationPaths, Client, Result};
use std::{
    ffi::{CStr, OsStr, c_char, c_void},
    os::unix::ffi::OsStrExt,
    path::PathBuf,
};

unsafe extern "C" {
    fn SDL_GetAndroidJNIEnv() -> *mut c_void;
    fn SDL_GetAndroidInternalStoragePath() -> *const c_char;
}

/// Whether SDL loaded from a Java application. Native CLI programs can run
/// offline checks without access to Android's activity and device APIs.
pub(crate) fn has_jvm() -> bool {
    // SAFETY: SDL returns NULL without a Java VM. The thread-local JNI
    // pointer is only tested for presence and never stored or dereferenced.
    unsafe { !SDL_GetAndroidJNIEnv().is_null() }
}

impl Application<&str> {
    /// Initialize from an SDLActivity's SDL_main on Android. Use the activity's
    /// private files directory for pairing and plugin data. An optional
    /// trusted package directory must contain the app's own native bindings.
    pub fn initialize_android(self, bundled_plugins: Option<PathBuf>) -> Result<Client> {
        if !has_jvm() {
            return Err("Android playback needs an SDLActivity".into());
        }
        // SAFETY: SDL owns the returned NUL-terminated path; copy it while
        // the calling activity is alive. An error is indicated by NULL.
        let path = unsafe { SDL_GetAndroidInternalStoragePath() };
        if path.is_null() {
            return Err("Android private files directory unavailable".into());
        }
        let bytes = unsafe { CStr::from_ptr(path) }.to_bytes();
        self.initialize_with_paths(ApplicationPaths {
            private_data: Some(PathBuf::from(OsStr::from_bytes(bytes))),
            bundled_plugins,
        })
    }
}
