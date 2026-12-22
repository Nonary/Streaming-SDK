//! A standalone signed hook. This sample requests encrypted discovery
//! independently of the selected client protocol. Only install it on a
//! host where plain HTTP discovery is intentionally unavailable.
use vibeshine_sdk::{
    client::{
        hooks::{Advice, Event, Listener, Requirement, Stage},
        operations, worker,
    },
    logging::Logger,
    outcome::Decision,
};

struct PrivateDiscovery;

impl Listener for PrivateDiscovery {
    fn event(&self, event: &Event, _: &Logger, decision: &mut Decision) -> Advice {
        let mut advice = Advice::default();
        if event.stage == Stage::BeforeAuth && event.operation == operations::DISCOVER {
            advice.require.push(Requirement::Encrypted);
        }
        decision.fulfill(advice)
    }
}

pub fn main() -> Result<(), Box<dyn std::error::Error>> {
    worker::listener("example.discovery", &[Stage::BeforeAuth], PrivateDiscovery)?.publish()?;
    Ok(())
}
