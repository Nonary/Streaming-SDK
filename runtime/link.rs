// Optional build script for manual modular Linux builds. The SDK's
// distribution.py passes these arguments directly to the final executable.
fn main() {
    println!("cargo:rerun-if-env-changed=STREAMING_COMMON_LIBRARY");
    if std::env::var_os("STREAMING_COMMON_LIBRARY").is_some()
        && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
    {
        for symbol in include_str!("../modules/client-exports.txt").lines() {
            println!("cargo:rustc-link-arg=-Wl,--export-dynamic-symbol={symbol}");
        }
    }
}
