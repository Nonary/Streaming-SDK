//! C access to streaming-plugins. See client/include/plugin_manager.h.
#![deny(unsafe_op_in_unsafe_fn)]
mod pacing;

use manager::native::extra::{FeedbackFn, LocalFeedback};
use manager::{
    FaceMap, Manager, Paths, Result, Slot,
    native::{DeviceOpen, FrameMeta, MediaEntry, Open, Session, Table},
    stream_supports_face_maps,
};
use std::{
    cell::RefCell,
    ffi::{CStr, CString, c_char, c_void},
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    ptr::{null, null_mut},
    slice,
    thread::{self, ThreadId},
};

thread_local! {
    static LAST_ERROR: RefCell<(CString, CString)> = RefCell::default();
}

// Preserve the borrowed description across successful calls, including cleanup.
fn call<T>(failure: T, run: impl FnOnce() -> Result<T>) -> T {
    let (message, code) = match catch_unwind(AssertUnwindSafe(|| {
        run().map_err(|e| {
            let code = e
                .downcast_ref::<manager::Problem>()
                .map_or("failed", |p| p.code());
            (e.to_string(), code)
        })
    })) {
        Ok(Ok(value)) => return value,
        Ok(Err(error)) => error,
        Err(_) => ("plugin manager panicked".into(), "failed"),
    };
    let _ = LAST_ERROR.try_with(|error| {
        *error.borrow_mut() = (
            CString::new(message).unwrap_or_else(|_| c"plugin manager error".into()),
            CString::new(code).unwrap_or_else(|_| c"failed".into()),
        );
    });
    failure
}

#[unsafe(no_mangle)]
pub extern "C" fn m7_plugins_error() -> *const c_char {
    LAST_ERROR
        .try_with(|e| e.borrow().0.as_ptr())
        .unwrap_or(c"".as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn m7_plugins_error_code() -> *const c_char {
    LAST_ERROR
        .try_with(|e| e.borrow().1.as_ptr())
        .unwrap_or(c"".as_ptr())
}

fn check<T>(p: *const T, name: &'static str) -> Result<()> {
    if p.is_null() || !p.is_aligned() {
        return Err(name.into());
    }
    Ok(())
}

// Non-null inputs must be readable through their terminating NUL for the call.
unsafe fn text<'a>(p: *const c_char) -> Result<&'a str> {
    check(p, "missing string")?;
    Ok(unsafe { CStr::from_ptr(p) }.to_str()?)
}

unsafe fn argument<'a>(p: *const c_char) -> Result<&'a str> {
    let value = unsafe { text(p)? };
    if value.len() > 16 * 1024 {
        return Err("plugin argument too long".into());
    }
    Ok(value)
}

unsafe fn path(p: *const c_char) -> Result<Option<PathBuf>> {
    if p.is_null() {
        Ok(None)
    } else {
        Ok(Some(unsafe { text(p)? }.into()))
    }
}

unsafe fn contract(p: *const c_char) -> Result<Slot> {
    Slot::from_contract(unsafe { text(p)? }).ok_or_else(|| "unknown plugin contract".into())
}

unsafe fn manager<'a>(p: *const Manager) -> Result<&'a Manager> {
    check(p, "invalid plugin manager")?;
    Ok(unsafe { &*p })
}

/// # Safety
/// Supply NUL-terminated strings, or NULL for a default path. Only use trusted
/// application packages for executable providers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_create(
    id: *const c_char,
    version: *const c_char,
    private_data: *const c_char,
    bundled_plugins: *const c_char,
) -> *mut Manager {
    call(null_mut(), || {
        let paths = Paths {
            private_data: unsafe { path(private_data)? },
            bundled_plugins: unsafe { path(bundled_plugins)? },
        };
        let manager = Manager::new(unsafe { text(id)? }, unsafe { text(version)? }, paths)?;
        Ok(Box::into_raw(Box::new(manager)))
    })
}

/// # Safety
/// Pass an exclusively borrowed, idle manager, NUL-terminated binding and a
/// static getter satisfying `Manager::register_media` for all future sessions.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_register_media(
    p: *mut Manager,
    binding_json: *const c_char,
    get: Option<MediaEntry>,
) -> i32 {
    call(-1, || {
        check(p, "invalid plugin manager")?;
        let binding = unsafe { text(binding_json)? };
        let entry = get.ok_or("missing linked media entry")?;
        unsafe { (&mut *p).register_media(binding, entry)? };
        Ok(0)
    })
}

