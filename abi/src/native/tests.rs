use super::*;
use std::path::Path;
fn endpoint(package: &Path, data: &Path, approved: bool) -> Box<dyn Endpoint> {
    let cfg = obj!({"id":"org.example.abi","version":"1.0.0","private_data":data,"bundled_plugins":package});
    let peer = Peer::new(move |m, b| {
        assert_eq!(m, "native.authorize");
        assert_eq!(parse::<serde_json::Value>(b)?["id"], "org.example.abi");
        json(approved)
    });
    open(&json(cfg).unwrap(), Some(peer)).unwrap()
}
const FILTER: &[u8] = br#"{"contract":"video-filter/1","width":2,"height":2,"fps":60,"format":1}"#;
#[test]
fn controls_require_authorization_and_reject_pointers() {
    let package = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut n = endpoint(package.path(), data.path(), false);
    for m in ["check_media", "pacing.load", "media.open"] {
        assert!(n.call(m, FILTER).is_err())
    }
    assert_eq!(n.call("selected", br#""video-filter/1""#).unwrap(), b"0");
    let mut n = endpoint(package.path(), data.path(), true);
    assert!(
        n.call("media.open", br#"{"contract":"video-render/2","window":1}"#)
            .is_err()
    );
    assert_eq!(n.call("media.open", FILTER).unwrap(), b"0");
    assert!(n.call("media.filter", &[0; 5]).is_err());
    assert_eq!(n.call("media.filter", &[7; 6]).unwrap(), [7; 6]);
    assert!(n.call("media.disable", b"0").is_err());
    assert_eq!(n.call("generated", b"{}").unwrap(), b"true");
}
#[cfg(target_os = "linux")]
fn compile(root: &Path, source: &str, target: &str) {
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    assert!(
        std::process::Command::new("cc")
            .current_dir(sdk)
            .args([
                "-std=c11",
                "-shared",
                "-fPIC",
                "-DREPLACEMENT",
                "-Iclient/include",
                source,
                "-o"
            ])
            .arg(root.join(target))
            .status()
            .unwrap()
            .success()
    );
}
#[test]
#[cfg(target_os = "linux")]
fn actual_filter_luma_and_disable() {
    let package = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = package.path();
    compile(
        root,
        "client/examples/levels.c",
        "core.video-filter.levels.so",
    );
    std::fs::write(
        root.join("video-filter.json"),
        include_str!("../../../client/examples/video-filter.json"),
    )
    .unwrap();
    let mut n = endpoint(root, data.path(), true);
    let checked = n.call("check_media", &[]).unwrap();
    assert_eq!(
        parse::<serde_json::Value>(&checked).unwrap()[0]["id"],
        "core.video-filter.levels"
    );
    assert_eq!(n.call("media.open", FILTER).unwrap(), b"1");
    assert_eq!(
        n.call("media.filter", &[0, 10, 250, 255, 4, 5]).unwrap(),
        [13, 23, 255, 255, 4, 5]
    );
    n.call("media.disable", b"0").unwrap();
    assert_eq!(n.call("media.active", &[]).unwrap(), b"[]");
    assert_eq!(n.call("media.filter", &[1; 6]).unwrap(), [1; 6]);
}
#[test]
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
fn actual_pacing_deadline_and_shutdown() {
    let package = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = package.path();
    compile(root, "abi/src/native/graph.c", "core.vrr.so");
    std::fs::write(
        root.join("video-pacing.json"),
        br#"{"id":"core.vrr","name":"Pacing","contract":"video-pacing/1","version":"1.0.0"}"#,
    )
    .unwrap();
    let mut n = test_endpoint(root, data.path());
    for _ in 0..2 {
        n.call("pacing.load", &[]).unwrap();
        assert!(n.call("pacing.plan", b"[{},[1000,1111]]").is_err());
        n.call("pacing.open", b"[60,120,1,1,1,0,1,1000,9950,120,500,1]")
            .unwrap();
        assert_eq!(
            n.call("pacing.plan", b"[{},[1000,1111]]").unwrap(),
            b"[10111,1]"
        );
        assert_eq!(n.call("pacing.timed_slot", &[]).unwrap(), b"[10111]");
        let caps: serde_json::Value = parse(&n.call("pacing.capabilities", &[]).unwrap()).unwrap();
        assert_eq!(caps["timed_slot"], true);
        assert_eq!(caps["compatible"], true);
        assert_eq!(n.call("pacing.borrow", b"policy").unwrap(), b"policy");
        assert!(view("table", "native.pacing.table").is_err());
        let points: serde_json::Value =
            parse(&n.call("pacing.points", b"[1111,32]").unwrap()).unwrap();
        assert_eq!(points[0]["frame"], 10111);
        assert_eq!(points[0]["producer_offset_us"], -13);
        assert!(n.call("pacing.points", b"[1111,4097]").is_err());
        let _ = n.call("pacing.planner", &[]).unwrap();
        extern "C" fn reader(_: u64, _: *mut std::ffi::c_void) -> i32 {
            0
        }
        let clock = std::sync::Arc::new(reader as extern "C" fn(u64, *mut std::ffi::c_void) -> i32);
        with_test_resource(
            "r",
            "pacing.clock",
            device::address(std::sync::Arc::as_ptr(&clock)).unwrap(),
            size_of_val(clock.as_ref()),
            clock.clone(),
            || {
                n.call("pacing.clock", br#""r""#).unwrap();
            },
        );
        assert!(std::sync::Arc::strong_count(&clock) > 1);
        n.call("pacing.clock", b"null").unwrap();
        assert_eq!(std::sync::Arc::strong_count(&clock), 1);
        #[repr(C)]
        struct Canvas {
            ctx: *mut std::ffi::c_void,
            label: extern "C" fn(*mut std::ffi::c_void, *const std::ffi::c_char, i32, i32, u32),
            line: extern "C" fn(*mut std::ffi::c_void, i32, i32, i32, i32, u32, i32),
        }
        extern "C" fn label(
            ctx: *mut std::ffi::c_void,
            _: *const std::ffi::c_char,
            x: i32,
            _: i32,
            _: u32,
        ) {
            // SAFETY: the test canvas lends this location until the draw returns.
            unsafe {
                *ctx.cast::<i32>() = x;
            }
        }
        extern "C" fn line(
            _: *mut std::ffi::c_void,
            _: i32,
            _: i32,
            _: i32,
            _: i32,
            _: u32,
            _: i32,
        ) {
        }
        let mut coordinate = 0i32;
        let canvas = Canvas {
            ctx: (&raw mut coordinate).cast(),
            label,
            line,
        };
        with_test_resource(
            "c",
            "pacing.canvas",
            device::address(&canvas).unwrap(),
            size_of_val(&canvas),
            (),
            || {
                assert_eq!(n.call("pacing.graph", br#"["c",0]"#).unwrap(), b"0");
                assert_eq!(n.call("pacing.graph", br#"["c",1111]"#).unwrap(), b"1");
            },
        );
        assert_eq!(coordinate, 10111);
        n.call("pacing.reset", &[]).unwrap();
        assert_eq!(n.call("pacing.timed_slot", &[]).unwrap(), b"[0]");
        n.call("pacing.unload", &[]).unwrap();
    }
}

#[cfg(target_os = "linux")]
fn test_endpoint(root: &Path, data: &Path) -> Box<dyn Endpoint> {
    let cfg =
        obj!({"id":"org.example.abi","version":"1.0.0","private_data":data,"bundled_plugins":root});
    let peer = Peer::new(|m, input| match m {
        "native.pacing" => {
            assert_eq!(view("table", "native.pacing.table")?.1, 0);
            assert_eq!(view("policy", "native.pacing.policy")?.1, 0);
            Ok(input.to_vec())
        }
        "native.authorize" | "native.answer" => json(true),
        "native.media" => {
            assert!(
                view("table", "native.media.table")?.1
                    >= size_of::<streaming_plugins::native::Table>()
            );
            assert_eq!(view("context", "native.media.context")?.1, 0);
            json("borrowed")
        }
        "native.settings" => {
            let (p, n) = view("settings", "native.settings")?;
            assert_eq!(n, size_of::<streaming_plugins::native::KeyValue>() * 2);
            // SAFETY: native.settings is a temporary array of terminated SDK key-value items.
            let items = unsafe {
                std::slice::from_raw_parts(
                    std::ptr::with_exposed_provenance::<streaming_plugins::native::KeyValue>(
                        p.get(),
                    ),
                    2,
                )
            };
            assert!(items[1].key.is_null());
            assert_eq!(
                unsafe { std::ffi::CStr::from_ptr(items[0].value) }.to_bytes(),
                b"42"
            );
            json(())
        }
        _ => Err(Error::unsupported()),
    });
    open(&json(cfg).unwrap(), Some(peer)).unwrap()
}
#[test]
#[cfg(target_os = "linux")]
fn staged_plugins_reject_stale_index_and_scope_table_borrows() {
    let package = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = package.path();
    compile(
        root,
        "client/examples/levels.c",
        "core.video-filter.levels.so",
    );
    std::fs::write(
        root.join("video-filter.json"),
        include_str!("../../../client/examples/video-filter.json"),
    )
    .unwrap();
    let mut n = test_endpoint(root, data.path());
    n.call("settings.borrow", br#"{"answer":42}"#).unwrap();
    assert!(view("settings", "native.settings").is_err());
    n.call("factories.load", br#""video-filter/1""#).unwrap();
    assert_eq!(n.call("factories.empty", &[]).unwrap(), b"false");
    assert!(
        n.call("factories.open", br#"{"contract":"video-filter/1"}"#)
            .is_err()
    );
    n.call("factories.open", FILTER).unwrap();
    assert_eq!(
        n.call("plugins.answer", br#""video-filter""#).unwrap(),
        b"0"
    );
    assert_eq!(
        n.call("plugins.chain", br#""video-filter""#).unwrap(),
        b"[0]"
    );
    assert_eq!(
        n.call("instance.borrow", b"[0,null]").unwrap(),
        br#""borrowed""#
    );
    assert!(view("context", "native.media.context").is_err());
    assert!(n.call("instance.check", b"[0,-1]").is_err());
    n.call("instance.check", b"[0,0]").unwrap();
    n.call("instance.reset", b"[0,null]").unwrap();
    n.call("plugins.reset", &[]).unwrap();
    assert_eq!(n.call("plugins.disable", b"0").unwrap(), b"false");
    assert!(n.call("instance.borrow", b"[0,null]").is_err());
    n.call("factory.close", &[]).unwrap();
}
#[test]
#[cfg(target_os = "linux")]
fn viewport_and_source_keep_device_until_close() {
    use std::sync::Arc;
    let package = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = package.path();
    compile(
        root,
        "client/examples/draw/zoom.c",
        "core.video-draw.zoom.so",
    );
    compile(
        root,
        "client/examples/draw/pattern.c",
        "core.video-source.pattern.so",
    );
    std::fs::write(
        root.join("video-draw.zoom.json"),
        include_str!("../../../client/examples/draw/video-draw.zoom.json"),
    )
    .unwrap();
    std::fs::write(
        root.join("video-source.pattern.json"),
        include_str!("../../../client/examples/draw/video-source.pattern.json"),
    )
    .unwrap();
    let mut n = test_endpoint(root, data.path());
    // Neither example reads the token. No GPU or GL context is used in the fixture.
    let token = Arc::new(42u8);
    let cfg = |contract: &str| {
        json(obj!({"contract":contract,"width":1280,"height":720,"fps":60,"format":1,"device":"gpu","detail":2})).unwrap()
    };
    assert!(n.call("media.open", &cfg("video-draw/2")).is_err());
    with_test_resource(
        "gpu",
        "draw.opengl.device",
        device::address(Arc::as_ptr(&token)).unwrap(),
        0,
        token.clone(),
        || {
            assert_eq!(n.call("media.open", &cfg("video-draw/2")).unwrap(), b"1");
        },
    );
    assert!(Arc::strong_count(&token) > 1);
    assert_eq!(
        n.call("media.viewport", b"[0,[0,0,1,1,0,0,1,1]]").unwrap(),
        b"[0.25,0.25,0.5,0.5,0.0,0.0,1.0,1.0]"
    );
    n.call("media.close", &[]).unwrap();
    assert_eq!(Arc::strong_count(&token), 1);
    with_test_resource(
        "gpu",
        "draw.opengl.device",
        device::address(Arc::as_ptr(&token)).unwrap(),
        0,
        token.clone(),
        || {
            assert_eq!(n.call("media.open", &cfg("video-source/2")).unwrap(), b"1");
        },
    );
    let data = n.call("media.source", b"[0,1000]").unwrap();
    let pos = data.iter().position(|b| *b == b'\n').unwrap();
    assert_eq!(data.len() - pos - 1, 64 * 64 * 4);
    assert_eq!(&data[pos + 1..pos + 5], &0xff00c000u32.to_ne_bytes());
    drop(n);
    assert_eq!(Arc::strong_count(&token), 1);
}
#[test]
#[cfg(target_os = "linux")]
fn packaged_renderer_lends_window_but_never_owner() {
    let package = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = package.path();
    compile(
        root,
        "abi/src/native/renderer.c",
        "core.video-render.test.so",
    );
    std::fs::write(root.join("video-render.json"),br#"{"id":"core.video-render.test","contract":"video-render/2","name":"Test","version":"1.0.0"}"#).unwrap();
    let mut n = test_endpoint(root, data.path());
    let mut window = 0u32;
    let mut owner = 123u32;
    let config=br#"{"contract":"video-render/2","window":"w","owner":"o","width":2,"height":2,"format":1,"fps":60}"#;
    with_test_resource(
        "w",
        "video.window",
        device::address(&raw mut window).unwrap(),
        0,
        (),
        || {
            with_test_resource(
                "o",
                "video.owner",
                device::address(&raw mut owner).unwrap(),
                0,
                (),
                || {
                    assert_eq!(n.call("media.open", config).unwrap(), b"1");
                    assert!(n.call("media.submit", b"{}\nabc").is_err());
                    assert_eq!(
                        n.call("media.submit", b"{\"id\":42}\nabcdef").unwrap(),
                        b"true"
                    );
                    assert_eq!(
                        n.call("media.submit", b"{\"id\":42,\"overlay\":1}\nabcdef")
                            .unwrap(),
                        b"false"
                    );
                    n.call("media.close", &[]).unwrap();
                    n.call("factory.prepare", br#""video-render/2""#).unwrap();
                    let details = n.call("factory.module", &[]).unwrap();
                    assert_eq!(
                        parse::<serde_json::Value>(&details).unwrap()["id"],
                        "core.video-render.test"
                    );
                    assert!(n.call("factory.open", config).is_err());
                    let cfg=br#"{"contract":"video-render/2","window":"w","width":2,"height":2,"format":1,"fps":60}"#;
                    n.call("factory.open", cfg).unwrap();
                    n.call("instance.check", b"[0,0]").unwrap();
                    n.call("factory.close", &[]).unwrap();
                },
            )
        },
    );
    assert_eq!(window, u32::from(b'a') + 2);
    assert_eq!(owner, 123);
}

#[test]
fn linked_filter_pins_registration_and_borrows_owner() {
    use std::sync::Arc;
    use streaming_plugins::native::{Context, MediaEntry, OwnerOpen, Table};
    struct ReadOnlyTable(Table);
    // SAFETY: this test's immutable static table contains only static string literals and functions.
    unsafe impl Sync for ReadOnlyTable {}
    unsafe extern "C" fn start(info: *const Open) -> Context {
        if unsafe { (*info).size as usize } < size_of::<OwnerOpen>() {
            return std::ptr::null_mut();
        }
        unsafe { (*info.cast::<OwnerOpen>()).owner }
    }
    unsafe extern "C" fn finish(ctx: Context) {
        unsafe {
            *ctx.cast::<u8>() += 1;
        }
    }
    unsafe extern "C" fn filter(
        ctx: Context,
        data: *mut u8,
        len: usize,
        _: *const FrameMeta,
    ) -> i32 {
        if len != 6 {
            return -1;
        }
        unsafe {
            *data = *ctx.cast::<u8>();
        }
        0
    }
    unsafe extern "C" fn entry() -> *const Table {
        static T: ReadOnlyTable = ReadOnlyTable(Table {
            version: 1,
            size: size_of::<Table>() as u32,
            id: c"core.video-filter.owner".as_ptr(),
            contract: c"video-filter/1".as_ptr(),
            capabilities: 0,
            open: Some(start),
            close: Some(finish),
            reset: None,
            filter: Some(filter),
            submit: None,
            send: None,
            receive: None,
            controllers: None,
            audio: None,
            desktop: None,
        });
        &T.0
    }
    let package = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut n = endpoint(package.path(), data.path(), true);
    let get = Arc::new(entry as MediaEntry);
    let reg=br#"{"entry":"f","binding":{"id":"core.video-filter.owner","contract":"video-filter/1","version":"1.0.0","name":"Local filter"}}"#;
    assert!(n.call("register.media", reg).is_err());
    with_test_resource(
        "f",
        "native.media.entry",
        device::address(Arc::as_ptr(&get)).unwrap(),
        size_of::<MediaEntry>(),
        get.clone(),
        || {
            n.call("register.media", reg).unwrap();
            assert!(n.call("register.media", reg).is_err());
        },
    );
    assert!(Arc::strong_count(&get) > 1);
    let viewer = n.share("viewer").unwrap();
    drop(n);
    let mut n = with_shared(&[viewer], || {
        open(
            br#"{"shared":true}"#,
            Some(Peer::new(|m, _| {
                assert_eq!(m, "native.authorize");
                json(true)
            })),
        )
    })
    .unwrap();
    assert!(Arc::strong_count(&get) > 1);
    let mut owner = 77u8;
    with_test_resource(
        "o",
        "video.owner",
        device::address(&raw mut owner).unwrap(),
        0,
        (),
        || {
            n.call("media.open",br#"{"contract":"video-filter/1","width":2,"height":2,"format":1,"fps":60,"owner":"o"}"#).unwrap();
            assert_eq!(
                n.call("media.filter", &[0; 6]).unwrap(),
                [77, 0, 0, 0, 0, 0]
            );
            n.call("media.close", &[]).unwrap();
        },
    );
    assert_eq!(owner, 78);
    drop(n);
    assert_eq!(Arc::strong_count(&get), 1);
}

#[test]
#[cfg(target_os = "linux")]
fn focused_mapping_dispatch_and_feedback() {
    let package = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = package.path();
    compile(
        root,
        "abi/src/native/mapper.c",
        "core.desktop-input.test.so",
    );
    std::fs::write(root.join("desktop-input.test.json"),br#"{"id":"core.desktop-input.test","contract":"desktop-input/1","name":"Test","version":"1.0.0","claims":["input.key.F8"]}"#).unwrap();
    let mut n = test_endpoint(root, data.path());
    assert_eq!(
        n.call("media.open", br#"{"contract":"desktop-input/1"}"#)
            .unwrap(),
        b"1"
    );
    let event =
        br#"{"kind":1,"code":65,"key":"F8","width":2,"height":2,"pressure":0.5,"now_us":32}"#;
    assert!(n.call("media.desktop", event).is_err());
    let reports: serde_json::Value = parse(&n.call("media.focused", event).unwrap()).unwrap();
    assert_eq!(reports[0]["pointer_id"], 32);
    assert_eq!(reports[0]["pressure"], 0.5);
    assert_eq!(reports[0]["x"], 65);
    let event = br#"{"kind":3,"code":1,"watch":[0],"width":2,"height":2}"#;
    assert_eq!(n.call("media.focused", event).unwrap(), b"null");
    let event = br#"{"kind":3,"code":1,"layer":0,"width":2,"height":2}"#;
    let reports: serde_json::Value = parse(&n.call("media.focused", event).unwrap()).unwrap();
    assert_eq!(reports[0]["x"], 66);
    assert_eq!(n.call("media.feedback", b"[0,250]").unwrap(), b"[1,42,250]");
    assert_eq!(n.call("media.feedback", b"[0,251]").unwrap(), b"null");
    n.call("media.reset", &[]).unwrap();
    assert_eq!(n.call("media.feedback", b"[0,10]").unwrap(), b"[0,42,10]");
    n.call("media.close", &[]).unwrap();
    n.call("factories.load", br#""desktop-input/1""#).unwrap();
    n.call("factories.open", br#"{"contract":"desktop-input/1"}"#)
        .unwrap();
    assert_eq!(
        n.call("instance.feedback", b"[0,10]").unwrap(),
        b"[0,42,10]"
    );
}

#[test]
fn clock_and_metrics_match_header_semantics() {
    let package = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut n = endpoint(package.path(), data.path(), false);
    assert_eq!(
        n.call("capture_correlate", b"[1000,100,1010,-5,2,7]")
            .unwrap(),
        b"[900,9,7]"
    );
    assert_eq!(
        n.call("capture_correlate", b"[1000,100,1200,-5,2,7]")
            .unwrap(),
        b"null"
    );
    assert_eq!(n.call("interval_error", b"[1100,1200]").unwrap(), b"100");
    assert_eq!(
        n.call("interval_miss", b"[1100,1200,100]").unwrap(),
        b"false"
    );
    assert_eq!(
        n.call("severity", b"[1500,1000,250]").unwrap(),
        b"[375.0,1500]"
    );
    assert_eq!(
        n.call("add_severity", b"[[375,1500],[0,1000]]").unwrap(),
        b"[375.0,2500]"
    );
    assert_eq!(
        n.call("remove_severity", b"[[375,2500],[0,1000]]").unwrap(),
        b"[375.0,1500]"
    );
    assert!(n.call("remove_severity", b"[[0,300],[0,1000]]").is_err());
    assert_eq!(n.call("loss_fraction", b"[375,1500]").unwrap(), b"0.25");
    assert_eq!(
        n.call("severity_met", b"[[375,1500],750000]").unwrap(),
        b"true"
    );
    assert!(n.call("severity_met", b"[[375,1500],1000001]").is_err());
    assert_eq!(
        n.call(
            "publish_score",
            b"[750000,[1,1,0,500,1500,1500,1,0,0],[375,1500]]"
        )
        .unwrap(),
        b"[1500,750000]"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn packet_map_reaches_real_decoder() {
    let package = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    compile(
        package.path(),
        "abi/src/native/decoder.c",
        "core.video-decode.test.so",
    );
    std::fs::write(package.path().join("video-decode.json"),br#"{"id":"core.video-decode.test","name":"Decoder","version":"1.0.0","contract":"video-decode/1"}"#).unwrap();
    let mut n = endpoint(package.path(), data.path(), true);
    n.call(
        "media.open",
        br#"{"contract":"video-decode/1","width":2,"height":2,"format":1,"fps":60}"#,
    )
    .unwrap();
    for (critical, flags, len) in [(3, 1, 1), (1, 3, 1), (1, 1, 2), (1, 1, 1)] {
        let mut packet=json(obj!({"idr":true,"critical_packets":critical,"packets":[{"size":3,"flags":2},{"size":len,"flags":flags}]})).unwrap();
        packet.extend(b"\nabcd");
        assert_eq!(
            n.call("media.send_packets", &packet).is_ok(),
            (critical, flags, len) == (1, 1, 1)
        );
    }
    assert!(n.call("media.receive", &[]).unwrap().ends_with(b"\ncccccc"));
    assert!(n.call("media.receive", &[]).unwrap().is_empty());
}

#[test]
#[cfg(feature = "compositor")]
fn empty_compositor_works_without_renderer() {
    let package = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut n = endpoint(package.path(), data.path(), true);
    let config =
        br#"{"video":{"contract":"video-draw/2","width":128,"height":64,"format":1,"fps":60}}"#;
    let unavailable = if cfg!(windows) {
        "draw.sdl"
    } else {
        "draw.d3d11"
    };
    assert_eq!(n.call(unavailable, b"[]").unwrap_err().code, 3);
    n.call("draw.open", config).unwrap();
    assert_eq!(n.call("draw.count", &[]).unwrap(), b"0");
    assert!(n.call("draw.open", config).is_err());
    assert_eq!(n.call("draw.redraw", b"10").unwrap(), b"false");
    #[cfg(not(windows))]
    n.call("draw.sdl", b"[{},1,100,0]").unwrap();
    n.call("draw.reset", &[]).unwrap();
    assert_eq!(
        n.call("draw.viewport", &[]).unwrap(),
        b"[[0.0,0.0,1.0,1.0],[0.0,0.0,1.0,1.0]]"
    );
    n.call("draw.close", &[]).unwrap();
    assert!(n.call("draw.count", &[]).is_err());
}

#[cfg(all(feature = "compositor", target_os = "linux"))]
#[test]
fn offscreen_compositor() {
    // Isolate the SDL process globals and force Mesa software GL.
    let gles = option_env!("STREAMING_DRAW_GL") == Some("gles");
    if std::env::var_os("STREAMING_ABI_OFFSCREEN_CHILD").is_none() {
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "native::tests::offscreen_compositor",
                    "--nocapture"
                ])
                .env("STREAMING_ABI_OFFSCREEN_CHILD", "1")
                .env("SDL_VIDEODRIVER", "offscreen")
                .env(
                    "SDL_RENDER_DRIVER",
                    if gles { "opengles2" } else { "opengl" }
                )
                .env("LIBGL_ALWAYS_SOFTWARE", "1")
                .status()
                .unwrap()
                .success()
        );
        return;
    }
    use std::ffi::{c_char, c_void};
    unsafe extern "C" {
        fn SDL_Init(flags: u32) -> bool;
        fn SDL_GL_SetAttribute(attr: i32, value: i32) -> bool;
        fn SDL_SetRenderDrawColor(renderer: *mut c_void, r: u8, g: u8, b: u8, a: u8) -> bool;
        fn SDL_RenderFillRect(renderer: *mut c_void, rect: *const f32) -> bool;
        fn glReadPixels(
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            format: u32,
            kind: u32,
            pixels: *mut c_void,
        );
        fn SDL_CreateWindow(
            title: *const c_char,
            w: i32,
            h: i32,
            flags: u64,
        ) -> *mut c_void;
        fn SDL_CreateRenderer(window: *mut c_void, name: *const c_char) -> *mut c_void;
        fn SDL_RenderClear(renderer: *mut c_void) -> bool;
        fn SDL_DestroyRenderer(renderer: *mut c_void);
        fn SDL_DestroyWindow(window: *mut c_void);
        fn SDL_Quit();
    }
    let package = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = package.path();
    compile(
        root,
        "client/examples/draw/zoom.c",
        "core.video-draw.zoom.so",
    );
    std::fs::write(
        root.join("video-draw.zoom.json"),
        include_str!("../../../client/examples/draw/video-draw.zoom.json"),
    )
    .unwrap();
    let mut n = endpoint(root, data.path(), true);
    // SAFETY: isolated SDL video context, current on this thread until draw.close.
    unsafe {
        assert!(SDL_Init(0x20));
        if gles {
            // SDL_GL_CONTEXT_PROFILE_ES, version 3.0.
            assert!(SDL_GL_SetAttribute(20, 4));
            assert!(SDL_GL_SetAttribute(17, 3));
            assert!(SDL_GL_SetAttribute(18, 0));
        }
        let window = SDL_CreateWindow(c"draw".as_ptr(), 128, 64, 0x02 | 0x08);
        assert!(!window.is_null());
        let renderer = SDL_CreateRenderer(window, std::ptr::null());
        assert!(!renderer.is_null());
        assert!(SDL_SetRenderDrawColor(renderer, 0, 0, 0, 255));
        assert!(SDL_RenderClear(renderer));
        assert!(SDL_SetRenderDrawColor(renderer, 0, 255, 0, 255));
        assert!(SDL_RenderFillRect(renderer, [32., 16., 64., 32.].as_ptr()));
        with_test_resource(
            "display",
            "draw.sdl.renderer",
            device::address(renderer).unwrap(),
            0,
            (),
            || {
                n.call("draw.open",br#"{"video":{"contract":"video-draw/2","width":128,"height":64,"format":1,"fps":60},"renderer":"display"}"#).unwrap();
            },
        );
        assert_eq!(n.call("draw.count", &[]).unwrap(), b"1");
        n.call("draw.sdl", br#"[{"tags":[1,0,0,0]},1,1000,0]"#)
            .unwrap();
        assert_eq!(
            n.call("draw.viewport", &[]).unwrap(),
            b"[[0.25,0.25,0.5,0.5],[0.0,0.0,1.0,1.0]]"
        );
        // A pixel originally outside the green center now lies inside it.
        let mut rgba = [0u8; 4];
        glReadPixels(12, 12, 1, 1, 0x1908, 0x1401, rgba.as_mut_ptr().cast());
        assert_eq!(&rgba[..3], &[0, 255, 0]);
        n.call("draw.close", &[]).unwrap();
        SDL_DestroyRenderer(renderer);
        SDL_DestroyWindow(window);
        SDL_Quit();
    }
}
