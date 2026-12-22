use super::*;
use vibeshine_sdk::client::{self, DisplayMode};
use vibeshine_sdk::outcome::{Completion, Disposition};
use vibeshine_sdk::{encoder::EncoderFrame, stream::CaptureProvider};

fn catalog() -> Catalog {
    Catalog {
        launch: true,
        view: true,
        terminate: true,
        ..Default::default()
    }
}

#[test]
fn usage_preserves_each_transport_phase_for_a_shared_client() {
    assert_eq!(Slot::Streaming.shared(Slot::Retained), Slot::Streaming);
    assert_eq!(Slot::Retained.shared(Slot::Streaming), Slot::Streaming);
    assert_eq!(Slot::Stopping.shared(Slot::Retained), Slot::Retained);
    assert_eq!(Slot::Starting.shared(Slot::Stopping), Slot::Starting);
    let mut screens = ScreenUsage::default();
    screens.observe(Slot::Empty);
    assert_eq!(screens.lifecycle(), "released");
    screens.observe(Slot::Stopping);
    assert_eq!(screens.lifecycle(), "leased");
    screens.observe(Slot::Starting);
    assert_eq!(screens.lifecycle(), "applying");
    screens.observe(Slot::Retained);
    assert_eq!(screens.lifecycle(), "ready");
    screens.observe(Slot::Streaming);
    assert_eq!(screens.lifecycle(), "ready");
    assert_eq!(
        (
            screens.streaming,
            screens.retained,
            screens.starting,
            screens.stopping
        ),
        (1, 1, 1, 1)
    );
}