/// # Safety
/// As for `m7_plugins_register_media`, with a matching advertised feedback
/// callback valid through the lifetime of every session.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_register_media_with_feedback(
    p: *mut Manager,
    binding_json: *const c_char,
    get: Option<MediaEntry>,
    feedback: Option<FeedbackFn>,
) -> i32 {
    call(-1, || {
        check(p, "invalid plugin manager")?;
        let binding = unsafe { text(binding_json)? };
        let entry = get.ok_or("missing linked media entry")?;
        let feedback = feedback.ok_or("missing local feedback callback")?;
        unsafe { (&mut *p).register_media_with_feedback(binding, entry, feedback)? };
        Ok(0)
    })
}

/// # Safety
/// Transfer an idle manager returned by create exactly once, or pass NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_destroy(p: *mut Manager) {
    call((), || {
        if !p.is_null() {
            check(p, "invalid plugin manager")?;
            drop(unsafe { Box::from_raw(p) });
        }
        Ok(())
    })
}

/// # Safety
/// Supply a live manager and argc pointers to NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_request(
    p: *mut Manager,
    argc: u32,
    argv: *const *const c_char,
) -> *mut c_char {
    call(null_mut(), || {
        let m = unsafe { manager(p)? };
        // The longest command is save-settings with three arguments.
        if !(1..=4).contains(&argc) {
            return Err("invalid plugin command length".into());
        }
        check(argv, "invalid plugin arguments")?;
        let mut args = [""; 4];
        let args = &mut args[..argc as usize];
        for (out, &arg) in args
            .iter_mut()
            .zip(unsafe { slice::from_raw_parts(argv, argc as usize) })
        {
            *out = unsafe { argument(arg)? };
        }
        Ok(CString::new(m.request(args)?)?.into_raw())
    })
}

/// # Safety
/// Supply a live manager and NUL-terminated strings. List accepts a NULL ID.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_module(
    p: *mut Manager,
    action: *const c_char,
    id: *const c_char,
) -> *mut c_char {
    call(null_mut(), || {
        let m = unsafe { manager(p)? };
        let action = unsafe { argument(action)? };
        let id = if id.is_null() {
            ""
        } else {
            unsafe { argument(id)? }
        };
        Ok(CString::new(m.module(action, id)?.to_string())?.into_raw())
    })
}

/// # Safety
/// Supply a live manager and only trusted application packages. Preflight
/// executes native provider entry points without opening devices.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_check_media(p: *mut Manager) -> *mut c_char {
    call(null_mut(), || {
        let checked = unsafe { manager(p)?.check_media()? };
        Ok(CString::new(serde_json::to_vec(&checked)?)?.into_raw())
    })
}

/// # Safety
/// Return an unmodified response from request, module or check_media exactly once, or pass NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_free(json: *mut c_char) {
    call((), || {
        if !json.is_null() {
            drop(unsafe { CString::from_raw(json) });
        }
        Ok(())
    })
}

/// An immutable snapshot. Applying it performs no I/O or provider callbacks.
pub struct PluginFaceMap(Option<FaceMap>);

/// # Safety
/// Supply a live manager. The caller owns the returned snapshot.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_face_map(p: *mut Manager) -> *mut PluginFaceMap {
    call(null_mut(), || {
        let m = unsafe { manager(p)? };
        let (operations, _) = m.managed(stream_supports_face_maps())?;
        let map = PluginFaceMap(operations.pad.map(|(_, map)| map));
        Ok(Box::into_raw(Box::new(map)))
    })
}

/// # Safety
/// A non-null snapshot must stay alive for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_buttons(p: *const PluginFaceMap, buttons: u32) -> u32 {
    call(buttons, || {
        check(p, "invalid plugin face map")?;
        Ok(unsafe { (*p).0 }.map_or(buttons, |map| map.apply(buttons)))
    })
}

/// # Safety
/// Transfer an idle snapshot exactly once, or pass NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_face_map_free(p: *mut PluginFaceMap) {
    call((), || {
        if !p.is_null() {
            check(p, "invalid plugin face map")?;
            drop(unsafe { Box::from_raw(p) });
        }
        Ok(())
    })
}

/// # Safety
/// Supply a live manager and a NUL-terminated contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_selected(p: *mut Manager, name: *const c_char) -> i32 {
    call(-1, || {
        let m = unsafe { manager(p)? };
        Ok(m.selected(unsafe { contract(name)? })?.try_into()?)
    })
}

