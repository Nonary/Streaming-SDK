//! A protocol receives only the reports accepted by the normal focus, mapping,
//! release and local shortcut path, just like the linked network sink.
use super::*;
use crate::plugins::native::protocol::Events;
use serde_json::json;

pub(crate) fn protocol_route(
    intent: Intent,
    feed: PadFeed,
    events: Events,
) -> Route<PadFeed, Reports> {
    let mut route = Route::new(
        feed,
        Reports {
            events,
            previous: [None; 15],
        },
    );
    route.intent = intent;
    route
}

pub(crate) struct Reports {
    events: Events,
    previous: [Option<IndexedPad>; 15],
}

impl Sink for Reports {
    fn arrive(&mut self, family: Family, touchpad: bool, feedback: Feedback) -> bool {
        self.events.send(
            json!({"kind":"controller","family":family as u8,"touchpad":touchpad,
                                "capabilities":feedback.caps}),
        )
    }
    fn report(&mut self, state: Pad, active: bool) -> bool {
        self.events
            .send(json!({"kind":"pad","active":active,"state":state}))
    }
    fn slots(&mut self, pads: &[Option<IndexedPad>; 15], forward: bool) {
        let mut devices = *pads;
        if !forward {
            for pad in devices.iter_mut().flatten() {
                pad.state = Pad::default();
            }
        }
        if self.previous != devices
            && self
                .events
                .send(json!({"kind":"additional","pads":devices}))
        {
            self.previous = devices;
        }
    }
    fn mouse(&mut self, x: i16, y: i16, left: bool, right: bool) {
        self.events
            .send(json!({"kind":"pad_mouse","x":x,"y":y,"left":left,"right":right}));
    }
    fn motion(&mut self, sensor: u8, value: [f32; 3]) -> bool {
        self.events
            .send(json!({"kind":"motion","sensor":sensor,"value":value}))
    }
    fn battery(&mut self, state: u8, percent: u8) -> bool {
        self.events
            .send(json!({"kind":"battery","state":state,"percent":percent}))
    }
    fn surface(&mut self, index: u8, finger: u32, event: Touch) -> bool {
        let (phase, c) = match event {
            Touch::Down(c) => ("down", c),
            Touch::Up(c) => ("up", c),
            Touch::Move(c) => ("move", c),
        };
        self.events.send(
            json!({"kind":"pad_touch","surface":index,"finger":finger,"phase":phase,
                               "x":c.x,"y":c.y,"pressure":c.pressure}),
        )
    }
}
