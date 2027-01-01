mod frame_plan;
mod native;
mod native_video;
mod portable;
mod processing;
mod processing_perf;
use super::fixture::{bind, config, settings};
use super::*;
use crate::moonlight::{
    Mode, PlayClaim, Sessions,
    media::DisplayHold,
    tests::{reserve_desktop, sessions_fixture},
};
use crate::windows_providers::{Conflict, Provider as DesktopProvider, Resource};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    sync::{Mutex, mpsc},
    time::Duration,
};
use streaming_host_sdk::{
    audio::{AudioPacket, AudioStream},
    lifecycle::ProviderScope,
    logging::Logger,
    outcome::Decision,
    session::{Phase, SessionEvent, SessionHooks},
    stream::{GamepadEffect, GamepadFeedback, InputEvent, InputProvider, ProviderResult},
};

struct Record(mpsc::Sender<SessionEvent>);

impl SessionHooks for Record {
    fn event(
        &mut self,
        event: &SessionEvent,
        _: &ProviderContext,
        decision: &mut Decision,
    ) -> ProviderResult<()> {
        self.0.send(*event)?;
        decision.fulfill(Ok(()))
    }
}

fn claim(sessions: &Arc<Sessions>, pairing: &Pairing) -> PlayClaim {
    let retained = sessions
        .paused()
        .as_ref()
        .and_then(|game| game.watch.session_id());
    let (_, watch) = bind(&pairing.extensions, retained);
    let mut slot = sessions.lock();
    let launch = slot.as_mut().unwrap();
    PlayClaim {
        activity: launch.activity.clone(),
        attempt: launch.attempt,
        watch: RefCell::new(watch),
        runtime: sessions.clone(),
        channel: sessions.primary.clone(),
        generation: launch.cancelled.clone(),
        sockets: launch.sockets.take(),
    }
}

#[test]
fn plan_subject_uses_the_paired_device_and_assigned_channel() {
    use crate::moonlight::{certificate_id, remote, tests::reserve_desktop_with};
    use data_encoding::HEXLOWER;
    let (_db, pairing) = crate::tests::moonlight_pairing_fixture();
    let (sessions, _) = sessions_fixture();
    reserve_desktop_with(
        &sessions,
        &pairing,
        &[("uniqueid", "claimed-device"), ("seat", "managed")],
    )
    .unwrap_or_else(|_| panic!("desktop refused"))
    .sent();
    let session = sessions.lock().as_ref().unwrap().extension.clone().unwrap();
    let primary = pairing
        .extensions
        .for_connection(&pairing, Some(&session), true);
    let expected = HEXLOWER.encode(&certificate_id(b"paired fixture certificate"));
    assert_eq!(primary.listeners.subject.client.as_ref(), Some(&expected));
    assert_eq!(primary.listeners.subject.seat.as_deref(), Some("primary"));
    let viewer = pairing
        .extensions
        .for_connection(&pairing, Some(&session), false);
    assert_eq!(viewer.listeners.subject.seat.as_deref(), Some("viewer"));
    let detached = primary.for_connection(&pairing, None, true);
    assert!(detached.listeners.subject.client.is_none());
    assert!(detached.listeners.subject.seat.is_none());

    let other = b"other paired device";
    pairing.host.trust(other, None).unwrap();
    let client = pairing
        .client(Some(other), streaming_host_sdk::client::Signal::Ordinary)
        .unwrap();
    let mut second = crate::client::stream::Session::new(client, Default::default());
    let mut host = pairing.extensions.clone();
    let subject = host.subject(&second, true);
    assert_ne!(subject.client, primary.listeners.subject.client);
    host.managed_desktop = true;
    assert_eq!(host.subject(&second, true).seat.as_deref(), Some("managed"));
    host.managed_desktop = false;
    second.parallel_display = true;
    assert_eq!(
        host.subject(&second, true).seat.as_deref(),
        Some("parallel")
    );
    second.parallel_display = false;
    second.remote = Some(remote::Role::Input);
    assert_eq!(host.subject(&second, false).seat.as_deref(), Some("input"));
    second.remote = Some(remote::Role::Monitor(remote::Monitor {
        slot: 2,
        #[cfg(target_os = "linux")]
        source: crate::capture::VirtualScreenSource {
            card: Some(0),
            connector: 3,
        },
        policy: Default::default(),
    }));
    assert_eq!(
        host.subject(&second, false).seat.as_deref(),
        Some("monitor-2")
    );
}

#[test]
fn first_play_for_the_same_device_gets_a_fresh_handle_after_restart() {
    use crate::client::routes::Connection;
    const CHILD: &str = "VIBESHINE_TEST_FIRST_PLAY";
    if std::env::var_os(CHILD).is_some() {
        let (_db, pairing) = crate::tests::moonlight_pairing_fixture();
        let (sessions, _) = sessions_fixture();
        reserve_desktop(&sessions, &pairing)
            .unwrap_or_else(|_| panic!("desktop refused"))
            .sent();
        let play = sessions.connect_fixture();
        let handle = play.session().handle();
        assert_eq!(play.session().handle(), handle);
        println!("first-play={handle}");
        return;
    }

    // Two fresh hosts start their local counters at the same value.
    // The fixture certificate and selected provider are identical.
    let first = || {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "moonlight::extensions::tests::first_play_for_the_same_device_gets_a_fresh_handle_after_restart", "--nocapture"])
            .env(CHILD, "1")
            .output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let output = String::from_utf8(result.stdout).unwrap();
        let handle = output
            .split_once("first-play=")
            .unwrap()
            .1
            .lines()
            .next()
            .unwrap();
        assert_eq!(handle.len(), 64);
        handle.to_owned()
    };
    assert_ne!(first(), first());
}

