fn main() {
    println!("cargo:rustc-check-cfg=cfg(vibeshine_ffmpeg)");
    println!("cargo:rustc-check-cfg=cfg(vibeshine_ffmpeg_cuda)");
    println!("cargo:rustc-check-cfg=cfg(vibeshine_ffmpeg_dma)");
    println!("cargo:rustc-check-cfg=cfg(vibeshine_ffmpeg_vaapi_rc)");
    println!("cargo:rustc-check-cfg=cfg(vibeshine_ffmpeg_vaapi_dma)");
    println!("cargo:rustc-check-cfg=cfg(vibeshine_ffmpeg_vulkan_dma)");
    println!("cargo:rerun-if-changed=src/ffmpeg/abi.c");
    println!("cargo:rerun-if-changed=src/ffmpeg/abi.h");
    println!("cargo:rerun-if-changed=src/ffmpeg/vaapi_rc.c");
    println!("cargo:rerun-if-changed=src/ffmpeg/vaapi_rc.h");
    println!("cargo:rerun-if-changed=src/ffmpeg/qsv_d3d11.c");
    println!("cargo:rerun-if-changed=src/ffmpeg/amf_main10.c");
    println!("cargo:rerun-if-changed=src/ffmpeg/amf_main10_policy.h");
    println!("cargo:rerun-if-changed=src/ffmpeg/dmabuf.c");
    println!("cargo:rerun-if-changed=src/ffmpeg/dmabuf_vulkan.c");
    println!("cargo:rerun-if-changed=src/ffmpeg/dmabuf_vulkan.h");
    println!("cargo:rerun-if-changed=src/ffmpeg/dmabuf_vulkan_spv.h");
    #[cfg(feature = "ffmpeg")]
    build_ffmpeg();
}

#[cfg(feature = "ffmpeg")]
fn build_ffmpeg() {
    use std::env;

    let names = ["libavcodec", "libavutil", "libswscale"];
    let Ok(libraries) = names
        .iter()
        .map(|name| pkg_config::Config::new().cargo_metadata(false).probe(name))
        .collect::<Result<Vec<_>, _>>()
    else {
        println!(
            "cargo:warning=FFmpeg encoder bindings require libavcodec, libavutil and libswscale development packages"
        );
        return;
    };

    let mut bridge = cc::Build::new();
    bridge.file("src/ffmpeg/abi.c").warnings(true);
    for library in &libraries {
        bridge.includes(&library.include_paths);
    }
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "windows" {
        bridge.file("src/ffmpeg/qsv_d3d11.c");
        // Older FFmpeg builds can expose the codec without shipping the
        // public AMF device context and its AMD SDK includes.
        let helper = "src/ffmpeg/amf_main10.c";
        let mut probe = cc::Build::new();
        probe
            .file(helper)
            .define("VIBE_FFMPEG_AMF_MAIN10", None)
            .cargo_metadata(false)
            .cargo_warnings(false)
            .warnings_into_errors(true);
        for library in &libraries {
            probe.includes(&library.include_paths);
        }
        if probe.try_compile("vibeshine_amf_main10_probe").is_ok() {
            bridge.file(helper).define("VIBE_FFMPEG_AMF_MAIN10", None);
        }
    }
    let linux = target_os == "linux";
    let cuda = (linux && env::var("CARGO_CFG_TARGET_POINTER_WIDTH").as_deref() == Ok("64"))
        .then(|| {
            pkg_config::Config::new()
                .cargo_metadata(false)
                .probe("ffnvcodec")
                .ok()
        })
        .flatten();
    if let Some(cuda) = &cuda {
        bridge.define("VIBE_FFMPEG_CUDA", None);
        bridge.includes(&cuda.include_paths);
        println!("cargo:rustc-cfg=vibeshine_ffmpeg_cuda");
    }
    let vaapi = matches!(target_os.as_str(), "linux" | "freebsd")
        .then(|| {
            pkg_config::Config::new()
                .cargo_metadata(false)
                .atleast_version("1.9.0")
                .probe("libva")
                .ok()
        })
        .flatten();
    let vulkan_api = libraries[1]
        .version
        .split('.')
        .next()
        .and_then(|part| part.parse::<u32>().ok())
        .is_some_and(|major| major >= 60);
    let freebsd_drm = (target_os == "freebsd")
        .then(|| {
            pkg_config::Config::new()
                .cargo_metadata(false)
                .probe("libdrm")
                .ok()
        })
        .flatten();
    let freebsd_dma = freebsd_drm.is_some()
        && pkg_config::Config::new()
            .cargo_metadata(false)
            .probe("gbm")
            .is_ok();
    let vulkan_dma = ((linux || freebsd_dma) && vulkan_api)
        .then(|| {
            pkg_config::Config::new()
                .cargo_metadata(false)
                .probe("vulkan")
                .ok()
        })
        .flatten();
    if let Some(libva) = &vaapi {
        bridge.file("src/ffmpeg/vaapi_rc.c");
        bridge.define("VIBE_FFMPEG_VAAPI_RC", None);
        bridge.includes(&libva.include_paths);
        println!("cargo:rustc-cfg=vibeshine_ffmpeg_vaapi_rc");
    }
    let vaapi_dma = (linux || freebsd_dma) && vaapi.is_some();
    if vaapi_dma {
        bridge.define("VIBE_FFMPEG_VAAPI_DMA", None);
        if let Some(drm) = &freebsd_drm {
            bridge.includes(&drm.include_paths);
        }
        println!("cargo:rustc-cfg=vibeshine_ffmpeg_vaapi_dma");
    }
    if let Some(vulkan) = &vulkan_dma {
        bridge.file("src/ffmpeg/dmabuf_vulkan.c");
        bridge.define("VIBE_FFMPEG_VULKAN_DMA", None);
        bridge.includes(&vulkan.include_paths);
        println!("cargo:rustc-cfg=vibeshine_ffmpeg_vulkan_dma");
    }
    if vaapi_dma || vulkan_dma.is_some() {
        bridge.file("src/ffmpeg/dmabuf.c");
        println!("cargo:rustc-cfg=vibeshine_ffmpeg_dma");
    }
    // Put the shim before its dependency libraries on targets with a one-pass linker.
    bridge.compile("vibeshine_ffmpeg");
    for name in names {
        pkg_config::probe_library(name).expect("FFmpeg pkg-config entries checked above");
    }
    if vaapi.is_some() {
        pkg_config::probe_library("libva").expect("VA-API pkg-config entry checked above");
    }
    if vaapi_dma && freebsd_drm.is_some() {
        pkg_config::probe_library("libdrm").expect("FreeBSD DRM pkg-config entry checked above");
    }
    if target_os == "macos" {
        println!("cargo:rustc-link-lib=framework=CoreVideo");
    }
    println!("cargo:rustc-cfg=vibeshine_ffmpeg");
}
