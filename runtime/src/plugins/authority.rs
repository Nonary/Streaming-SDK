//! Authorize host dispatch independently of the execution mode. The SDK
//! sandbox is the process boundary. Only explicit native mode permits DLLs.
use super::packaged::{Provider, Slot};
use crate::control::Result;
use std::sync::OnceLock;
use vibeshine_sdk_security::{Mediator, Operation};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Command {
    Host(String),
    Stream,
    Video,
    Audio,
    AudioFixture,
    Data,
    Input,
    CheckMedia,
    CheckPacing,
}

static ACTIVE: std::sync::Mutex<Option<Command>> = std::sync::Mutex::new(None);

/// A process can host one active viewer. End its grants and worker when the
/// blocking operation returns, including on early failure or a retry by an embedder.
pub(crate) struct Scope;

impl Drop for Scope {
    fn drop(&mut self) {
        #[cfg(any(windows, target_os = "linux"))]
        super::sdk_worker::shutdown();
        ACTIVE.lock().unwrap().take();
    }
}

impl Command {
    fn select(args: &[&str]) -> Option<Self> {
        Some(match args {
            [op, ..] if crate::session::host_operation(op) => Self::Host((*op).into()),
            ["stream", ..] => Self::Stream,
            ["video-fixture" | "demo-video", ..] => Self::Video,
            ["--audio-worker" | "--local-audio-worker", ..]
            | ["data-stream-v1", "audio-output"] => Self::Audio,
            ["audio-fixture"] => Self::AudioFixture,
            ["data-stream-v1", "data-output"] => Self::Data,
            ["input-status"] => Self::Input,
            ["plugins", "check-media"] => Self::CheckMedia,
            ["plugins", "check-pacing", ..] => Self::CheckPacing,
            _ => return None,
        })
    }

    pub(super) fn permits(&self, slot: Slot) -> bool {
        if *self == Self::CheckMedia {
            return Slot::MEDIA.contains(&slot);
        }
        match slot {
            Slot::LauncherUi | Slot::ClientProtocol => false,
            Slot::Pacing => matches!(self, Self::Stream | Self::Video | Self::CheckPacing),
            Slot::Host => matches!(self, Self::Host(_) | Self::Stream),
            Slot::Decoder
            | Slot::Renderer
            | Slot::VideoFilter
            | Slot::VideoRepair
            | Slot::VideoDraw
            | Slot::VideoSource => matches!(self, Self::Stream | Self::Video),
            Slot::Controllers => matches!(self, Self::Stream | Self::Input),
            Slot::Audio => matches!(self, Self::Stream | Self::Audio),
            Slot::Data => matches!(self, Self::Stream | Self::Data),
            Slot::Desktop | Slot::Session | Slot::SessionHooks => *self == Self::Stream,
        }
    }

    fn callbacks(&self, slot: Slot, id: &str, settings: bool) -> Result<Mediator> {
        if !self.permits(slot) {
            return Err(format!("no permission to load {id} for this command").into());
        }
        let mut callbacks = vec!["inspect"];
        if *self != Self::CheckMedia {
            if !matches!(self, Self::CheckPacing) {
                callbacks.push("open");
            }
            if settings {
                callbacks.push("settings");
            }
            match slot {
                Slot::Renderer => callbacks.push("window"),
                Slot::VideoDraw | Slot::VideoRepair | Slot::VideoSource => callbacks.push("device"),
                Slot::Host => callbacks.push(match self {
                    Self::Host(op) => op,
                    Self::Stream => "authorize",
                    _ => unreachable!(),
                }),
                _ => (),
            }
        }
        Ok(Mediator::callbacks(
            id,
            callbacks.into_iter().map(|name| Operation {
                interface: slot.interface().into(),
                major: 1,
                operation: name.into(),
            }),
        )?)
    }
}

// The launcher supplies its saved Diagnostics preference before spawning a
// backend. Freeze the choice before any plugin or callback can run.
pub(crate) fn isolated() -> bool {
    static ISOLATED: OnceLock<bool> = OnceLock::new();
    *ISOLATED.get_or_init(|| {
        cfg!(any(windows, target_os = "linux"))
            && !cfg!(test)
            && std::env::var_os("M7_CORE_SANDBOX").as_deref() != Some("off".as_ref())
    })
}

