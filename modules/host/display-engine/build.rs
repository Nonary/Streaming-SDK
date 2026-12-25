fn main() {
    println!("cargo:rerun-if-changed=native");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos")
        && std::env::var_os("CARGO_FEATURE_CAPTURE").is_some()
    {
        let mut objc = cc::Build::new();
        objc.flag("-fobjc-arc").flag("-fblocks");
        objc.clone()
            .file("native/macos/capture.m")
            .compile("vibeshine_screen_capture");
        // Only unit tests and the test-capture feature link the offscreen fixture.
        objc.cargo_metadata(false)
            .file("native/macos/samples.m")
            .compile("vibeshine_capture_samples");
        for framework in ["Foundation", "CoreGraphics", "CoreMedia", "CoreVideo"] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
        println!("cargo:rustc-link-lib=objc");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let mut native = cc::Build::new();
    native
        .cpp(true)
        .std("c++23")
        .define("VIBESHINE_DISPLAY_ENGINE_PORTABLE", None)
        .flag_if_supported("-Wno-missing-field-initializers")
        .include("native")
        .include("native/compat")
        .include("native/vendor/libdisplaydevice/common/include")
        .include("native/vendor/libdisplaydevice/windows/include")
        .include("native/vendor/nlohmann/include");
    for unit in [
        "diagnostics",
        "golden_health",
        "operations",
        "snapshot",
        "snapshot_codec",
        "topology_policy",
    ] {
        native.file(format!(
            "native/src/platform/windows/display_helper_v2/{unit}.cpp"
        ));
    }
    native
        .file("native/owned_output.cpp")
        .compile("vibeshine_display_engine_v2");
}
