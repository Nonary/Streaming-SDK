//! Linked pacing uses package metadata and deferred ABI checks.
#![cfg(target_pointer_width = "64")]
use std::{
    ffi::c_void,
    ptr,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};
use streaming_plugins::{Manager, Paths, Result, Slot};

static CALLS: AtomicUsize = AtomicUsize::new(0);
unsafe extern "C" fn unavailable() -> *const c_void {
    CALLS.fetch_add(1, Relaxed);
    ptr::null()
}

#[test]
fn registration_validates_pacing_metadata_and_defers_the_getter_until_load() -> Result<()> {
    const BINDING: &str = r#"{"id":"core.vrr.viewer","name":"Viewer","contract":"video-pacing/1"}"#;
    let data = tempfile::tempdir()?;
    let package = tempfile::tempdir()?;
    let mut manager = Manager::new(
        "org.example.presenter",
        "1.0.0",
        Paths {
            private_data: Some(data.path().into()),
            bundled_plugins: Some(package.path().into()),
        },
    )?;
    // SAFETY: a null return reports an unavailable implementation.
    let register =
        |m: &mut Manager, binding: &str| unsafe { m.register_pacing(binding, unavailable, None) };
    for invalid in [
        BINDING.replace("video-pacing/1", "video-pacing/2"),
        BINDING
            .replace("video-pacing", "video-filter")
            .replace("core.vrr", "core.video-filter"),
        BINDING.replace("core.vrr.viewer", "core.video-filter.viewer"),
        BINDING.replace('{', r#"{"library":"core.vrr.other","#),
        BINDING.replace('{', r#"{"supports":{"core.vrr.other":"^1"},"#),
        format!("{BINDING}{}", " ".repeat(4096)),
    ] {
        assert!(register(&mut manager, &invalid).is_err());
    }
    assert_eq!(manager.selected(Slot::Pacing)?, 0);
    register(&mut manager, BINDING)?;
    assert_eq!(manager.selected(Slot::Pacing)?, 1);
    assert_eq!(manager.state()?["providers"][0]["id"], "core.vrr.viewer");
    assert_eq!(CALLS.load(Relaxed), 0);
    // SAFETY: this isolated package is empty, and the registered getter
    // returns no table. Each failed load must release the process lease.
    for count in 1..=2 {
        assert!(unsafe { manager.pacing() }.is_err());
        assert_eq!(CALLS.load(Relaxed), count);
    }
    Ok(())
}
