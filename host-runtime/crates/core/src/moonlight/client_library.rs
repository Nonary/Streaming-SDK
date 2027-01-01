//! The same filtered game records back a protocol's pages and cover reads.
//! Providers see only public entries and explicitly declared listing fields.
//! The host sends an approved PNG directly to the authorized client.
use super::library;
use crate::{
    Pairing, artwork,
    client::{Installed, routes::ActionError},
};
use streaming_host_sdk::client::{GameDetails, LibraryPage, MAX_BODY, MAX_INLINE};

pub(super) fn details(p: &Installed, app: &library::App) -> GameDetails {
    GameDetails {
        fields: p.catalog_values(&app.client_values),
        cover_revision: match &app.cover {
            artwork::CoverReference::Stored(key) => Some(
                data_encoding::HEXLOWER
                    .encode(&crate::identity::hash(&[b"catalog.cover", key.as_bytes()])),
            ),
            _ => None,
        },
    }
}

pub(super) fn game(pairing: &Pairing, app: &library::App) -> bool {
    !app.hosted_viewer
        && !app.preset
        && app.monitor_overrides.is_none()
        && app.visible_in_catalog(&pairing.protocol.buttons)
}

impl Pairing {
    pub(crate) fn client_library(
        &self,
        provider: &Installed,
        offset: Option<usize>,
        current: Option<u32>,
    ) -> Result<LibraryPage, ActionError> {
        let mut games = library::catalog(self)?;
        games.retain(|app| game(self, app));
        games.sort_by_key(|app| app.order);
        let mut page = LibraryPage {
            total: games.len(),
            offset: offset.unwrap_or_default(),
            ..Default::default()
        };
        let complete = offset.is_none();
        let limit = if complete { MAX_BODY } else { MAX_INLINE };
        // Reserve space for totals, current ID and map syntax. A whole
        // response is atomic. A paged response always makes progress.
        let mut bytes = 192;
        for app in games.iter().skip(page.offset) {
            if !complete && page.entries.len() == 24 {
                break;
            }
            let entry = app.entry();
            let detail = details(provider, app);
            let metadata =
                (!detail.fields.is_empty() || detail.cover_revision.is_some()).then_some(detail);
            bytes += serde_json::to_vec(&entry)
                .map_err(|_| ActionError::Unavailable)?
                .len()
                + 1;
            if let Some(row) = &metadata {
                bytes += serde_json::to_vec(row)
                    .map_err(|_| ActionError::Unavailable)?
                    .len()
                    + 14;
            }
            if bytes > limit {
                if complete || page.entries.is_empty() {
                    let _ = provider.logger.log_warning(
                        "Client game list too large",
                        "The approved game metadata exceeds the declared transport limit",
                        "This request receives no library snapshot. The ordinary application list remains available",
                    );
                    return Err(ActionError::Unavailable);
                }
                break;
            }
            if current == Some(entry.id) {
                page.current = current;
            }
            if let Some(row) = metadata {
                page.details.insert(entry.id, row);
            }
            page.entries.push(entry);
        }
        Ok(page)
    }

    pub(crate) fn client_cover(&self, id: u32) -> Result<Option<artwork::Cover>, ActionError> {
        let Some(app) = library::find_app(self, id)?.filter(|app| game(self, app)) else {
            return Ok(None);
        };
        Ok(artwork::resolve(self, &app.cover)?)
    }
}
