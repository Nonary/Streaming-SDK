//! A standalone paired text endpoint. The host checks device permission,
//! connection scope and the operator's separate service grant. The worker
//! never receives the clipboard bytes or a desktop handle.
use vibeshine_sdk::{
    client::{
        Check, DevicePolicy, MAX_BODY, Manifest, Protocol, Route, Rule, Scope, Source, Target,
    },
    interfaces::Requirement,
    settings::{Field, FieldKind, Schema},
};

pub struct Notes;

impl Protocol for Notes {
    fn manifest(&self) -> Manifest {
        let enabled =
            |key: &str, title: &str| Field::new(key, title, FieldKind::Boolean { default: false });
        let methods = [
            (
                "notes.read",
                "read_text",
                Source::Get("/notes/text".into()),
                "read",
                0,
            ),
            (
                "notes.write",
                "write_text",
                Source::Post("/notes/text".into()),
                "write",
                MAX_BODY,
            ),
        ];
        let mut manifest = Manifest {
            device: DevicePolicy {
                schema: Some(
                    Schema::from_fields(
                        "Desktop notes",
                        [
                            enabled("read_text", "Receive text from this computer"),
                            enabled("write_text", "Send text to this computer"),
                        ],
                    )
                    .unwrap(),
                ),
                ..Default::default()
            },
            ..Default::default()
        };
        for (name, key, source, method, max_body) in methods {
            manifest.device.rules.push(Rule {
                operation: name.into(),
                field: key.into(),
                require: Check::Equals(true.into()),
            });
            manifest.routes.push(Route {
                source,
                operation: name.into(),
                scope: Scope::Connected,
                max_body,
                target: Target::Service {
                    interface: Requirement::new("vibeshine.desktop-text", 1, 0),
                    operation: method.into(),
                },
            });
        }
        manifest
    }
}

pub fn main() -> Result<(), Box<dyn std::error::Error>> {
    vibeshine_sdk::client::worker::router(Notes)?.publish()?;
    Ok(())
}