#[test]
fn failed_play_interrupted_resume_reattach_and_quit_have_distinct_events() {
    let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
    let (tx, rx) = mpsc::channel();
    let mut pairing = Arc::into_inner(pairing)
        .unwrap()
        .with_session_hooks(Record(tx));
    let (sessions, _) = sessions_fixture();
    let snapshot = {
        let monitor = pairing
            .extensions
            .listeners
            .monitor
            .get_or_insert_default()
            .clone();
        move || monitor.snapshot()
    };
    let next = |phase| {
        let event = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(event.phase, phase);
        event.stream
    };
    let launch = || {
        reserve_desktop(&sessions, &pairing)
            .unwrap_or_else(|_| panic!("desktop refused"))
            .sent();
        claim(&sessions, &pairing)
    };
    let resume = || {
        let fields = BTreeMap::from([
            ("mode".into(), "1280x720x60".into()),
            ("rikey".into(), "11111111111111111111111111111111".into()),
            ("rikeyid".into(), "2".into()),
        ]);
        sessions
            .reserve(
                &pairing,
                sessions.bind.ip(),
                b"paired fixture certificate",
                &fields,
                true,
                &crate::client::hooks::RequestContext::new(),
            )
            .unwrap_or_else(|_| panic!("resume refused"))
            .sent();
        claim(&sessions, &pairing)
    };
    let pause = |claim: PlayClaim| {
        let display = DisplayHold::fixture(config().mode, sessions.logger.clone());
        claim.retain_game(&mut None, display, None);
        drop(claim);
        assert_eq!(sessions.current_app(), Some(1));
    };

    drop(launch());
    let rolled_back = next(Phase::Preparing);
    assert_eq!(next(Phase::Aborted), rolled_back);
    let initial = launch();
    let first = next(Phase::Preparing);
    assert!(!first.resuming);
    assert_ne!(first.session_id, rolled_back.session_id);
    assert!(initial.activate());
    assert!(initial.resume_application(None).is_none());
    pause(initial);
    for phase in [Phase::Activated, Phase::Connected, Phase::Paused] {
        assert_eq!(next(phase), first);
    }

    let interrupted = resume();
    {
        let state = snapshot();
        assert_eq!(state.paused, Some(first));
        assert!(state.active.unwrap().stream.resuming);
    }
    assert!(interrupted.activate());
    drop(interrupted);
    let second = next(Phase::Preparing);
    assert!(second.resuming);
    assert_eq!(second.session_id, first.session_id);
    assert_ne!(second.generation, first.generation);
    assert_eq!(next(Phase::Activated), second);
    assert_eq!(next(Phase::Aborted), second);
    {
        assert_eq!(snapshot().paused, Some(first));
        assert!(snapshot().active.is_none());
    }

    let resumed = resume();
    assert!(resumed.activate());
    assert!(resumed.resume_application(None).is_none());
    assert!(sessions.paused().is_none());
    let third = next(Phase::Preparing);
    assert_eq!(third.session_id, first.session_id);
    assert_ne!(third.generation, second.generation);
    assert_eq!(next(Phase::Activated), third);
    assert_eq!(next(Phase::Connected), third);
    {
        assert!(snapshot().paused.is_none());
        assert_eq!(snapshot().active.unwrap().stream, third);
    }
    pause(resumed);
    assert_eq!(next(Phase::Paused), third);
    assert!(sessions.cancel_paired(Some(1)).is_ok());
    assert_eq!(next(Phase::Ended), third);
    {
        let state = snapshot();
        assert_eq!(state.revision, 14);
        assert!(state.active.is_none() && state.paused.is_none());
    }
    let final_claim = launch();
    assert!(final_claim.activate());
    drop(final_claim);
    let last = next(Phase::Preparing);
    assert_ne!(last.session_id, third.session_id);
    assert_eq!(next(Phase::Activated), last);
    assert_eq!(next(Phase::Ended), last);
}

struct Plan(StreamPlan);
impl SessionHooks for Plan {
    fn prepare(
        &mut self,
        _: &StreamInfo,
        _: &ProviderContext,
        decision: &mut Decision,
    ) -> ProviderResult<StreamPlan> {
        decision.fulfill(Ok(self.0.clone()))
    }
}

#[test]
fn nearly_expired_play_keeps_notifications_but_skips_optional_planning() {
    let (tx, rx) = mpsc::channel();
    let mut extensions = Extensions::default();
    let logger = Logger::new(|_| Ok(()));
    extensions.listeners.add(
        Plan(StreamPlan {
            rumble_percent: Some(57),
            ..Default::default()
        }),
        &logger,
    );
    extensions.listeners.add(Record(tx), &logger);
    let until = Instant::now() + Duration::from_millis(50);
    let (hooks, watch) = extensions.begin(config(), &settings(), 1, None, until);
    assert_eq!(hooks.bound.unwrap().plan, StreamPlan::default());
    drop(watch);
    for expected in [Phase::Preparing, Phase::Aborted] {
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap().phase,
            expected
        );
    }
    let (hooks, _) = bind(&extensions, None);
    assert_eq!(hooks.bound.unwrap().plan.rumble_percent, Some(57));
}

#[test]
fn stalled_listener_shares_one_deadline_and_cannot_suppress_healthy_plans() {
    struct Stalled(mpsc::Receiver<()>);
    impl SessionHooks for Stalled {
        fn prepare(
            &mut self,
            _: &StreamInfo,
            _: &ProviderContext,
            decision: &mut Decision,
        ) -> ProviderResult<StreamPlan> {
            self.0.recv_timeout(Duration::from_secs(3))?;
            decision.fulfill(Ok(StreamPlan {
                rumble_percent: Some(99),
                ..Default::default()
            }))
        }
    }
    let mut extensions = Extensions::default();
    let (release, stuck) = mpsc::channel();
    let logger = Logger::new(|_| Err(std::io::ErrorKind::BrokenPipe.into()));
    extensions.listeners.add(Stalled(stuck), &logger);
    extensions.listeners.add(
        Plan(StreamPlan {
            prefer_encoder: Some("bad\nidentifier".into()),
            rumble_percent: Some(150),
            stick_deadzone: Some(600),
            ..Default::default()
        }),
        &logger,
    );
    extensions.listeners.add(
        Plan(StreamPlan {
            prefer_encoder: Some("builtin/test".into()),
            rumble_percent: Some(30),
            stick_deadzone: Some(100),
            ..Default::default()
        }),
        &logger,
    );
    let started = Instant::now();
    let (hooks, _watch) = bind(&extensions, None);
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_millis(500), "{elapsed:?}");
    assert_eq!(hooks.prefer_encoder(), Some("builtin/test"));
    release.send(()).unwrap();
    let plan = &hooks.bound.as_ref().unwrap().plan;
    assert_eq!(plan.rumble_percent, Some(30));
    assert_eq!(plan.stick_deadzone, Some(600));
}

struct Broken;
impl StreamHooks for Broken {
    fn input(
        &self,
        _: &StreamInfo,
        _: &ProviderContext,
        hooks: &mut InputHooks,
        _: &mut FeedbackHooks,
    ) {
        hooks.before(|_| panic!("partial group must not run"));
        panic!("partial registration")
    }
}

struct Native(Arc<Mutex<Vec<&'static str>>>, &'static str);
impl StreamHooks for Native {
    fn input(
        &self,
        stream: &StreamInfo,
        _: &ProviderContext,
        hooks: &mut InputHooks,
        _: &mut FeedbackHooks,
    ) {
        assert_eq!(stream.width, 1280);
        let order = self.0.clone();
        let name = self.1;
        hooks.before(move |_| order.lock().unwrap().push(name));
    }
    fn audio(&self, _: &StreamInfo, _: &ProviderContext, hooks: &mut AudioHooks) {
        let order = self.0.clone();
        let name = self.1;
        hooks.after(move |_| order.lock().unwrap().push(name));
    }
    fn encoder(&self, _: &StreamInfo, _: &ProviderContext, hooks: &mut EncoderHooks) {
        hooks.push(|mut frame, next, _| {
            native_video::edit_encoder_input(&mut frame);
            next.call(frame)
        });
    }
    fn capture(&self, _: &StreamInfo, _: &ProviderContext, hooks: &mut CaptureHooks<CaptureFrame>) {
        hooks.push(|(), next, _| Ok(next.call(())?.map(native_video::edit_capture)));
    }
}

#[derive(Default)]
struct Device(Option<InputEvent>);
impl InputProvider for Device {
    fn apply(&mut self, event: InputEvent, decision: &mut Decision) -> ProviderResult<()> {
        assert_eq!(event.controller_slot(), Some(3));
        match event {
            InputEvent::GamepadState {
                left_x,
                left_y,
                right_y,
                buttons,
                ..
            } => {
                assert_eq!((left_x, left_y, right_y, buttons), (0, 700, i16::MAX, 18));
            }
            _ => panic!("controller state required"),
        }
        self.0 = Some(event);
        decision.fulfill(Ok(()))
    }
    fn poll_feedback(&mut self, decision: &mut Decision) -> ProviderResult<Vec<GamepadFeedback>> {
        assert!(self.0.is_some());
        decision.fulfill(Ok(vec![GamepadFeedback {
            pad: 3,
            effect: GamepadEffect::Rumble {
                low: 1000,
                high: 2000,
            },
        }]))
    }
}
impl AudioStream for Device {
    fn next_packet(
        &mut self,
        _: Duration,
        decision: &mut Decision,
    ) -> std::io::Result<Option<AudioPacket>> {
        decision.fulfill(Ok(Some(AudioPacket {
            sequence: 51,
            data: vec![1, 2],
        })))
    }
}