// The caller supplies at least the size prefix and all bytes it advertises.
// Never form a reference to a full object until its ABI prefix has been checked.
unsafe fn open_args(slot: Slot, info: *const Open) -> Result<DeviceOpen> {
    check(info, "invalid plugin open arguments")?;
    let size = unsafe { info.cast::<u32>().read() } as usize;
    let device = matches!(
        slot,
        Slot::VideoDraw | Slot::VideoSource | Slot::VideoRepair
    );
    let required = if device {
        size_of::<DeviceOpen>()
    } else {
        size_of::<Open>()
    };
    if size < required {
        return Err("plugin open structure is too small for this contract".into());
    }
    let mut args = if device {
        unsafe { info.cast::<DeviceOpen>().read() }
    } else {
        DeviceOpen {
            base: unsafe { info.read() },
            ..DeviceOpen::default()
        }
    };
    args.base.size = required as u32;
    args.base.settings = null();
    Ok(args)
}

/// Opaque to the caller. Each session owns the libraries that back its tables.
pub struct PluginSession {
    owner: ThreadId,
    inner: RefCell<Session>,
}

unsafe fn session<'a>(p: *const PluginSession) -> Result<&'a RefCell<Session>> {
    check(p, "invalid plugin session")?;
    if unsafe { (*p).owner } != thread::current().id() {
        return Err("plugin session used outside its owner thread".into());
    }
    Ok(unsafe { &(*p).inner })
}

/// # Safety
/// Supply a live manager, a NUL-terminated contract and an initialized ABI
/// structure of the advertised size. The device and window must outlive close.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_open(
    p: *mut Manager,
    name: *const c_char,
    info: *const Open,
) -> *mut PluginSession {
    unsafe { m7_plugins_open_for(p, name, info, null_mut()) }
}

/// # Safety
/// Follow `m7_plugins_open`. A non-null application pointer must satisfy the
/// linked provider's borrowing contract for the entire session.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_open_for(
    p: *mut Manager,
    name: *const c_char,
    info: *const Open,
    owner: *mut c_void,
) -> *mut PluginSession {
    call(null_mut(), || {
        let m = unsafe { manager(p)? };
        let slot = unsafe { contract(name)? };
        let args = unsafe { open_args(slot, info)? };
        let inner = unsafe { m.open_for(slot, args, owner)? };
        Ok(Box::into_raw(Box::new(PluginSession {
            owner: thread::current().id(),
            inner: RefCell::new(inner),
        })))
    })
}

/// # Safety
/// Transfer an idle session once on its owner thread, or pass NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_close(p: *mut PluginSession) {
    call((), || {
        if !p.is_null() {
            // Do not drop provider state in the middle of a callback.
            drop(unsafe { session(p)? }.try_borrow_mut()?);
            drop(unsafe { Box::from_raw(p) });
        }
        Ok(())
    })
}

/// # Safety
/// Supply a live session on its owner thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_reset(p: *mut PluginSession) {
    call((), || {
        unsafe { session(p)? }.try_borrow_mut()?.reset();
        Ok(())
    })
}

/// # Safety
/// Supply a live owner-thread session, an exclusive writable array of length
/// bytes, and a separate initialized frame metadata structure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_filter(
    p: *mut PluginSession,
    bytes: *mut u8,
    length: usize,
    meta: *const FrameMeta,
) -> i32 {
    call(-1, || {
        let mut filters = unsafe { session(p)? }.try_borrow_mut()?;
        check(meta, "invalid frame metadata")?;
        if bytes.is_null() || length == 0 || length > isize::MAX as usize {
            return Err("invalid frame buffer".into());
        }
        filters.validate_frame_len(length)?;
        let frame = unsafe { slice::from_raw_parts_mut(bytes, length) };
        filters.filter(frame, unsafe { &*meta })?;
        Ok(0)
    })
}

/// # Safety
/// Supply a live session on its owner thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_count(p: *const PluginSession) -> u32 {
    call(0, || {
        Ok(unsafe { session(p)? }.try_borrow()?.len().try_into()?)
    })
}

/// # Safety
/// Supply a live owner-thread session and writable context output. Borrow the
/// returned table and context only while the provider is active.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_get(
    p: *const PluginSession,
    index: u32,
    context: *mut *mut c_void,
) -> *const Table {
    call(null(), || {
        check(context, "invalid plugin context output")?;
        unsafe { context.write(null_mut()) };
        let providers = unsafe { session(p)? }.try_borrow()?;
        if let Some((table, ctx)) = providers.get(index as usize) {
            unsafe { context.write(ctx) };
            Ok(table)
        } else {
            Ok(null())
        }
    })
}

