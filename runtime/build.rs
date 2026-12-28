use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const COMMON: &str = "94c65fd364d17b223f00a8763c9a5d94a66cb8dd";
const ENET: &str = "98dbb897ac4a7208038e0782cddedf89dcf0723a";
const NANORS: &str = "a9b1636f9c98dbfdd0daeaf6982ccd24d1c30f29";

// Build the worker separately from the client so its executable depends only
// on the SDK's minimal system runtime. Embed it for portable and offline use.
// Use the workspace lock but an independent target directory to avoid waiting
// on the parent Cargo process or mixing host and target artifacts.
fn build_worker(root: &Path, windows: bool) {
    println!("cargo:rerun-if-changed=multiseat");
    println!("cargo:rerun-if-changed=launch-sdk");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=Cargo.lock");
    let target = env::var("TARGET").expect("worker target");
    let multiseat = env::var_os("CARGO_FEATURE_MULTISEAT").is_some();
    // The Windows build sets an absolute CARGO_TARGET_DIR. Nesting a second
    // Cargo tree under OUT_DIR exceeds Ninja's path limit during Opus's
    // CMake probes. Keep distinct images for the two feature sets.
    let output = if windows {
        env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| {
                root.ancestors()
                    .find(|p| p.ends_with("build"))
                    .unwrap_or(root)
                    .to_owned()
            })
            .join(if multiseat { "worker-ms" } else { "worker" })
    } else {
        root.join("core-worker")
    };
    let features = if multiseat {
        "worker-image,multiseat"
    } else {
        "worker-image"
    };
    let status = Command::new(env::var_os("CARGO").expect("Cargo"))
        .args([
            "build",
            "--release",
            "--locked",
            "--offline",
            "-p",
            "tsuki-core-worker",
            "--features",
            features,
            "--target",
            &target,
            "--target-dir",
        ])
        .arg(&output)
        .status()
        .expect("build SDK worker");
    assert!(status.success(), "could not build the isolated core worker");
    let exe = if windows {
        "tsuki-core-worker.exe"
    } else {
        "tsuki-core-worker"
    };
    println!(
        "cargo:rustc-env=TSUKI_CORE_IMAGE={}",
        output.join(&target).join("release").join(exe).display()
    );
}