#[test]
fn reopen_builds_fresh_hook_groups_with_the_same_plan_and_no_partial_factories() {
    let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
    let order = Arc::new(Mutex::new(Vec::new()));
    let pairing = Arc::into_inner(pairing)
        .unwrap()
        .with_session_hooks(Plan(StreamPlan {
            stick_deadzone: Some(250),
            invert_right_y: Some(true),
            rumble_percent: Some(40),
            ..Default::default()
        }))
        .with_stream_hooks(Native(order.clone(), "first"))
        .with_stream_hooks(Broken)
        .with_stream_hooks(Native(order.clone(), "second"));
    let (hooks, _watch) = bind(&pairing.extensions, None);
    for _ in 0..2 {
        let scope = ProviderScope::new(Logger::new(|_| Err(std::io::ErrorKind::BrokenPipe.into())));
        let ctx = scope.context();
        native_video::check_layers(&hooks, &ctx, 2);
        let (apply, feedback) = hooks.input(
            &ctx,
            #[cfg(windows)]
            None,
        );
        let mut device = feedback.wrap(apply.wrap(Device::default()));
        let event = InputEvent::GamepadState {
            pad: 3,
            active_mask: 8,
            buttons: 18,
            left_trigger: 0,
            right_trigger: 0,
            left_x: -249,
            left_y: 700,
            right_x: 0,
            right_y: i16::MIN,
        };
        let mut decision = Decision::default();
        device.apply(event, &mut decision).unwrap();
        assert_eq!(decision, Decision::fulfilled());
        assert_eq!(
            device.poll_feedback(&mut Decision::default()).unwrap(),
            [GamepadFeedback {
                pad: 3,
                effect: GamepadEffect::Rumble {
                    low: 400,
                    high: 800
                },
            }]
        );
        let mut audio = hooks.audio(&ctx).wrap(Device::default());
        let packet = audio
            .next_packet(Duration::ZERO, &mut Decision::default())
            .unwrap()
            .unwrap();
        assert_eq!((packet.sequence, packet.data), (51, vec![1, 2]));
        assert_eq!(
            std::mem::take(&mut *order.lock().unwrap()),
            ["first", "second", "second", "first"]
        );
    }
}

#[test]
fn application_callbacks_keep_original_generation_and_release_on_both_rollback_and_exit() {
    use crate::moonlight::application::launch_with_hooks;
    use std::sync::atomic::AtomicBool;
    use streaming_host_sdk::{
        application::{ApplicationExit, ApplicationProvider, LaunchRequest},
        lifecycle::{CleanupResult, ResourceReuse},
        session::ApplicationPhase,
    };
    struct Game {
        fail_launch: bool,
        first: bool,
    }
    impl ApplicationProvider for Game {
        fn launch(
            &mut self,
            _: &LaunchRequest,
            _: &ProviderContext,
            decision: &mut Decision,
        ) -> ProviderResult<()> {
            if self.fail_launch {
                return Err(std::io::Error::other("unconfirmed launch").into());
            }
            decision.fulfill(Ok(()))
        }

        fn poll_exit(
            &mut self,
            decision: &mut Decision,
        ) -> ProviderResult<Option<ApplicationExit>> {
            if std::mem::take(&mut self.first) {
                // A claimed exit without a disposition cannot end a session.
                return Ok(Some(ApplicationExit::Success));
            }
            decision.fulfill(Ok(Some(ApplicationExit::Unsuccessful)))
        }

        fn cleanup(&mut self) -> CleanupResult {
            Ok(())
        }
    }
    struct Attachment(mpsc::Sender<u64>);
    impl StreamHooks for Attachment {
        fn application(&self, info: &StreamInfo, context: &ProviderContext) {
            let tx = self.0.clone();
            let generation = info.generation;
            context.defer_cleanup(move || {
                tx.send(generation).unwrap();
                Ok(())
            });
        }
    }

    let (events, receiver) = mpsc::channel();
    let (released, cleanup) = mpsc::channel();
    let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
    let pairing = Arc::into_inner(pairing)
        .unwrap()
        .with_stream_hooks(Attachment(released))
        .with_session_hooks(Record(events));
    let next = |wanted| {
        let event = receiver.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(event.phase, wanted);
        event.stream
    };
    for fail_launch in [true, false] {
        let (bindings, mut watch) = bind(&pairing.extensions, None);
        let original = next(Phase::Preparing);
        let running = launch_with_hooks(
            Game {
                fail_launch,
                first: true,
            },
            LaunchRequest::new(1, Arc::new(AtomicBool::new(false))),
            Logger::new(|_| Err(std::io::ErrorKind::BrokenPipe.into())),
            ResourceReuse::Independent,
            Duration::from_secs(2),
            bindings,
        );
        assert_eq!(
            next(Phase::Application(ApplicationPhase::Starting)),
            original
        );
        if fail_launch {
            assert!(running.is_err());
            assert_eq!(
                next(Phase::Application(ApplicationPhase::LaunchFailed)),
                original
            );
        } else {
            let mut running = running.unwrap();
            assert_eq!(
                next(Phase::Application(ApplicationPhase::Running)),
                original
            );
            watch.activate();
            watch.connected();
            watch.pause();
            for phase in [Phase::Activated, Phase::Connected, Phase::Paused] {
                assert_eq!(next(phase), original);
            }
            let (_, mut resumed) = bind(&pairing.extensions, watch.session_id());
            let current = next(Phase::Preparing);
            resumed.activate();
            watch.reattach();
            resumed.connected();
            watch = resumed;
            assert_eq!(next(Phase::Activated), current);
            assert_eq!(next(Phase::Connected), current);
            assert_ne!(current.generation, original.generation);
            assert!(cleanup.try_recv().is_err());
            assert!(running.poll_exit().is_none());
            assert_eq!(
                next(Phase::Application(ApplicationPhase::StatusUnavailable)),
                original
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(result) = running.poll_exit() {
                    assert_eq!(result, ApplicationExit::Unsuccessful);
                    break;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                next(Phase::Application(ApplicationPhase::UnsuccessfulExit)),
                original
            );
            drop(running);
        }
        assert_eq!(
            next(Phase::Application(ApplicationPhase::Retiring)),
            original
        );
        assert_eq!(
            cleanup.recv_timeout(Duration::from_secs(2)).unwrap(),
            original.generation
        );
        drop(watch);
        next(if fail_launch {
            Phase::Aborted
        } else {
            Phase::Ended
        });
    }
}

#[test]
fn unavailable_signed_group_leaves_existing_hooks_and_later_plays_usable() {
    use std::num::NonZeroUsize;
    use streaming_host_services::{MemoryAuditRecorder, NetworkHost, StderrEmergencyLog};

    let (db, pairing) = crate::tests::moonlight_pairing_fixture();
    let network = NetworkHost::new(
        Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(8).unwrap())),
        Arc::new(StderrEmergencyLog),
    );
    let (tx, rx) = mpsc::channel();
    let pairing = Arc::into_inner(pairing)
        .unwrap()
        .with_session_hooks(Plan(StreamPlan {
            rumble_percent: Some(39),
            ..Default::default()
        }))
        .with_session_workers(&db.0.with_extension("missing.json"), network)
        .with_session_hooks(Record(tx));
    assert!(pairing.extensions.listeners.monitor.is_none());
    for end in [Phase::Aborted, Phase::Ended] {
        let (bindings, mut watch) = bind(&pairing.extensions, None);
        assert_eq!(bindings.bound.unwrap().plan.rumble_percent, Some(39));
        let id = watch.session_id().unwrap();
        let expect = |phase| {
            let event = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(event.stream.session_id, id);
            assert_eq!(event.phase, phase);
        };
        expect(Phase::Preparing);
        if end == Phase::Ended {
            watch.activate();
            expect(Phase::Activated);
            watch.connected();
            expect(Phase::Connected);
        }
        drop(watch);
        expect(end);
    }
}

