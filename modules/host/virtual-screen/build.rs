use std::env;

fn main() {
    println!("cargo:rustc-check-cfg=cfg(vibeshine_capture_snapshot)");
    println!("cargo:rerun-if-changed=src/snapshot_native.c");
    println!("cargo:rerun-if-changed=src/snapshot_native.h");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let names = ["egl", "gbm", "glesv2", "libdrm"];
    let Ok(libraries) = names
        .iter()
        .map(|name| pkg_config::Config::new().cargo_metadata(false).probe(name))
        .collect::<Result<Vec<_>, _>>()
    else {
        return;
    };
    let mut bridge = cc::Build::new();
    bridge
        .file("src/snapshot_native.c")
        .flag_if_supported("-std=c11");
    for library in libraries {
        bridge.includes(library.include_paths);
    }
    bridge.compile("vibeshine_capture_snapshot");
    for name in names {
        pkg_config::probe_library(name).expect("GPU snapshot dependencies checked above");
    }
    println!("cargo:rustc-cfg=vibeshine_capture_snapshot");
}
