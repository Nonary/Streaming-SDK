//! The host service and its CLI must agree on whether RTSP is available.
use std::env;

fn main() {
    println!("cargo:rerun-if-changed={}", file!());
    println!("cargo:rustc-check-cfg=cfg(moonlight_host)");
    let os = env::var("CARGO_CFG_TARGET_OS").expect("Cargo target OS");
    let arch = env::var("CARGO_CFG_TARGET_ARCH").expect("Cargo target architecture");
    if env::var("CARGO_PKG_NAME").unwrap() == "streaming-host-core"
        && matches!(os.as_str(), "linux" | "macos" | "windows")
    {
        for path in [
            "console-transport/Cargo.toml",
            "console-transport/Cargo.lock",
            "console-transport/src",
        ] {
            println!("cargo:rerun-if-changed={path}");
        }
        let target = env::var("TARGET").unwrap();
        let out = std::path::PathBuf::from(env::var_os("OUT_DIR").unwrap());
        let dir = out.join("transport");
        // A separate dependency graph keeps host code and plugins out of
        // the worker. Its exact bytes are covered by the host signature.
        // The host's signed DLL graph uses prefer-dynamic. This standalone,
        // panic=abort worker must not inherit a dependency on the host's
        // panic_unwind runtime. Preserve the cross sysroot and linker flags.
        let flags = env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
        let flags = flags
            .split('\x1f')
            .filter(|flag| !matches!(*flag, "-Cprefer-dynamic" | "-Cprefer-dynamic=yes"))
            .collect::<Vec<_>>()
            .join("\x1f");
        let status = std::process::Command::new(env::var_os("CARGO").unwrap())
            .env("CARGO_ENCODED_RUSTFLAGS", flags)
            .args([
                "build",
                "--manifest-path",
                "console-transport/Cargo.toml",
                "--release",
                "--locked",
                "--target",
                &target,
                "--target-dir",
            ])
            .arg(&dir)
            .status()
            .expect("build console transport");
        assert!(status.success(), "could not build console transport");
        let name = if os == "windows" {
            "console-transport.exe"
        } else {
            "console-transport"
        };
        std::fs::copy(
            dir.join(target).join("release").join(name),
            out.join("console-transport"),
        )
        .unwrap();
        if os == "macos" {
            println!("cargo:rerun-if-env-changed=SIGN_IDENTITY");
            // Sign before embedding, so the bundle can copy the identical
            // image from the build output without signing it a second time.
            if env::var("HOST").unwrap().ends_with("-apple-darwin") {
                let signer = env::var("SIGN_IDENTITY")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "-".into());
                let status = std::process::Command::new("/usr/bin/codesign")
                    .args([
                        "--force",
                        "--sign",
                        &signer,
                        if signer == "-" {
                            "--timestamp=none"
                        } else {
                            "--timestamp"
                        },
                    ])
                    .arg(out.join("console-transport"))
                    .status()
                    .expect("sign console transport");
                assert!(status.success(), "could not sign console transport");
            }
        }
    }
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
