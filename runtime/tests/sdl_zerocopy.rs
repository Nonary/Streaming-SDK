//! Correctness tests for zero-copy VideoToolbox pictures drawn by SDL's Metal
//! renderer. Harness-free: SDL must run on the process main thread.
//!
//!     cargo test --release --test sdl_zerocopy -- all       # every test
//!     cargo test --release --test sdl_zerocopy -- faults    # by name
//!
//! Exit 0 pass, 1 fail, 77 skipped (no Metal renderer or no window session).

#[cfg(sdl_surface)]
mod zerocopy;

#[cfg(sdl_surface)]
fn main() -> std::process::ExitCode {
    // The native objects are bundled in the library crate.
    use streaming_client as _;
    zerocopy::main()
}

#[cfg(not(sdl_surface))]
fn main() {
    println!("zerocopy-test all skip this build has no cfg(sdl_surface)");
    if std::env::args().len() > 1 {
        std::process::exit(77);
    }
}
