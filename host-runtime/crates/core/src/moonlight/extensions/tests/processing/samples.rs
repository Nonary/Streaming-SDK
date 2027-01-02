//! Synthetic paired connections and independent receipts from a real signed
//! process. Exercise the production pre-Opus and translated event paths only.
use super::super::processing_perf::stick;
use super::{encoder_policy::metadata, *};
use crate::client::{
    access::{CONTROLLER, Grants, VIEW},
    stream::Session,
};
use serde_json::json;
use std::sync::atomic::Ordering;
use streaming_host_sdk::stream::InputHooks;

const CERT: &[u8] = b"sample-client";
const OTHER: &[u8] = b"other-client";
const BOTH: &[&str] = &[
    "pcm_observe",
    "gamepad_observe",
    "audio_plan",
    "gamepad_plan",
];
type Audio = (u64, u64, u64, usize, bool);
type Pad = (u64, u64, u64, u8, u8);

fn fixture(names: &[&str]) -> Signed {
    with_filters(names, &["replace"], false)
}

fn with_filters(names: &[&str], methods: &[&str], exclusive: bool) -> Signed {
    let mut graph: serde_json::Value = serde_json::from_str(r#"{"processing":{},"providers":[{"package":{"id":"test.samples","pinned_key":"plugin.pem","signature":"plugin.sig","executable":"worker"},"interface":"test.samples","major":1}],
        "hooks":[
        {"name":"session.gamepad_filter.v1","timeout_ms":60,"participants":[{"interface":"test.samples","major":1,"operation":"buttons"}]},
        {"name":"session.haptics_observe.v1","timeout_ms":60,"participants":[{"interface":"test.samples","major":1,"operation":"feedback"}]},
        {"name":"session.pcm_filter.v1","timeout_ms":25,"participants":[{"interface":"test.samples","major":1,"operation":"replace"}]},
        {"name":"session.pcm_observe.v1","timeout_ms":60,"participants":[{"interface":"test.samples","major":1,"operation":"samples"}]},
        {"name":"session.gamepad_observe.v1","timeout_ms":60,"participants":[{"interface":"test.samples","major":1,"operation":"pad"}]},
        {"name":"session.audio_plan.v1","timeout_ms":60,"participants":[{"interface":"test.samples","major":1,"operation":"gain"}]},
        {"name":"session.gamepad_plan.v1","timeout_ms":60,"participants":[{"interface":"test.samples","major":1,"operation":"zone"}]}]}"#).unwrap();
    let filter = graph["hooks"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|hook| hook["name"] == "session.pcm_filter.v1")
        .unwrap();
    filter["participants"] = methods
        .iter()
        .map(|operation| json!({"interface":"test.samples","major":1,"operation":operation}))
        .collect();
    if exclusive {
        graph["processing"]["exclusive_pcm_filter"] = true.into();
    }
    let graph = graph.to_string();
    let client = data_encoding::HEXLOWER.encode(&crate::moonlight::certificate_id(CERT));
    let signed = Signed::from_example(
        Example {
            variable: "VIBESHINE_TEST_SAMPLE_WORKER",
            id: "test.samples",
            manifest: br#"{"version":3,"drivers":[],"privileges":{"level":"user","optional":[
            {"interface":"streaming.worker","major":1,"operation":"gamepad_filter"},
            {"interface":"streaming.worker","major":1,"operation":"haptics_observe"},
            {"interface":"streaming.worker","major":1,"operation":"pcm_filter"},
            {"interface":"streaming.worker","major":1,"operation":"pcm_observe"},
            {"interface":"streaming.worker","major":1,"operation":"gamepad_observe"},
            {"interface":"streaming.worker","major":1,"operation":"audio_plan"},
            {"interface":"streaming.worker","major":1,"operation":"gamepad_plan"}]}}"#,
            graph: &graph,
        },
        names,
        &[42, 43, 44, 45, 46, 47, 48, 49],
        3,
        Some(
            json!({"clients":[client],"seats":["primary"],"applications":[42,43,44,46,47,48,49],"gamepad_slots":1}),
        ),
        &[CERT, OTHER],
    );
    assert!(!signed.review.automatic);
    assert!(signed.review.scope.contains("desktop stereo PCM"));
    assert!(signed.review.scope.contains("normalized controller"));
    signed.isolation();
    signed
}

