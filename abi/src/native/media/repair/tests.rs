use super::*;
use serde_json::Value;

fn fixture() -> (tempfile::TempDir, Box<dyn Endpoint>) {
    let root = tempfile::tempdir().unwrap();
    let package = root.path().join("plugins");
    std::fs::create_dir(&package).unwrap();
    std::fs::create_dir(root.path().join("data")).unwrap();
    assert!(
        std::process::Command::new("cc")
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args([
                "-std=c11",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-shared",
                "-fPIC",
                "-I../client/include",
                "src/native/media/repair/provider.c",
                "-o"
            ])
            .arg(package.join("core.video-repair.test.so"))
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(
        package.join("video-repair.json"),
        br#"{"id":"core.video-repair.test",
        "contract":"video-repair/2","name":"Test repair","version":"1.0.0",
        "settings":[{"key":"enabled","kind":"boolean","label":"Enable","default":true}]}"#,
    )
    .unwrap();
    let config = json(obj!({
        "id":"org.example.repair","version":"1.0.0","private_data":root.path().join("data"),
        "bundled_plugins":package
    }))
    .unwrap();
    let peer = Peer::new(|m, _| {
        assert_eq!(m, "native.authorize");
        json(true)
    });
    (root, crate::native::open(&config, Some(peer)).unwrap())
}

fn start(n: &mut dyn Endpoint, vulkan: bool) {
    let mut args = obj!({"contract":"video-repair/2","width":1920,"height":1080,
        "format":1,"fps":60,"flags":8,"detail":500});
    if vulkan {
        assert_eq!(n.call("media.open", &json(args).unwrap()).unwrap(), b"1");
    } else {
        args["flags"] = obj!(0);
        args["device"] = obj!("renderer");
        let data = json(args).unwrap();
        assert_eq!(n.call("media.open", &data).unwrap_err().code, 1);
        let owner = std::sync::Arc::new(0u32);
        let address = device::address(std::sync::Arc::as_ptr(&owner)).unwrap();
        with_test_resource("renderer", "repair.sdl.device", address, 0, owner, || {
            assert_eq!(n.call("media.open", &data).unwrap(), b"1");
        });
    }
    let caps: Value = parse(&n.call("media.repair.capabilities", b"").unwrap()).unwrap();
    assert_eq!(
        caps,
        obj!({"vulkan_fsr":true,"deadline_swap":true,
        "backend": if vulkan { "vulkan" } else { "sdl" }})
    );
}

fn metadata(n: &mut dyn Endpoint, rtp: u32) {
    n.call(
        "media.metadata",
        &json(obj!({"tags":[17,rtp,1,0],"reassembled_us":100})).unwrap(),
    )
    .unwrap();
}

fn plan(vulkan: bool) -> Value {
    obj!({"id":9007199254740993u64, "epoch":42,"now_us":4000,"previous_target_us":2000,
        "decoded_us":3800,"refresh_us":8333,"adaptive":vulkan,"predict":vulkan,
        "overlap_us":301,"gpu_decode_us":450,"gpu_draw_us":870,"handoff_us":2900})
}

fn call(n: &mut dyn Endpoint, args: Value) -> Value {
    parse(&n.call("media.repair.plan", &json(args).unwrap()).unwrap()).unwrap()
}

#[test]
fn vulkan_schedule_preserves_original_cadence_and_prediction() {
    let (_root, mut n) = fixture();
    let n = n.as_mut();
    start(n, true);
    let args = plan(true);
    assert_eq!(
        n.call("media.repair.plan", &json(&args).unwrap())
            .unwrap_err()
            .code,
        1
    );
    metadata(n, 0);
    let mut expected = obj!({"reconstructed":false,"rtp":0,"target_us":10001,
        "source_period_us":16667,"earliest_us":4800,"fraction":0.0,
        "stall":{"wait_us":10000,"fraction":1.625}});
    assert_eq!(call(n, args.clone()), expected);
    metadata(n, u32::MAX);
    expected["reconstructed"] = obj!(true);
    expected["target_us"] = obj!(10002);
    expected["fraction"] = obj!(1.125);
    assert_eq!(call(n, args.clone()), expected);
    n.call("media.reset", b"").unwrap();
    assert_eq!(
        n.call("media.repair.plan", &json(&args).unwrap())
            .unwrap_err()
            .code,
        1
    );
    metadata(n, 8765);
    expected["rtp"] = obj!(8766);
    expected["target_us"] = obj!(10001);
    assert_eq!(call(n, args.clone()), expected);
    let mut observe = args;
    observe["observe_only"] = obj!(true);
    assert_eq!(
        call(n, observe),
        obj!({"reconstructed":false,"rtp":0,"target_us":0,
        "source_period_us":0,"earliest_us":0,"fraction":0.0,
        "stall":{"wait_us":10000,"fraction":1.625}})
    );
}

#[test]
fn sdl_layout_accepts_named_device_and_rejects_wire_pointers() {
    let (_root, mut n) = fixture();
    let n = n.as_mut();
    start(n, false);
    metadata(n, 120);
    for key in [
        "context",
        "back",
        "target",
        "frame",
        "next",
        "draw_next",
        "device",
    ] {
        let mut invalid = plan(false);
        invalid[key] = obj!(42);
        assert_eq!(
            n.call("media.repair.plan", &json(invalid).unwrap())
                .unwrap_err()
                .code,
            1
        );
    }
    assert_eq!(
        n.call("media.repair.plan", &json(plan(true)).unwrap())
            .unwrap_err()
            .code,
        1
    );
    assert_eq!(
        call(n, plan(false)),
        obj!({"reconstructed":true,"rtp":121,"target_us":10001,
        "source_period_us":16667,"earliest_us":4800,"fraction":0.0,"stall":null})
    );
}

#[test]
fn invalid_repair_outputs_retire_the_provider() {
    let (_root, mut n) = fixture();
    let n = n.as_mut();
    for tag in 1..=4 {
        start(n, true);
        metadata(n, tag);
        assert_eq!(
            n.call("media.repair.plan", &json(plan(true)).unwrap())
                .unwrap_err()
                .code,
            2
        );
        assert_eq!(n.call("media.active", b"").unwrap(), b"[]");
        assert!(n.call("media.repair.capabilities", b"").is_err());
        n.call("media.close", b"").unwrap();
    }
}
