//! Runner: tests selectable by name, one result line each.
mod fallback;
mod ffi;
mod pattern;
mod reference;
mod sdl;
mod tests;

use std::{
    env,
    process::ExitCode,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

/// Ok is the measured detail, Err what broke (with what was measured).
pub type Outcome = Result<String, String>;
/// Prefix of an Err that means the test could not run.
pub const SKIP: &str = "skip:";

/// Name, watchdog seconds, body.
const TESTS: [(&str, u64, fn() -> Outcome); 14] = [
    ("colour", 120, tests::colour),
    ("scale", 60, tests::scale),
    ("stress", 420, tests::stress),
    ("lease-order", 60, tests::lease_order),
    ("faults", 60, tests::faults),
    ("fallback", 240, fallback::fallback),
    ("hud", 60, tests::hud),
    ("resize", 180, tests::resize),
    ("occluded", 90, tests::occluded),
    ("flush", 120, tests::flush),
    ("dropped", 90, tests::dropped),
    ("intermittent", 90, tests::intermittent),
    ("leaks", 240, tests::leaks),
    ("validation", 420, tests::validation),
];

static DEADLINE: AtomicU64 = AtomicU64::new(u64::MAX);

fn watchdog() {
    let start = Instant::now();
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_millis(500));
            if start.elapsed().as_secs() >= DEADLINE.load(Ordering::Relaxed) {
                println!("zerocopy-test watchdog fail the running test hung");
                unsafe { libc::_exit(1) }
            }
        }
    });
}

pub fn main() -> ExitCode {
    // The fallback test's child is the player, with its own arguments.
    if env::var_os(fallback::PLAY).is_some() {
        return fallback::child();
    }
    let args: Vec<String> = env::args()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .collect();
    // Children of the tests that need their own process.
    match args.first().map(String::as_str) {
        Some("leaks-run") => return tests::leaks_child(true),
        Some("leaks-base") => return tests::leaks_child(false),
        Some("child-dropped") => return tests::child(tests::dropped_child()),
        Some("child-intermittent") => return tests::child(tests::intermittent_child()),
        _ => {}
    }
    // These open, resize and minimise windows, so a plain `cargo test` skips them.
    if args.is_empty() {
        println!(
            "zerocopy-test all skip name a test or `all`: {:?}",
            TESTS.map(|t| t.0)
        );
        return ExitCode::SUCCESS;
    }
    if let Some(bad) = args
        .iter()
        .find(|a| *a != "all" && !TESTS.iter().any(|t| t.0 == *a))
    {
        println!("zerocopy-test {bad} fail no such test");
        return ExitCode::FAILURE;
    }
    if let Err(why) = sdl::probe() {
        println!("zerocopy-test all skip {why}");
        return ExitCode::from(77);
    }
    watchdog();
    let start = Instant::now();
    let (mut run, mut failed, mut skipped) = (0, 0, 0);
    for (name, seconds, test) in TESTS {
        if !args.iter().any(|a| a == name || a == "all") {
            continue;
        }
        DEADLINE.store(start.elapsed().as_secs() + seconds, Ordering::Relaxed);
        let began = Instant::now();
        let result = test();
        let took = began.elapsed().as_secs_f64();
        run += 1;
        match result {
            Ok(detail) => println!("zerocopy-test {name} pass {detail} [{took:.1}s]"),
            Err(why) if why.starts_with(SKIP) => {
                skipped += 1;
                println!("zerocopy-test {name} skip {}", &why[SKIP.len()..]);
            }
            Err(why) => {
                failed += 1;
                println!(
                    "zerocopy-test {name} fail {} [{took:.1}s]",
                    why.replace('\n', " | ")
                );
            }
        }
    }
    println!(
        "zerocopy-tests: {} passed, {failed} failed, {skipped} skipped in {:.0}s",
        run - failed - skipped,
        start.elapsed().as_secs_f64()
    );
    match (failed, skipped == run) {
        (0, true) => ExitCode::from(77),
        (0, false) => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}