fn begin(
    f: &Signed,
    cert: &[u8],
    primary: bool,
    app: u32,
    previous: Option<u64>,
) -> (Bindings, Watch) {
    let device = f
        .pairing
        .client(Some(cert), streaming_host_sdk::client::Signal::Ordinary)
        .unwrap();
    let session = Arc::new(Session::new(device, Default::default()));
    session.update(Grants(VIEW | CONTROLLER));
    let mut ext = f
        .pairing
        .extensions
        .for_connection(&f.pairing, Some(&session), primary);
    // Never connect to a controller driver, including on a signed-in Windows host.
    struct Synthetic;
    impl StreamHooks for Synthetic {}
    ext.gamepads = Some(Arc::new(Synthetic));
    let mut video = config();
    video.haptics_pcm = app == 42;
    if app == 46 {
        video.audio_duration_ms = 10;
    }
    let (mut b, mut watch) = ext.begin(
        video,
        &settings(),
        app,
        previous,
        Instant::now() + Duration::from_secs(2),
    );
    session.connected.store(true, Ordering::Release);
    b.client = Some(session);
    watch.activate();
    watch.connected();
    #[cfg(windows)]
    assert!(
        b.begin_desktop_media(true).load(Ordering::Acquire),
        "requires eligible signed-in Windows desktop"
    );
    (b, watch)
}

fn input(b: &Bindings) -> InputHooks {
    let scope = ProviderScope::new(Logger::new(|_| Err(std::io::ErrorKind::BrokenPipe.into())));
    b.input(
        &scope.context(),
        #[cfg(windows)]
        None,
    )
    .0
}
fn submit(input: &mut InputHooks, event: InputEvent, expected: InputEvent) {
    let mut called = false;
    input
        .run(event, &mut Decision::default(), Result::is_ok, |out, d| {
            assert_eq!(out, expected);
            called = true;
            d.fulfill(Ok(()))
        })
        .unwrap();
    assert!(called);
}
fn audio(b: &Bindings, effect: bool) {
    let mut block = [[10000, -10000]; 240];
    if let Some(mut audio) = b.audio_processing(&Logger::stderr("sample-test")) {
        audio.apply(&mut block);
    }
    assert_eq!(block, [[if effect { 5000 } else { 10000 }, -10000]; 240]);
}
#[track_caller]
fn wait(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "no matching signed worker receipt or cleanup"
        );
        std::thread::sleep(Duration::from_millis(8));
    }
}
fn stopped(f: &Signed) -> bool {
    permissions::list(&f.pairing.host.database)
        .unwrap()
        .into_iter()
        .find(|r| r.owner == f.review.owner && r.scope == f.review.scope)
        .unwrap()
        .isolation
        .is_none_or(|i| i.active == 0)
}
fn settled() {
    std::thread::sleep(Duration::from_millis(160));
}

#[test]
#[ignore = "requires a separately built signed sample_worker"]
fn signed_samples_storage_delay_does_not_retire_processing() {
    let f = fixture(BOTH);
    let (b, _watch) = begin(&f, CERT, true, 42, None);
    let generation = b.bound.as_ref().unwrap().info.generation;
    let mut events = input(&b);
    let mut db = rusqlite::Connection::open(&f._db.0).unwrap();

    // A slow receipt must not make the broker revoke the other media hooks.
    // Block only this disposable fixture's own writer beyond the callback budget.
    let writer = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    audio(&b, true);
    std::thread::sleep(Duration::from_millis(160));
    assert!(metadata::<Audio>(&f, "pcm").is_none());
    drop(writer);
    wait(|| metadata::<Audio>(&f, "pcm") == Some((generation, 3, 160, 80, true)));
    submit(&mut events, stick(0, false), stick(0, true));
    wait(|| metadata::<Pad>(&f, "pad") == Some((generation, 1, 1, 0, 1)));
    audio(&b, true);
    wait(|| metadata::<Audio>(&f, "pcm") == Some((generation, 6, 400, 80, true)));
}

