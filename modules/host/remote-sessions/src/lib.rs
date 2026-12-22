//! Vibeshine v2 remote controls. The plugin receives public catalog and mode
//! data only. Core owns certificates, stream reservations and display leases.
use std::collections::BTreeSet;
use vibeshine_sdk::{
    client::{Entry, Launch, Manifest, Page, Plan, Protocol, Row},
    logging::Logger,
    outcome::Decision,
};

pub const MODULE_ID: &str = "vibeshine.remote-sessions";
use vibeshine_sdk::client::{
    SessionAction, SessionBindings, SessionButton, SessionFacts, SessionMenu,
};
pub use vibeshine_sdk::{
    session::screens::{MAX_SCREENS, ScreenUsage, Slot, select_slot},
    stream::BlackFrames,
};

// Control identities and catalog transitions follow Vibeshine's remote_session.cpp.
// A secondary or legacy ID can be cached long after the catalog changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Control {
    Resume = 1,
    DisconnectMonitor,
    DisconnectInput,
    Terminate,
    Monitor,
    Input,
    RunningGame,
}

impl Control {
    // Keep the cached IDs and v2 rank aliases in one table. Only the
    // associated host operation crosses the SDK boundary.
    const BINDINGS: [(Self, SessionAction, &'static [u32]); 7] = [
        (
            Self::Resume,
            SessionAction::Resume,
            &[2147483511, 2147483601],
        ),
        (
            Self::DisconnectMonitor,
            SessionAction::DisconnectMonitor,
            &[2147483602],
        ),
        (
            Self::DisconnectInput,
            SessionAction::DisconnectInput,
            &[2147483603],
        ),
        (
            Self::Terminate,
            SessionAction::Terminate,
            &[2147483514, 2147483604],
        ),
        (Self::Input, SessionAction::Input, &[2147483516, 2147483606]),
        (
            Self::Monitor,
            SessionAction::Monitor,
            &[2147483515, 2147483605],
        ),
        (Self::RunningGame, SessionAction::RunningGame, &[]),
    ];

    pub const SYSTEM_APPS: [(&'static str, Self); 2] =
        [("input", Self::Input), ("monitor", Self::Monitor)];

    pub fn system_key(self) -> Option<&'static str> {
        Self::SYSTEM_APPS
            .iter()
            .find_map(|&(key, role)| (self == role).then_some(key))
    }

    /// Hiding a launch tile never retires an existing connection. The owner
    /// can still reconnect, resume, or use a separate disconnect control.
    pub fn available(self, hidden: &[Self], reconnect: bool) -> bool {
        reconnect || !hidden.contains(&self)
    }

    pub fn id(self) -> u32 {
        2_147_483_500 + self as u32
    }

    pub fn uuid(self) -> String {
        format!("9a1c5a25-58fe-40e0-b9aa-7d3f0000000{}", self as u32)
    }

    pub fn from_id(id: u32) -> Option<Self> {
        Self::BINDINGS.iter().find_map(|&(control, _, aliases)| {
            (control.id() == id || aliases.contains(&id)).then_some(control)
        })
    }

    pub fn from_uuid(uuid: &str) -> Option<Self> {
        let (prefix, digit) = uuid.split_at_checked(35)?;
        if !prefix.eq_ignore_ascii_case("9a1c5a25-58fe-40e0-b9aa-7d3f0000000") || digit.len() != 1 {
            return None;
        }
        Self::from_id(2_147_483_500 + digit.parse::<u32>().ok()?)
    }

    pub fn entry(self) -> Entry {
        Entry {
            id: self.id(),
            uuid: self.uuid(),
            name: match self {
                Self::Resume | Self::RunningGame => "Resume",
                Self::DisconnectMonitor => "Disconnect Monitor",
                Self::DisconnectInput => "Disconnect Input",
                Self::Terminate => "Terminate",
                Self::Monitor => "Remote Monitor",
                Self::Input => "Remote Input",
            }
            .into(),
        }
    }
}

/// v2 owns these launch titles, including ranked and case variants.
/// A marked monitor profile keeps its operator-supplied title.
const RESERVED: [&str; 3] = ["Remote Input", "Remote Monitor", "Terminate"];

pub fn reserved_title(title: &str) -> bool {
    RESERVED
        .iter()
        .any(|name| title.trim_start().eq_ignore_ascii_case(name))
}

#[derive(Default)]
pub struct Catalog {
    pub hidden: Vec<Control>,
    pub input: bool,
    pub monitor: bool,
    pub custom_monitor: bool,
    pub game: bool,
    pub owner: bool,
    pub launch: bool,
    pub view: bool,
    pub terminate: bool,
}

impl Catalog {
    /// Keep the active game's copy and its actions together at the front
    /// even for clients that display the wire order without sorting titles.
    pub fn leading_controls(&self, entries: &[Entry]) -> usize {
        if self.monitor {
            return entries.len();
        }
        entries
            .iter()
            .take_while(|e| {
                !matches!(
                    Control::from_uuid(&e.uuid),
                    Some(Control::Input | Control::Monitor)
                )
            })
            .count()
    }

    /// A second, resume-only copy keeps the configured app available under
    /// its original ID. The salted ID is shared with v2 and its cover cache.
    pub fn running_tile(
        &self,
        game: &Entry,
        occupied: impl IntoIterator<Item = u32>,
    ) -> Option<Entry> {
        if !self.game || self.owner || self.monitor || !self.view {
            return None;
        }
        let taken = occupied.into_iter().collect::<BTreeSet<_>>();
        let mut id = (game.id ^ 0x4000_0000) & 0x7fff_ffff;
        while id <= 1 || id == game.id || Control::from_id(id).is_some() || taken.contains(&id) {
            id = (id + 1) & 0x7fff_ffff;
        }
        Some(Entry {
            id,
            uuid: Control::RunningGame.uuid(),
            name: format!("     {}", game.name),
        })
    }

    pub fn controls(&self) -> Vec<Entry> {
        use Control::*;
        let mut entries = Vec::new();
        let secondary = self.game && !self.owner && !self.monitor;
        let mut push = |control: Control, rank| {
            let mut entry = control.entry();
            if secondary && rank > 0 {
                entry.id += 10;
                entry.name = format!("{}{}", " ".repeat(rank), entry.name);
            }
            entries.push(entry);
        };
        if self.monitor {
            if self.view {
                push(Resume, 0);
            }
            if self.terminate {
                push(DisconnectMonitor, 0);
            }
        } else {
            if secondary && self.view {
                push(Resume, 2);
            }
            if secondary && self.terminate {
                push(Terminate, 1);
            }
            if self.input && self.terminate {
                push(DisconnectInput, 0);
            }
            if self.launch && self.view && Input.available(&self.hidden, self.input) {
                push(Input, 3);
            }
        }
        if self.launch
            && self.view
            && !self.input
            && !self.custom_monitor
            && Monitor.available(&self.hidden, false)
        {
            push(Monitor, 4);
        }
        entries
    }
}

/// Fixed identities from the previous catalog format. Register these
/// during migration even when the operator chooses a different menu.
pub fn legacy_session_uuids() -> Vec<String> {
    Control::BINDINGS
        .iter()
        .map(|(control, _, _)| control.uuid())
        .collect()
}

pub struct RemoteSessions;

impl Protocol for RemoteSessions {
    fn manifest(&self) -> Manifest {
        Manifest {
            sessions: Some(SessionBindings {
                buttons: Control::BINDINGS
                    .into_iter()
                    .map(|(c, action, aliases)| SessionButton {
                        action,
                        entry: c.entry(),
                        aliases: aliases.to_vec(),
                        visibility: c.system_key().map(String::from),
                        cover_reference: (c == Control::Monitor)
                            .then(|| "remote-session/remote-monitor.png".into()),
                    })
                    .collect(),
                reserved_titles: RESERVED.map(String::from).into(),
            }),
            query: vec!["appuuid".into(), "virtualDisplay".into()],
            target_key: Some("appuuid".into()),
            display_key: Some("virtualDisplay".into()),
            ..Manifest::default()
        }
    }

    fn menu(&self, facts: &SessionFacts, _: &Logger, decision: &mut Decision) -> SessionMenu {
        let catalog = Catalog {
            hidden: Control::BINDINGS
                .iter()
                .filter_map(|&(c, a, _)| facts.hidden.contains(&a).then_some(c))
                .collect(),
            input: facts.input,
            monitor: facts.monitor,
            custom_monitor: facts.custom_monitor,
            game: facts.game,
            owner: facts.owner,
            launch: facts.launch,
            view: facts.view,
            terminate: facts.terminate,
        };
        let mut entries = catalog.controls();
        if let Some(running) = &facts.running
            && let Some(tile) = catalog.running_tile(running, [])
        {
            entries.insert(0, tile);
        }
        decision.fulfill(SessionMenu {
            leading: catalog.leading_controls(&entries),
            entries,
        })
    }

    fn page(&self, page: &Page, _: &Logger, decision: &mut Decision) -> Vec<Row> {
        decision.fulfill(
            page.entries
                .iter()
                .map(|app| Row {
                    id: app.id,
                    title: app.name.clone(),
                    hdr: page.hdr
                        && matches!(
                            Control::from_uuid(&app.uuid),
                            Some(Control::Monitor | Control::Resume | Control::RunningGame)
                        ),
                    fields: {
                        let mut fields = vec![("UUID".into(), app.uuid.clone())];
                        if Control::from_uuid(&app.uuid) != Some(Control::RunningGame) {
                            fields.push(("ArtVersion".into(), "remote-session-v6".into()));
                        }
                        fields
                    },
                })
                .collect(),
        )
    }

    fn plan(&self, launch: &Launch, _: &Logger, decision: &mut Decision) -> Plan {
        decision.fulfill(Plan {
            display: Some(launch.requested),
            virtual_display: Some(true),
            unnamed_device: Some("Remote Monitor".into()),
            ..Plan::default()
        })
    }

    fn artwork(&self, id: u32) -> Option<&[u8]> {
        Some(match Control::from_id(id)? {
            Control::Resume | Control::RunningGame => include_bytes!("../assets/resume.png"),
            Control::Monitor => include_bytes!("../assets/remote-monitor.png"),
            Control::Input => include_bytes!("../assets/remote-input.png"),
            Control::DisconnectMonitor => include_bytes!("../assets/disconnect-remote-monitor.png"),
            Control::DisconnectInput => include_bytes!("../assets/disconnect-remote-input.png"),
            Control::Terminate => include_bytes!("../assets/terminate.png"),
        })
    }
}

#[cfg(test)]
mod tests;
