//! A linked implementation is selectable without putting a library on disk.
use std::{
    env::consts::DLL_EXTENSION,
    fs, ptr,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};
use streaming_plugins::{
    Manager, Paths, Result, Slot,
    native::{Context, DeviceOpen, FrameMeta, Open, OwnerOpen, Table},
};

const BINDING: &str = r#"{"id":"core.video-filter.owner","name":"Owner","contract":"video-filter/1","version":"1.0.0"}"#;

fn manager(data: &tempfile::TempDir, bundle: &tempfile::TempDir) -> Result<Manager> {
    Manager::new(
        "org.example.owner",
        "1.0.0",
        Paths {
            private_data: Some(data.path().into()),
            bundled_plugins: Some(bundle.path().into()),
        },
    )
}

#[derive(Default)]
struct Stream {
    frames: u8,
    closes: u8,
}

unsafe extern "C" fn open(args: *const Open) -> Context {
    // SAFETY: inspect the borrowed request before reading the owner tail.
    unsafe {
        if (*args).size < size_of::<OwnerOpen>() as u32 {
            return ptr::null_mut();
        }
        (*args.cast::<OwnerOpen>()).owner
    }
}

unsafe extern "C" fn close(ctx: Context) {
    // SAFETY: the stream outlives its session on the same thread.
    unsafe { (*ctx.cast::<Stream>()).closes += 1 }
}

unsafe extern "C" fn filter(ctx: Context, _: *mut u8, _: usize, _: *const FrameMeta) -> i32 {
    // SAFETY: the stream outlives its session on the same thread.
    unsafe { (*ctx.cast::<Stream>()).frames += 1 }
    0
}

struct Static(Table);
// SAFETY: all pointers in this immutable table are static strings or code.
unsafe impl Sync for Static {}

static ENTRY_CALLS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn entry() -> *const Table {
    static API: Static = Static(Table {
        version: 1,
        size: size_of::<Table>() as u32,
        id: c"core.video-filter.owner".as_ptr(),
        contract: c"video-filter/1".as_ptr(),
        open: Some(open),
        close: Some(close),
        filter: Some(filter),
        // SAFETY: remaining fields are flags or optional callbacks.
        ..unsafe { std::mem::zeroed() }
    });
    ENTRY_CALLS.fetch_add(1, Relaxed);
    &API.0
}

#[test]
fn linked_streams_retain_distinct_contexts_after_manager_drop() -> Result<()> {
    let data = tempfile::tempdir()?;
    let bundle = tempfile::tempdir()?;
    let mut manager = manager(&data, &bundle)?;
    let prior = manager.clone();
    // SAFETY: entry returns the immutable test API.
    unsafe { manager.register_media(BINDING, entry)? };
    assert_eq!(prior.selected(Slot::VideoFilter)?, 0);
    assert_eq!(manager.selected(Slot::VideoFilter)?, 1);
    assert_eq!(manager.state()?["providers"][0]["packaged"], false);
    assert_eq!(ENTRY_CALLS.load(Relaxed), 0);
    let args = DeviceOpen {
        base: Open {
            width: 2,
            height: 2,
            format: 1,
            ..Open::default()
        },
        ..DeviceOpen::default()
    };
    let (mut a, mut b) = (Stream::default(), Stream::default());
    // SAFETY: the test streams stay in place until both sessions are gone.
    unsafe {
        assert_eq!(manager.check_media()?[0].id, "core.video-filter.owner");
        assert_eq!(ENTRY_CALLS.load(Relaxed), 1);
        assert!(manager.open(Slot::VideoFilter, args).is_err());
        let mut first = manager.open_for(Slot::VideoFilter, args, ptr::from_mut(&mut a).cast())?;
        let mut second = manager.open_for(Slot::VideoFilter, args, ptr::from_mut(&mut b).cast())?;
        drop(manager);
        first.filter(&mut [0; 6], &FrameMeta::default())?;
        drop(first);
        second.filter(&mut [0; 6], &FrameMeta::default())?;
        second.filter(&mut [0; 6], &FrameMeta::default())?;
    }
    assert_eq!((a.frames, a.closes), (1, 1));
    assert_eq!((b.frames, b.closes), (2, 1));
    Ok(())
}

#[test]
fn registration_rejects_ambiguous_or_unsupported_defaults_and_checks_abi_on_load() -> Result<()> {
    let data = tempfile::tempdir()?;
    let bundle = tempfile::tempdir()?;
    let mut manager = manager(&data, &bundle)?;
    unsafe extern "C" fn unavailable() -> *const Table {
        ptr::null()
    }
    // SAFETY: a null result reports no available implementation.
    let register = |m: &mut Manager, json: &str| unsafe { m.register_media(json, unavailable) };
    for binding in [
        BINDING.replace("video-filter", "host-provider"),
        BINDING.replace("video-filter", "session-provider"),
        BINDING.replace("video-filter", "video-pacing"),
        BINDING.replace("video-filter", "client-protocol"),
        BINDING.replace("video-filter/1", "video-filter/2"),
        BINDING.replace("1.0.0", "unknown"),
        BINDING.replace("core.video-filter", "core.audio-output"),
        BINDING.replace('{', r#"{"library":"core.video-filter.shared","#),
        BINDING.replace('{', r#"{"supports":{"core.video-filter.other":"^1"},"#),
        format!("{BINDING}{}", " ".repeat(65536)),
    ] {
        assert!(register(&mut manager, &binding).is_err());
    }
    assert_eq!(manager.selected(Slot::VideoFilter)?, 0);
    let binding = bundle.path().join("video-filter.json");
    fs::write(&binding, BINDING)?;
    fs::write(
        bundle
            .path()
            .join(format!("core.video-filter.owner.{DLL_EXTENSION}")),
        [],
    )?;
    assert!(register(&mut manager, BINDING).is_err());
    fs::remove_file(&binding)?;
    register(&mut manager, BINDING)?;
    assert!(register(&mut manager, &BINDING.replace("owner", "second")).is_err());
    assert_eq!(manager.selected(Slot::VideoFilter)?, 1);
    // SAFETY: unavailable returns no table, which preflight must reject.
    assert!(unsafe { manager.check_media() }.is_err());
    fs::write(binding, BINDING)?;
    assert!(manager.selected(Slot::VideoFilter).is_err());
    Ok(())
}
