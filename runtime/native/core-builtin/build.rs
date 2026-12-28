// Link the stock timing policies into the only executable admitted to the
// shared sandbox. No package-supplied library or executable joins this image.
fn main() {
    if std::env::var_os("CARGO_FEATURE_WORKER_IMAGE").is_none() {
        return;
    }
    for source in [
        "../../../modules/client/core-vrr",
        "../../../modules/client/core-repair",
        "../../../modules/client/qt-vrr",
        "../../../modules/client/pacing.cpp",
    ] {
        println!("cargo:rerun-if-changed={source}");
    }
    for entry in std::fs::read_dir("../../../modules/client")
        .unwrap()
        .flatten()
    {
        if entry.path().extension().is_some_and(|ext| ext == "h") {
            println!("cargo:rerun-if-changed={}", entry.path().display());
        }
    }
    let mut timing = cc::Build::new();
    timing
        .flag_if_supported("-Wno-missing-field-initializers")
        .cpp(true)
        .std("c++17")
        .define("M7_EMBEDDED", None)
        .file("../../../modules/client/core-vrr/worker.cpp")
        .file("../../../modules/client/core-vrr/plugin.cpp")
        .file("../../../modules/client/pacing.cpp")
        .file("../../../modules/client/qt-vrr/app/streaming/video/ffmpeg-renderers/pacer/vrr/vrrtimingcontroller.cpp");
    for pkg in ["libavutil", "sdl3"] {
        timing.includes(
            pkg_config::Config::new()
                .cargo_metadata(false)
                .probe(pkg)
                .expect("timing headers")
                .include_paths,
        );
    }
    let windows_gnu = std::env::var("TARGET").unwrap().contains("windows-gnu");
    if windows_gnu {
        // The SDK launches the single embedded image without the viewer's
        // DLL search path. Bind the C++ runtime before the system libraries.
        timing
            .cpp_link_stdlib("stdc++")
            .cpp_link_stdlib_static(true);
    }
    timing.compile("core_vrr");
    if windows_gnu {
        println!("cargo:rustc-link-lib=static:-bundle=winpthread");
    }
    cc::Build::new()
        .define("M7_EMBEDDED", None)
        .file("../../../modules/client/core-repair/worker.c")
        .compile("core_repair");
}
