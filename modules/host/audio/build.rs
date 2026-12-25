fn main() {
    println!("cargo:rerun-if-changed=native");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let mut objc = cc::Build::new();
    objc.flag("-fobjc-arc").flag("-fblocks");
    objc.clone()
        .file("native/macos/capture.m")
        .compile("vibeshine_desktop_audio");
    // Only unit tests link the offscreen Core Media fixture.
    objc.cargo_metadata(false)
        .file("native/macos/samples.m")
        .compile("vibeshine_audio_samples");
    for framework in ["Foundation", "CoreGraphics", "CoreMedia", "CoreFoundation"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
    println!("cargo:rustc-link-lib=objc");
}