fn session_interfaces() -> streaming_host_module_state::interfaces::SessionInterfaces {
    #[cfg(target_os = "linux")]
    let account = Some(streaming_host_module_state::interfaces::WorkerAccount {
        uid: 65534,
        gid: 65534,
    });
    #[cfg(windows)]
    let account = None;
    streaming_host_module_state::interfaces::SessionInterfaces::new(account).unwrap()
}

#[test]
fn a_request_only_graph_attaches_the_host_router_and_session_monitor() {
    use streaming_host_module_state::interfaces::{HookConfig, Participant};
    use streaming_host_sdk::client::hooks::BEFORE_PAIR;

    let mut graph = session_interfaces();
    graph
        .register_hook(HookConfig {
            name: BEFORE_PAIR.name().into(),
            participants: vec![Participant::method(BEFORE_PAIR.method(
                "test.request",
                1,
                0,
                "before_pair",
            ))],
            timeout_ms: 80,
        })
        .unwrap();
    let (_db, pairing) = crate::tests::moonlight_pairing_fixture();
    let pairing = Arc::into_inner(pairing)
        .unwrap()
        .with_session_interfaces(graph);
    assert!(pairing.protocol.hooks.enabled());
    assert!(pairing.extensions.listeners.monitor.is_some());
    assert!(bind(&pairing.extensions, None).1.session_id().is_some());
}

#[test]
fn a_granted_snapshot_tracks_play_without_a_session_listener() {
    use streaming_host_module_state::interfaces::Grant;
    use streaming_host_sdk::{interfaces::InterfaceError, session::CURRENT};

    let (_db, pairing) = crate::tests::moonlight_pairing_fixture();
    let mut pairing = Arc::into_inner(pairing).unwrap();
    assert!(bind(&pairing.extensions, None).1.session_id().is_none());
    let mut graph = session_interfaces();
    // Client graphs can read the monitor with no PREPARE or EVENT hook.
    pairing.register_client_monitor(&mut graph).unwrap();
    let graph = Arc::new(graph);
    pairing.attach_graph(graph.clone()).unwrap();
    let grants = [Grant::method(CURRENT)];
    let reader = graph.builtin("observer", &grants).unwrap();
    let denied = graph.builtin("unrelated", &[]).unwrap();
    let snapshot = || CURRENT.call(&reader, &()).unwrap();
    let idle = snapshot();
    assert!(idle.active.is_none() && idle.paused.is_none());

    let (_, mut watch) = bind(&pairing.extensions, None);
    let preparing = snapshot().active.expect("registered monitor missed PLAY");
    assert_eq!(preparing.phase, Phase::Preparing);
    assert_eq!(watch.session_id(), Some(preparing.stream.session_id));
    watch.activate();
    watch.connected();
    assert_eq!(CURRENT.call(&denied, &()), Err(InterfaceError::Denied));
    let connected = snapshot();
    assert!(connected.revision > idle.revision);
    assert_eq!(connected.active.unwrap().phase, Phase::Connected);

    // A concurrent viewer must still get its own events without replacing
    // the primary session in CURRENT, even when the viewer leaves first.
    let pairing = Arc::new(pairing);
    let mut side = pairing.extensions.for_connection(&pairing, None, false);
    let (tx, rx) = mpsc::channel();
    side.listeners
        .add(Record(tx), &Logger::stderr("secondary-test"));
    let (_, mut additional) = bind(&side, None);
    additional.activate();
    additional.connected();
    let secondary = additional.session_id().unwrap();
    assert_ne!(Some(secondary), watch.session_id());
    assert_eq!(snapshot(), connected);
    let expect = |id, phases: &[Phase]| {
        for &phase in phases {
            let event = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(event.stream.session_id, id);
            assert_eq!(event.phase, phase);
        }
    };
    drop(additional);
    expect(
        secondary,
        &[
            Phase::Preparing,
            Phase::Activated,
            Phase::Connected,
            Phase::Ended,
        ],
    );
    assert_eq!(
        snapshot(),
        connected,
        "secondary release lost the primary session"
    );

    watch.pause();
    let paused = snapshot();
    assert!(paused.active.is_none());
    assert_eq!(paused.paused, Some(preparing.stream));
    let (_, failed) = bind(&side, None);
    let attempt = failed.session_id().unwrap();
    drop(failed);
    expect(attempt, &[Phase::Preparing, Phase::Aborted]);
    assert_eq!(
        snapshot(),
        paused,
        "failed secondary PLAY changed the retained game"
    );
    drop(watch);
    let released = snapshot();
    assert!(released.revision > paused.revision);
    assert!(released.active.is_none() && released.paused.is_none());
}

#[test]
fn composed_session_graph_can_read_its_own_generation_and_keep_independent_contributions() {
    use streaming_host_module_state::interfaces::{Grant, HookConfig, Participant};
    use streaming_host_sdk::{
        interfaces::{InterfaceError, worker::Router},
        logging::{FailureAction, Warning},
        session::{CURRENT, PREPARE, worker::MOONLIGHT},
    };
    let mut graph = session_interfaces();
    let first = PREPARE.method("test.optional", 1, 0, "prepare");
    let second = PREPARE.method("test.local", 1, 0, "prepare");
    graph
        .register_builtin("one", first.interface, 1, &[], move |_, services| {
            let mut router = Router::new(first.interface, 1, 0);
            router.add_with_context(first, move |caller, _, ctx, decision| {
                assert_eq!(caller, MOONLIGHT);
                assert_eq!(
                    CURRENT.call(services.as_ref(), &()),
                    Err(InterfaceError::Denied)
                );
                *decision = Decision::explained(
                    ctx.logger(),
                    Warning::new(
                        "Profile unavailable",
                        "The fixture declined this request",
                        "The next profile can still supply a preference",
                    )
                    .for_operation("prepare", FailureAction::FailOperation)
                    .with_audit_id(67),
                );
                Err(InterfaceError::ProviderFailed)
            })?;
            Ok(router)
        })
        .unwrap();
    graph
        .register_builtin(
            "two",
            second.interface,
            1,
            &[Grant::method(CURRENT)],
            move |_, services| {
                let mut router = Router::new(second.interface, 1, 0);
                router.add(second, move |caller, stream, decision| {
                    assert_eq!(caller, MOONLIGHT);
                    let event = CURRENT.call(services.as_ref(), &())?.active.unwrap();
                    assert_eq!(
                        event,
                        SessionEvent {
                            stream,
                            phase: Phase::Preparing
                        }
                    );
                    Ok(decision.fulfill(StreamPlan {
                        rumble_percent: Some(42),
                        ..Default::default()
                    }))
                })?;
                Ok(router)
            },
        )
        .unwrap();
    graph
        .register_hook(HookConfig {
            name: PREPARE.name().into(),
            timeout_ms: 80,
            participants: vec![Participant::method(first), Participant::method(second)],
        })
        .unwrap();
    let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
    let pairing = Arc::into_inner(pairing)
        .unwrap()
        .with_session_interfaces(graph);
    let monitor = pairing.extensions.listeners.monitor.as_ref().unwrap();
    for _ in 0..2 {
        let (bindings, watch) = bind(&pairing.extensions, None);
        let view = monitor.snapshot();
        assert_eq!(
            view.active.unwrap().stream,
            bindings.bound.as_ref().unwrap().info
        );
        assert_eq!(bindings.bound.unwrap().plan.rumble_percent, Some(42));
        drop(watch);
        assert!(monitor.snapshot().active.is_none());
    }
}

