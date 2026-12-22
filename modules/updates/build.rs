fn main() {
    println!(
        "cargo:rustc-env=MODULE_TARGET={}",
        std::env::var("TARGET").unwrap()
    );
}
