//! Runner: tests selectable by name, one PASS/FAIL line each.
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

/// What a test measured: the largest per-channel error (None where the test
/// compares no pixels) and a short note.
#[derive(Default)]
pub struct Measured {
    pub error: Option<u8>,
    pub note: String,
}

/// A test failure keeps whatever had been measured.
pub struct Failure {
    pub error: Option<u8>,
    pub why: String,
}

impl From<String> for Failure {
    fn from(why: String) -> Self {
        Failure { error: None, why }
    }
}

type Test = fn() -> Result<Measured, Failure>;

/// Name, tolerance text, watchdog seconds, body.
const TESTS: [(&str, &str, u64, Test); 7] = [
    ("reference", "+-1", 180, tests::reference),
    ("parity", "+-2", 240, tests::parity),
    ("faults", "-", 60, tests::faults),
    ("leases", "-", 180, tests::leases),
    ("window", "+-1", 240, tests::window),
    ("hud", "+-1", 90, tests::hud),
    ("validation", "-", 900, tests::validation),
];

static DEADLINE: AtomicU64 = AtomicU64::new(u64::MAX);

fn watchdog() {
    let start = Instant::now();
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(500));
        if start.elapsed().as_secs() >= DEADLINE.load(Ordering::Relaxed) {
            println!("FAIL (watchdog) the running test hung");
            unsafe { libc::_exit(3) }
        }
    });
}

pub fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).filter(|a| !a.starts_with('-')).collect();
    // Children of the validation test, run under `leaks`.
    match args.first().map(String::as_str) {
        Some("leaks-run") => return tests::leaks_run(true),
        Some("leaks-base") => return tests::leaks_run(false),
        _ => {}
    }
    // These open, resize and minimise windows, so a plain `cargo test` skips them.
    if args.is_empty() {
        println!("metal_direct: skipped, name a test or `all`; names are {:?}", TESTS.map(|t| t.0));
        return ExitCode::SUCCESS;
    }
    let selected: Vec<_> = TESTS.iter()
        .filter(|t| args.iter().any(|a| a == t.0 || a == "all"))
        .collect();
    if selected.is_empty() {
        println!("metal_direct: NOTHING RUN, no test named {args:?}; names are {:?}",
                 TESTS.map(|t| t.0));
        return ExitCode::FAILURE;
    }
    watchdog();
    let start = Instant::now();
    let mut failed = 0;
    for (name, tolerance, seconds, test) in &selected {
        DEADLINE.store(start.elapsed().as_secs() + seconds, Ordering::Relaxed);
        let shown = |e: Option<u8>| e.map_or("n/a".into(), |e| e.to_string());
        match test() {
            Ok(m) => println!("PASS {name:<10} max_error={} tolerance={tolerance} {}",
                              shown(m.error), m.note),
            Err(f) => {
                failed += 1;
                println!("FAIL {name:<10} max_error={} tolerance={tolerance} {}",
                         shown(f.error), f.why.replace('\n', " | "));
            }
        }
    }
    println!("metal_direct: {} passed, {failed} failed", selected.len() - failed);
    if failed == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
