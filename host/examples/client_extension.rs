//! A standalone, SDK-only provider. Install as a client extension to add
//! paired check-in and device policy alongside any selected client protocol.
//! It can also supply discovery metadata when selected as the primary.
use vibeshine_sdk::{
    client::{
        hooks::{Advice, Event, Guard, Requirement, Stage},
        *,
    },
    logging::Logger,
    outcome::Decision,
    settings::{Field, FieldKind, Schema},
};

pub struct Studio;

impl Protocol for Studio {
    fn manifest(&self) -> Manifest {
        let boolean = |key: &str, label: &str, default| {
            Field::new(key, label, FieldKind::Boolean { default })
        };
        let mut declaration = Manifest {
            settings: Some(
                Schema::from_fields(
                    "Studio status",
                    [boolean("ready", "Ready for check-in", true)],
                )
                .unwrap(),
            ),
            ..Default::default()
        };
        declaration.device.schema = Some(
            Schema::from_fields(
                "Studio permissions",
                [
                    boolean("studio_checkin", "Check in", false),
                    boolean("studio_desktop", "Use the shared desktop", false),
                ],
            )
            .unwrap(),
        );
        declaration.device.rules = [
            ("studio.checkin", "studio_checkin"),
            ("studio.desktop", "studio_desktop"),
        ]
        .map(|(operation, field)| Rule {
            operation: operation.into(),
            field: field.into(),
            require: Check::Equals(true.into()),
        })
        .into();
        // An unavailable listener cannot open the desktop to a guest.
        declaration.guards.push(Guard {
            stage: Stage::BeforeLaunch,
            operation: None,
            app_id: Some(1),
            require: Requirement::Permission("studio.desktop".into()),
        });
        declaration.listen = vec![Stage::BeforeAuth, Stage::AfterAuth];
        declaration.routes.push(Route {
            source: Source::Get("/studio/status".into()),
            operation: "studio.checkin".into(),
            scope: Scope::Paired,
            max_body: 0,
            target: Target::Handler,
        });
        declaration
    }

    fn event(&self, event: &Event, _: &Logger, decision: &mut Decision) -> Advice {
        let requirement = match event.stage {
            Stage::BeforeAuth if event.operation == "studio.checkin" => {
                Some(Requirement::Encrypted)
            }
            Stage::AfterAuth if event.operation == "studio.checkin" => Some(Requirement::Paired),
            _ => None,
        };
        decision.fulfill(Advice {
            require: requirement.into_iter().collect(),
        })
    }

    fn action(&self, request: &ActionRequest, _: &Logger, decision: &mut Decision) -> Action {
        let status = if request.settings["ready"] == true {
            "ready"
        } else {
            "away"
        };
        decision.fulfill(Action::Reply(status.into()))
    }

    fn interpret(&self, request: &Request, _: &Logger, decision: &mut Decision) -> Profile {
        decision.fulfill(Profile {
            active: true,
            context: request.settings.clone(),
            ..Profile::default()
        })
    }

    fn discovery(&self, facts: &DiscoveryFacts, _: &Logger, decision: &mut Decision) -> Discovery {
        let mut info = Discovery::ordinary(facts);
        info.fields
            .push(("StudioReady".into(), facts.context["ready"].to_string()));
        decision.fulfill(info)
    }
}

pub fn main() -> Result<(), Box<dyn std::error::Error>> {
    vibeshine_sdk::client::worker::router(Studio)?.publish()?;
    Ok(())
}