#[test]
#[ignore = "build host --test sample_worker and set VIBESHINE_TEST_SAMPLE_WORKER"]
fn signed_samples_scope_composition_and_withdrawal() {
    let f = fixture(BOTH);
    for (cert, primary, app) in [(OTHER, true, 42), (CERT, false, 42), (CERT, true, 45)] {
        let (b, _watch) = begin(&f, cert, primary, app, None);
        assert!(b.pcm_observer().is_none());
        audio(&b, false);
        submit(&mut input(&b), stick(0, false), stick(0, false));
    }
    let (b, mut watch) = begin(&f, CERT, true, 42, None);
    let id = watch.session_id();
    let gen1 = b.bound.as_ref().unwrap().info.generation;
    let mut events = input(&b);
    submit(&mut events, stick(1, false), stick(1, false));
    let mut inactive = stick(0, false);
    if let InputEvent::GamepadState { active_mask, .. } = &mut inactive {
        *active_mask = 0;
    }
    submit(&mut events, inactive, inactive);
    settled();
    assert!(metadata::<Audio>(&f, "pcm").is_none());
    assert!(metadata::<Pad>(&f, "pad").is_none());
    audio(&b, true);
    wait(|| metadata::<Audio>(&f, "pcm") == Some((gen1, 3, 160, 80, true)));
    submit(&mut events, stick(0, false), stick(0, true));
    wait(|| metadata::<Pad>(&f, "pad") == Some((gen1, 1, 1, 0, 1)));
    for (kind, event) in [
        (
            2,
            InputEvent::GamepadButton {
                pad: 0,
                usage: 1,
                pressed: true,
            },
        ),
        (
            3,
            InputEvent::GamepadAxis {
                pad: 0,
                usage: 48,
                value: -35,
            },
        ),
    ] {
        submit(&mut events, event, event);
        wait(|| metadata::<Pad>(&f, "pad") == Some((gen1, kind, kind, 0, kind as u8)));
    }
    let client = b.client.as_ref().unwrap();
    client.update(Grants(VIEW));
    client.update(Grants(VIEW | CONTROLLER));
    submit(&mut events, stick(0, false), stick(0, true));
    settled();
    assert_eq!(metadata::<Pad>(&f, "pad"), Some((gen1, 3, 3, 0, 3)));
    watch.pause();
    audio(&b, false);
    settled();
    assert_eq!(metadata::<Audio>(&f, "pcm"), Some((gen1, 3, 160, 80, true)));
    let (resumed, mut next) = begin(&f, CERT, true, 42, id);
    watch.reattach();
    let gen2 = resumed.bound.as_ref().unwrap().info.generation;
    assert_ne!(gen1, gen2);
    audio(&resumed, true);
    wait(|| metadata::<Audio>(&f, "pcm") == Some((gen2, 6, 160, 80, true)));
    let mut fresh = input(&resumed);
    submit(&mut fresh, stick(0, false), stick(0, true));
    wait(|| metadata::<Pad>(&f, "pad") == Some((gen2, 4, 1, 0, 1)));
    let revoked = f.revoke();
    audio(&resumed, false);
    submit(&mut fresh, stick(0, false), stick(0, false));
    wait(|| stopped(&f));
    decide(&f.pairing, &revoked, Action::Approve, BOTH);
    audio(&resumed, false);
    submit(&mut fresh, stick(0, false), stick(0, false));
    settled();
    assert_eq!(metadata::<Audio>(&f, "pcm"), Some((gen2, 6, 160, 80, true)));
    assert_eq!(metadata::<Pad>(&f, "pad"), Some((gen2, 4, 1, 0, 1)));
    next.pause();
}

