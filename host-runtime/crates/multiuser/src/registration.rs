//! Trusted distribution choices. The host grants resources and enforces
//! reservations. Only this plugin knows the desktop protocol and policy.
use super::MODULE_ID;
use streaming_host_sdk::{
    session::{ClientFeature, ExclusiveLaunch},
    settings::{Field, FieldKind, Schema},
};

pub fn suggestion(capability: fn() -> Option<&'static str>) -> ClientFeature {
    ClientFeature {
        provider: MODULE_ID,
        feature: "multiseat",
        client: "core.multiseat",
        version: 1,
        capability,
        exclusive: Some(ExclusiveLaunch {
            namespace: "seat-v1",
            selector: "pairedSeatV1",
        }),
    }
}

/// A managed profile owns application processes on the console. It has
/// no Windows desktop of its own. Publish status only, never an exclusive
/// selector that could send an isolated launch or resume to the console.
pub fn local_status() -> ClientFeature {
    ClientFeature {
        feature: "multiseat-local",
        version: 2,
        capability: || Some("console-only"),
        exclusive: None,
        ..suggestion(|| Some("console"))
    }
}

/// Distinct from v2 local multiplexing. Only a verified device binding
/// with the external desktop controller installed can receive this status.
pub fn managed_status() -> ClientFeature {
    ClientFeature {
        feature: "multiseat-managed",
        exclusive: None,
        ..suggestion(|| None)
    }
}

/// Device fields are saved by the authenticated host operator, never
/// selected by a streaming request.
pub struct DesktopAccounts;
pub(crate) const ACCOUNT: &str = "windows_account";

impl streaming_host_sdk::client::Protocol for DesktopAccounts {
    fn manifest(&self) -> streaming_host_sdk::client::Manifest {
        let mut manifest = streaming_host_sdk::client::Manifest::default();
        manifest.device.schema = Some(Schema::from_fields("Multiseat", [
            Field::new(ACCOUNT, "Isolated Windows account", FieldKind::Text {
                default: String::new(), max_length: 20,
            }).with_description("Leave blank to open games in the console user’s profile, with their files and saves. For another user, enter the local Windows account name enrolled with Set-MultiseatAccount.ps1 on the host. Enter @paired to reuse this device’s previous private profile. Changes apply to a new session."),
        ]).expect("static desktop account schema"));
        manifest
    }
}

const BUDGET: &str = "multiuser_gpu_budget";
const BORROW: &str = "multiuser_gpu_borrow";

pub fn settings() -> Result<Schema, streaming_host_sdk::settings::Error> {
    Schema::from_fields("Multiseat", [
        Field::new(BUDGET, "Player GPU budget (%)", FieldKind::Number {
            default: 60., min: Some(10.), max: Some(100.), step: Some(1.),
        }).with_description("Charge private XInput players for their own account’s GPU work on this desktop. Remote desktops use their session’s work. Requires the seat pacing ReShade add-on and an active frame limiter. The FPS limit sets the ceiling."),
        Field::new(BORROW, "Borrow unused GPU capacity", FieldKind::Boolean{ default:false })
            .with_description("Let this player exceed the budget while the GPU has spare capacity. Return to the configured budget when other players need it."),
    ].into_iter().chain(super::viewer::fields()))
}

#[cfg(windows)]
pub fn limiter(
    reader: streaming_host_sdk::settings::Reader,
) -> streaming_host_sdk::application::windows::JobLimiter {
    // Pin the configured local identity at registration, like the input provider.
    let owner = super::pacing::Owner::configured();
    limiter_for(reader, move || owner)
}

#[cfg(windows)]
pub(crate) fn limiter_for(
    reader: streaming_host_sdk::settings::Reader,
    owner: impl Fn() -> Result<super::pacing::Owner, &'static str> + Send + Sync + 'static,
) -> streaming_host_sdk::application::windows::JobLimiter {
    std::sync::Arc::new(move |context, job, activity, rate| {
        let read = || -> Result<_, streaming_host_sdk::settings::Error> {
            let s = reader.snapshot()?;
            Ok((s.get::<f64>(BUDGET)?.round() as u8, s.get::<bool>(BORROW)?))
        };
        let (budget, borrow) = read().map_err(|e| {
            let _ = context.logger().log_warning(
                "Multiseat GPU settings unavailable",
                &e.to_string(),
                "The game continues without a per-session frame limit",
            );
            std::io::Error::other(e)
        })?;
        super::pacing::start_for(context, job, activity, rate, budget, borrow, owner())
    })
}

#[cfg(windows)]
pub enum Controller {
    Managed,
    Private(super::PrivatePads),
    /// Created only after the provider has verified its worker channel.
    Worker(super::PrivatePads),
    Driver(super::Multiuser),
}

#[cfg(windows)]
impl Controller {
    pub fn launch_options(&self) -> streaming_host_sdk::application::windows::DesktopLaunchOptions {
        use std::time::Duration;
        use streaming_host_sdk::application::windows::{
            DesktopLaunchOptions, DesktopProfile, WindowPlacement,
        };

        DesktopLaunchOptions {
            profile: match self {
                Self::Worker(_) => DesktopProfile::CurrentProcess {
                    defaults: &[super::accounts::hosted::STEAM_IPC],
                },
                _ => DesktopProfile::Interactive,
            },
            // Games may restore a saved monitor late during startup. Stop
            // intervening once the startup window or retry budget expires.
            placement: WindowPlacement {
                watch: Duration::from_secs(45),
                retry_interval: Duration::from_secs(1),
                attempts: std::num::NonZeroU8::new(8).unwrap(),
                fit_fullscreen: true,
            },
        }
    }

