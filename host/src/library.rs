//! Native library discovery and on-demand artwork. Providers own their data
//! sources; this interface grants no filesystem or network capability.
use crate::{logging::Logger, outcome::Decision, stream::ProviderResult};
use std::path::PathBuf;

/// Whether the provider could authoritatively enumerate its installed entries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LibraryCoverage {
    /// The provider's library was not available.
    Absent,
    /// Some sources or entries could not be inspected.
    Partial,
    /// Every source in the provider's inventory was inspected.
    Complete,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LibraryEntryKind {
    Game,
    Tool,
}

/// An installed item. Its ID is opaque and meaningful only to the provider
/// that returned it. An installation directory is descriptive, not authority
/// for the host to execute or read arbitrary paths.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LibraryEntry {
    pub id: String,
    pub name: String,
    pub kind: LibraryEntryKind,
    /// Unix timestamp in seconds, if known.
    pub last_played: Option<u64>,
    pub install_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LibrarySnapshot {
    pub coverage: LibraryCoverage,
    /// Optional source location for authenticated administrative status.
    pub source_location: Option<PathBuf>,
    pub entries: Vec<LibraryEntry>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArtworkMime {
    Png,
    Jpeg,
    Webp,
}

/// Whether the image is provider-selected or explicitly selected by the user.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArtworkProvenance {
    Provider,
    UserOverride,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Artwork {
    pub bytes: Vec<u8>,
    pub mime: ArtworkMime,
}

/// Optional artwork metadata, returned alongside the original payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArtworkWithProvenance {
    pub artwork: Artwork,
    pub provenance: ArtworkProvenance,
}

/// Each call must settle its own decision. For incomplete discovery or an
/// artwork failure, explain the cause and user-visible effect through the
/// scoped logger and decision. A missing optional image is an ordinary result.
/// The host must only use complete snapshots to infer that entries disappeared.
/// Artwork is selected by the issuing provider using its own roots, and must
/// not exceed `max_bytes`; callers must independently enforce that bound.
pub trait LibraryProvider: Send + Sync {
    fn discover(&self, logger: &Logger, decision: &mut Decision)
    -> ProviderResult<LibrarySnapshot>;

    fn artwork(
        &self,
        id: &str,
        max_bytes: usize,
        logger: &Logger,
        decision: &mut Decision,
    ) -> ProviderResult<Option<Artwork>>;

    /// Providers that know a user explicitly chose the artwork can override
    /// this method. Existing providers delegate once to their artwork method.
    fn artwork_with_provenance(
        &self,
        id: &str,
        max_bytes: usize,
        logger: &Logger,
        decision: &mut Decision,
    ) -> ProviderResult<Option<ArtworkWithProvenance>> {
        self.artwork(id, max_bytes, logger, decision)
            .map(|artwork| {
                artwork.map(|artwork| ArtworkWithProvenance {
                    artwork,
                    provenance: ArtworkProvenance::Provider,
                })
            })
    }
}