#[test]
#[ignore = "build host --test sample_worker and set VIBESHINE_TEST_SAMPLE_WORKER"]
fn signed_samples_independent_opt_in_and_incomplete_scope() {
    for grants in [&[][..], &BOTH[2..], &BOTH[..1], &BOTH[1..2]] {
        let f = fixture(grants);
        let (b, _watch) = begin(&f, CERT, true, 42, None);
        audio(&b, grants.contains(&"audio_plan"));
        submit(
            &mut input(&b),
            stick(0, false),
            stick(0, grants.contains(&"gamepad_plan")),
        );
        if grants.contains(&"pcm_observe") {
            wait(|| metadata::<Audio>(&f, "pcm").is_some());
        }
        if grants.contains(&"gamepad_observe") {
            wait(|| metadata::<Pad>(&f, "pad").is_some());
        }
        settled();
        assert_eq!(
            metadata::<Audio>(&f, "pcm").is_some(),
            grants.contains(&"pcm_observe")
        );
        assert_eq!(
            metadata::<Pad>(&f, "pad").is_some(),
            grants.contains(&"gamepad_observe")
        );
        let path = f.files.0.join("session.json");
        let graph: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        for key in ["clients", "seats", "applications", "gamepad_slots"] {
            let mut bad = graph.clone();
            bad["providers"][0]["session_scope"]
                .as_object_mut()
                .unwrap()
                .remove(key);
            fs::write(&path, serde_json::to_vec(&bad).unwrap()).unwrap();
            assert!(session_config::review(&f.pairing.host.database, &path).is_err());
        }
    }
}

#[test]
#[ignore = "build host --test sample_worker and set VIBESHINE_TEST_SAMPLE_WORKER"]
fn signed_samples_crash_and_timeout_leave_output_intact() {
    for app in [43, 44] {
        let f = fixture(&["pcm_observe"]);
        let (b, _watch) = begin(&f, CERT, true, app, None);
        audio(&b, false);
        wait(|| metadata::<Audio>(&f, "pcm").is_some());
        let start = Instant::now();
        for _ in 0..32 {
            audio(&b, false);
        }
        assert!(start.elapsed() < Duration::from_secs(1));
        wait(|| stopped(&f));
        audio(&b, false);
        settled();
        assert_eq!(metadata::<Audio>(&f, "pcm").unwrap().1, 1);
    }
}

#[test]
#[ignore = "build host --test sample_worker and set VIBESHINE_TEST_SAMPLE_WORKER"]
fn signed_samples_two_independent_observers_survive_sibling_revoke() {
    let mut first = fixture(&BOTH[..2]);
    let second = fixture(&BOTH[..2]);
    let left = &mut Arc::get_mut(&mut first.pairing)
        .unwrap()
        .extensions
        .listeners;
    let right = &second.pairing.extensions.listeners;
    Arc::make_mut(&mut left.processors).extend(right.processors.iter().cloned());
    let (b, _watch) = begin(&first, CERT, true, 42, None);
    let generation = b.bound.as_ref().unwrap().info.generation;
    let mut events = input(&b);
    audio(&b, false);
    for worker in [&first, &second] {
        wait(|| metadata::<Audio>(worker, "pcm") == Some((generation, 3, 160, 80, false)));
    }
    submit(&mut events, stick(0, false), stick(0, false));
    for worker in [&first, &second] {
        wait(|| metadata::<Pad>(worker, "pad") == Some((generation, 1, 1, 0, 0)));
    }
    first.revoke();
    wait(|| stopped(&first));
    audio(&b, false);
    wait(|| metadata::<Audio>(&second, "pcm") == Some((generation, 6, 400, 80, false)));
    submit(&mut events, stick(0, false), stick(0, false));
    wait(|| metadata::<Pad>(&second, "pad") == Some((generation, 2, 2, 0, 0)));
    assert_eq!(
        metadata::<Audio>(&first, "pcm"),
        Some((generation, 3, 160, 80, false))
    );
    assert_eq!(
        metadata::<Pad>(&first, "pad"),
        Some((generation, 1, 1, 0, 0))
    );
}

