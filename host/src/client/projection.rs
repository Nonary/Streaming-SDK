use crate::settings::Values;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Public catalog metadata. A row does not name a process or a launch command.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub id: u32,
    pub uuid: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Catalog {
    pub desktop: Option<Entry>,
    pub tiles: Vec<Tile>,
    pub include_presets: bool,
    pub saved_order: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tile {
    pub entry: Entry,
    pub action: TileAction,
}

/// A tile can only select a host-defined action. A real library entry
/// always owns its numeric ID and UUID in case of a collision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TileAction {
    /// Another presentation of a desktop. A provider can define multiple
    /// independent entries and tailor its launch plan to the chosen ID.
    Desktop,
    VirtualDesktop,
    InputOnly,
    CloseApplication,
}

/// Snapshot of the current application's connected primary video source.
/// Ownership is relative to this caller. No session or owner identifier
/// is exposed. Discovery cannot reserve the source or authorize a join.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveSource {
    pub format: super::StreamFormat,
    pub owned: bool,
    /// Number of connected view-only guests of this same source.
    pub viewers: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DiscoveryFacts {
    pub current: Option<Entry>,
    /// Only for paired clients with catalog and view permissions, when
    /// the selected protocol declares a viewer binding and the game is visible.
    pub live: Option<LiveSource>,
    pub available: BTreeSet<String>,
    pub attributes: Values,
    pub paired: bool,
    pub virtual_ready: bool,
    pub shortcuts: Vec<String>,
    pub context: Values,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Discovery {
    pub game: u32,
    pub state: String,
    /// Repeated names are allowed. Core reserves its own tags and escapes values.
    pub fields: Vec<(String, String)>,
}

impl Discovery {
    pub fn ordinary(facts: &DiscoveryFacts) -> Self {
        let game = facts.current.as_ref().map_or(0, |entry| entry.id);
        Self {
            game,
            state: if game == 0 {
                "VIBESHINE_SERVER_FREE"
            } else {
                "VIBESHINE_SERVER_BUSY"
            }
            .into(),
            fields: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Page {
    pub entries: Vec<Entry>,
    /// Public application metadata scoped to the visible rows on this page.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub details: std::collections::BTreeMap<u32, super::GameDetails>,
    pub offset: usize,
    pub total: usize,
    pub current: Option<u32>,
    pub hdr: bool,
    /// A restricted page has no entries, catalog size or running target.
    pub restricted: bool,
    pub context: Values,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Row {
    pub id: u32,
    pub title: String,
    pub hdr: bool,
    pub fields: Vec<(String, String)>,
}

impl From<&Entry> for Row {
    fn from(entry: &Entry) -> Self {
        Self {
            id: entry.id,
            title: entry.name.clone(),
            hdr: true,
            fields: Vec::new(),
        }
    }
}
