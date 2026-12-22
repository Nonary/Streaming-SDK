use super::*;
pub const DESKTOP: u32 = 1;
pub const DESKTOP_UUID: &str = "EAAC6159-089A-46A9-9E24-6436885F6610";
pub const VIRTUAL_UUID: &str = "8902CB19-674A-403D-A587-41B092E900BA";
pub const INPUT_UUID: &str = "8CB5C136-DA67-4F99-B4A1-F9CD35005CF4";
pub const TERMINATE_UUID: &str = "E16CBE1B-295D-4632-9A76-EC4180C857D3";
// Synthetic IDs stay in the client's positive signed range. Never shadow a
// real catalog record. UUIDs, unlike image-dependent IDs, are interoperable.
pub const VIRTUAL: u32 = 0x7fff_fffa;
pub const INPUT: u32 = 0x7fff_fffb;
pub const TERMINATE: u32 = 0x7fff_fffc;
pub fn special(id: u32) -> bool {
    matches!(id, VIRTUAL | INPUT | TERMINATE)
}

/// Only for entries resolved as built-ins, never for user Library records.
pub fn tile_png(id: u32) -> Option<&'static [u8]> {
    Some(match id {
        DESKTOP => include_bytes!("../assets/desktop.png"),
        VIRTUAL => include_bytes!("../assets/virtual.png"),
        INPUT => include_bytes!("../assets/input.png"),
        TERMINATE => include_bytes!("../assets/terminate.png"),
        _ => return None,
    })
}

pub(super) fn catalog(input_only: bool) -> Catalog {
    let entry = |id, uuid: &str, name: &str| Entry {
        id,
        uuid: uuid.into(),
        name: name.into(),
    };
    let mut tiles = vec![Tile {
        entry: entry(VIRTUAL, VIRTUAL_UUID, "Virtual Display"),
        action: TileAction::VirtualDesktop,
    }];
    if input_only {
        tiles.extend([
            Tile {
                entry: entry(INPUT, INPUT_UUID, "Remote Input"),
                action: TileAction::InputOnly,
            },
            Tile {
                entry: entry(TERMINATE, TERMINATE_UUID, "Terminate"),
                action: TileAction::CloseApplication,
            },
        ]);
    }
    Catalog {
        desktop: Some(entry(DESKTOP, DESKTOP_UUID, "Desktop")),
        tiles,
        include_presets: true,
        saved_order: true,
    }
}

pub(super) fn discovery(facts: &DiscoveryFacts) -> Discovery {
    let permissions = permissions::advertised(facts);
    let current = facts
        .current
        .as_ref()
        .filter(|_| facts.paired && facts.available.contains(operations::CATALOG));
    let game = current
        .filter(|app| !flag(&facts.context, "input_only") || app.id == INPUT)
        .map_or(0, |app| app.id);
    let mut fields = vec![
        ("Permission".into(), permissions.to_string()),
        (
            "currentgameuuid".into(),
            current.map_or_else(String::new, |entry| entry.uuid.clone()),
        ),
    ];
    if facts.paired {
        fields.push(("VirtualDisplayCapable".into(), "true".into()));
        fields.push((
            "VirtualDisplayDriverReady".into(),
            facts.virtual_ready.to_string(),
        ));
        if permissions & SERVER_COMMAND != 0 {
            fields.extend(
                facts
                    .shortcuts
                    .iter()
                    .map(|name| ("ServerCommand".into(), name.clone())),
            );
        }
    }
    Discovery {
        game,
        fields,
        state: if game == 0 {
            "SUNSHINE_SERVER_FREE"
        } else {
            "SUNSHINE_SERVER_BUSY"
        }
        .into(),
    }
}

pub(super) fn list(page: &Page) -> Vec<Row> {
    if page.restricted {
        return vec![Row {
            id: 114514,
            title: "Permission Denied".into(),
            hdr: false,
            fields: vec![("UUID".into(), String::new()), ("IDX".into(), "0".into())],
        }];
    }
    let restricted =
        flag(&page.context, "input_only") && page.current.is_some_and(|id| id != INPUT);
    let bits = usize::BITS - page.total.saturating_sub(1).leading_zeros();
    let mut rows = Vec::new();
    for (offset, app) in page.entries.iter().enumerate() {
        let index = page.offset + offset;
        let input = app.id == INPUT && app.uuid == INPUT_UUID;
        let terminate = app.id == TERMINATE && app.uuid == TERMINATE_UUID;
        if restricted && Some(app.id) != page.current && !input && !terminate
            || !restricted && terminate
        {
            continue;
        }
        let mut title = String::new();
        if flag(&page.context, "legacy_ordering") {
            for bit in (0..bits).rev() {
                title.push(if index & (1 << bit) == 0 {
                    '\u{200b}'
                } else {
                    '\u{200c}'
                });
            }
        }
        title.push_str(&app.name);
        rows.push(Row {
            id: app.id,
            title,
            hdr: page.hdr && !input && !terminate,
            fields: vec![
                ("UUID".into(), app.uuid.clone()),
                ("IDX".into(), index.to_string()),
            ],
        });
    }
    rows
}
