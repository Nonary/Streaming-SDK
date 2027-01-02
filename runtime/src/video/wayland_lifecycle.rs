//! Qualification on a real, preferably private compositor. A synthetic 720p
//! H.264 clip with a dependent frame after number 20 checks decoder continuity.
use super::*;

pub(super) struct State<'a> {
    pub(super) tracker: &'a mut Option<WaylandFeedback>,
    pub(super) retired: &'a mut bool,
    pub(super) readback: &'a mut Option<Option<[u8; 32]>>,
}

unsafe extern "C" {
    fn ml_feedback_pending(tracker: *mut c_void, frame: u64, id: *mut u32) -> u32;
    fn ml_feedback_replacement_source(tracker: *mut c_void, display: *mut *mut c_void) -> u64;
    fn ml_feedback_rebind(
        window: *mut c_void,
        display: *mut c_void,
        generation: u64,
    ) -> *mut c_void;
}

fn fixture() -> Result<(Output, std::io::BufReader<std::fs::File>)> {
    let path = std::env::var_os("MOONLIGHT_TEST_WAYLAND_CLIP").expect("synthetic H.264 fixture");
    let input = std::io::BufReader::new(std::fs::File::open(path)?);
    let output = Output::open(
        true,
        &DecodePreference::Software,
        Mode::default(),
        DecoderPolicy::Software,
        None,
        false,
        WindowMode::Windowed,
        None,
        None,
        None,
        wayland_pacing::Request {
            profile: Profile::H264,
            presentation: None,
            vrr: None,
            ullm: false,
            plugin: None,
            loaded: Default::default(),
        },
        None,
        Default::default(),
        Default::default(),
    )?;
    assert_eq!(output.driver, "wayland");
    Ok((output, input))
}

fn play_frame(playback: &mut Playback<'_>, input: &mut impl Read, sequence: u32) -> Result<()> {
    let unit = read_fixture_unit(input, sequence)?.expect("60 fixture frames");
    if sequence == 20 {
        assert!(!unit.idr, "fixture must continue on a dependent frame");
    }
    assert_eq!(playback.process(0, unit)?, DecodeProgress::Normal);
    thread::sleep(Duration::from_millis(16));
    Ok(())
}

fn pending(playback: &mut Playback<'_>) -> (u32, u32) {
    let state = playback.renderer.fixture_feedback().unwrap();
    let tracker = state.tracker.as_ref().expect("live tracker");
    let mut id = 0;
    // SAFETY: reads only slots owned by this renderer without dispatching.
    let count = unsafe { ml_feedback_pending(tracker.0.as_ptr(), 20, &mut id) };
    (count, id)
}

#[test]
#[ignore = "resizes its own fixture window on a real Wayland compositor"]
fn wayland_feedback_resizes_fixture_window() -> Result<()> {
    let (mut output, mut input) = fixture()?;
    let signal = AtomicBool::new(false);
    let before = output.canvas.output_size()?;
    output.playback(|playback| {
        playback.enable_wayland_feedback();
        for sequence in 0..60 {
            assert!(!playback.quit_requested(&signal));
            if sequence == 20 {
                println!("[test-wayland] resizing fixture-owned window");
                playback.window.set_size(960, 540)?;
            }
            play_frame(playback, &mut input, sequence)?;
        }
        assert_eq!(playback.stats.presented, 60);
        assert!(
            playback
                .renderer
                .fixture_feedback()
                .unwrap()
                .tracker
                .is_some()
        );
        playback.report();
        Ok(())
    })?;
    assert_ne!(output.canvas.output_size()?, before);
    Ok(())
}

