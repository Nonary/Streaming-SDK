//! Apollo's client dialect. The same pure protocol implementation runs
//! as a trusted native plugin or a signed worker.
mod catalog;
mod launch;
mod permissions;
pub use permissions::*;
#[cfg(test)]
mod tests;

pub use catalog::*;
pub use launch::{Pacing, parse_mode};
pub use vibeshine_sdk::client::*;
use vibeshine_sdk::{
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
    settings::{Choice, Field, FieldKind, Schema, Values},
};

pub const MODULE_ID: &str = "vibeshine.apollo-compat";
pub const CLIPBOARD_PATH: &str = "/actions/clipboard";
pub const COMMAND: u16 = 0x3000;
pub const CLIPBOARD: u16 = 0x3001;
pub const FILE_NONCE: u16 = 0x3002;

pub fn schema() -> Schema {
    let activation = FieldKind::Choice {
        default: "auto".into(),
        options: [
            ("auto", "Automatic per client"),
            ("enabled", "Enabled for all clients"),
            ("disabled", "Disabled"),
        ]
        .into_iter()
        .map(|(value, label)| Choice {
            value: value.into(),
            label: label.into(),
        })
        .collect(),
    };
    let toggle = || FieldKind::Boolean { default: false };
    let command_list = || FieldKind::Text {
        default: "[]".into(),
        max_length: 2048,
    };
    let fields = [
        Field::new("mode", "Activation", activation)
            .with_description("Automatic recognizes Apollo requests on paired connections. Enable for clients that wait for the host to advertise support."),
        Field::new("enable_pairing", "Allow new pairings", FieldKind::Boolean { default: true })
            .with_description("Host-wide, including ordinary Moonlight. Turning this off closes pending pairings and invitations. Paired devices keep their access."),
        Field::new("enable_discovery", "Advertise host on the LAN", FieldKind::Boolean { default: true })
            .with_description("Host-wide mDNS discovery. Changes take effect within one minute. Clients can still connect by address."),
        Field::new("pairing_permissions", "Use Apollo permissions for new pairings", toggle())
            .with_description("Applies to every new device. The first paired device receives all supported access, including clipboard and commands. Later devices can only list apps and view streams. Existing devices keep their permissions."),
        Field::new("fallback_mode", "Default launch mode", FieldKind::Text {
            default: "1920x1080x60".into(),
            max_length: 32,
        })
            .with_description("Resolution and refresh rate to use when an Apollo launch omits its mode. For example, 1920x1080x59.94."),
        Field::new("headless_mode", "Headless mode", toggle())
            .with_description("Require a virtual display for Apollo desktop and application launches, even when the client has no virtual display preference."),
        Field::new("double_refreshrate", "Double virtual display refresh rate", toggle())
            .with_description("Request twice the launch refresh on virtual displays. A 59.94 FPS stream requests 119.88 Hz. Encoding and script FPS stay unchanged."),
        Field::new("isolated_virtual_display_option", "Isolate the Windows virtual display", toggle())
            .with_description("Place the owned monitor at the lower-right corner so it shares no edge with another screen. Other monitors keep their positions."),
        Field::new("forward_rumble", "Forward controller rumble", FieldKind::Boolean { default: true })
            .with_description("Send ordinary gamepad vibration to the client. Other feedback, including lightbar and adaptive triggers, is independent."),
        Field::new("limit_framerate", "Limit encoding to the launch refresh rate", FieldKind::Boolean { default: true })
            .with_description("Keep the display rate and restore the bitrate for Artemis Warp mode. Turn off to use the decoder rate when it fits the host profile."),
        Field::new("envvar_compatibility_mode", "Round FPS for Sunshine scripts", toggle())
            .with_description("Use a whole number for SUNSHINE_CLIENT_FPS. APOLLO_CLIENT_FPS retains the fractional refresh rate."),
        Field::new("legacy_ordering", "Preserve app order on older clients", toggle())
            .with_description("Prefix app titles with invisible sorting characters. Modern Artemis clients read the app index directly."),
        Field::new("input_only", "Offer Remote Input and Terminate", toggle())
            .with_description("Remote Input sends a blank picture and no desktop audio. While an app is running, select it again to resume."),
        Field::new("state_commands", "Global resume and pause commands", command_list())
            .with_description(r#"Ordered JSON list, e.g. [{"do":"on-resume","undo":"on-pause"}]. Runs as the host user before application-specific actions."#),
        Field::new("server_commands", "Server commands", command_list())
            .with_description(r#"Ordered JSON list, e.g. [{"name":"Example","cmd":"example"}]. Only clients granted server commands can request an index. Runs as the host user."#),
    ];
    Schema::from_fields("Apollo Backwards Compatibility", fields).expect("built-in Apollo settings")
}

fn valid_fallback(value: &str) -> bool {
    parse_mode(value).is_some_and(|mode| {
        (320..=3840).contains(&mode.width)
            && mode.width.is_multiple_of(2)
            && (240..=2160).contains(&mode.height)
            && mode.height.is_multiple_of(2)
            && (15000..=120000).contains(&mode.refresh_millihz)
    })
}

pub fn detect<'a>(path: &str, field: impl Fn(&str) -> Option<&'a str>) -> Signal {
    match path {
        CLIPBOARD_PATH => Signal::Exclusive,
        "/pair" if field("otpauth").is_some() => Signal::Exclusive,
        "/launch" | "/resume" | "/appasset" | "/cancel"
            if field("appuuid").is_some()
                || field("scaleFactor").is_some()
                || field("virtualDisplay").is_some()
                || field("mode").is_some_and(|mode| {
                    parse_mode(mode).is_some()
                        && mode.rsplit_once('x').is_some_and(|(_, rate)| {
                            rate.contains('.') || rate.parse::<u32>().is_ok_and(|v| v >= 1000)
                        })
                })
                || field("appid")
                    .and_then(|s| s.parse().ok())
                    .is_some_and(special) =>
        {
            Signal::Exclusive
        }
        // Artemis adds its model to the normal Moonlight request ID pair on
        // discovery too. Do not classify generic pairing names or UUIDs alone.
        "/serverinfo" | "/applist" | "/appasset"
            if field("devicename").is_some_and(|s| !s.trim().is_empty() && s != "roth")
                && field("uniqueid").is_some_and(|s| !s.is_empty())
                && field("uuid").is_some_and(is_uuid) =>
        {
            Signal::Discovery
        }
        _ => Signal::Ordinary,
    }
}

pub fn is_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// The host supplies the provider's own settings, excluding privileged
/// bindings. Recognition never grants access or changes a pairing's policy.
pub struct Apollo;

impl Protocol for Apollo {
    fn manifest(&self) -> Manifest {
        Manifest {
            settings: Some(schema()),
            bindings: Bindings {
                pairing: Some("enable_pairing".into()),
                discovery: Some("enable_discovery".into()),
                shortcuts: Some("server_commands".into()),
                transitions: Some("state_commands".into()),
                disable_when: Some(("mode".into(), "disabled".into())),
            },
            query: [
                "type",
                "appuuid",
                "scaleFactor",
                "virtualDisplay",
                "mode",
                "appid",
                "devicename",
                "uniqueid",
                "uuid",
            ]
            .map(String::from)
            .into(),
            target_key: Some("appuuid".into()),
            display_key: Some("virtualDisplay".into()),
            listen: Vec::new(),
            guards: Vec::new(),
            device: permissions::policy(),
            invitation_proof: Some(InvitationProof {
                field: "otpauth".into(),
                transcript: Transcript::PinSaltPassphrase,
            }),
            routes: permissions::routes(),
            remember_on: permissions::identifying_operations(),
            console: Console {
                name: "Apollo".into(),
                invitation_title: Some("Pair with an Apollo invitation".into()),
                applications: true,
                devices: true,
                launch: true,
                reorder: true,
                links: Some(ClientLinks {
                    name: "Artemis".into(),
                    scheme: "art".into(),
                    file_extension: "art".into(),
                    pairing: PairingLink {
                        pin: "pin".into(),
                        passphrase: "passphrase".into(),
                        name: "name".into(),
                    },
                    shortcut: Shortcut {
                        action: "launch".into(),
                        fields: vec![
                            ("host_uuid".into(), LinkValue::HostUuid),
                            ("host_name".into(), LinkValue::HostName),
                            ("app_uuid".into(), LinkValue::AppUuid),
                            ("app_name".into(), LinkValue::AppName),
                        ],
                        format: ShortcutFormat::Bracketed {
                            heading: "Artemis app entry".into(),
                        },
                    },
                }),
            },
            ..Default::default()
        }
    }

    fn action(&self, request: &ActionRequest, logger: &Logger, decision: &mut Decision) -> Action {
        permissions::action(request, logger, decision)
    }

    fn validate(&self, edits: &Values, logger: &Logger, decision: &mut Decision) -> bool {
        if edits
            .get("fallback_mode")
            .is_some_and(|v| !v.as_str().is_some_and(valid_fallback))
        {
            *decision = Decision::explained(
                logger,
                Warning::new(
                    "Apollo launch mode was not saved",
                    "The requested resolution or refresh rate is invalid",
                    "The previous settings remain in effect",
                )
                .for_operation("client.validate", FailureAction::Degrade),
            );
            return false;
        }
        decision.fulfill(true)
    }

    fn interpret(&self, request: &Request, logger: &Logger, decision: &mut Decision) -> Profile {
        let settings = &request.settings;
        let signal = if request.signal == Signal::Ordinary {
            detect(&request.path, |name| {
                request.fields.get(name).map(String::as_str)
            })
        } else {
            request.signal
        };
        let active = match settings.get("mode").and_then(|v| v.as_str()) {
            Some("auto") => signal != Signal::Ordinary || request.remembered,
            Some("enabled") => true,
            Some("disabled") => false,
            _ => {
                *decision = Decision::explained(
                    logger,
                    Warning::new(
                        "Apollo compatibility settings unavailable",
                        "The Settings SDK could not supply an activation policy",
                        "The host keeps paired permissions and ordinary Moonlight behavior",
                    )
                    .for_operation("client.interpret", FailureAction::UseFallback),
                );
                return Profile::default();
            }
        };
        let mut profile = Profile {
            active,
            context: settings.clone(),
            ..Profile::default()
        };
        if active {
            profile.remember = signal == Signal::Exclusive;
            profile.direct_pointers = true;
            profile.suppress_rumble = settings.get("forward_rumble").is_some_and(|v| v == false);
            profile.catalog = catalog::catalog(flag(settings, "input_only"));
            if request
                .attributes
                .get("enable_legacy_ordering")
                .is_some_and(|v| v == false)
            {
                profile
                    .context
                    .insert("legacy_ordering".into(), false.into());
            }
            let fallback = settings
                .get("fallback_mode")
                .and_then(|v| v.as_str())
                .filter(|s| valid_fallback(s));
            if fallback.is_none() {
                *decision = Decision::explained(
                    logger,
                    Warning::new(
                        "Apollo launch default unavailable",
                        "The saved mode is invalid",
                        "A launch without a mode will use 1920x1080 at 60 FPS",
                    )
                    .for_operation("client.interpret", FailureAction::UseFallback),
                );
            }
            profile.selection = Selection {
                missing_id: Some("-1".into()),
                display: request.fields.get("mode").and_then(|m| parse_mode(m)),
                default_display: parse_mode(fallback.unwrap_or("1920x1080x60")),
                resume_matching: true,
                allow_viewers: true,
                resize_stream: true,
            };
        }
        if decision.explanation().is_none() {
            decision.fulfill(());
        }
        profile
    }

    fn discovery(&self, facts: &DiscoveryFacts, _: &Logger, decision: &mut Decision) -> Discovery {
        decision.fulfill(catalog::discovery(facts))
    }

    fn page(&self, page: &Page, _: &Logger, decision: &mut Decision) -> Vec<Row> {
        decision.fulfill(catalog::list(page))
    }

    fn plan(&self, facts: &Launch, logger: &Logger, decision: &mut Decision) -> Plan {
        launch::plan(facts, logger, decision)
    }

    fn artwork(&self, id: u32) -> Option<&[u8]> {
        tile_png(id)
    }
}

fn flag(values: &Values, name: &str) -> bool {
    values.get(name).is_some_and(|value| value == true)
}
