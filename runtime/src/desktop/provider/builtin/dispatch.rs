//! The provider receives preferences once. Actual SDL events and resulting
//! protocol messages stay inside the client, including in isolated mode.
use super::*;
use crate::desktop::Link;
use sdl2::{
    keyboard::{Keycode, Mod, Scancode},
    mouse::{MouseButton, MouseState, MouseWheelDirection},
};
use serde_json::json;
use std::sync::{Arc, Mutex};

fn replay(video: &sdl2::VideoSubsystem, custom: bool) -> Result<()> {
    let reports = Arc::new(Mutex::new(Vec::new()));
    let sink = reports.clone();
    let link = Link::new(
        move |message| {
            sink.lock()
                .unwrap()
                .push(serde_json::to_value(message).unwrap());
            true
        },
        || false,
        true,
    );
    let _live = link.open();
    let p = Intent {
        absolute: custom,
        swap: custom,
        reverse: custom,
        trackpad: custom,
        ..Intent::default()
    };
    let mut window = video.window("Desktop fixture", 320, 240).build()?;
    window.raise();
    let mut capture = Capture::new(link, window, p, Default::default());
    capture.sync();
    assert!(capture.input_focused() && capture.acquired);
    let key = Event::KeyDown {
        timestamp: 1,
        window_id: 1,
        keycode: Some(Keycode::A),
        scancode: Some(Scancode::A),
        keymod: Mod::LSHIFTMOD,
        repeat: false,
    };
    let touch = Event::FingerDown {
        timestamp: 7,
        touch_id: 1,
        finger_id: 9,
        x: 0.25,
        y: 0.5,
        dx: 0.,
        dy: 0.,
        pressure: 1.,
    };
    let lift = Event::FingerUp {
        timestamp: 9,
        touch_id: 1,
        finger_id: 9,
        x: 0.5,
        y: 0.25,
        dx: 0.,
        dy: 0.,
        pressure: 0.,
    };
    let events = [
        (1, key.clone()),
        (
            2,
            Event::KeyUp {
                timestamp: 2,
                window_id: 1,
                keycode: Some(Keycode::A),
                scancode: Some(Scancode::A),
                keymod: Mod::NOMOD,
                repeat: false,
            },
        ),
        (
            3,
            Event::MouseButtonDown {
                timestamp: 3,
                window_id: 1,
                which: 1,
                mouse_btn: MouseButton::Left,
                clicks: 1,
                x: 1,
                y: 2,
            },
        ),
        (
            4,
            Event::MouseButtonUp {
                timestamp: 4,
                window_id: 1,
                which: 1,
                mouse_btn: MouseButton::Left,
                clicks: 1,
                x: 1,
                y: 2,
            },
        ),
        (
            5,
            Event::MouseMotion {
                timestamp: 5,
                window_id: 1,
                which: 1,
                mousestate: MouseState::from_sdl_state(0),
                x: 250,
                y: 90,
                xrel: -11,
                yrel: 7,
            },
        ),
        (
            6,
            Event::MouseWheel {
                timestamp: 6,
                window_id: 1,
                which: 1,
                x: 3,
                y: -4,
                direction: MouseWheelDirection::Normal,
                precise_x: 3.,
                precise_y: -4.,
                mouse_x: 1,
                mouse_y: 2,
            },
        ),
        (7, touch.clone()),
        (
            9,
            Event::FingerMotion {
                timestamp: 8,
                touch_id: 1,
                finger_id: 9,
                x: 0.5,
                y: 0.25,
                dx: 0.25,
                dy: -0.25,
                pressure: 1.,
            },
        ),
        (8, lift.clone()),
        (7, touch),
        (8, lift),
    ];
    for (kind, event) in events {
        let input = DesktopEvent::from_sdl(&event, capture.w.size(), p).unwrap();
        assert_eq!(
            (input.kind, input.flags),
            (kind, if custom { 15 } else { 0 })
        );
        assert!(capture.map_builtin(&event));
    }
    let button = |number: u8, down: bool| json!({"kind":"button","button":number,"down":down});
    let position = |x: i32, y: i32| json!({"kind":"position","x":x,"y":y,"width":320,"height":240});
    let shift_a = json!({"kind":"key","code":65,"down":true,"modifiers":1});
    let release = json!({"kind":"key","code":65,"down":false,"modifiers":0});
    let left = if custom { 3 } else { 1 };
    let mut expected = vec![
        shift_a.clone(),
        release.clone(),
        button(left, true),
        button(left, false),
    ];
    if custom {
        expected.extend([
            position(250, 90),
            json!({"kind":"scroll","x":-3,"y":4}),
            json!({"kind":"move","x":80,"y":-60}),
        ]);
    } else {
        expected.extend([
            json!({"kind":"move","x":-11,"y":7}),
            json!({"kind":"scroll","x":3,"y":-4}),
            position(80, 120),
            button(1, true),
            position(160, 60),
            button(1, false),
            position(80, 120),
        ]);
    }
    expected.extend([button(1, true), button(1, false)]);
    assert_eq!(*reports.lock().unwrap(), expected);
    // Losing focus releases the held key once and suppresses new presses.
    assert!(capture.map_builtin(&key));
    capture.suspended = true;
    assert!(capture.map_builtin(&key));
    assert!(capture.map_builtin(&key));
    expected.extend([shift_a, release]);
    assert_eq!(*reports.lock().unwrap(), expected);
    Ok(())
}

#[test]
#[ignore = "real SDK User isolation, run alone with SDL_VIDEODRIVER=dummy"]
fn isolated_stock_desktop() -> Result<()> {
    assert_eq!(std::env::var("SDL_VIDEODRIVER")?, "dummy");
    let sdl = sdl2::init()?;
    let video = sdl.video()?;
    assert_eq!(video.current_video_driver(), "dummy");
    assert!(!authority::isolated());
    for custom in [false, true] {
        replay(&video, custom)?;
    }
    authority::test_in_worker(|| -> Result<()> {
        let _scope = authority::playback(true, false)?;
        assert!(authority::isolated());
        for custom in [false, true] {
            replay(&video, custom)?;
        }
        Ok(())
    })?;
    eprintln!(
        "stock desktop native and isolated setup matched local dispatch for 9 event kinds, 4 preference bits, 5 report kinds, direct and trackpad gestures and lost-focus release"
    );
    Ok(())
}