#[test]
fn vibeshine_identities_match_cached_and_ranked_wire_tiles() {
    use Control::*;
    for (index, control) in [
        Resume,
        DisconnectMonitor,
        DisconnectInput,
        Terminate,
        Monitor,
        Input,
        RunningGame,
    ]
    .into_iter()
    .enumerate()
    {
        let id = 2_147_483_501 + index as u32;
        assert_eq!(control.id(), id);
        assert_eq!(Control::from_id(id), Some(control));
        assert_eq!(
            Control::from_id(id + 100),
            (control != RunningGame).then_some(control)
        );
        assert_eq!(
            Control::from_id(id + 10),
            matches!(control, Resume | Terminate | Monitor | Input).then_some(control)
        );
        let uuid = format!("9a1c5a25-58fe-40e0-b9aa-7d3f0000000{}", index + 1);
        assert_eq!(control.uuid(), uuid);
        assert_eq!(Control::from_uuid(&uuid.to_uppercase()), Some(control));
        assert_eq!(Control::from_uuid(&(uuid + "0")), None);
        let cover = RemoteSessions.artwork(id).unwrap();
        assert!(cover.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
    assert!(Control::from_uuid("9a1c5a25-58fe-40e0-b9aa-7d3f00000000").is_none());
    assert!(Control::from_uuid("aé").is_none());
    assert!(RemoteSessions.artwork(1).is_none());
}

#[test]
fn hidden_system_apps_leave_reconnect_and_cleanup_controls_available() {
    use Control::*;
    let mut state = catalog();
    state.hidden = vec![Input, Monitor];
    assert!(state.controls().is_empty());
    state.input = true;
    assert_eq!(state.controls(), [DisconnectInput.entry(), Input.entry()]);
    state.input = false;
    state.monitor = true;
    assert_eq!(
        state.controls(),
        [Resume.entry(), DisconnectMonitor.entry()]
    );
    for (key, role) in Control::SYSTEM_APPS {
        assert_eq!(role.system_key(), Some(key));
        assert!(role.available(&state.hidden, true));
    }
}

#[test]
fn catalog_is_specific_to_the_verified_owner_and_permissions() {
    use Control::*;
    let controls = |catalog: &Catalog| {
        catalog
            .controls()
            .into_iter()
            .map(|e| Control::from_id(e.id).unwrap())
            .collect::<Vec<_>>()
    };
    let mut state = catalog();
    assert_eq!(controls(&state), [Input, Monitor]);
    state.input = true;
    assert_eq!(controls(&state), [DisconnectInput, Input]);
    state.input = false;
    state.monitor = true;
    assert_eq!(controls(&state), [Resume, DisconnectMonitor, Monitor]);
    state.custom_monitor = true;
    assert_eq!(controls(&state), [Resume, DisconnectMonitor]);
    state.terminate = false;
    state.launch = false;
    assert_eq!(controls(&state), [Resume]);
    state.monitor = false;
    assert!(controls(&state).is_empty());
    state.game = true;
    assert_eq!(controls(&state), [Resume]);
    assert_eq!(state.controls()[0].id, 2_147_483_511);
    assert_eq!(state.controls()[0].name, "  Resume");
    state.owner = true;
    assert!(controls(&state).is_empty());
}

#[test]
fn running_copy_avoids_aliases_configured_ids_and_reserved_controls() {
    let mut state = Catalog {
        game: true,
        ..catalog()
    };
    let game = Entry {
        id: 99,
        name: "Stream".into(),
        ..Default::default()
    };
    let first = state.running_tile(&game, []).unwrap();
    assert_eq!(first.id, 99 ^ 0x4000_0000);
    assert_eq!(first.name, "     Stream");
    assert_eq!(first.uuid, Control::RunningGame.uuid());
    assert_eq!(
        state
            .running_tile(&game, [first.id, first.id + 1])
            .unwrap()
            .id,
        first.id + 2
    );
    let colliding = Entry {
        id: Control::Monitor.id() ^ 0x4000_0000,
        ..game.clone()
    };
    assert_eq!(
        state.running_tile(&colliding, []).unwrap().id,
        Control::RunningGame.id() + 1
    );
    state.owner = true;
    assert!(state.running_tile(&game, []).is_none());
    state.owner = false;
    state.monitor = true;
    assert!(state.running_tile(&game, []).is_none());
}

#[test]
fn reconnect_precedes_create_and_pending_or_retiring_claims_are_fenced() {
    use Slot::*;
    let mut slots = [Empty; MAX_SCREENS as usize];
    assert_eq!(select_slot(&slots, false), None);
    assert_eq!(select_slot(&slots, true), Some(0));
    slots[5] = Retained;
    assert_eq!(select_slot(&slots, true), Some(5));
    assert_eq!(select_slot(&slots, false), Some(5));
    slots[1] = Starting;
    assert_eq!(select_slot(&slots, true), Some(5));
    slots[1] = Stopping;
    assert_eq!(select_slot(&slots, false), Some(5));
    slots[5] = Empty;
    assert_eq!(select_slot(&slots, false), None);
    assert_eq!(select_slot(&slots, true), None);
    slots[1] = Starting;
    assert_eq!(select_slot(&slots, true), None);
    slots.fill(Streaming);
    assert_eq!(select_slot(&slots, true), None);
}

#[test]
fn client_provider_fulfills_page_and_private_plan_contracts() {
    let logger = Logger::stderr(MODULE_ID);
    let page = Page {
        entries: catalog().controls(),
        hdr: true,
        ..Default::default()
    };
    let rows = client::PAGE.run(&RemoteSessions, &page, &logger);
    rows.decision.check(Some(Disposition::Fulfilled)).unwrap();
    assert_eq!(rows.result.len(), 2);
    assert!(!rows.result[0].hdr && rows.result[1].hdr);
    assert_eq!(
        rows.result[1].fields,
        [
            ("UUID".into(), Control::Monitor.uuid()),
            ("ArtVersion".into(), "remote-session-v6".into())
        ]
    );
    let request = Launch {
        app: Control::Monitor.entry(),
        tile: None,
        requested: DisplayMode {
            width: 1920,
            height: 1080,
            refresh_millihz: 59940,
        },
        virtual_display: Some(false),
        local_audio: false,
        hdr: true,
        active: false,
        preferences: Default::default(),
        attributes: Default::default(),
        device: Default::default(),
        fields: Default::default(),
        context: Default::default(),
    };
    let plan = client::PLAN.run(&RemoteSessions, &request, &logger);
    plan.decision.check(Some(Disposition::Fulfilled)).unwrap();
    assert_eq!(plan.result.display, Some(request.requested));
    assert_eq!(plan.result.virtual_display, Some(true));
    assert!(!plan.result.actions && plan.result.variables.is_empty());
}

#[test]
fn every_input_picture_is_independent_opaque_black_and_advances_time() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CLOCK: AtomicU64 = AtomicU64::new(0);
    let mut black = BlackFrames::new(320, 240, || CLOCK.load(Ordering::Relaxed));
    for n in 1..=4 {
        let captured = 9_835_000_000_000 + n * 16_683_350;
        CLOCK.store(captured, Ordering::Relaxed);
        let captured = Completion::run(|outcome| black.capture(outcome));
        captured
            .decision
            .check(Some(Disposition::Fulfilled))
            .unwrap();
        let EncoderFrame::Cpu(mut frame) = captured.result.unwrap().unwrap() else {
            panic!("expected CPU frame")
        };
        assert_eq!(frame.sequence, n);
        assert_eq!(frame.timestamp_ns, CLOCK.load(Ordering::Relaxed));
        assert_eq!(frame.planes[0].stride, 1280);
        assert_eq!(frame.bytes.len(), 320 * 240 * 4);
        assert!(
            frame
                .bytes
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == [0, 0, 0, 255])
        );
        frame.bytes.fill(123);
    }
}
