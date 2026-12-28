// Built only for applications using the optional SDK compositor.
pub fn build() {
    let platform = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    for file in [
        "plugin_draw.c",
        "draw_stage.h",
        "draw_inputs.h",
        "draw_gl.c",
        "draw_gl.h",
        "draw_gl_api.h",
    ] {
        println!("cargo:rerun-if-changed=../modules/client/{file}");
    }
    println!("cargo:rerun-if-env-changed=STREAMING_DRAW_GL");
    println!("cargo:rerun-if-changed=src/native/draw_checked.c");
    let mut draw = cc::Build::new();
    draw.include("../client/include")
        .file("../modules/client/plugin_draw.c")
        .file("src/native/draw_checked.c");
    if platform == "windows" {
        println!("cargo:rustc-link-lib=d3d11");
        println!("cargo:rustc-link-lib=d3dcompiler");
    } else {
        draw.includes(
            pkg_config::Config::new()
                .atleast_version("3.4.0")
                .probe("sdl3")
                .expect("SDL 3 development files")
                .include_paths,
        )
        .file("../modules/client/draw_gl.c");
        // The runtime may already link the player stage with its own GL profile.
        // Keep its exported functions separate even for static linkage.
        for op in ["open", "close", "device", "reset", "draw"] {
            draw.define(
                &format!("m7_gl_{op}"),
                format!("streaming_compositor_gl_{op}").as_str(),
            );
        }
        match platform.as_str() {
            "android" => println!("cargo:rustc-link-lib=GLESv3"),
            "macos" => println!("cargo:rustc-link-lib=framework=OpenGL"),
            _ => {
                let module = match std::env::var("STREAMING_DRAW_GL").as_deref() {
                    Err(_) | Ok("gl") => "gl",
                    Ok("gl21") => {
                        draw.define("M7_GL21", None);
                        "gl"
                    }
                    Ok("gles") => {
                        draw.define("M7_GLES", None);
                        "glesv2"
                    }
                    _ => panic!("expected STREAMING_DRAW_GL=gl, gl21 or gles"),
                };
                draw.includes(
                    pkg_config::probe_library(module)
                        .expect("OpenGL development files")
                        .include_paths,
                );
            }
        }
        println!("cargo:rustc-link-lib=m");
    }
    draw.compile("streaming_compositor");
}
