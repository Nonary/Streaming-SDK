//! An optional, operator-selected menu of host session operations.
//! Wire identities, aliases, visibility and ordering belong to the provider.
//! Each action stays subject to the host's grants and generation checks.
use super::Entry;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionAction {
    /// Resume the caller's retained display, or join the foreground app.
    Resume,
    /// Release only this device's independent displays.
    DisconnectMonitor,
    /// Release only the caller's input-only stream.
    DisconnectInput,
    /// Request an authorized close of the foreground application.
    Terminate,
    /// Request a host-managed private display.
    Monitor,
    /// Start a stream without desktop capture or audio.
    Input,
    /// Join one specific live application. The host assigns a collision-free
    /// alias to this item and binds it to the requesting device and generation.
    RunningGame,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionButton {
    pub action: SessionAction,
    pub entry: Entry,
    /// Alternate numeric IDs that the provider may render or recognize.
    #[serde(default)]
    pub aliases: Vec<u32>,
    /// Optional library visibility key for an input or monitor launcher.
    #[serde(default)]
    pub visibility: Option<String>,
    /// Legacy cover identifier. Only compared for equality, never opened.
    #[serde(default)]
    pub cover_reference: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionBindings {
    pub buttons: Vec<SessionButton>,
    /// Omit ordinary applications with these names from the client listing.
    pub reserved_titles: Vec<String>,
}

impl SessionBindings {
    pub fn button(&self, action: SessionAction) -> Option<&SessionButton> {
        self.buttons.iter().find(|b| b.action == action)
    }

    pub fn by_id(&self, id: u32) -> Option<SessionAction> {
        self.buttons
            .iter()
            .find(|b| b.entry.id == id || b.aliases.contains(&id))
            .map(|b| b.action)
    }

    pub fn by_uuid(&self, uuid: &str) -> Option<SessionAction> {
        self.buttons
            .iter()
            .find(|b| b.entry.uuid.eq_ignore_ascii_case(uuid))
            .map(|b| b.action)
    }

    pub fn reserved_title(&self, title: &str) -> bool {
        self.reserved_titles
            .iter()
            .any(|name| title.trim_start().eq_ignore_ascii_case(name))
    }

    pub fn launchers(&self) -> impl Iterator<Item = (&str, &SessionButton)> {
        self.buttons
            .iter()
            .filter_map(|b| Some((b.visibility.as_deref()?, b)))
    }
}

/// Snapshot taken before calling the provider. A listing is never a capability
/// to act on another device, and cannot retain a display or a session.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionFacts {
    pub hidden: Vec<SessionAction>,
    pub input: bool,
    pub monitor: bool,
    pub custom_monitor: bool,
    pub game: bool,
    pub owner: bool,
    pub launch: bool,
    pub view: bool,
    pub terminate: bool,
    /// Available only when the caller may see and join this application.
    pub running: Option<Entry>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionMenu {
    /// Each UUID must match its declared action. Numeric IDs must also
    /// match, except for the proposed per-device alias of RunningGame.
    pub entries: Vec<Entry>,
    /// How many entries go before the ordinary catalog.
    pub leading: usize,
}
