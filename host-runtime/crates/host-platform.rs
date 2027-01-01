//! The host service and its CLI must agree on whether RTSP is available.
use std::env;

fn main() {
    println!("cargo:rerun-if-changed={}", file!());
    println!("cargo:rustc-check-cfg=cfg(moonlight_host)");
    let os = env::var("CARGO_CFG_TARGET_OS").expect("Cargo target OS");
    let arch = env::var("CARGO_CFG_TARGET_ARCH").expect("Cargo target architecture");
    if os == "linux" && env::var("CARGO_PKG_NAME").unwrap() == "streaming-host-core" {
        let source = "src/admin/console_worker.c";
        println!("cargo:rerun-if-changed={source}");
        println!("cargo:rerun-if-env-changed=CC");
        let output =
            std::path::PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("console-worker");
        let compiler = env::var_os("CC").unwrap_or_else(|| "cc".into());
        let status = std::process::Command::new(compiler)
            .args([
                "-std=c11",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-O2",
                "-static-pie",
                "-fstack-protector-strong",
                "-D_FORTIFY_SOURCE=2",
                "-Wl,-z,relro,-z,now",
                "-s",
                source,
                "-o",
            ])
            .arg(output)
            .status()
            .expect("build the confined console worker");
        assert!(status.success(), "could not build console worker");
    }
    if matches!(os.as_str(), "linux" | "macos") || (os == "windows" && arch == "x86_64") {
        println!("cargo:rustc-cfg=moonlight_host");
    }
}
