pub const CONTROLLER: u32 = 1 << 8;
pub const TOUCH: u32 = 1 << 9;
pub const PEN: u32 = 1 << 10;
pub const MOUSE: u32 = 1 << 11;
pub const KEYBOARD: u32 = 1 << 12;
pub const WRITE_TEXT: u32 = 1 << 16;
pub const READ_TEXT: u32 = 1 << 17;
pub const SERVER_COMMAND: u32 = 1 << 20;
pub const LIST: u32 = 1 << 24;
pub const VIEW: u32 = 1 << 25;
pub const LAUNCH: u32 = 1 << 26;
pub const NATIVE: u32 = LIST | VIEW | LAUNCH | MOUSE | KEYBOARD | CONTROLLER;
pub const SUPPORTED: u32 = NATIVE | TOUCH | PEN | WRITE_TEXT | READ_TEXT | SERVER_COMMAND;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Grants(pub u32);

impl Grants {
    pub fn allows(self, mask: u32) -> bool {
        self.0 & mask != 0
    }
    pub fn catalog(self) -> bool {
        self.allows(LIST | VIEW | LAUNCH)
    }
    pub fn view(self) -> bool {
        self.allows(VIEW | LAUNCH)
    }
}

use super::*;
use vibeshine_sdk::{interfaces::Requirement, settings::Field};

const READ: &str = "text.read";
const WRITE: &str = "text.write";
const EXEC: &str = "shortcut.run";
const REJECT: &str = "file.nonce";
const MASK: &str = "perm";

const BITS: [(u32, &str, &str); 11] = [
    (LIST, operations::CATALOG, "List applications"),
    (VIEW, operations::VIEW, "Join or resume a stream"),
    (LAUNCH, operations::LAUNCH, "Launch and quit apps"),
    (KEYBOARD, operations::KEYBOARD, "Keyboard"),
    (MOUSE, operations::MOUSE, "Mouse and scroll"),
    (CONTROLLER, operations::CONTROLLER, "Game controller"),
    (TOUCH, operations::TOUCH, "Touchscreen"),
    (PEN, operations::PEN, "Pen and eraser"),
    (WRITE_TEXT, WRITE, "Write host clipboard"),
    (READ_TEXT, READ, "Read host clipboard"),
    (SERVER_COMMAND, EXEC, "Run server commands"),
];

pub(super) fn policy() -> DevicePolicy {
    let schema = Schema::from_fields("Apollo access and commands", [
        Field::integer(MASK,"Permissions",NATIVE.into(),0..=u32::MAX.into())
            .with_description("Applies to this device in every client. Launch includes viewing and resuming. Clipboard and server commands require a connected stream and Apollo compatibility."),
        Field::new("enable_legacy_ordering", "Use legacy app ordering when enabled in Plugins", FieldKind::Boolean {default: true}),
    ]).expect("device schema");
    DevicePolicy {
        schema: Some(schema),
        exports: vec![MASK.into(), "enable_legacy_ordering".into()],
        rules: BITS
            .iter()
            .map(|&(bit, op, _)| Rule {
                operation: op.into(),
                field: MASK.into(),
                require: Check::AnyBits(match bit {
                    LIST => LIST | VIEW | LAUNCH,
                    VIEW => VIEW | LAUNCH,
                    _ => bit,
                }),
            })
            .collect(),
        enrollment: Some(Enrollment {
            when_enabled: "pairing_permissions".into(),
            first: Values::from([(MASK.into(), SUPPORTED.into())]),
            subsequent: Values::from([(MASK.into(), (LIST | VIEW).into())]),
        }),
        flags: vec![Flags {
            field: MASK.into(),
            items: BITS
                .iter()
                .map(|(bit, _, label)| (*bit, (*label).into()))
                .collect(),
        }],
    }
}

pub(super) fn advertised(facts: &DiscoveryFacts) -> u32 {
    if !facts.paired {
        return 0;
    }
    let saved = facts
        .attributes
        .get(MASK)
        .and_then(|v| v.as_u64())
        .unwrap_or_default() as u32;
    BITS.iter()
        .filter(|(_, op, _)| facts.available.contains(*op))
        .fold(0, |mask, (bit, _, _)| mask | (saved & bit))
}

pub(super) fn identifying_operations() -> Vec<String> {
    [READ, WRITE, EXEC].map(String::from).into()
}

pub(super) fn routes() -> Vec<Route> {
    let text = |operation: &str| Target::Service {
        interface: Requirement::new("vibeshine.desktop-text", 1, 0),
        operation: operation.into(),
    };
    let route = |source, operation: &str, max_body, target| Route {
        source,
        operation: operation.into(),
        scope: Scope::Connected,
        max_body,
        target,
    };
    vec![
        route(Source::Get(CLIPBOARD_PATH.into()), READ, 0, text("read")),
        route(
            Source::Post(CLIPBOARD_PATH.into()),
            WRITE,
            MAX_BODY,
            text("write"),
        ),
        route(
            Source::Control(COMMAND),
            EXEC,
            32,
            Target::ConfiguredShortcut,
        ),
        route(Source::Control(CLIPBOARD), WRITE, MAX_BODY, text("write")),
        route(
            Source::Control(FILE_NONCE),
            REJECT,
            MAX_INLINE,
            Target::Handler,
        ),
    ]
}

pub(super) fn action(request: &ActionRequest, logger: &Logger, decision: &mut Decision) -> Action {
    match (request.operation.as_str(), request.body.as_slice()) {
        // Artemis LiSendExecServerCmd pads its byte index to four bytes.
        (EXEC, [index] | [index, 0, 0, 0]) => decision.fulfill(Action::Shortcut((*index).into())),
        (READ | WRITE, _)
            if request.control || request.fields.get("type").is_some_and(|v| v == "text") =>
        {
            decision.fulfill(Action::Forward)
        }
        _ => {
            *decision = Decision::explained(
                logger,
                Warning::new(
                    "Apollo control action unavailable",
                    "The operation is unsupported or its parameters are malformed",
                    "The host skips this action and keeps the connection",
                )
                .for_operation("client.action", FailureAction::Degrade),
            );
            Action::Invalid
        }
    }
}
