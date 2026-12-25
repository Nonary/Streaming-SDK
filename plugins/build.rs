fn main() {
    println!("cargo:rerun-if-changed=native/pacing_loader.c");
    println!("cargo:rerun-if-changed=../client/include");
    if std::env::var("CARGO_CFG_TARGET_POINTER_WIDTH").as_deref() != Ok("64") {
        return;
    }
    cc::Build::new()
        .file("native/pacing_loader.c")
        .compile("streaming_pacing_loader");
    if matches!(
        std::env::var("CARGO_CFG_TARGET_OS").as_deref(),
        Ok("linux" | "android")
    ) {
        println!("cargo:rustc-link-lib=dl");
    }
}