fn main() {
    println!("cargo:rerun-if-env-changed=MOONLIGHT_COMMON_CHECKOUT");
    println!("cargo:rerun-if-changed=native");
    println!("cargo:rerun-if-changed=../modules/client");
    println!("cargo:rerun-if-changed=../client/include");
    let root = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    let source = if let Some(checkout) = env::var_os("MOONLIGHT_COMMON_CHECKOUT") {
        let checkout = PathBuf::from(checkout);
        let source = root.join(format!("common-{COMMON}"));
        export(&checkout, COMMON, &source);
        export(&checkout.join("enet"), ENET, &source.join("enet"));
        export(&checkout.join("nanors"), NANORS, &source.join("nanors"));
        source
    } else {
        println!("cargo:rerun-if-changed=vendor/common");
        PathBuf::from("vendor/common")
    };

    println!("cargo:rerun-if-changed=streaming/include");
    println!("cargo:rerun-if-env-changed=STREAMING_COMMON_LIBRARY");
    let shared_transport = env::var_os("STREAMING_COMMON_LIBRARY").map(PathBuf::from);
    let target = env::var("CARGO_CFG_TARGET_OS").expect("Rust target OS");
    let windows = target == "windows";
    let linux = target == "linux";
    let macos = target == "macos";
    let android = target == "android";
    let sdl_presenter = linux || macos || android;
    let media = sdl_presenter || windows;
    for (cfg, enabled) in [
        ("streaming_media", media),
        ("sdl_presenter", sdl_presenter),
        ("sdl_controllers", media),
        ("legacy_stereo", !windows && !android),
    ] {
        println!("cargo:rustc-check-cfg=cfg({cfg})");
        if enabled {
            println!("cargo:rustc-cfg={cfg}");
        }
    }

    let mut common = cmake::Config::new(&source);
    if android {
        for var in ["ANDROID_ABI", "ANDROID_API", "STREAMING_ANDROID_PREFIX"] {
            println!("cargo:rerun-if-env-changed={var}");
        }
        let prefix = env::var_os("STREAMING_ANDROID_PREFIX")
            .expect("set STREAMING_ANDROID_PREFIX to the Android native dependencies");
        let abi = env::var("ANDROID_ABI").expect("set ANDROID_ABI for the Android target");
        let api = env::var("ANDROID_API").unwrap_or_else(|_| "26".to_owned());
        common
            .define("ANDROID_ABI", abi)
            .define("ANDROID_PLATFORM", format!("android-{api}"))
            .define("ANDROID_SUPPORT_FLEXIBLE_PAGE_SIZES", "ON")
            .define("CMAKE_POLICY_VERSION_MINIMUM", "3.5")
            .define("CMAKE_FIND_ROOT_PATH", &prefix)
            .define("OPENSSL_ROOT_DIR", &prefix);
    }
    let output = common
        .profile("Release")
        .define("BUILD_SHARED_LIBS", "OFF")
        .define("CMAKE_POSITION_INDEPENDENT_CODE", "ON")
        .define("USE_MBEDTLS", "OFF")
        .build_target("moonlight-common-c")
        .build();

    let mut bridge = cc::Build::new();
    bridge
        .define("M7_SESSION_HOOKS", None)
        .include(source.join("src"))
        .include(source.join("enet/include"))
        .include("streaming/include")
        .file("native/session_net.c")
        .file("native/session_clock.c")
        .file("native/transport.c")
        .file("native/wayland_feedback.c");
    println!("cargo:rustc-check-cfg=cfg(linked_decoder)");
    if windows || linux {
        build_worker(&root, windows);
        let shader = root.join("m7_repair_shader.h");
        let generated = Command::new("cmake")
            .arg(if windows {
                "-DM7_WINDOWS=1"
            } else {
                "-DM7_WINDOWS=0"
            })
            .arg(format!("-DM7_OUTPUT={}", shader.display()))
            .args(["-P", "../modules/client/core-repair/shader.cmake"])
            .status()
            .expect("generate the trusted repair shader");
        assert!(generated.success());
        bridge
            .include(&root)
            .include("../modules/client")
            .file("../modules/client/repair_broker.c");
    }
    if linux {
        bridge
            .file("native/local_video.c")
            .file("../plugins/native/plugin_sandbox.c")
            .file("../plugins/native/plugin_worker.c")
            .include("../client/include");
        println!("cargo:rerun-if-changed=../plugins/native");
    }
    if shared_transport.is_none() {
        println!("cargo:rustc-cfg=linked_decoder");
        bridge.file("../modules/client/decoder.c");
    }
    // Zero-copy pictures need the linked decoder. Objective-C with ARC stays
    // apart from the C bridge and its flags.
    println!("cargo:rustc-check-cfg=cfg(sdl_surface)");
    if macos && shared_transport.is_none() {
        println!("cargo:rustc-cfg=sdl_surface");
        let mut surface = cc::Build::new();
        surface.file("native/sdl_surface.m");
        surface
            .flag("-fobjc-arc")
            .includes(sdl_includes(true).unwrap())
            .warnings_into_errors(true)
            .compile("moonlight_sdl_surface");
        for framework in [
            "Foundation",
            "Metal",
            "QuartzCore",
            "CoreVideo",
            "IOSurface",
        ] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
    if media {
        let ds = Path::new("native/dualsense");
        let qt = ds.join("qt/app/streaming/input");
        let mut feedback = cc::Build::new();
        feedback
            .cpp(true)
            .std("c++17")
            .include(ds)
            .include("streaming/include")
            .include(source.join("src"))
            .includes(sdl_includes(true).unwrap())
            .includes(pkg_config::probe_library("opus").unwrap().include_paths)
            .file(ds.join("feedback.cpp"))
            .file(qt.join("dualsensehaptics.cpp"));
        if windows || linux {
            feedback.file(qt.join("dualsensehid.cpp"));
        }
        if windows {
            feedback
                .define("_WIN32_WINNT", "0x0A00")
                .define("WINVER", "0x0A00");
        }
        let alsa = linux
            && pkg_config::Config::new()
                .cargo_metadata(false)
                .probe("alsa")
                .is_ok_and(|lib| {
                    feedback
                        .define("HAVE_DUALSENSE_ALSA", None)
                        .includes(lib.include_paths);
                    true
                });
        feedback.compile("moonlight_dualsense");
        if alsa {
            pkg_config::probe_library("alsa").expect("ALSA link metadata");
        } else if linux {
            println!(
                "cargo:warning=ALSA development files not found; wired DualSense speaker and waveform output will be unavailable"
            );
        }
    }
    if media {
        let mut cpp = cc::Build::new();
        if sdl_presenter {
            cpp.file("native/sdl_timing.cpp");
        }
        if linux || windows {
            cpp.file("../modules/client/pacing_broker.cpp");
        }
        cpp.cpp(true)
            .std("c++17")
            .flag_if_supported("-O2")
            .file("native/stream_stats.cpp")
            .includes(
                pkg_config::probe_library("libavutil")
                    .unwrap()
                    .include_paths,
            )
            .compile("moonlight_stream_stats");
    }
    if sdl_presenter {
        // The repair broker stays in the runtime when a modular build moves
        // the SDL HUD and drawing code into the shared renderer.
        if linux {
            bridge.includes(
                pkg_config::probe_library("gl")
                    .expect("OpenGL development files")
                    .include_paths,
            );
        }
        if shared_transport.is_none() {
            bridge
                .file("native/sdl_hud.c")
                .file("../modules/client/draw_gl.c");
            if macos {
                println!("cargo:rustc-link-lib=framework=OpenGL");
                println!("cargo:rustc-link-lib=framework=VideoToolbox");
            } else if android {
                println!("cargo:rustc-link-lib=GLESv3");
                println!("cargo:rustc-link-lib=android");
                println!("cargo:rustc-link-lib=log");
            }
        }
        bridge.includes(sdl_includes(true).unwrap()).includes(
            pkg_config::probe_library("freetype2")
                .unwrap()
                .include_paths,
        );
    }
    if windows {
        bridge.define("M7_DXGI_BROKER", None).file("native/dxgi.c");
        bridge.includes(sdl_includes(true).unwrap()).includes(
            pkg_config::probe_library("libswscale")
                .unwrap()
                .include_paths,
        );
    }
    println!("cargo:rerun-if-env-changed=M7_PYRO_LIB_DIR");
    println!("cargo:rustc-check-cfg=cfg(linux_pyrowave)");
    let pyro = if linux { linux_pyrowave(&root) } else { None };
    if let Some(dir) = &pyro {
        assert!(
            dir.is_absolute() && dir.join("libm7pyro.a").is_file(),
            "M7_PYRO_LIB_DIR must point at the built Linux PyroWave archive"
        );
        println!(
            "cargo:rerun-if-changed={}",
            dir.join("libm7pyro.a").display()
        );
        println!("cargo:rustc-cfg=linux_pyrowave");
        bridge.define("M7_STATIC_PYRO", None);
    }
    let wayland = linux && add_wayland_feedback(&mut bridge, &root);
    for module in ["libavcodec", "libavutil", "libswscale"] {
        let info = pkg_config::Config::new()
            .cargo_metadata(false)
            .probe(module)
            .unwrap_or_else(|error| panic!("{module}: {error}"));
        for dir in info.include_paths {
            bridge.include(dir);
        }
    }
    bridge.warnings_into_errors(true).compile("tsuki_native");
    if let Some(transport) = &shared_transport {
        let target = transport.parent().unwrap();
        println!("cargo:rerun-if-changed=../modules/build-media.py");
        let mut media = Command::new("python3");
        media
            .args(["-B", "../modules/build-media.py"])
            .arg(target)
            .arg("native/sdl_hud.c");
        if let Some(dir) = pyro {
            media.arg(dir.join("libm7pyro.a"));
        }
        assert!(media.status().expect("build media modules").success());
        println!("cargo:rustc-link-search=native={}", target.display());
        println!("cargo:rustc-link-lib=dylib=streaming_render");
        println!("cargo:rustc-link-lib=dylib=streaming_decode");
        for symbol in include_str!("../modules/client-exports.txt").lines() {
            println!("cargo:rustc-link-arg=-Wl,--export-dynamic-symbol={symbol}");
        }
    } else if let Some(dir) = pyro {
        println!("cargo:rustc-link-search=native={}", dir.display());
        println!("cargo:rustc-link-lib=static=m7pyro");
        println!("cargo:rustc-link-lib=stdc++");
    }
    if wayland {
        pkg_config::probe_library("wayland-client").expect("Wayland client link metadata");
    }
    if let Some(file) = shared_transport {
        assert!(
            linux && file.is_absolute(),
            "modular transport requires a Linux package path"
        );
        // Keep ENet and Common-C globals together in one transport implementation.
        let dir = file.parent().unwrap();
        fs::create_dir_all(dir).unwrap();
        let status = cc::Build::new()
            .get_compiler()
            .to_command()
            .args([
                "-shared",
                "-Wl,-z,defs",
                "-Wl,-soname,libmoonlight-common-c.so",
                "-Wl,--whole-archive",
            ])
            .arg(output.join("build/libmoonlight-common-c.a"))
            .arg(output.join("build/enet/libenet.a"))
            .args([
                "-Wl,--no-whole-archive",
                "-lcrypto",
                "-pthread",
                "-lm",
                "-o",
            ])
            .arg(&file)
            .status()
            .expect("link transport");
        assert!(status.success(), "linking modular Common-C failed");
        println!("cargo:rustc-link-search=native={}", dir.display());
        println!("cargo:rustc-link-lib=dylib=moonlight-common-c");
    } else {
        for (subdir, library) in [("build", "moonlight-common-c"), ("build/enet", "enet")] {
            println!(
                "cargo:rustc-link-search=native={}",
                output.join(subdir).display()
            );
            println!("cargo:rustc-link-lib=static={library}");
        }
    }
    // MinGW resolves these import libraries from left to right. Both
    // the native bridge and common-c must precede them in test executables.
    if windows {
        for lib in [
            "ws2_32",
            "winmm",
            "d3d11",
            "d3dcompiler_47",
            "dxgi",
            "dxguid",
            "gdi32",
            "xinput9_1_0",
            "cfgmgr32",
            "hid",
            "ole32",
            "uuid",
        ] {
            println!("cargo:rustc-link-lib={lib}");
        }
    }
    for module in ["openssl", "libavcodec", "libavutil", "libswscale", "opus"] {
        pkg_config::probe_library(module).unwrap_or_else(|error| panic!("{module}: {error}"));
    }
}

// Some packages also list an SDL2 directory in sdl3.pc. Leave it out, so that
// a leftover SDL 2 include fails instead of mixing the two APIs.
fn sdl_includes(link: bool) -> Result<Vec<PathBuf>, pkg_config::Error> {
    let mut paths = pkg_config::Config::new()
        .cargo_metadata(link)
        .atleast_version("3.4.0")
        .probe("sdl3")?
        .include_paths;
    paths.retain(|path| !path.ends_with("SDL2"));
    Ok(paths)
}

fn add_wayland_feedback(bridge: &mut cc::Build, root: &Path) -> bool {
    let Ok(wayland) = pkg_config::Config::new()
        .cargo_metadata(false)
        .probe("wayland-client")
    else {
        return false;
    };
    let Ok(sdl) = sdl_includes(false) else {
        return false;
    };
    if !Command::new("wayland-scanner")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
    {
        return false;
    }
    for (kind, name) in [
        ("client-header", "presentation-time-client.h"),
        ("private-code", "presentation-time.c"),
    ] {
        let status = Command::new("wayland-scanner")
            .args([kind, "native/protocols/presentation-time.xml"])
            .arg(root.join(name))
            .status()
            .expect("run wayland-scanner");
        assert!(status.success(), "generate presentation-time {kind}");
    }
    for (kind, name) in [
        ("client-header", "commit-timing-client.h"),
        ("private-code", "commit-timing.c"),
    ] {
        assert!(
            Command::new("wayland-scanner")
                .args([kind, "native/protocols/commit-timing-v1.xml"])
                .arg(root.join(name))
                .status()
                .expect("run wayland-scanner")
                .success()
        );
    }
    bridge
        .file(root.join("commit-timing.c"))
        .define("MOONLIGHT_WAYLAND_FEEDBACK", None)
        .includes(wayland.include_paths)
        .includes(sdl)
        .include(root)
        .file(root.join("presentation-time.c"));
    true
}

// The client ships the decoder. A packaging build can still supply its own
// archive or set M7_PYRO_LIB_DIR to the empty string for a standard-only build.
fn linux_pyrowave(out: &Path) -> Option<PathBuf> {
    if let Some(dir) = env::var_os("M7_PYRO_LIB_DIR") {
        return (!dir.is_empty()).then(|| PathBuf::from(dir));
    }
    println!("cargo:rerun-if-env-changed=MOONLIGHT_QT");
    let client = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR")?);
    let qt = env::var_os("MOONLIGHT_QT")
        .map(PathBuf::from)
        .unwrap_or_else(|| client.join("vendor/pyro"));
    let qt = std::path::absolute(qt).expect("resolve Moonlight Qt path");
    let sources = qt.join("pyrowave");
    let framing = qt.join("app/streaming/video/pyrowave");
    for path in [&sources, &framing, &qt.join("third-party/lz4")] {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    if !sources.join("pyrowave/Granite/vulkan/device.cpp").is_file()
        || !framing.join("pyrowaveframing.cpp").is_file()
        || env::var_os("HOST") != env::var_os("TARGET")
        || ["qmake6", "glslangValidator", "make"]
            .iter()
            .any(|tool| Command::new(tool).arg("--version").output().is_err())
    {
        println!(
            "cargo:warning=Building standard codecs only. Native Linux PyroWave needs the bundled codec sources, qmake6, glslangValidator and make, or a prebuilt M7_PYRO_LIB_DIR."
        );
        return None;
    }
    let build = out.join(if env::var_os("STREAMING_COMMON_LIBRARY").is_some() {
        "pyrowave-modular"
    } else {
        "pyrowave"
    });
    fs::create_dir_all(&build).expect("create PyroWave build directory");
    let status = Command::new("qmake6")
        .current_dir(&build)
        .arg(client.join("../modules/client/pyro/linux.pro"))
        .arg(format!("MOONLIGHT_QT={}", qt.display()))
        .arg(if env::var_os("STREAMING_COMMON_LIBRARY").is_some() {
            "STREAMING_SHARED=1"
        } else {
            "STREAMING_SHARED=0"
        })
        .status()
        .expect("configure PyroWave");
    assert!(
        status.success(),
        "configuring the Linux PyroWave decoder failed"
    );
    let jobs = env::var("NUM_JOBS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, 10);
    let status = Command::new("make")
        .current_dir(&build)
        .args([&format!("-j{jobs}"), "libm7pyro.a"])
        .status()
        .expect("build PyroWave");
    assert!(
        status.success(),
        "building the Linux PyroWave decoder failed"
    );
    Some(build)
}

fn export(repo: &Path, revision: &str, destination: &Path) {
    fs::create_dir_all(destination).expect("native dependency output directory");
    let archive = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["archive", "--format=tar", revision])
        .output()
        .expect("run git archive");
    assert!(
        archive.status.success(),
        "could not export pinned object {revision} from {}: {}",
        repo.display(),
        String::from_utf8_lossy(&archive.stderr)
    );
    let mut tar = Command::new("tar")
        .arg("-xf")
        .arg("-")
        .arg("-C")
        .arg(destination)
        .stdin(Stdio::piped())
        .spawn()
        .expect("run tar");
    tar.stdin
        .take()
        .expect("tar input")
        .write_all(&archive.stdout)
        .expect("send pinned archive");
    assert!(
        tar.wait().expect("tar outcome").success(),
        "unpack {revision}"
    );
}
