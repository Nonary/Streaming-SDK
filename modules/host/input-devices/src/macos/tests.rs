use super::*;
use vibeshine_sdk::outcome::{
    Disposition,
    contract::{self, Effect, Scenario},
};
use vibeshine_sdk::stream::InputHooks;

#[derive(Default)]
struct State {
    denied: bool,
    failed: bool,
    local: Option<Control>,
    events: Vec<(Event, u64, Option<u32>)>,
}

#[derive(Clone)]
struct Recording(Arc<Mutex<State>>, usize);

impl Default for Recording {
    fn default() -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        Self(Default::default(), NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

impl Device for Recording {
    fn available(&self) -> bool {
        !self.0.lock().unwrap().denied
    }

    fn local_down(&self, control: Control) -> bool {
        self.0.lock().unwrap().local == Some(control)
    }

    fn post(&self, event: Event, flags: u64, drag: Option<u32>) -> io::Result<()> {
        let mut state = self.0.lock().unwrap();
        if state.failed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        state.events.push((event, flags, drag));
        Ok(())
    }
}

impl Recording {
    fn attach(&self, desktop: &DesktopInput, member: &str) -> ProviderResult<MacInput> {
        let name = format!("test macOS desktop {}", self.1);
        desktop.attach_with(
            member,
            Logger::new(|_| Err(io::Error::other("sink unavailable"))),
            &name,
            self.clone(),
        )
    }

    fn events(&self) -> Vec<(Event, u64, Option<u32>)> {
        std::mem::take(&mut self.0.lock().unwrap().events)
    }
}

const SHIFT: InputEvent = InputEvent::Key {
    usage: 225,
    pressed: true,
};
const RIGHT: InputEvent = InputEvent::PointerButton {
    usage: 3,
    pressed: true,
};
const MOVE: InputEvent = InputEvent::PointerMove { dx: -1, dy: 2 };

fn send(input: &mut MacInput, event: InputEvent) {
    let mut decision = Decision::default();
    input.apply(event, &mut decision).unwrap();
    assert_eq!(decision.disposition(), Disposition::Fulfilled);
}

#[test]
fn independent_members_share_drag_modifiers_and_release_only_their_presses() {
    let desktop = DesktopInput::default();
    let rec = Recording::default();
    let mut one = rec.attach(&desktop, "one").unwrap();
    let mut two = rec.attach(&desktop, "two").unwrap();
    assert!(rec.attach(&desktop, "one").is_err());
    assert!(rec.attach(&DesktopInput::default(), "three").is_err());
    for input in [&mut one, &mut two] {
        send(input, SHIFT);
        send(input, SHIFT);
        send(input, RIGHT);
    }
    one.cleanup().unwrap();
    one.cleanup().unwrap();
    let mut new = rec.attach(&desktop, "one").unwrap();
    send(
        &mut new,
        InputEvent::Key {
            usage: 225,
            pressed: false,
        },
    );
    send(&mut new, MOVE);
    let shift = 1 << 17;
    assert_eq!(
        rec.events(),
        [
            (Event::Control(Control::Key(56), true), shift, None),
            (Event::Control(Control::Button(1), true), shift, None),
            (Event::Move(-1, 2), shift, Some(1)),
        ]
    );
    drop(two);
    assert_eq!(
        rec.events(),
        [
            (Event::Control(Control::Key(56), false), 0, Some(1)),
            (Event::Control(Control::Button(1), false), 0, None),
        ]
    );
    new.cleanup().unwrap();
    rec.attach(&DesktopInput::default(), "three").unwrap();
}

#[test]
fn local_presses_permission_loss_and_recovery_do_not_replay_input() {
    let rec = Recording::default();
    let mut input = rec.attach(&DesktopInput::default(), "single").unwrap();
    let mut skipped = |event| {
        let mut decision = Decision::default();
        input.apply(event, &mut decision).unwrap();
        assert_eq!(
            decision.disposition(),
            Disposition::Changed(FailureAction::Degrade)
        );
        assert_eq!(decision.explanation().unwrap().operation, "moonlight.input");
    };
    rec.0.lock().unwrap().local = Some(Control::Key(56));
    skipped(SHIFT);
    skipped(InputEvent::GamepadArrival { pad: 0 });
    skipped(InputEvent::Key {
        usage: u16::MAX,
        pressed: true,
    });
    assert!(rec.events().is_empty());
    rec.0.lock().unwrap().local = None;
    send(&mut input, SHIFT);
    rec.0.lock().unwrap().denied = true;
    let mut decision = Decision::default();
    for _ in 0..2 {
        input.apply(RIGHT, &mut decision).unwrap();
        assert!(
            decision
                .explanation()
                .unwrap()
                .reason
                .contains("Accessibility")
        );
    }
    rec.0.lock().unwrap().denied = false;
    send(&mut input, MOVE);
    assert_eq!(
        rec.events(),
        [
            (Event::Control(Control::Key(56), true), 1 << 17, None),
            (Event::Control(Control::Key(56), false), 0, None),
            (Event::Move(-1, 2), 0, None),
        ]
    );
}

#[test]
fn unconfirmed_up_fences_replacement_even_after_the_last_member_drops() {
    let desktop = DesktopInput::default();
    let rec = Recording::default();
    let mut input = rec.attach(&desktop, "one").unwrap();
    send(&mut input, RIGHT);
    rec.0.lock().unwrap().failed = true;
    assert!(input.cleanup().is_err());
    assert!(rec.attach(&desktop, "one").is_err());
    assert!(rec.attach(&DesktopInput::default(), "two").is_err());
}

#[test]
fn wheel_remainders_and_signed_axes_are_local_to_each_member() {
    let desktop = DesktopInput::default();
    let rec = Recording::default();
    let mut first = rec.attach(&desktop, "first").unwrap();
    let mut second = rec.attach(&desktop, "second").unwrap();
    let half = InputEvent::Scroll {
        horizontal: 60,
        vertical: -60,
    };
    send(&mut first, half);
    send(&mut second, half);
    assert!(rec.events().is_empty());
    send(&mut first, half);
    send(
        &mut second,
        InputEvent::Scroll {
            horizontal: 0,
            vertical: 180,
        },
    );
    assert_eq!(
        rec.events(),
        [
            (Event::Wheel(-1, -1), 0, None),
            (Event::Wheel(1, 0), 0, None),
        ]
    );
}

#[test]
fn committed_text_is_bounded_complete_and_redacted() {
    for bytes in [&[][..], &[0xff], &[b'x'; 33], &[0xf0, 0x9f]] {
        assert!(matches!(decode_text(bytes), Packet::Invalid));
    }
    let rec = Recording::default();
    let mut input = rec.attach(&DesktopInput::default(), "one").unwrap();
    for value in ["入力 🍎", "12345678123456781234567812345678"] {
        let Packet::Event(event @ InputEvent::Text(text)) = decode_text(value.as_bytes()) else {
            panic!("expected a committed text event");
        };
        assert_eq!(text.as_str(), value);
        assert!(!format!("{event:?}").contains(value));
        send(&mut input, event);
        assert_eq!(rec.events(), [(Event::Text(text), 0, None)]);
    }
}

#[test]
fn keyboard_positions_and_display_edges_round_trip() {
    assert_eq!(key_code(4), Some(0));
    assert_eq!(key_code(40), Some(36));
    assert_eq!(key_code(82), Some(126));
    assert_eq!(key_code(231), Some(54));
    assert_eq!(key_code(112), None);
    let mut occupied = BTreeSet::new();
    for code in (0..=255).filter_map(key_code) {
        assert!(occupied.insert(code));
    }
    assert_eq!(display_axis(-1440.0, 1440.0, 0).unwrap(), -1440.0);
    assert_eq!(display_axis(-1440.0, 1440.0, u16::MAX).unwrap(), -1.0);
    assert_eq!(display_axis(0.0, 900.0, 32768).unwrap(), 450.0);
    assert!(display_axis(0.0, 0.0, 1).is_err());
}

#[test]
fn input_hooks_keep_decisions_through_failure_dropped_diagnostics_and_recovery() {
    let rec = Recording::default();
    let mut input = rec.attach(&DesktopInput::default(), "single").unwrap();
    contract::verify(|scenario| {
        let event = match scenario {
            Scenario::Idle => InputEvent::PointerButton {
                usage: 1,
                pressed: false,
            },
            Scenario::ExplainedFallback => InputEvent::GamepadArrival { pad: 0 },
            _ => MOVE,
        };
        rec.0.lock().unwrap().failed = matches!(
            scenario,
            Scenario::Failed | Scenario::UnexplainedFallback | Scenario::ContradictoryDisposition
        );
        let mut hooks = InputHooks::default();
        hooks.push(move |event, next, decision| match scenario {
            Scenario::Unanswered => Ok(()),
            Scenario::UnexplainedFallback => {
                assert!(next.call(event).is_err());
                Ok(())
            }
            Scenario::ContradictoryDisposition => {
                *decision = Decision::fulfilled();
                next.call(event)
            }
            _ => next.call(event),
        });
        let mut decision = Decision::default();
        let result = hooks.run(event, &mut decision, Result::is_ok, |event, inner| {
            input.apply(event, inner)
        });
        let output = rec.events();
        if decision.check_result(result.is_ok()).is_err() {
            assert!(output.is_empty());
            return (Effect::Failed, true);
        }
        let effect = if result.is_err() {
            assert!(output.is_empty());
            assert_eq!(decision.explanation().unwrap().operation, "moonlight.input");
            Effect::Failed
        } else if decision.explanation().is_some() {
            assert!(output.is_empty());
            Effect::Fallback
        } else if output.is_empty() {
            Effect::Idle
        } else {
            assert_eq!(output, [(Event::Move(-1, 2), 0, None)]);
            Effect::Delivered
        };
        (effect, false)
    });
}