pub(crate) fn playback(live: bool, managed: bool) -> Result<Scope> {
    #[cfg(target_os = "linux")]
    if managed {
        super::sandbox::prepare_managed();
    }
    #[cfg(not(target_os = "linux"))]
    let _ = managed;
    enter(&[if live { "stream" } else { "video-fixture" }])
}

pub(crate) fn enter(args: &[&str]) -> Result<Scope> {
    if cfg!(any(windows, target_os = "linux")) && !isolated() && !cfg!(test) {
        eprintln!("[plugins] WARNING: native core plugins have full client access");
    }
    super::native::install_frame_clock();
    let mut active = ACTIVE.lock().unwrap();
    if active.is_some() {
        return Err("another client command is active".into());
    }
    #[cfg(target_os = "linux")]
    super::sandbox::prepare_local(args);
    *active = Command::select(args);
    Ok(Scope)
}

// The active operation may authorize provider calls from a presentation thread.
pub(super) fn active() -> Result<Command> {
    let selected = ACTIVE.lock().unwrap().clone();
    #[cfg(test)]
    return Ok(selected.unwrap_or(Command::Stream));
    #[cfg(not(test))]
    selected.ok_or_else(|| "package plugin policy was not initialized".into())
}

pub(crate) fn callbacks(slot: Slot, provider: &Provider) -> Result<Mediator> {
    let grants = active()?.callbacks(slot, provider.id(), !provider.settings.is_empty())?;
    if Slot::from_contract(&provider.descriptor.contract) != Some(slot)
        || !grants.allows(slot.interface(), 1, "inspect")
    {
        return Err("package provider does not match the authorized role".into());
    }
    Ok(grants)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk_security::Level;

    #[test]
    fn only_the_selected_host_action_is_available() {
        let command = Command::select(&["probe", "127.0.0.1"]).unwrap();
        let grant = command
            .callbacks(Slot::Host, "core.host-provider", false)
            .unwrap();
        assert_eq!(grant.grants().level(), Level::User);
        assert!(grant.allows("host-provider", 1, "probe"));
        for name in ["pair", "authorize", "settings", "device"] {
            assert!(!grant.allows("host-provider", 1, name));
        }
        assert!(
            command
                .callbacks(Slot::Session, "core.session-provider", false)
                .is_err()
        );
        assert!(Command::select(&["plugins", "manage", "state"]).is_none());
    }

    #[test]
    fn preflight_cannot_open_and_lending_is_role_specific() {
        for &slot in Slot::MEDIA {
            let check = Command::CheckMedia
                .callbacks(slot, "core.test", true)
                .unwrap();
            assert_eq!(check.grants().operations().len(), 1);
            assert!(check.allows(slot.interface(), 1, "inspect"));
            let grant = Command::Stream.callbacks(slot, "core.test", true).unwrap();
            assert_eq!(grant.grants().level(), Level::User);
            assert!(grant.allows(slot.interface(), 1, "open"));
            assert!(grant.allows(slot.interface(), 1, "settings"));
            assert_eq!(
                grant.allows(slot.interface(), 1, "window"),
                slot == Slot::Renderer
            );
            assert_eq!(
                grant.allows(slot.interface(), 1, "device"),
                matches!(
                    slot,
                    Slot::VideoRepair | Slot::VideoSource | Slot::VideoDraw
                )
            );
            for name in [
                "settings",
                "state",
                "network",
                "gpu",
                "encoder",
                "protected",
            ] {
                assert!(!grant.allows_worker(name));
            }
        }
        let pacing = Command::Video
            .callbacks(Slot::Pacing, "core.vrr", true)
            .unwrap();
        assert!(pacing.allows("video-pacing", 1, "settings"));
        assert!(!pacing.allows("video-pacing", 1, "device"));
        assert!(!pacing.allows("video-repair", 1, "open"));
        let check = Command::CheckPacing
            .callbacks(Slot::Pacing, "core.vrr", true)
            .unwrap();
        assert!(!check.allows("video-pacing", 1, "open"));
        assert!(check.allows("video-pacing", 1, "settings"));
        assert!(!Command::Audio.permits(Slot::Renderer));
        assert!(!Command::Data.permits(Slot::Audio));
    }
}
