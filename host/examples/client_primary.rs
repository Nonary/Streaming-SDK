//! A replacement primary using custom invitation and shortcut formats.
//! The operator configures commands. Only public names and indices cross
//! this interface. The host verifies the certificate and the signed proof.
use vibeshine_sdk::{
    client::*,
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
    settings::{Field, FieldKind, Schema},
};

pub struct Orchard;
const RUN: &str = "orchard.run";

impl Protocol for Orchard {
    fn manifest(&self) -> Manifest {
        let route = |source, max_body, target| Route {
            source,
            operation: RUN.into(),
            scope: Scope::Connected,
            max_body,
            target,
        };
        Manifest {
            settings: Some(
                Schema::from_fields(
                    "Orchard",
                    [Field::new(
                        "favorites",
                        "Favorite actions",
                        FieldKind::Text {
                            default: "[]".into(),
                            max_length: 2048,
                        },
                    )],
                )
                .unwrap(),
            ),
            bindings: Bindings {
                shortcuts: Some("favorites".into()),
                ..Default::default()
            },
            invitation_proof: Some(InvitationProof {
                field: "orchardProof".into(),
                transcript: Transcript::SaltPinPassphrase,
            }),
            console: Console {
                name: "Orchard".into(),
                invitation_title: Some("Invite an Orchard device".into()),
                links: Some(ClientLinks {
                    name: "Orchard".into(),
                    scheme: "orchard".into(),
                    file_extension: "orchard".into(),
                    pairing: PairingLink {
                        pin: "code".into(),
                        passphrase: "phrase".into(),
                        name: "label".into(),
                    },
                    shortcut: Shortcut {
                        action: "play".into(),
                        fields: vec![
                            ("machine".into(), LinkValue::HostId),
                            ("game".into(), LinkValue::AppUuid),
                            ("label".into(), LinkValue::AppName),
                        ],
                        format: ShortcutFormat::Json,
                    },
                }),
                ..Default::default()
            },
            device: DevicePolicy {
                schema: Some(
                    Schema::from_fields(
                        "Orchard permissions",
                        [Field::new(
                            "favorites",
                            "Use favorite actions",
                            FieldKind::Boolean { default: false },
                        )],
                    )
                    .unwrap(),
                ),
                rules: vec![Rule {
                    operation: RUN.into(),
                    field: "favorites".into(),
                    require: Check::Equals(true.into()),
                }],
                ..Default::default()
            },
            routes: vec![
                route(
                    Source::Get("/orchard/actions".into()),
                    0,
                    Target::ShortcutNames,
                ),
                route(
                    Source::Post("/orchard/actions/{index}".into()),
                    0,
                    Target::ConfiguredShortcut,
                ),
            ],
            query: vec!["game".into()],
            target_key: Some("game".into()),
            announcements: vec![("OrchardVersion".into(), "1".into())],
            ..Default::default()
        }
    }

    fn interpret(&self, _: &Request, _: &Logger, d: &mut Decision) -> Profile {
        d.fulfill(Profile {
            active: true,
            ..Default::default()
        })
    }

    fn action(&self, r: &ActionRequest, logger: &Logger, d: &mut Decision) -> Action {
        if let Some(value) = r.parameters.get("index") {
            if let Ok(index) = value.parse() {
                return d.fulfill(Action::Shortcut(index));
            }
            *d = Decision::explained(
                logger,
                Warning::new(
                    "Orchard action unavailable",
                    "The requested index is invalid",
                    "No command runs and the stream continues",
                )
                .for_operation("client.action", FailureAction::Degrade),
            );
            return Action::Invalid;
        }
        d.fulfill(Action::Respond(Response::json(&serde_json::json!(
            r.shortcuts
        ))))
    }
}

pub fn main() -> Result<(), Box<dyn std::error::Error>> {
    vibeshine_sdk::client::worker::router(Orchard)?.publish()?;
    Ok(())
}
