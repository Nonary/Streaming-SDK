//! Optional desktop drivers. Reading the catalog must never allocate a pad,
//! lease a display, or change the active topology.
use super::{Entry, Install, Status, probe::Probe, requirement};
use std::io::ErrorKind;
use streaming_host_display_engine::windows::virtual_display::{self, Failure};
use streaming_host_services::drivers::State;

const GAMEPAD: &str = "windows.vibeshine-vhf-gamepad";
const DISPLAY: &str = "windows.sunshine-virtual-display";
pub(super) const DEPENDENCIES: [&str; 2] = [GAMEPAD, DISPLAY];

fn gamepad() -> Option<Result<String, ErrorKind>> {
    static PROBE: Probe<Result<String, ErrorKind>> = Probe::new();
    PROBE.get("vhf-discovery", || {
        crate::moonlight::inspect_driver().map_err(|e| e.kind())
    })
}

pub(crate) fn gamepad_ready() -> bool {
    matches!(gamepad(), Some(Ok(_)))
}

fn display() -> Option<Result<(), Failure>> {
    static PROBE: Probe<Result<(), Failure>> = Probe::new();
    PROBE.get(
        "sunshine-display-discovery",
        virtual_display::inspect_driver,
    )
}

pub(crate) fn display_ready() -> bool {
    matches!(display(), Some(Ok(())))
}

fn display_status(probe: Option<Result<(), Failure>>) -> (State, String) {
    match probe {
        Some(Ok(())) if virtual_display::in_remote_session()==Ok(true) => (State::Ready, "The Sunshine Remote Display Driver and display service verified the sole monitor in this Windows session. HDR still requires active presentation and FP16 capture.".into()),
        Some(Ok(())) => (State::Ready, "The Sunshine display driver answered the version and state queries. Temporary displays still require lease permission at launch.".into()),
        Some(Err(error)) => {
            let state = match error {
                Failure::Unavailable | Failure::RemoteUnavailable => State::Missing,
                Failure::Protocol => State::Unsupported,
                _ => State::Unavailable,
            };
            (state, format!("{error}. Physical displays can still be used."))
        }
        None => (State::Unavailable, "The virtual display check did not finish. Physical displays can still be used.".into()),
    }
}

pub(super) fn metadata(settings: &crate::config::Settings) -> serde_json::Value {
    if settings
        .option("dd_use_sunshine_virtual_display_driver")
        .and_then(serde_json::Value::as_bool)
        == Some(false)
    {
        return serde_json::json!({"configured":"sudovda","status":"failed","detail":"This host cannot create a SudoVDA display. Select Vibeshine or use a physical display."});
    }
    let probe = display();
    let (state, mut detail) = display_status(probe);
    let status = match state {
        State::Ready => "ready",
        State::Unsupported => {
            detail.push_str(if virtual_display::in_remote_session() == Ok(true) {
                " This session requires remote driver protocol 3.10+."
            } else {
                " The desktop driver must support protocol 3.7 or later in the 3.x series."
            });
            "version_incompatible"
        }
        _ => "failed",
    };
    serde_json::json!({"configured":"vibeshine", "active": (state == State::Ready).then_some("vibeshine"), "status":status, "detail":detail})
}

pub(super) fn inspect(id: String, entry: Entry) -> Status {
    let (name, state, detail, instructions) = match id.as_str() {
        GAMEPAD => {
            let (state, detail) = match gamepad() {
                Some(Ok(description)) => (State::Ready, description),
                Some(Err(ErrorKind::NotFound)) => (State::Missing, "No active Vibeshine virtual gamepad interface was found.".into()),
                Some(Err(ErrorKind::PermissionDenied)) => (State::Unavailable, "Windows denied access to the virtual gamepad interface for this account.".into()),
                Some(Err(ErrorKind::ResourceBusy)) => (State::Unavailable, "The virtual gamepad interface is busy. Check again after the other client releases it.".into()),
                Some(Err(ErrorKind::Unsupported | ErrorKind::InvalidData)) => (State::Unsupported, "The driver did not report compatible v2 controller profiles.".into()),
                _ => (State::Unavailable, "The host could not verify virtual controller support. Keyboard and mouse input remain available.".into()),
            };
            (
                "Vibeshine VHF Gamepad",
                state,
                detail,
                "Check the signed Vibeshine virtual gamepad driver in Device Manager and the host account's access to it.",
            )
        }
        DISPLAY => {
            let (state, detail) = display_status(display());
            (
                "Sunshine Virtual Display",
                state,
                detail,
                if virtual_display::in_remote_session() == Ok(true) {
                    "Use a session provisioned with SUNSHINE_REMOTE_IDDCX protocol 3.10+ and the matching display broker service. Standard RDP uses its own display driver."
                } else {
                    "Check the Sunshine driver (protocol 3.7+) and the display broker service. Run Install-DisplayService.ps1 as administrator, then start the host elevated in the presenting session."
                },
            )
        }
        _ => unreachable!("only the two built-in Windows probes are registered"),
    };
    Status {
        id,
        name: name.into(),
        requirement: requirement(entry.required),
        state: state.as_str(),
        detail,
        version: None,
        install: (state != State::Ready).then(|| Install {
            documentation: Some("docs/web-console.md#windows-desktop-streaming"),
            instructions: instructions.into(),
            command: None,
        }),
        requested_by: entry.requested_by,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_inventory_distinguishes_missing_incompatible_and_inaccessible_displays() {
        for (error, expected) in [
            (Failure::Unavailable, State::Missing),
            (Failure::Protocol, State::Unsupported),
            (Failure::DriverAccess, State::Unavailable),
            (Failure::AmbiguousDriver, State::Unavailable),
        ] {
            let (state, explanation) = display_status(Some(Err(error)));
            assert_eq!(state, expected);
            assert!(explanation.contains(&error.to_string()));
        }
        assert_eq!(display_status(None).0, State::Unavailable);
        assert_eq!(display_status(Some(Ok(()))).0, State::Ready);
    }

    #[test]
    fn windows_inventory_lists_optional_probes_without_installing_drivers() {
        let inventory = crate::drivers::inventory();
        for id in DEPENDENCIES {
            let status = inventory.iter().find(|item| item.id == id).unwrap();
            assert_eq!(status.requirement, "optional");
            assert_ne!(status.state, "unregistered");
            assert!(!status.detail.is_empty());
            assert!(
                status
                    .install
                    .as_ref()
                    .is_none_or(|help| help.command.is_none())
            );
        }
    }
}