#[test]
fn composed_plan_keeps_valid_fields_and_the_audit_of_a_correction_or_failure() {
    use streaming_host_module_state::interfaces::{HookConfig, Participant};
    use streaming_host_sdk::{
        interfaces::{InterfaceError, worker::Router},
        logging::{FailureAction, Warning},
        outcome::Completion,
        session::PREPARE,
    };
    let mut graph = session_interfaces();
    let prepare = PREPARE.method("test.profile", 1, 0, "plan");
    graph
        .register_builtin("profile", prepare.interface, 1, &[], move |_, _| {
            let mut router = Router::new(prepare.interface, 1, 0);
            let mut calls = 0;
            router.add_with_context(prepare, move |_, _, ctx, decision| {
                calls += 1;
                if calls == 3 {
                    return Ok(decision.fulfill(StreamPlan::default()));
                }
                let failed = calls == 2;
                let action = if failed {
                    FailureAction::FailOperation
                } else {
                    FailureAction::Degrade
                };
                *decision = Decision::explained(
                    ctx.logger(),
                    Warning::new(
                        "Profile did not load",
                        "The selected profile was unreadable",
                        "Only verified preferences can take effect",
                    )
                    .for_operation("plan", action)
                    .with_audit_id(80 + calls),
                );
                if failed {
                    return Err(InterfaceError::ProviderFailed);
                }
                Ok(StreamPlan {
                    prefer_encoder: Some("invalid//name".into()),
                    rumble_percent: Some(42),
                    ..Default::default()
                })
            })?;
            Ok(router)
        })
        .unwrap();
    graph
        .register_hook(HookConfig {
            name: PREPARE.name().into(),
            participants: vec![Participant::method(prepare)],
            timeout_ms: 500,
        })
        .unwrap();
    let mut listener = SessionPlugins::new(graph).unwrap();
    let mut extensions = Extensions::default();
    let scope = ProviderScope::new(Logger::new(|_| Err(std::io::ErrorKind::BrokenPipe.into())));
    let context = scope.context();
    extensions
        .listeners
        .add(Plan(StreamPlan::default()), context.logger());
    let (bindings, _watch) = bind(&extensions, None);
    let stream = bindings.bound.unwrap().info;
    let mut call = || Completion::run(|decision| listener.prepare(&stream, &context, decision));
    let corrected = call();
    let plan = corrected.result.unwrap();
    assert_eq!((plan.prefer_encoder, plan.rumble_percent), (None, Some(42)));
    let warning = corrected.decision.explanation().unwrap();
    assert_eq!(warning.audit_id, Some(81));
    assert_eq!(warning.action, FailureAction::Degrade);
    assert!(warning.reason.contains("invalid encoder"));
    let failed = call();
    assert_eq!(failed.result.unwrap(), StreamPlan::default());
    let warning = failed.decision.explanation().unwrap();
    assert_eq!(warning.audit_id, Some(82));
    assert_eq!(warning.reason, "The selected profile was unreadable");
    let recovered = call();
    assert_eq!(recovered.result.unwrap(), StreamPlan::default());
    assert_eq!(recovered.decision, Decision::fulfilled());
}