#[test]
#[ignore = "hides and shows its own fixture window on a real Wayland compositor"]
fn wayland_feedback_hides_fixture_window() -> Result<()> {
    let (mut output, mut input) = fixture()?;
    let signal = AtomicBool::new(false);
    let pending_at_hide = std::env::var_os("MOONLIGHT_TEST_HIDE_PENDING").is_some();
    output.playback(|playback| {
        playback.enable_wayland_feedback();
        playback.digest = Some(openssl::sha::Sha256::new());
        for sequence in 0..60 {
            if !pending_at_hide || sequence != 20 {
                assert!(!playback.quit_requested(&signal));
            }
            if pending_at_hide && sequence == 19 {
                let deadline = Instant::now() + Duration::from_secs(1);
                while pending(playback).0 != 0 && Instant::now() < deadline {
                    assert!(!playback.quit_requested(&signal));
                    thread::sleep(Duration::from_millis(4));
                }
                assert_eq!(pending(playback).0, 0, "earlier requests must settle");
            }
            if sequence == 20 {
                if pending_at_hide {
                    let (count, id) = pending(playback);
                    assert_eq!(count, 1);
                    assert_ne!(id, 0);
                    eprintln!("[test-wayland] pending at hide frame=20 feedback={id}");
                }
                eprintln!("[test-wayland] hiding fixture window after frame=20");
                playback.window.hide();
                let deadline = Instant::now() + Duration::from_secs(1);
                while !*playback.renderer.fixture_feedback().unwrap().retired
                    && Instant::now() < deadline
                {
                    assert!(!playback.quit_requested(&signal));
                    thread::sleep(Duration::from_millis(4));
                }
                assert!(*playback.renderer.fixture_feedback().unwrap().retired);
                eprintln!("[test-wayland] showing fixture window");
                playback.window.show();
                *playback.renderer.fixture_feedback().unwrap().readback = Some(None);
            }
            play_frame(playback, &mut input, sequence)?;
        }
        assert!(*playback.renderer.fixture_feedback().unwrap().retired);
        assert_eq!(playback.stats.presented, 60);
        playback.report();
        println!(
            "canonical planar SHA-256: {}",
            hex::encode(playback.digest.take().unwrap().finish())
        );
        Ok(())
    })
}

#[test]
#[ignore = "recreates its own fixture window on a real Wayland compositor"]
fn wayland_feedback_replaces_fixture_surface() -> Result<()> {
    let (mut output, mut input) = fixture()?;
    let signal = AtomicBool::new(false);
    let (stats, generation, created, digest, display, previous) = output.playback(|playback| {
        playback.enable_wayland_feedback();
        playback.digest = Some(openssl::sha::Sha256::new());
        for sequence in 0..20 {
            assert!(!playback.quit_requested(&signal));
            play_frame(playback, &mut input, sequence)?;
        }
        eprintln!(
            "[test-wayland] retiring original surface at frame={}",
            playback.stats.presented
        );
        let mut display = std::ptr::null_mut();
        let state = playback.renderer.fixture_feedback().unwrap();
        let tracker = state.tracker.as_ref().expect("live tracker");
        // SAFETY: the output still owns the SDL window and video subsystem.
        let previous = unsafe { ml_feedback_replacement_source(tracker.0.as_ptr(), &mut display) };
        assert_ne!(previous, 0);
        playback.renderer.suspend_feedback();
        assert!(*playback.renderer.fixture_feedback().unwrap().retired);
        Ok((
            std::mem::take(&mut playback.stats),
            playback.generation,
            playback.created,
            playback.digest.take(),
            display,
            previous,
        ))
    })?;
    // Keep the SDL connection and decoder. Dispose of the old window before
    // allocating the next one, even if the compositor recycles its numeric ID.
    let video = output._sdl.video()?;
    let old_id = output.canvas.window().id();
    drop(output.canvas);
    println!("[test-wayland] creating replacement canvas with same decoder");
    output.canvas = video
        .window("Replacement fixture", 1280, 720)
        .resizable()
        .build()?
        .into_canvas()
        .software()
        .build()?;
    assert_ne!(output.canvas.window().id(), old_id);
    output.canvas.clear();
    output.canvas.present();
    output.playback(|playback| {
        playback.stats = stats;
        playback.generation = generation;
        playback.created = created;
        playback.digest = digest;
        *playback.renderer.fixture_feedback().unwrap().retired = true;
        playback.enable_wayland_feedback();
        let state = playback.renderer.fixture_feedback().unwrap();
        assert!(state.tracker.is_none());
        // SAFETY: the only live fixture window is this replacement. Rebind
        // verifies the borrowed display, then opens a new queue and registry.
        let tracker =
            unsafe { ml_feedback_rebind(playback.window.raw().cast(), display, previous) };
        *state.tracker = Some(WaylandFeedback(NonNull::new(tracker).expect("new tracker")));
        *state.retired = false;
        *state.readback = Some(None);
        for sequence in 20..60 {
            assert!(!playback.quit_requested(&signal));
            play_frame(playback, &mut input, sequence)?;
        }
        assert_eq!(playback.stats.presented, 60);
        playback.report();
        println!(
            "canonical planar SHA-256: {}",
            hex::encode(playback.digest.take().unwrap().finish())
        );
        Ok(())
    })
}
