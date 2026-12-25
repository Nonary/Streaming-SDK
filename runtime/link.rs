// Include this file as the final executable's build script for modular Linux
// builds. Cargo does not forward rustc-link-arg from a library dependency.
fn main() {
    println!("cargo:rerun-if-env-changed=STREAMING_COMMON_LIBRARY");
    if std::env::var_os("STREAMING_COMMON_LIBRARY").is_some()
        && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
    {
        println!("cargo:rustc-link-arg=-Wl,--export-dynamic-symbol=ml_*");
        println!("cargo:rustc-link-arg=-Wl,--export-dynamic-symbol=m7_fsr_line");
    }
}
