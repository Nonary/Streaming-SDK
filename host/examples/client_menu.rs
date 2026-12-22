//! A standalone, input-only session menu. No primary protocol is required.
use vibeshine_sdk::{
    client::{
        Entry, Manifest, Protocol, SessionAction, SessionBindings, SessionButton, SessionFacts,
        SessionMenu,
    },
    logging::Logger,
    outcome::Decision,
};

pub struct Slate;

fn button(action: SessionAction, id: u32, uuid: &str, title: &str) -> SessionButton {
    SessionButton {
        action,
        entry: Entry {
            id,
            uuid: uuid.into(),
            name: title.into(),
        },
        aliases: Vec::new(),
        visibility: None,
        cover_reference: None,
    }
}

impl Protocol for Slate {
    fn manifest(&self) -> Manifest {
        let mut connect = button(
            SessionAction::Input,
            7012,
            "31dabab3-4004-4488-82da-3ef164802d23",
            "Slate controller",
        );
        connect.aliases.push(7014);
        connect.visibility = Some("slate-controller".into());
        let disconnect = button(
            SessionAction::DisconnectInput,
            7013,
            "5890538d-44f2-42c7-aa55-cdf7384840e7",
            "Release controller",
        );
        Manifest {
            query: vec!["slide".into()],
            target_key: Some("slide".into()),
            announcements: vec![("SlateVersion".into(), "1".into())],
            sessions: Some(SessionBindings {
                buttons: vec![connect, disconnect],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn menu(&self, facts: &SessionFacts, _: &Logger, d: &mut Decision) -> SessionMenu {
        let mut entries = Vec::new();
        if let Some(menu) = self.manifest().sessions {
            for b in menu.buttons {
                let include = match b.action {
                    SessionAction::Input => {
                        facts.launch
                            && facts.view
                            && !facts.input
                            && !facts.monitor
                            && !facts.hidden.contains(&b.action)
                    }
                    SessionAction::DisconnectInput => facts.input && facts.terminate,
                    _ => false,
                };
                if include {
                    entries.push(b.entry)
                }
            }
        }
        d.fulfill(SessionMenu {
            leading: entries.len(),
            entries,
        })
    }
}

pub fn main() -> Result<(), Box<dyn std::error::Error>> {
    vibeshine_sdk::client::worker::router(Slate)?.publish()?;
    Ok(())
}