#[cfg(target_os = "linux")]
#[test]
fn apollo_actions_are_scoped_to_connected_generations() {
    use crate::client::actions::state_commands;
    use crate::{
        client::stream::Session,
        tests::{apollo::configure_plugin, moonlight_pairing_fixture},
    };
    use serde_json::json;
    use std::sync::atomic::AtomicBool;
    use streaming_host_sdk::client::Signal;
    let (db, pairing) = moonlight_pairing_fixture();
    let cert = b"scoped-apollo-actions";
    pairing.host.trust(cert, None).unwrap();
    configure_plugin(&pairing, json!({"mode":"enabled"}));
    let key = format!(
        "client-settings/{}",
        pairing.client(Some(cert), Signal::Ordinary).unwrap().id
    );
    let dir = db.0.with_extension("transitions");
    std::fs::create_dir(&dir).unwrap();
    let script = |file: &str| {
        format!(
            r#"printf '%s\n' "$APOLLO_APP_STATUS" >> '{}'"#,
            dir.join(file).display()
        )
    };
    pairing.host.records.put(&key,json!({
        "allow_client_commands":true,"do":[{"cmd":script("connected")}],"undo":[{"cmd":script("disconnected")}]
    }).to_string().as_bytes()).unwrap();
    let start = |retained| {
        let client = pairing.client(Some(cert), Signal::Ordinary).unwrap();
        let mut session = Session::new(client, Arc::new(AtomicBool::new(false)));
        session.client_commands = true;
        session
            .environment
            .insert("APOLLO_APP_STATUS".into(), "STARTING".into());
        session.state_commands=state_commands(&json!([
            {"do":r#"printf '%s\n' "$APOLLO_APP_STATUS" >> state"#,"undo":r#"printf '%s\n' "$APOLLO_APP_STATUS" >> state"#},
            {"do":"printf 'ready\\n' >> state"}
        ])).unwrap();
        session.directory = Some(dir.to_str().unwrap().into());
        let scoped = pairing
            .extensions
            .for_connection(&pairing, Some(&Arc::new(session)), true);
        bind(&scoped, retained).1
    };
    let expect = |file: &str, expected: &str| {
        let deadline = Instant::now() + Duration::from_secs(4);
        let path = dir.join(file);
        loop {
            let actual = std::fs::read_to_string(&path).unwrap_or_default();
            if actual == expected {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{file}: {actual:?}, wanted {expected:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    drop(start(None)); // Aborted before the authenticated handshake
    let mut unrelated = bind(&pairing.extensions, None).1;
    unrelated.activate();
    unrelated.connected();
    unrelated.pause();
    drop(unrelated);
    let mut first = start(None);
    first.activate();
    assert_eq!(dir.read_dir().unwrap().count(), 0);
    first.connected();
    expect("connected", "RUNNING\n");
    assert!(!dir.join("state").exists());
    first.pause();
    expect("disconnected", "PAUSING\n");
    expect("state", "PAUSING\n");
    let mut second = start(Some(first.session_id().unwrap()));
    second.activate();
    first.reattach();
    second.connected();
    expect("connected", "RUNNING\nRUNNING\n");
    expect("state", "PAUSING\nRESUMING\nready\n");
    drop(second);
    expect("disconnected", "PAUSING\nPAUSING\n");
    expect("state", "PAUSING\nRESUMING\nready\n");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn replacement_owns_controller_lifetime_inside_live_grants() {
    use crate::client::access::{CONTROLLER, Grants, VIEW};
    use crate::moonlight::tests::reserve_desktop_with;

    struct Replacement(mpsc::Sender<u8>);
    impl StreamHooks for Replacement {
        fn input(
            &self,
            _: &StreamInfo,
            _context: &ProviderContext,
            input: &mut InputHooks,
            feedback: &mut FeedbackHooks,
        ) {
            #[cfg(windows)]
            assert_eq!(
                _context.gamepad().family,
                Some(streaming_host_sdk::stream::GamepadFamily::PlayStation)
            );
            let writes = self.0.clone();
            input.push(move |event, _, decision| {
                writes.send(event.controller_slot().unwrap()).unwrap();
                decision.fulfill(Ok(()))
            });
            feedback.push(|(), _, decision| {
                decision.fulfill(Ok(vec![GamepadFeedback {
                    pad: 0,
                    effect: GamepadEffect::Lightbar([1, 2, 3]),
                }]))
            });
        }
    }

    let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
    let (tx, rx) = mpsc::channel();
    let order = Arc::default();
    let mut pairing = Arc::into_inner(pairing)
        .unwrap()
        .with_stream_hooks(Native(Arc::clone(&order), "filter"));
    assert!(pairing.windows_provider_owners().is_empty());
    pairing
        .register_windows_providers(
            "player",
            [DesktopProvider::Gamepads {
                hooks: Arc::new(Replacement(tx)),
                game_environment: &[("TEST_CONTROLLER", "1")],
            }],
        )
        .unwrap();
    // Neither a checked competitor nor an older embedder can redirect input.
    let other = || Native(Arc::clone(&order), "other");
    let conflict = pairing
        .register_windows_providers(
            "second",
            [DesktopProvider::Gamepads {
                hooks: Arc::new(other()),
                game_environment: &[],
            }],
        )
        .unwrap_err();
    assert_eq!(
        conflict.downcast_ref::<Conflict>(),
        Some(&Conflict {
            resource: Resource::Gamepads,
            selected: "player",
            requested: "second",
        })
    );
    let pairing = pairing.with_windows_gamepad_hooks(other(), &[]);
    assert_eq!(
        pairing.windows_provider_owners()[&Resource::Gamepads],
        "player"
    );
    assert!(pairing.extensions.gamepad_environment(None).is_empty());
    let (sessions, _) = sessions_fixture();
    reserve_desktop_with(&sessions, &pairing, &[("gcpersist", "1"), ("psmap", "1")])
        .unwrap_or_else(|_| panic!("desktop launch refused"))
        .sent();
    let session = {
        let guard = sessions.lock();
        let launch = guard.as_ref().unwrap();
        assert!(launch.player_one(true, None).is_none());
        launch.extension.clone().unwrap()
    };
    session.connected.store(true, Ordering::Release);
    let (mut bindings, _watch) = bind(&pairing.extensions, None);
    bindings.client = Some(session.clone());
    let scope = ProviderScope::new(Logger::stderr("test"));
    let (input, feedback) = bindings.input(
        &scope.context(),
        #[cfg(windows)]
        None,
    );
    scope.started();
    let mut provider = feedback.wrap(input.wrap(Device(None)));
    for (grants, allowed) in [
        (VIEW | CONTROLLER, true),
        (VIEW, false),
        (VIEW | CONTROLLER, true),
    ] {
        session.update(Grants(grants));
        let settings = pairing.extensions.gamepad_environment(Some(&session));
        assert_eq!(
            settings.first().copied(),
            allowed.then_some(("TEST_CONTROLLER", "1"))
        );
        let mut decision = Decision::default();
        provider
            .apply(InputEvent::GamepadArrival { pad: 0 }, &mut decision)
            .unwrap();
        assert_eq!(rx.try_recv().ok(), allowed.then_some(0));
        let messages = provider.poll_feedback(&mut Decision::default()).unwrap();
        assert_eq!(messages.len(), usize::from(allowed));
    }
    assert_eq!(*order.lock().unwrap(), ["filter"; 3]);
}

#[test]
fn session_worker_requires_its_own_active_launch_family() -> Result<(), crate::Error> {
    let feature = ClientFeature {
        provider: "example",
        feature: "room",
        client: "example.client",
        version: 3,
        capability: || Some("primary"),
        exclusive: Some(streaming_host_sdk::session::ExclusiveLaunch {
            namespace: "room-v3",
            selector: "pairedRoomV3",
        }),
    };
    let factory = || -> streaming_host_sdk::session::WorkerFactory {
        Box::new(|_, _, _, _| panic!("registration or discovery started a worker"))
    };
    let host = || Pairing::temporary()?.with_client_feature(feature);
    for (owner, namespace, capability) in [
        ("foreign", "room-v3", "guest"),
        ("example", "room-v2", "guest"),
        ("example", "room-v3", "primary"),
    ] {
        assert!(
            host()?
                .with_session_worker(owner, namespace, capability, factory())
                .is_err()
        );
    }
    let grants = Callbacks::new(feature.provider, &[Callback::Capability])?;
    let revoked = Pairing::temporary()?.with_mediated_client_feature(feature, grants.clone())?;
    grants.revoke();
    assert!(
        revoked
            .with_session_worker("example", "room-v3", "guest", factory())
            .is_err()
    );
    let pairing = host()?.with_session_worker("example", "room-v3", "guest", factory())?;
    assert!(pairing.windows_provider_owners().is_empty());
    assert!(pairing.extensions.reserved_selector("pairedRoomV3"));
    assert_eq!(
        pairing.extensions.broker.as_ref().unwrap().capability,
        "guest"
    );
    assert!(
        pairing
            .extensions
            .suggestions(true, "known")
            .contains("room")
    );
    assert!(
        pairing
            .with_session_worker("example", "room-v3", "other", factory())
            .is_err()
    );
    Ok(())
}

#[test]
fn desktop_registration_conflict_preserves_original_even_without_diagnostics() {
    let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
    let mut pairing = Arc::into_inner(pairing).unwrap();
    let (sink, warnings) = mpsc::channel();
    pairing.protocol.logger = Logger::with_diagnostics(move |record| {
        if let streaming_host_sdk::logging::Diagnostic::Warning(w) = record {
            sink.send(w.reason.clone()).unwrap();
        }
        Err(std::io::Error::other("unavailable"))
    });
    let native = || Native(Arc::default(), "backend");
    let pads = || DesktopProvider::Gamepads {
        hooks: Arc::new(native()),
        game_environment: &[],
    };
    for (owner, group) in [("bad id", vec![pads()]), ("player", vec![pads(), pads()])] {
        assert!(pairing.register_windows_providers(owner, group).is_err());
        assert!(pairing.windows_provider_owners().is_empty());
        assert!(!pairing.extensions.replaces_gamepads());
    }
    let mut pairing = pairing.with_windows_gamepad_hooks(native(), &[("A", "1")]);
    assert!(
        pairing
            .register_windows_providers("second", [pads()])
            .is_err()
    );
    assert_eq!(pairing.extensions.gamepad_environment, [("A", "1")]);
    // Legacy-to-legacy keeps its historic behavior and reports the overlap.
    let pairing = pairing.with_windows_gamepad_hooks(native(), &[("B", "2")]);
    assert_eq!(pairing.extensions.gamepad_environment, [("B", "2")]);
    let warnings: Vec<_> = warnings.try_iter().collect();
    assert_eq!(warnings.len(), 4);
    assert!(warnings[2].contains("gamepads") && warnings[2].contains("second"));
    assert!(warnings[3].contains("gamepads"));
}

#[cfg(windows)]
#[test]
fn managed_desktop_owns_the_entire_group_and_binds_once_per_connection() {
    use crate::client::stream::Session;
    use std::sync::atomic::AtomicBool;
    use streaming_host_sdk::{application::windows::ClientDesktop, client::Signal};

    let calls = Arc::new(AtomicU64::new(0));
    let factory: ClientDesktopFactory = {
        let calls = calls.clone();
        Arc::new(move |_, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            ClientDesktop {
                worker: Arc::new(|_, _| panic!("registration cannot start a worker")),
                preparation: Arc::new(Native(Arc::default(), "prep")),
                gamepads: Arc::new(Native(Arc::default(), "pads")),
                limiter: Arc::new(|_, _, _, _| panic!("no running game")),
            }
        })
    };
    let launch = DesktopLaunch {
        handles: |_| false,
        launch: |_, _, _, _| panic!("no command"),
    };
    let managed = || DesktopProvider::Managed {
        launch,
        desktops: factory.clone(),
    };
    let limiter = || DesktopProvider::JobLimiter(Arc::new(|_, _, _, _| panic!("no job")));
    // Old factories also need an exclusive launch policy, in either order.
    let (_legacy_db, legacy) = crate::tests::moonlight_pairing_fixture();
    let mut legacy = Arc::into_inner(legacy)
        .unwrap()
        .with_windows_client_desktops(factory.clone());
    assert!(
        legacy
            .register_windows_providers("unrelated", [DesktopProvider::DesktopLaunch(launch)])
            .is_err()
    );
    let legacy = legacy.with_windows_desktop_launch(launch);
    assert!(legacy.extensions.desktop_launch.is_some() && legacy.extensions.desktops.is_some());
    let (_mixed_db, mixed) = crate::tests::moonlight_pairing_fixture();
    let mut mixed = Arc::into_inner(mixed).unwrap();
    mixed
        .register_windows_providers("unrelated", [DesktopProvider::DesktopLaunch(launch)])
        .unwrap();
    let mixed = mixed.with_windows_client_desktops(factory.clone());
    assert!(mixed.extensions.desktops.is_none());
    assert_eq!(mixed.windows_provider_owners().len(), 1);

    let (_first_db, first) = crate::tests::moonlight_pairing_fixture();
    let mut first = Arc::into_inner(first).unwrap();
    first
        .register_windows_providers("limiter", [limiter()])
        .unwrap();
    let err = first
        .register_windows_providers("managed", [managed()])
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<Conflict>().unwrap().resource,
        Resource::JobLimiter
    );
    assert_eq!(first.windows_provider_owners().len(), 1);
    assert!(first.extensions.desktop_launch.is_none());
    assert!(first.extensions.desktops.is_none());
    assert!(!first.extensions.replaces_gamepads());
    first
        .register_windows_providers("launcher", [DesktopProvider::DesktopLaunch(launch)])
        .unwrap();

    let (_second_db, second) = crate::tests::moonlight_pairing_fixture();
    let mut second = Arc::into_inner(second).unwrap();
    use streaming_host_sdk::application::windows::{DesktopLaunchOptions, DesktopProfile};
    let options = DesktopLaunchOptions {
        profile: DesktopProfile::CurrentProcess {
            defaults: &["EXAMPLE"],
        },
        ..Default::default()
    };
    // A worker alone never changes the launch policy. Neither a limiter
    // nor a per-client factory may opt into inheriting the host identity.
    second.extensions.managed_desktop = true;
    for provider in [limiter(), managed()] {
        assert!(
            second
                .register_windows_providers_with_options("other", [provider], options)
                .is_err()
        );
        assert!(second.windows_provider_owners().is_empty());
        assert_eq!(
            second.extensions.launch_options,
            DesktopLaunchOptions::default()
        );
    }
    let (_third_db, third) = crate::tests::moonlight_pairing_fixture();
    let mut third = Arc::into_inner(third).unwrap();
    third
        .register_windows_providers_with_options(
            "example",
            [DesktopProvider::DesktopLaunch(launch)],
            options,
        )
        .unwrap();
    assert!(
        third
            .register_windows_providers_with_options(
                "other",
                [DesktopProvider::DesktopLaunch(launch)],
                Default::default(),
            )
            .is_err()
    );
    assert_eq!(third.extensions.launch_options, options);
    second.extensions.managed_desktop = false;
    second
        .register_windows_providers("managed", [managed()])
        .unwrap();
    assert!(
        second
            .register_windows_providers("limiter", [limiter()])
            .is_err()
    );
    for resource in Resource::MANAGED {
        assert_eq!(second.windows_provider_owners()[resource], "managed");
    }
    let pairing = Arc::new(second);
    let unbound = pairing.extensions.for_connection(&pairing, None, true);
    assert!(unbound.gamepads.is_some() && unbound.worker.is_none());
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let seat = |cert: &[u8]| {
        pairing.host.trust(cert, None).unwrap();
        let client = pairing.client(Some(cert), Signal::Ordinary).unwrap();
        Arc::new(Session::new(client, Arc::new(AtomicBool::new(false))))
    };
    let a = seat(b"desktop-a");
    let b = seat(b"desktop-b");
    let open = |session| {
        pairing
            .extensions
            .for_connection(&pairing, Some(session), true)
    };
    let first = open(&a);
    let resumed = open(&a);
    let other = open(&b);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    let desktop = a.desktop.get().unwrap();
    assert!(Arc::ptr_eq(first.worker.as_ref().unwrap(), &desktop.worker));
    assert!(Arc::ptr_eq(
        first.job_limiter.as_ref().unwrap(),
        &desktop.limiter
    ));
    assert!(Arc::ptr_eq(
        resumed.gamepads.as_ref().unwrap(),
        &desktop.gamepads
    ));
    assert!(Arc::ptr_eq(
        &first.native.last().unwrap().factory,
        &desktop.preparation
    ));
    assert!(!Arc::ptr_eq(
        other.gamepads.as_ref().unwrap(),
        &desktop.gamepads
    ));
    assert!(!Arc::ptr_eq(
        unbound.gamepads.as_ref().unwrap(),
        &desktop.gamepads
    ));
}

#[test]
fn mediated_callbacks_recheck_preparation_and_installed_media_on_revocation() {
    struct Withdraw(Callbacks, mpsc::Sender<()>);
    impl SessionHooks for Withdraw {
        fn prepare(
            &mut self,
            _: &StreamInfo,
            _: &ProviderContext,
            decision: &mut Decision,
        ) -> ProviderResult<StreamPlan> {
            self.0.revoke();
            decision.fulfill(Ok(StreamPlan {
                prefer_encoder: Some("withdrawn".into()),
                ..Default::default()
            }))
        }
        fn event(
            &mut self,
            _: &SessionEvent,
            _: &ProviderContext,
            _: &mut Decision,
        ) -> ProviderResult<()> {
            panic!("no event subscription")
        }
        fn cleanup(&mut self) -> streaming_host_sdk::lifecycle::CleanupResult {
            self.1.send(()).unwrap();
            Ok(())
        }
    }

    let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
    let prepare = Callbacks::new("session.test", &[Callback::Prepare]).unwrap();
    let audio_only = Callbacks::new("stream.test", &[Callback::Audio]).unwrap();
    let (tx, cleaned) = mpsc::channel();
    let order = Arc::new(Mutex::new(Vec::new()));
    let pairing = Arc::into_inner(pairing)
        .unwrap()
        .with_mediated_session_hooks(Withdraw(prepare.clone(), tx), prepare.clone())
        .with_session_hooks(Plan(StreamPlan {
            prefer_encoder: Some("healthy".into()),
            ..Default::default()
        }))
        .with_mediated_stream_hooks(Native(order.clone(), "optional"), audio_only.clone())
        .with_stream_hooks(Native(order.clone(), "independent"));
    let (hooks, watch) = bind(&pairing.extensions, None);
    assert!(!prepare.permits(Callback::Prepare));
    assert_eq!(hooks.prefer_encoder(), Some("healthy"));
    let scope = ProviderScope::new(Logger::new(|_| Ok(())));
    let ctx = scope.context();
    native_video::check_layers(&hooks, &ctx, 1);
    let mut audio = hooks.audio(&ctx).wrap(Device::default());
    for expected in [vec!["independent", "optional"], vec!["independent"]] {
        let mut decision = Decision::default();
        let packet = audio
            .next_packet(Duration::ZERO, &mut decision)
            .unwrap()
            .unwrap();
        assert_eq!(packet.data, [1, 2]);
        assert_eq!(decision, Decision::fulfilled());
        assert_eq!(std::mem::take(&mut *order.lock().unwrap()), expected);
        audio_only.revoke();
    }
    assert_eq!(hooks.audio(&ctx).len(), 1);
    drop((watch, hooks, pairing));
    cleaned.recv_timeout(Duration::from_secs(2)).unwrap();
}

#[test]
fn withdrawn_feature_stops_advertising_and_keeps_its_selector_reserved() {
    let (_database, pairing) = crate::tests::moonlight_pairing_fixture();
    let callbacks = Callbacks::new("test.feature", &[Callback::Capability]).unwrap();
    let feature = ClientFeature {
        provider: "test.feature",
        feature: "display",
        client: "client",
        version: 1,
        capability: || Some("private"),
        exclusive: Some(streaming_host_sdk::session::ExclusiveLaunch {
            namespace: "display-v1",
            selector: "pairedDisplayV1",
        }),
    };
    let pairing = Arc::into_inner(pairing)
        .unwrap()
        .with_mediated_client_feature(feature, callbacks.clone())
        .unwrap();
    let ext = &pairing.extensions;
    assert!(ext.suggestions(true, "device").contains("private"));
    let fields = [("pairedDisplayV1".into(), "private".into())].into();
    assert!(matches!(ext.exclusive(&fields), Ok(true)));
    callbacks.revoke();
    assert!(ext.suggestions(true, "device").is_empty());
    assert!(ext.reserved_selector("pairedDisplayV1"));
    assert!(ext.exclusive(&fields).is_err());
}

#[cfg(windows)]
impl Extensions {
    pub(in crate::moonlight) fn windows_test_bindings(&self) -> (Bindings, Watch) {
        bind(self, None)
    }
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn stream_provider_stacks_audio_checks_and_claims_only_the_controller() {
    use streaming_host_sdk::session::Resources;
    let order = Arc::default();
    let provider = || Native(Arc::clone(&order), "linked");
    let filters = Resources {
        exclusive_controller: false,
        verified_audio_capture: true,
    };
    let controller = Resources {
        exclusive_controller: true,
        verified_audio_capture: false,
    };
    let setup = || Pairing::temporary().unwrap();
    assert!(
        setup()
            .with_stream_provider(provider(), filters, &[("TEST", "1")])
            .is_err()
    );
    let pairing = setup()
        .with_stream_provider(provider(), filters, &[])
        .unwrap()
        .with_stream_provider(provider(), filters, &[])
        .unwrap();
    assert!(pairing.extensions.session_audio);
    assert!(pairing.windows_provider_owners().is_empty());
    let pairing = pairing
        .with_stream_provider(provider(), controller, &[("TEST", "1")])
        .unwrap();
    assert_eq!(pairing.extensions.native.len(), 3);
    assert_eq!(pairing.windows_provider_owners().len(), 1);
    assert!(pairing.extensions.replaces_gamepads());
    let selected = &pairing.extensions.native[2].callbacks;
    assert!(selected.permits(Callback::Audio));
    assert!(!selected.permits(Callback::Input));
    assert!(!selected.permits(Callback::Feedback));
    assert!(
        pairing
            .with_stream_provider(provider(), controller, &[])
            .is_err()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_desktop_rejects_replacement_but_keeps_filters_and_other_workers()
-> Result<(), crate::Error> {
    use streaming_host_display_engine::capture::VirtualScreenCapture;

    let order = Arc::default();
    let mut pairing = Pairing::temporary()?.with_stream_hooks(Native(Arc::clone(&order), "before"));
    let (sink, warnings) = mpsc::channel();
    pairing.protocol.logger = Logger::with_diagnostics(move |record| {
        if let streaming_host_sdk::logging::Diagnostic::Warning(w) = record {
            sink.send(w.reason.clone()).unwrap();
        }
        Err(std::io::Error::other("diagnostics unavailable"))
    });
    let register = |p: &mut Pairing, owner: &'static str| {
        p.register_linux_desktop::<VirtualScreenCapture, Device>(
            owner,
            |_, _, _, _| panic!("registration must not open a display"),
            |_| Ok(Device::default()),
        )
    };
    assert!(register(&mut pairing, "bad id").is_err());
    assert!(pairing.extensions.linux_desktop.is_none());
    register(&mut pairing, "primary")?;
    let original = pairing.extensions.linux_desktop.clone().unwrap();
    for owner in ["primary", "competitor"] {
        let error = pairing
            .register_linux_desktop::<VirtualScreenCapture, Device>(
                owner,
                |_, _, _, _| panic!("conflicting capture must not run"),
                |_| panic!("conflicting input must not run"),
            )
            .unwrap_err();
        let reason = error.to_string();
        assert!(reason.contains("primary") && reason.contains(owner));
        let selected = pairing.extensions.linux_desktop.as_ref().unwrap();
        assert!(Arc::ptr_eq(&selected.capture, &original.capture));
        assert!(Arc::ptr_eq(&selected.input, &original.input));
    }
    let warnings: Vec<_> = warnings.try_iter().collect();
    assert_eq!(warnings.len(), 3);
    assert!(warnings[2].contains("primary") && warnings[2].contains("competitor"));
    let mut other = Pairing::temporary()?;
    register(&mut other, "competitor")?;

    let pairing = pairing.with_stream_hooks(Native(Arc::clone(&order), "after"));
    let (mut hooks, _watch) = bind(&pairing.extensions, None);
    hooks.linux_desktop = pairing.extensions.linux_desktop.clone();
    let scope = ProviderScope::new(Logger::stderr("test"));
    assert_eq!(hooks.capture(&scope.context()).len(), 2);
    let selected = pairing.extensions.linux_desktop.as_ref().unwrap();
    let input = (selected.input)(Logger::stderr("test"), hooks).unwrap();
    input
        .submit(InputEvent::GamepadState {
            pad: 3,
            active_mask: 8,
            buttons: 18,
            left_trigger: 0,
            right_trigger: 0,
            left_x: 0,
            left_y: 700,
            right_x: 0,
            right_y: i16::MAX,
        })
        .unwrap()
        .wait()
        .unwrap();
    assert_eq!(*order.lock().unwrap(), ["before", "after"]);
    assert_eq!(
        input.poll_feedback().unwrap().wait().unwrap(),
        [GamepadFeedback {
            pad: 3,
            effect: GamepadEffect::Rumble {
                low: 1000,
                high: 2000
            }
        }]
    );
    Ok(())
}
