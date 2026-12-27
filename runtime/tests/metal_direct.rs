//! Correctness tests for the zero-copy VideoToolbox-to-Metal path.
//! Harness-free: SDL must run on the process main thread.
//!
//!     cargo test --release --test metal_direct -- all       # every test
//!     cargo test --release --test metal_direct -- faults    # by name

#[cfg(metal_direct)]
mod metal;

#[cfg(metal_direct)]
fn main() -> std::process::ExitCode {
    // The native objects are bundled in the library crate.
    use streaming_client as _;
    metal::main()
}

#[cfg(not(metal_direct))]
fn main() {
    println!("metal_direct: skipped, this build has no cfg(metal_direct)");
}
