//! Prove the player dispatches the same application registration as a standalone viewer.
#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};
use streaming_client::{Application, ApplicationPaths, DecoderPolicy, FixtureOptions, Result};
use streaming_plugins::{
    Slot,
    native::{Context, FrameMeta, Open, Table},
};

const BINDING: &str = r#"{"id":"core.video-filter.example","name":"Example","contract":"video-filter/1","version":"1.0.0"}"#;
const RENDERER: &str = r#"{"id":"core.video-render.example","name":"Example output","contract":"video-render/1","version":"1.0.0"}"#;
const FRAME_BYTES: usize = 1280 * 720 * 3 / 2;
static SUBMITTED: AtomicUsize = AtomicUsize::new(0);
static OPENS: AtomicUsize = AtomicUsize::new(0);
static FRAMES: AtomicUsize = AtomicUsize::new(0);
static CLOSES: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn open(_: *const Open) -> Context {
    OPENS.fetch_add(1, Relaxed);
    Box::into_raw(Box::new(0_usize)).cast()
}

unsafe extern "C" fn apply(ctx: Context, bytes: *mut u8, len: usize, _: *const FrameMeta) -> i32 {
    if len != FRAME_BYTES || bytes.is_null() {
        return -1;
    }
    // SAFETY: the filter ABI lends this frame and the exclusive state from open.
    unsafe {
        *ctx.cast::<usize>() += 1;
        *bytes = 128u8.wrapping_add(*ctx.cast::<usize>() as u8);
    }
    0
}

unsafe extern "C" fn submit(
    ctx: Context,
    bytes: *const u8,
    len: usize,
    _: *const FrameMeta,
    _: u64,
    _: u32,
) -> i32 {
    if len != FRAME_BYTES || bytes.is_null() {
        return -1;
    }
    // SAFETY: the renderer owns this counter and borrows the first luma sample.
    unsafe {
        let sequence = &mut *ctx.cast::<usize>();
        *sequence += 1;
        if usize::from(*bytes) != 128 + *sequence {
            return -1;
        }
    }
    0
}

unsafe extern "C" fn close_renderer(ctx: Context) {
    // SAFETY: the renderer owns a separate allocation from the filter.
    let submitted = unsafe { Box::from_raw(ctx.cast::<usize>()) };
    SUBMITTED.fetch_add(*submitted, Relaxed);
    CLOSES.fetch_add(1, Relaxed);
}

unsafe extern "C" fn close(ctx: Context) {
    // SAFETY: close takes back the box from this session's open exactly once.
    let frames = unsafe { Box::from_raw(ctx.cast::<usize>()) };
    FRAMES.fetch_add(*frames, Relaxed);
    CLOSES.fetch_add(1, Relaxed);
}

struct Static(Table);
// SAFETY: an immutable table of static strings and callbacks.
unsafe impl Sync for Static {}
unsafe extern "C" fn get() -> *const Table {
    static API: Static = Static(Table {
        version: 1,
        size: size_of::<Table>() as u32,
        contract: c"video-filter/1".as_ptr(),
        id: c"core.video-filter.example".as_ptr(),
        open: Some(open),
        filter: Some(apply),
        close: Some(close),
        // SAFETY: all remaining fields are flags or optional callbacks.
        ..unsafe { std::mem::zeroed() }
    });
    &API.0
}

unsafe extern "C" fn renderer() -> *const Table {
    static API: Static = Static(Table {
        version: 1,
        size: size_of::<Table>() as u32,
        contract: c"video-render/1".as_ptr(),
        id: c"core.video-render.example".as_ptr(),
        open: Some(open),
        submit: Some(submit),
        close: Some(close_renderer),
        // SAFETY: all remaining fields are flags or optional callbacks.
        ..unsafe { std::mem::zeroed() }
    });
    &API.0
}

#[test]
fn playback_uses_the_registered_filter() -> Result<()> {
    // SDL needs a private environment and application registration is process-wide.
    const WORKER: &str = "SDK_LINKED_FILTER_WORKER";
    let Ok(output) = std::env::var(WORKER) else {
        // Built-in DXGI needs a real desktop. The linked renderer accepts a dummy window.
        for output in ["linked", "sdl"] {
            if cfg!(windows) && output == "sdl" {
                continue;
            }
            let status = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "playback_uses_the_registered_filter",
                    "--nocapture",
                ])
                .env(WORKER, output)
                .env("SDL_VIDEODRIVER", "dummy")
                .env_remove("STREAMING_MODULES")
                .env_remove("STREAMING_MODULAR_CLIENT")
                .status()?;
            assert!(status.success(), "{output} renderer");
        }
        return Ok(());
    };
    let linked = output == "linked";

    let data = tempfile::tempdir()?;
    let bundle = tempfile::tempdir()?;
    let paths = ApplicationPaths {
        private_data: Some(data.path().to_owned()),
        bundled_plugins: Some(bundle.path().to_owned()),
    };
    let app = Application::new("Example", "org.example.player");
    assert!(
        app.initialize_with_plugins(paths.clone(), |_| Err("not ready".into()))
            .is_err()
    );
    let mut player = app.initialize_with_plugins(paths, |manager| {
        // SAFETY: the process owns the static, matching table above.
        unsafe {
            manager.register_media(BINDING, get)?;
            if linked {
                manager.register_media(RENDERER, renderer)?;
            }
        }
        Ok(())
    })?;
    assert_eq!(player.plugins().selected(Slot::VideoFilter)?, 1);
    assert_eq!(OPENS.load(Relaxed), 0);
    player.play_fixture_bytes(
        include_bytes!("../assets/sweep-720p.h264au"),
        FixtureOptions {
            managed_plugins: true,
            decoder: Some(DecoderPolicy::Software),
            ..Default::default()
        },
        &Arc::new(AtomicBool::new(false)),
    )?;
    let providers = 1 + usize::from(linked);
    assert_eq!(OPENS.load(Relaxed), providers);
    assert_eq!(FRAMES.load(Relaxed), 60);
    assert_eq!(SUBMITTED.load(Relaxed), if linked { 60 } else { 0 });
    assert_eq!(CLOSES.load(Relaxed), providers);
    Ok(())
}
