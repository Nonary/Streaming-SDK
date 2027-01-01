//! Playback end of the client viewer_worker offscreen test. Only the device,
//! game and samples are synthetic. Every decision comes from the independent
//! launcher pipe. Each approved plugin runs behind the real worker transport.
use super::*;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use surface::{channel, dot, menu_line, render};

#[path = "lifecycle.rs"]
mod lifecycle;

const TIMEOUT: Duration = Duration::from_secs(10);

impl Hook {
    fn playback(manager: &Arc<Manager>, state: &Arc<Viewer>, name: &str) -> Result<Self> {
        let mut hook = Self::connect(manager, state, &format!("core.session-hooks.{name}"), true)?;
        hook.scope.test_manager(manager.clone());
        let start = Instant::now();
        while !hook.scope.test_connected() {
            assert!(start.elapsed() < TIMEOUT, "no greeting from launcher");
            thread::sleep(Duration::from_millis(5));
        }
        Ok(hook)
    }

    fn reviewed(&mut self, now: u64, expected: &str, approved: bool) {
        assert_eq!(self.poll(now, expected), 0);
        assert!(self.scope.waiting(), "missing {expected} dialog");
        let start = Instant::now();
        loop {
            if let Some((tag, reply)) = self.scope.complete(&self.stop) {
                assert_eq!(reply.is_some(), approved, "{expected} decision");
                self.active
                    .result(tag, approved, reply.as_deref().unwrap_or_default());
                return;
            }
            assert!(start.elapsed() < TIMEOUT, "no decision for {expected}");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn menu(root: &Path) -> Result<()> {
    let (_tmp, manager) = packages(root, [("beacon", true), ("palette", true)])?;
    let state = Arc::new(Viewer::default());
    let mut overlays = surface::filters(&manager, true, 2)?;
    let mut keys = open::<Desktop>(&manager, Slot::Desktop, "core.desktop-input.palette", true)?;
    let mut beacon = Hook::playback(&manager, &state, "beacon")?;
    let mut palette = Hook::playback(&manager, &state, "palette")?;
    assert!(!Arc::ptr_eq(&channel(&beacon), &channel(&palette)));
    beacon.reviewed(1000, "snapshot", true);
    assert!(beacon.poll(51000, "contribute") > 0);
    assert!(beacon.poll(101000, "snapshot") > 0);
    palette.reviewed(120000, "snapshot", true);
    let before = render(&mut overlays)?;
    assert_eq!((menu_line(&before, true), dot(&before)), (75, 21));
    command(&mut keys, Scancode::F5);
    palette.reviewed(170000, "activate", false);
    // Continue polling through the real two-second cooldown. Neither the row
    // nor the selection token can gain a longer lifetime for this test.
    let start = Instant::now();
    let mut now = 170000;
    while start.elapsed() < Duration::from_millis(2050) {
        thread::sleep(Duration::from_millis(50));
        now += 50000;
        assert!(beacon.poll(now, "snapshot") > 0);
        assert!(palette.poll(now, "snapshot") > 0);
        let denied = render(&mut overlays)?;
        assert_eq!((menu_line(&denied, true), dot(&denied)), (75, 21));
    }
    command(&mut keys, Scancode::F5);
    palette.reviewed(now + 50000, "activate", true);
    assert_eq!(dot(&render(&mut overlays)?), 21); // Until delivery.
    assert!(beacon.poll(now + 100000, "snapshot") > 0);
    assert_eq!(dot(&render(&mut overlays)?), 0);
    assert!(beacon.poll(now + 150000, "withdraw") > 0);
    assert!(palette.poll(now + 200000, "snapshot") > 0);
    let after = render(&mut overlays)?;
    assert_eq!((menu_line(&after, false), dot(&after)), (0, 0));
    assert!(!state.visible());
    println!("test-effects menu denied=75+21 approved=0+0 graph=false");
    Ok(())
}

fn graphs(root: &Path) -> Result<()> {
    let (_tmp, manager) = packages(root, [("controls", true), ("meter", true)])?;
    let state = Arc::new(Viewer::default());
    let mut picture =
        open::<VideoFilter>(&manager, Slot::VideoFilter, "core.video-filter.meter", true)?;
    let mut keys = open::<Desktop>(&manager, Slot::Desktop, "core.desktop-input.controls", true)?;
    let mut controls = Hook::playback(&manager, &state, "controls")?;
    let mut meter = Hook::playback(&manager, &state, "meter")?;
    assert!(!Arc::ptr_eq(&channel(&controls), &channel(&meter)));
    controls.reviewed(1000, "snapshot", true);
    meter.active.dispatch(arrival(1));
    meter.reviewed(2000, "snapshot", true);
    let blank = vec![16; 64 * 16 * 3 / 2];
    assert_eq!(frame(&mut picture)?, blank);

    for (n, approved) in [false, true].into_iter().enumerate() {
        if n != 0 {
            thread::sleep(Duration::from_millis(2050));
        }
        let now = n as u64 * 2100000 + 3000;
        command(&mut keys, Scancode::F6);
        controls.reviewed(now, "settings", approved);
        assert_eq!(state.visible(), approved);
        assert!(meter.poll(now + 1000, "snapshot") > 0);
        if !approved {
            assert_eq!(frame(&mut picture)?, blank);
        }
    }
    // These widths come from three independent synthetic observations.
    state.pacing(PacingDetail {
        id: 12,
        submitted_us: 10000,
        buffer_us: 5000,
        ..Default::default()
    });
    state.audio(AudioMetrics {
        sequence: 9,
        request_us: 5000,
        buffered_us: 11000,
        ..Default::default()
    });
    assert!(meter.poll(2200000, "snapshot") > 0);
    let mut expected = blank.clone();
    for (row, width) in [(0, 7), (4, 5), (8, 11)] {
        for y in row..row + 3 {
            expected[y * 64..y * 64 + width].fill(205);
        }
    }
    assert_eq!(frame(&mut picture)?, expected);
    assert!(controls.poll(2250000, "snapshot") > 0);
    command(&mut keys, Scancode::F8);
    assert!(controls.poll(2300000, "visibility") > 0);
    assert!(!state.visible());
    assert!(meter.poll(2350000, "snapshot") > 0);
    assert_eq!(frame(&mut picture)?, blank);
    state.toggle();
    assert!(meter.poll(2400000, "snapshot") > 0);
    assert_eq!(frame(&mut picture)?, expected);

    // A setting change is a permission grant, decided at install/update:
    // it applies without a prompt.
    thread::sleep(Duration::from_millis(2050));
    {
        let now = 4500000u64;
        assert!(controls.poll(now, "snapshot") > 0);
        command(&mut keys, Scancode::F11);
        controls.reviewed(now + 50000, "set", true);
        let saved = manager.preferences().arrange(Slot::VideoFilter)?;
        assert_eq!(saved.plugins[0].config["brightness"], 112);
        assert_eq!(frame(&mut picture)?[0], 112);
    }
    println!(
        "test-effects graph denied=blank approved=7+5+11 menu=off keyboard=on brightness=112"
    );
    Ok(())
}

#[test]
#[ignore = "requires the client offscreen viewer_worker launcher and a C11 compiler"]
fn qt_confirmed_worker_playback() -> Result<()> {
    assert!(std::env::var_os("STREAMING_VIEWER_TEST_RUNTIME").is_some());
    let tmp = tempfile::tempdir()?;
    build_examples(tmp.path())?;
    println!(); // Separate the libtest heading from line-based launcher records.
    for name in ["beacon", "palette", "controls", "meter"] {
        for file in fs::read_dir(tmp.path().join(name).join("core-plugins"))? {
            let path = file?.path();
            if path
                .extension()
                .is_some_and(|x| x == std::env::consts::DLL_EXTENSION)
            {
                let digest = openssl::sha::sha256(&fs::read(&path)?);
                println!("test-image {name} {}", hex::encode(digest));
            }
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    crate::viewer::listen(stop.clone())?;
    menu(tmp.path())?;
    graphs(tmp.path())?;
    assert!(!stop.load(Ordering::Acquire));
    Ok(())
}