    pub fn preparation(&self) -> Option<super::private::Prepare> {
        match self {
            Self::Private(pads) | Self::Worker(pads) => Some(pads.preparation()),
            Self::Managed | Self::Driver(_) => None,
        }
    }

    pub fn game_environment(&self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Managed | Self::Private(_) | Self::Worker(_) => &[],
            Self::Driver(pads) => pads.0.game_environment(),
        }
    }

    // Only newly created RDP desktops can publish their first output after
    // the game has chosen its audio device. Keep time for the application
    // launch inside the broker's cold-start budget.
    pub fn startup_audio_budget(&self) -> Option<std::time::Duration> {
        matches!(self, Self::Worker(_)).then_some(std::time::Duration::from_secs(22))
    }

    pub fn session_audio(&self) -> bool {
        matches!(self, Self::Driver(_))
    }
}

#[cfg(windows)]
impl streaming_host_sdk::session::StreamHooks for Controller {
    fn input(
        &self,
        info: &super::StreamInfo,
        context: &super::ProviderContext,
        input: &mut super::InputHooks,
        feedback: &mut super::FeedbackHooks,
    ) {
        match self {
            Self::Managed => {}
            Self::Private(pads) | Self::Worker(pads) => pads.input(info, context, input, feedback),
            Self::Driver(pads) => pads.input(info, context, input, feedback),
        }
    }
}

#[cfg(windows)]
pub fn configure<F>(
    value: &std::ffi::OsStr,
    grant: impl FnOnce() -> F,
) -> Result<(Controller, ClientFeature), &'static str>
where
    F: Fn(
            &streaming_host_sdk::network::Purpose,
        ) -> streaming_host_sdk::network::NetworkResult<
            Box<dyn streaming_host_sdk::network::TcpServer>,
        > + Send
        + Sync
        + 'static,
{
    use super::{Mode, Multiuser, private_pads, profile_capability, seat_capability};
    if value == "xinput" {
        let role = match std::env::var_os("VIBESHINE_MULTIUSER_PROFILE").as_deref() {
            Some(flag) if flag == "1" => profile_capability,
            None => seat_capability,
            _ => {
                return Err(
                    "Use 1 for a secondary profile host or leave VIBESHINE_MULTIUSER_PROFILE unset",
                );
            }
        };
        let controller = match std::env::var("VIBESHINE_MULTIUSER_PLAYER") {
            Ok(name) => Controller::Private(private_pads(&name)?),
            Err(std::env::VarError::NotPresent) => Controller::Managed,
            Err(_) => return Err("Invalid Windows player name"),
        };
        return Ok((controller, suggestion(role)));
    }
    let pads = match value.to_str() {
        Some("1") => Multiuser::new(Mode::Exclusive, grant()),
        Some("sdl") => Multiuser::new(Mode::Sdl, grant()),
        Some("vhf") => Multiuser::vhf(),
        _ => return Err("VIBESHINE_MULTIUSER must be 0, 1, sdl, vhf or xinput"),
    };
    Ok((Controller::Driver(pads), suggestion(seat_capability)))
}

#[cfg(windows)]
pub fn supervised() -> bool {
    std::env::var_os("VIBESHINE_MULTIUSER_SUPERVISED").as_deref() == Some(std::ffi::OsStr::new("1"))
}

#[cfg(windows)]
pub type Diagnostic = (&'static str, fn() -> &'static str, &'static str, bool);

/// One inventory probe and one longer cold counter probe, only on CLI startup.
#[cfg(windows)]
pub fn diagnostics(args: &[String]) -> Option<Result<[Diagnostic; 2], &'static str>> {
    if args.first()?.as_str() != "multiuser-check" {
        return None;
    }
    let controller: fn() -> &'static str = match &args[1..] {
        [] => || {
            if super::controller_inventory_available() {
                "The USB/IP driver answered the inventory query"
            } else {
                "The USB/IP driver is unavailable or incompatible. Controller input needs usbip-win2"
            }
        },
        [mode] if mode == "vhf" => super::vhf_readiness,
        [mode] if mode == "managed-vhf" => super::windows::managed_readiness,
        [mode] if mode == "xinput" => super::private_readiness,
        _ => {
            return Some(Err(
                "Use multiuser-check with optional vhf, managed-vhf or xinput",
            ));
        }
    };
    Some(Ok([
        (
            "controller",
            controller,
            "Controller verification timed out",
            false,
        ),
        (
            "pacing",
            if args.get(1).is_some_and(|s| s == "xinput") {
                super::pacing::profile_readiness
            } else {
                super::pacing_readiness
            },
            "GPU counter verification timed out",
            true,
        ),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn profile_has_no_isolated_launch_binding() {
        let local = local_status();
        assert_eq!((local.capability)(), Some("console-only"));
        assert!(local.exclusive.is_none());
    }

    #[test]
    fn paired_contract_and_operator_defaults() {
        let f = suggestion(|| Some("isolated"));
        assert_eq!(f.exclusive.unwrap().namespace, "seat-v1");
        assert_eq!(f.client, "core.multiseat");
        let schema = settings().unwrap();
        let values = schema.effective_values(&Default::default()).unwrap();
        assert_eq!(values[BUDGET].as_f64(), Some(60.));
        assert_eq!(values[BORROW].as_bool(), Some(false));
        assert!(!schema.fields[0].kind.accepts_value(&9.into()));
        assert!(schema.fields[0].kind.accepts_value(&45.into()));
    }
}
