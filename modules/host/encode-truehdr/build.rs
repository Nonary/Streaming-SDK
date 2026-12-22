fn main() {
    println!("cargo:rerun-if-changed=src/auto_hdr.cpp");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        cc::Build::new()
            .cpp(true)
            .std("c++20")
            .flag_if_supported("/EHsc")
            .file("src/auto_hdr.cpp")
            .compile("streaming_auto_hdr");
        println!("cargo:rustc-link-lib=bcrypt");
    }
}