#[test]
#[ignore = "requires signed sample workers and native OS isolation"]
fn signed_samples_slow_plans_leave_independent_observers_live() {
    // Two 60 ms callbacks can use up the shared 100 ms PLAY budget.
    // A third graph only observes and needs no synchronous callback.
    let mut first = fixture(&["audio_plan"]);
    let second = fixture(&["audio_plan"]);
    let observer = fixture(&BOTH[..2]);
    let processors = &mut Arc::get_mut(&mut first.pairing)
        .unwrap()
        .extensions
        .listeners
        .processors;
    for source in [&second, &observer] {
        Arc::make_mut(processors).extend(
            source
                .pairing
                .extensions
                .listeners
                .processors
                .iter()
                .cloned(),
        );
    }
    let start = Instant::now();
    let (b, _watch) = begin(&first, CERT, true, 49, None);
    eprintln!(
        "PLAY returned after {:?} with two timed plans and an observer",
        start.elapsed()
    );
    assert!(start.elapsed() < Duration::from_secs(1));
    let generation = b.bound.as_ref().unwrap().info.generation;
    audio(&b, false);
    wait(|| metadata::<Audio>(&observer, "pcm") == Some((generation, 3, 160, 80, false)));
    let mut events = input(&b);
    submit(&mut events, stick(0, false), stick(0, false));
    wait(|| metadata::<Pad>(&observer, "pad") == Some((generation, 1, 1, 0, 0)));
    assert!(metadata::<Audio>(&first, "pcm").is_none());
    assert!(metadata::<Audio>(&second, "pcm").is_none());
    observer.revoke();
    wait(|| stopped(&observer));
    audio(&b, false);
    submit(&mut events, stick(0, false), stick(0, false));
    settled();
    assert_eq!(metadata::<Audio>(&observer, "pcm").unwrap().1, 3);
    assert_eq!(metadata::<Pad>(&observer, "pad").unwrap().1, 1);
}

#[test]
#[ignore = "requires a signed sample_worker and native OS isolation"]
fn signed_samples_filter_preserves_release_presence_and_other_slots() {
    use streaming_host_sdk::outcome::Disposition;
    let f = fixture(&["gamepad_filter"]);
    assert!(
        f.review
            .scope
            .contains("suppress selected controller button presses")
    );
    let button = |usage, pressed| InputEvent::GamepadButton {
        pad: 0,
        usage,
        pressed,
    };
    // A different client, an unselected seat, an out-of-scope mask and an
    // empty mask must all leave the real input continuation untouched.
    for (cert, primary, app) in [
        (OTHER, true, 42),
        (CERT, false, 42),
        (CERT, true, 43),
        (CERT, true, 44),
    ] {
        let (b, _watch) = begin(&f, cert, primary, app, None);
        submit(&mut input(&b), button(1, true), button(1, true));
    }
    let (b, _watch) = begin(&f, CERT, true, 42, None);
    let mut events = input(&b);
    let mut masked = stick(0, false);
    if let InputEvent::GamepadState { buttons, .. } = &mut masked {
        *buttons = 16;
    }
    submit(&mut events, stick(0, false), masked);
    submit(&mut events, stick(1, false), stick(1, false));
    let mut disconnected = stick(0, false);
    if let InputEvent::GamepadState { active_mask, .. } = &mut disconnected {
        *active_mask = 0;
    }
    submit(&mut events, disconnected, disconnected);
    let mut decision = Decision::default();
    events
        .run(button(1, true), &mut decision, Result::is_ok, |_, _| {
            panic!("masked press arrived")
        })
        .unwrap();
    assert_eq!(decision.disposition(), Disposition::Fulfilled);
    for event in [
        button(1, false),
        button(2, true),
        button(33, true),
        InputEvent::GamepadAxis {
            pad: 0,
            usage: 48,
            value: 123,
        },
    ] {
        submit(&mut events, event, event);
    }
    let client = b.client.as_ref().unwrap();
    client.update(Grants(VIEW));
    client.update(Grants(VIEW | CONTROLLER));
    submit(&mut events, button(1, true), button(1, true));
    let (b, _watch2) = begin(&f, CERT, true, 42, None);
    let mut fresh = input(&b);
    fresh
        .run(
            button(1, true),
            &mut Decision::default(),
            Result::is_ok,
            |_, _| panic!("masked press arrived"),
        )
        .unwrap();
    f.revoke();
    submit(&mut fresh, button(1, true), button(1, true));
    wait(|| stopped(&f));
    assert!(metadata::<Pad>(&f, "pad").is_none());
    println!(
        "PASS signed controller filter: mask 18 to 16, release and other slot preserved, revoked and no event receipt"
    );
}