/// # Safety
/// Supply a live owner-thread session and separate, writable pulse storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_poll_local_feedback(
    p: *mut PluginSession,
    index: u32,
    now_us: u64,
    out: *mut LocalFeedback,
) -> i32 {
    call(-1, || {
        check(out, "invalid feedback output")?;
        unsafe { out.write(LocalFeedback::default()) };
        let mut providers = unsafe { session(p)? }.try_borrow_mut()?;
        let Some(pulse) = providers.poll_local_feedback(index as usize, now_us)? else {
            return Ok(0);
        };
        unsafe { out.write(pulse) };
        Ok(1)
    })
}

/// # Safety
/// Supply a live owner-thread session and a NUL-terminated claim.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_claim(
    p: *const PluginSession,
    claim: *const c_char,
    position: u32,
) -> i32 {
    call(-1, || {
        let providers = unsafe { session(p)? }.try_borrow()?;
        let claim = unsafe { text(claim)? };
        match providers.claim(claim, position as usize) {
            Some(index) => Ok(index.try_into()?),
            None => Ok(-1),
        }
    })
}

/// # Safety
/// Supply a live session on its owner thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m7_plugins_disable(p: *mut PluginSession, index: u32) -> i32 {
    call(-1, || {
        let mut providers = unsafe { session(p)? }.try_borrow_mut()?;
        Ok(i32::from(providers.disable(index as usize)?))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicPtr, Ordering};

    fn error() -> String {
        unsafe { CStr::from_ptr(m7_plugins_error()) }
            .to_str()
            .unwrap()
            .to_owned()
    }

    fn video() -> Open {
        Open {
            size: size_of::<Open>() as u32,
            width: 2,
            height: 2,
            fps: 60,
            format: 1,
            ..Open::default()
        }
    }

    #[test]
    fn failures_are_thread_local_and_cleanup_preserves_the_description() {
        assert_eq!(call(-1, || panic!("unexpected internal failure")), -1);
        let previous = m7_plugins_error();
        assert_eq!(error(), "plugin manager panicked");
        thread::spawn(|| unsafe {
            assert!(error().is_empty());
            assert_eq!(m7_plugins_count(null()), 0);
            assert!(error().contains("invalid plugin session"));
        })
        .join()
        .unwrap();
        unsafe {
            m7_plugins_close(null_mut());
            m7_plugins_face_map_free(null_mut());
            m7_plugins_free(null_mut());
            m7_plugins_destroy(null_mut());
        }
        assert_eq!(m7_plugins_error(), previous);
        assert_eq!(error(), "plugin manager panicked");
    }

    #[test]
    fn rejects_bad_arguments_before_dispatch() {
        let version = c"1.0.0".as_ptr();
        let invalid = c"\xff".as_ptr();
        unsafe {
            assert!(m7_plugins_create(null(), version, null(), null()).is_null());
            assert!(m7_plugins_create(invalid, version, null(), null()).is_null());
            let m = m7_plugins_create(c"viewer".as_ptr(), version, null(), null());
            assert!(!m.is_null(), "{}", error());
            let state = c"state".as_ptr();
            assert!(m7_plugins_request(m, 1, &c"invalid".as_ptr()).is_null());
            assert_eq!(CStr::from_ptr(m7_plugins_error_code()), c"invalid_request");
            assert!(m7_plugins_request(m, 0, null()).is_null());
            assert_eq!(CStr::from_ptr(m7_plugins_error_code()), c"failed");
            assert!(m7_plugins_request(m, u32::MAX, &state).is_null());
            assert!(m7_plugins_request(m, 1, null()).is_null());
            assert!(m7_plugins_request(m, 1, &null()).is_null());
            assert!(m7_plugins_request(m, 1, &invalid).is_null());
            let large = CString::new(vec![b'x'; 16 * 1024 + 1]).unwrap();
            assert!(m7_plugins_request(m, 1, &large.as_ptr()).is_null());
            assert!(error().contains("too long"));
            assert_eq!(m7_plugins_selected(m, c"video-filter/2".as_ptr()), -1);
            assert!(m7_plugins_module(m, null(), null()).is_null());
            m7_plugins_destroy(m);
        }
    }

    #[test]
    fn reads_only_the_advertised_open_structure() {
        // This allocation only holds the size, even for an aligned read.
        let prefix = [4_usize];
        let base = video();
        unsafe {
            assert!(open_args(Slot::VideoFilter, null()).is_err());
            assert!(open_args(Slot::VideoFilter, prefix.as_ptr().cast()).is_err());
            let misaligned = std::ptr::from_ref(&base).byte_add(1);
            assert!(open_args(Slot::VideoFilter, misaligned).is_err());
            let plain = open_args(Slot::VideoFilter, &base).unwrap();
            assert!(plain.device.is_null());
            assert_eq!(plain.base.width, 2);
            let mut extended = DeviceOpen {
                base,
                device: std::ptr::dangling_mut(),
                detail: 3,
            };
            extended.base.size = size_of::<DeviceOpen>() as u32;
            for slot in [Slot::VideoDraw, Slot::VideoSource, Slot::VideoRepair] {
                assert!(open_args(slot, &base).is_err());
                let parsed = open_args(slot, std::ptr::from_ref(&extended).cast()).unwrap();
                assert_eq!(parsed.device, extended.device);
                assert_eq!(parsed.detail, extended.detail);
            }
        }
    }

    #[test]
    fn snapshot_remaps_only_the_four_face_buttons() {
        let map = Box::into_raw(Box::new(PluginFaceMap(Some(FaceMap::SWAP))));
        unsafe {
            for (src, dst) in [(12, 13), (13, 12), (14, 15), (15, 14)] {
                for other in [0, !0xf000] {
                    assert_eq!(
                        m7_plugins_buttons(map, other | (1 << src)),
                        other | (1 << dst)
                    );
                }
            }
            m7_plugins_face_map_free(map);
            assert_eq!(m7_plugins_buttons(null(), 0x1071), 0x1071);
            assert!(error().contains("invalid plugin face map"));
            assert!(m7_plugins_face_map(null_mut()).is_null());
        }
    }

    #[cfg(windows)]
    #[test]
    fn signed_southpaw_snapshot_uses_the_app_owned_input_loop() {
        let data = tempfile::tempdir().unwrap();
        let bundle = tempfile::tempdir().unwrap();
        let private = CString::new(data.path().to_str().unwrap()).unwrap();
        let package = CString::new(bundle.path().to_str().unwrap()).unwrap();
        unsafe {
            let m = m7_plugins_create(
                c"app.pad".as_ptr(),
                c"1.0.0".as_ptr(),
                private.as_ptr(),
                package.as_ptr(),
            );
            assert!(!m.is_null(), "{}", error());
            let apply = |args: &[&CStr]| {
                let args: Vec<_> = args.iter().map(|p| p.as_ptr()).collect();
                let json = m7_plugins_request(m, args.len() as u32, args.as_ptr());
                assert!(!json.is_null(), "{}", error());
                m7_plugins_free(json);
            };
            let id = c"moonlight.southpaw";
            apply(&[c"install", c"moonlight:collection", id]);
            apply(&[c"enable", id]);
            let active = m7_plugins_face_map(m);
            assert!(!active.is_null(), "{}", error());
            apply(&[c"disable", id]);
            let bypass = m7_plugins_face_map(m);
            assert!(!bypass.is_null(), "{}", error());
            m7_plugins_destroy(m);
            for other in [0, 0xffff_9fff] {
                assert_eq!(m7_plugins_buttons(active, other | 0x2000), other | 0x4000);
                assert_eq!(m7_plugins_buttons(active, other | 0x4000), other | 0x2000);
                assert_eq!(m7_plugins_buttons(bypass, other | 0x2000), other | 0x2000);
            }
            m7_plugins_face_map_free(active);
            m7_plugins_face_map_free(bypass);
        }
    }

    #[test]
    fn simultaneous_managers_keep_separate_identities_and_bundles() {
        let data = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let private = CString::new(data.path().to_str().unwrap()).unwrap();
        let create = |id: &CStr, version: &CStr, package: &tempfile::TempDir| {
            let path = CString::new(package.path().to_str().unwrap()).unwrap();
            unsafe {
                m7_plugins_create(
                    id.as_ptr(),
                    version.as_ptr(),
                    private.as_ptr(),
                    path.as_ptr(),
                )
            }
        };
        let a = create(c"app.one", c"2.2.9", &first);
        let b = create(c"app.two", c"1.0.0-beta.1", &second);
        assert!(!a.is_null() && !b.is_null());
        unsafe {
            let one = manager(a).unwrap();
            let two = manager(b).unwrap();
            assert_eq!((one.id(), one.version()), ("app.one", "2.2.9"));
            assert_eq!((two.id(), two.version()), ("app.two", "1.0.0-beta.1"));
            assert_eq!(
                one.paths().bundled_plugins,
                Some(first.path().canonicalize().unwrap())
            );
            assert_eq!(
                two.paths().bundled_plugins,
                Some(second.path().canonicalize().unwrap())
            );
            let install = [
                c"install".as_ptr(),
                c"moonlight:collection".as_ptr(),
                c"moonlight.shadow-lift".as_ptr(),
            ];
            let reply = m7_plugins_request(a, 3, install.as_ptr());
            assert!(!reply.is_null(), "{}", error());
            m7_plugins_free(reply);
            assert_eq!(one.state().unwrap()["installed"][0]["enabled"], false);
            assert!(
                two.state().unwrap()["installed"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
            m7_plugins_destroy(a);
            m7_plugins_destroy(b);
        }
    }

    #[test]
    fn empty_session_outlives_manager_and_checks_owner_and_frame_size() {
        let mut dirs = tempfile::Builder::new();
        dirs.prefix("sdk-capi-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            dirs.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let data = dirs.tempdir().unwrap();
        let bundle = dirs.tempdir().unwrap();
        let private = CString::new(data.path().to_str().unwrap()).unwrap();
        let package = CString::new(bundle.path().to_str().unwrap()).unwrap();
        let filter = c"video-filter/1".as_ptr();
        unsafe {
            let m = m7_plugins_create(
                c"viewer".as_ptr(),
                c"1.0.0".as_ptr(),
                private.as_ptr(),
                package.as_ptr(),
            );
            assert!(!m.is_null(), "{}", error());
            let json = m7_plugins_request(m, 1, &c"state".as_ptr());
            assert!(!json.is_null(), "{}", error());
            assert!(CStr::from_ptr(json).to_bytes().starts_with(b"{"));
            m7_plugins_free(json);
            let modules = m7_plugins_module(m, c"list".as_ptr(), null());
            assert!(!modules.is_null(), "{}", error());
            assert_eq!(CStr::from_ptr(modules).to_bytes(), br#"{"modules":[]}"#);
            m7_plugins_free(modules);
            let checked = m7_plugins_check_media(m);
            assert!(!checked.is_null(), "{}", error());
            assert_eq!(CStr::from_ptr(checked), c"[]");
            m7_plugins_free(checked);
            assert_eq!(m7_plugins_selected(m, filter), 0);
            let filters = m7_plugins_open(m, filter, &video());
            assert!(!filters.is_null(), "{}", error());
            let map = m7_plugins_face_map(m);
            assert!(!map.is_null(), "{}", error());
            m7_plugins_destroy(m);
            for faces in 0..16 {
                let buttons = 0x8000_0abc | faces << 12;
                assert_eq!(m7_plugins_buttons(map, buttons), buttons);
            }
            m7_plugins_face_map_free(map);

            let borrowed = AtomicPtr::new(filters);
            thread::spawn(move || {
                m7_plugins_reset(borrowed.load(Ordering::Relaxed));
                assert!(error().contains("owner thread"));
            })
            .join()
            .unwrap();

            assert_eq!(m7_plugins_disable(filters, 0), -1);
            let previous = m7_plugins_error();
            assert_eq!(m7_plugins_count(filters), 0);
            assert_eq!(m7_plugins_claim(filters, filter, 0), -1);
            let mut context = std::ptr::dangling_mut();
            assert!(m7_plugins_get(filters, 0, &mut context).is_null());
            assert!(context.is_null());
            assert_eq!(m7_plugins_error(), previous);

            let meta = FrameMeta::default();
            let mut frame = [1, 2, 3, 4, 5, 6];
            let bytes = frame.as_mut_ptr();
            assert_eq!(m7_plugins_filter(filters, null_mut(), 6, &meta), -1);
            assert_eq!(m7_plugins_filter(filters, bytes, 6, null()), -1);
            assert_eq!(m7_plugins_filter(filters, bytes, usize::MAX, &meta), -1);
            assert_eq!(m7_plugins_filter(filters, bytes, 5, &meta), -1);
            m7_plugins_reset(filters);
            assert_eq!(
                m7_plugins_filter(filters, bytes, 6, &meta),
                0,
                "{}",
                error()
            );
            assert_eq!(frame, [1, 2, 3, 4, 5, 6]);
            m7_plugins_close(filters);
        }
    }
}
