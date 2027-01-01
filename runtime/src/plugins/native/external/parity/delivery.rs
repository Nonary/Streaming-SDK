//! Exercise the focused router through to its session sink. The only window
//! belongs to a private dummy SDL driver. No OS events or network sends.
use super::*;
use crate::desktop::{Capture, Intent, Link};
use sdl2::{
    event::Event,
    keyboard::{Keycode, Mod, Scancode},
    mouse::MouseState,
};
use serde_json::json;
use std::sync::{Arc, Mutex};

fn key(scan: Scancode, down: bool, ctrl: bool) -> Event {
    let scancode = Some(scan);
    let keycode = Keycode::from_scancode(scan);
    let keymod = if ctrl { Mod::LCTRLMOD } else { Mod::NOMOD };
    if down {
        Event::KeyDown {
            timestamp: 0,
            window_id: 1,
            keycode,
            scancode,
            keymod,
            repeat: false,
        }
    } else {
        Event::KeyUp {
            timestamp: 0,
            window_id: 1,
            keycode,
            scancode,
            keymod,
            repeat: false,
        }
    }
}

fn delivery(root: &Path, sandbox: bool) -> Result<()> {
    let sdl = sdl2::init()?;
    let video = sdl.video()?;
    assert_eq!(video.current_video_driver(), "dummy");
    let window = video.window("Synthetic focused viewer", 320, 240).build()?;
    assert!(window.has_input_focus());
    let sent = Arc::new(Mutex::new(Vec::new()));
    let receiver = sent.clone();
    let link = Link::new(
        move |report| {
            receiver
                .lock()
                .unwrap()
                .push(serde_json::to_value(report).unwrap());
            true
        },
        || false,
        true,
    );
    let live = link.open();
    let slot = Slot::Desktop;
    let authorize: abi::Authorize = if sandbox { isolated } else { dispatch };
    // SAFETY: trusted mode loads only our freshly compiled test package.
    // Isolated mode receives the host's restricted callback table.
    let arranged = slot.arranged(root, &[])?;
    let loaded = unsafe { abi::Factories::load_with(slot, arranged, Some(authorize))? };
    let mappers = Factories::<Desktop>(loaded, PhantomData).desktop()?;
    let index = mappers.running().next().unwrap();
    assert_eq!(mappers[index].id(), "core.desktop-input.delivery");
    assert_eq!(
        super::super::image_digest(mappers[index].module()).is_some(),
        sandbox
    );
    let grants = if let Some(digest) = super::super::image_digest(mappers[index].module()) {
        let entry = format!("{}:{}", mappers[index].id(), hex::encode(digest));
        assert!(!mappers[index].shortcut_active(11, ""));
        assert!(!mappers[index].shortcut_active(11, &format!("{entry}:hide-stats")));
        assert!(!mappers[index].shortcut_active(11, &format!("{entry}0:show-stats")));
        ["show-stats", "hide-stats", "borderless", "windowed"]
            .map(|name| format!("{entry}:{name}"))
            .join(",")
    } else {
        String::new()
    };
    let observed_window = window.clone();
    let mut viewer = Capture::new(link, window, Intent::default(), mappers);
    viewer.shortcut_grants = grants;
    viewer.sync();
    assert!(viewer.input_focused());
    for down in [true, false] {
        assert!(viewer.event(&key(Scancode::A, down, false)));
    }
    let motion = Event::MouseMotion {
        timestamp: 0,
        window_id: 1,
        which: 1,
        mousestate: MouseState::from_sdl_state(0),
        x: 120,
        y: 95,
        xrel: 3,
        yrel: -7,
    };
    assert!(viewer.event(&motion));
    for down in [true, false] {
        assert!(viewer.event(&key(Scancode::M, down, true)));
    }
    assert_eq!(viewer.take_actions(), 1);
    assert_eq!(viewer.take_actions(), 0);
    for down in [true, false] {
        assert!(viewer.event(&key(Scancode::M, down, false)));
    }
    assert_eq!(viewer.take_actions(), 0);
    let state = crate::viewer::Viewer::default();
    for (code, visible) in [
        (Scancode::H, true),
        (Scancode::H, true),
        (Scancode::I, false),
        (Scancode::I, false),
    ] {
        for down in [true, false] {
            assert!(viewer.event(&key(code, down, true)));
            viewer.apply_shortcut(&state);
            assert_eq!(state.visible(), visible);
        }
    }
    use sdl2::video::FullscreenType;
    for (code, target) in [
        (Scancode::K, FullscreenType::Desktop),
        (Scancode::J, FullscreenType::Off),
    ] {
        for down in [true, false] {
            assert!(viewer.event(&key(code, down, true)));
            viewer.apply_shortcut(&state);
            assert_eq!(observed_window.fullscreen_state(), target);
        }
    }
    // A request queued before suspension cannot be replayed after refocus.
    assert!(viewer.event(&key(Scancode::H, true, true)));
    viewer.event(&Event::AppWillEnterBackground { timestamp: 0 });
    viewer.event(&Event::AppDidEnterForeground { timestamp: 0 });
    viewer.apply_shortcut(&state);
    assert!(!state.visible());
    eprintln!(
        "isolated={sandbox} explicit stats show/show/hide/hide and focus cancellation checked"
    );
    let mut expected = vec![
        json!({"kind":"key","code":90,"down":true,"modifiers":0}),
        json!({"kind":"key","code":90,"down":false,"modifiers":0}),
        json!({"kind":"move","x":6,"y":7}),
        json!({"kind":"key","code":77,"down":true,"modifiers":0}),
        json!({"kind":"key","code":77,"down":false,"modifiers":0}),
    ];
    assert_eq!(*sent.lock().unwrap(), expected);
    // Losing focus while a remapped key is pressed must release the mapped
    // destination once, and prevent new reports and shortcuts.
    assert!(viewer.event(&key(Scancode::A, true, false)));
    viewer.event(&Event::AppWillEnterBackground { timestamp: 0 });
    assert!(!viewer.input_focused());
    expected.extend_from_within(..2);
    for blocked in [
        &motion,
        &key(Scancode::A, true, false),
        &key(Scancode::M, true, true),
    ] {
        assert!(!viewer.event(blocked));
    }
    assert_eq!(viewer.take_actions(), 0);
    assert_eq!(*sent.lock().unwrap(), expected);
    viewer.event(&Event::AppDidEnterForeground { timestamp: 0 });
    assert!(viewer.event(&motion));
    expected.push(json!({"kind":"move","x":6,"y":7}));
    assert!(viewer.event(&key(Scancode::H, true, true)));
    drop(live);
    viewer.apply_shortcut(&state);
    assert!(!state.visible());
    viewer.sync();
    assert!(!viewer.event(&motion));
    assert_eq!(*sent.lock().unwrap(), expected);
    eprintln!(
        "isolated={sandbox} focused key A to Z down/up, motion (3,-7) to (6,7), Ctrl+M consumed into one local stats action, plain M delivered. Held key released, background and inactive link refused"
    );
    Ok(())
}

#[test]
#[ignore = "requires real SDK User isolation, C compiler and SDL_VIDEODRIVER=dummy"]
fn isolated_focused_delivery() -> Result<()> {
    assert_eq!(std::env::var("SDL_VIDEODRIVER")?, "dummy");
    let root = tempfile::tempdir()?;
    fixture(root.path(), Slot::Desktop, "delivery", "focused_delivery")?;
    for sandbox in [false, true] {
        delivery(root.path(), sandbox)?;
    }
    Ok(())
}