#[test]
#[ignore = "requires a signed sample_worker and native OS isolation"]
fn signed_samples_haptics_follow_authorized_post_limit_feedback() {
    use super::super::processing_perf::effects;
    type Rumble = (u64, u64, bool);
    type Haptics = (u64, u64, bool, usize);
    let poll = |b: &Bindings, limited: bool| {
        let scope = ProviderScope::new(Logger::new(|_| Err(std::io::ErrorKind::BrokenPipe.into())));
        let mut feedback = b
            .input(
                &scope.context(),
                #[cfg(windows)]
                None,
            )
            .1;
        let delivered = feedback
            .run((), &mut Decision::default(), Result::is_ok, |(), d| {
                d.fulfill(Ok(effects(false)))
            })
            .unwrap();
        assert_eq!(delivered, effects(limited));
    };
    let f = fixture(&["gamepad_plan"]);
    let (b, _watch) = begin(&f, CERT, true, 42, None);
    poll(&b, true);
    settled();
    assert!(metadata::<Rumble>(&f, "rumble").is_none());
    assert!(metadata::<Haptics>(&f, "haptics").is_none());
    let f = fixture(&["haptics_observe", "gamepad_plan"]);
    assert!(
        f.review
            .scope
            .contains("read controller rumble and stereo haptics")
    );
    let (unassigned, _watch) = begin(&f, OTHER, true, 42, None);
    poll(&unassigned, false);
    settled();
    assert!(metadata::<Rumble>(&f, "rumble").is_none());
    let (disabled, _watch) = begin(&f, CERT, true, 43, None);
    poll(&disabled, true);
    wait(|| metadata::<Rumble>(&f, "rumble").is_some());
    settled();
    assert!(metadata::<Haptics>(&f, "haptics").is_none());
    let (b, _watch) = begin(&f, CERT, true, 42, None);
    let generation = b.bound.as_ref().unwrap().info.generation;
    poll(&b, true);
    wait(|| metadata::<Rumble>(&f, "rumble") == Some((generation, 1, true)));
    let receipt = Some((generation, 2, true, 240));
    wait(|| metadata::<Haptics>(&f, "haptics") == receipt);
    let client = b.client.as_ref().unwrap();
    client.update(Grants(VIEW));
    client.update(Grants(VIEW | CONTROLLER));
    poll(&b, true);
    settled();
    assert_eq!(metadata::<Haptics>(&f, "haptics"), receipt);
    f.revoke();
    poll(&b, false);
    wait(|| stopped(&f));
    assert_eq!(metadata::<Haptics>(&f, "haptics"), receipt);
    assert!(metadata::<Pad>(&f, "pad").is_none());
    println!(
        "PASS signed feedback: slot 0 rumble 600/1200, 240 post-limit frames, no other slot, stale or unnegotiated PCM"
    );
}

mod filters;

#[cfg(target_os = "linux")]
mod private_pulse;
