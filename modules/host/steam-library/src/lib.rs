//! Local Steam library discovery. The host owns persistence and synchronization.
mod artwork;
mod keyvalues;
mod launch;
pub use launch::launch_command;
mod metadata;

use keyvalues::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use streaming_host_sdk::{
    library::{
        Artwork, LibraryCoverage, LibraryEntry, LibraryEntryKind, LibraryProvider, LibrarySnapshot,
    },
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
    stream::ProviderResult,
};

const MAX_BYTES: u64 = 1024 * 1024;
const MAX_LIBRARIES: usize = 64;
const MAX_ENTRIES: usize = 100_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Game {
    pub app_id: u32,
    pub name: String,
    pub install_directory: PathBuf,
    pub kind: LibraryEntryKind,
    pub last_played: Option<u64>,
}

/// A partial result must never be interpreted as a complete inventory.
#[derive(Debug)]
pub struct Scan {
    pub games: Vec<Game>,
    pub complete: bool,
}

fn warn(logger: &Logger, cause: &'static str) {
    let _ = logger.log_warning(
        "Steam library discovery was incomplete",
        cause,
        "Existing library entries are retained until a successful refresh",
    );
}

// Steam can atomically replace files during a scan. Inspect the opened file
// and avoid waiting on a special file in a cache or metadata location.
fn open_regular(path: &Path) -> std::io::Result<File> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

fn read_document(path: &Path) -> Result<Value, ()> {
    read_optional_document(path)?.ok_or(())
}

fn read_optional_document(path: &Path) -> Result<Option<Value>, ()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return Err(());
    }
    let mut bytes = Vec::new();
    open_regular(path)
        .map_err(|_| ())?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(());
    }
    keyvalues::parse(std::str::from_utf8(&bytes).map_err(|_| ())?)
        .map(Some)
        .map_err(|_| ())
}

fn manifest_id(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("appmanifest_")?.strip_suffix(".acf")?;
    let id: u32 = digits.parse().ok()?;
    (id != 0 && id.to_string() == digits).then_some(id)
}

fn library_paths(doc: &Value) -> Result<Vec<PathBuf>, ()> {
    let Value::Object(folders) = doc.field("libraryfolders").map_err(|_| ())? else {
        return Err(());
    };
    let mut paths = Vec::new();
    for (index, entry) in folders {
        if index.parse::<u32>().is_err() {
            continue;
        }
        let text = match entry {
            Value::Text(text) => text.as_str(),
            Value::Object(_) => entry
                .field("path")
                .map_err(|_| ())?
                .text()
                .map_err(|_| ())?,
        };
        let path = PathBuf::from(text);
        if text.len() > 4096 || text.contains('\0') || !path.is_absolute() {
            return Err(());
        }
        paths.push(path);
    }
    Ok(paths)
}

fn artwork_library_root(mut path: PathBuf) -> PathBuf {
    if path
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("steamapps"))
    {
        path.pop();
    }
    path
}

// Resolve library roots without enumerating or parsing the installed manifests.
// This also works on the first artwork call after a host restart.
fn artwork_roots(roots: &[PathBuf]) -> (Vec<PathBuf>, Option<&'static str>) {
    let mut pending: VecDeque<_> = roots.iter().cloned().collect();
    let mut seen = BTreeSet::new();
    let mut result = Vec::new();
    let mut issue = None;
    while let Some(root) = pending.pop_front() {
        let Ok(root) = artwork_library_root(root).canonicalize() else {
            issue.get_or_insert("A configured or indexed Steam library root was unavailable");
            continue;
        };
        // An alias may resolve to a steamapps directory even if its own name
        // was different. Inspect the index and artwork from the same root.
        let root = artwork_library_root(root);
        if !seen.insert(root.clone()) {
            continue;
        }
        if seen.len() > MAX_LIBRARIES {
            issue.get_or_insert("The Steam artwork search reached its library limit");
            break;
        }
        let folders = root.join("steamapps/libraryfolders.vdf");
        // An absent index is ordinary for artwork-only and secondary roots. A
        // present but unreadable index can hide other artwork sources.
        match read_optional_document(&folders)
            .and_then(|doc| doc.map(|doc| library_paths(&doc)).transpose())
        {
            Ok(Some(paths)) => {
                for path in paths {
                    if !seen.contains(&path) && !pending.contains(&path) {
                        if seen.len() + pending.len() >= MAX_LIBRARIES {
                            issue.get_or_insert(
                                "The Steam artwork search reached its library limit",
                            );
                            break;
                        }
                        pending.push_back(path);
                    }
                }
            }
            Ok(None) => {}
            Err(()) => {
                issue
                    .get_or_insert("A Steam library folder index could not be inspected or parsed");
            }
        }
        result.push(root);
    }
    (result, issue)
}

fn game(path: &Path, library: &Path, id: u32) -> Result<Option<Game>, ()> {
    let document = read_document(path)?;
    let app = document.field("appstate").map_err(|_| ())?;
    let get = |key| app.field(key).map_err(|_| ())?.text().map_err(|_| ());
    if get("appid")?.parse::<u32>().map_err(|_| ())? != id {
        return Err(());
    }
    let name = get("name")?;
    let directory = get("installdir")?;
    if name.trim().is_empty()
        || name.len() > 512
        || name.chars().any(char::is_control)
        || directory.is_empty()
        || directory.len() > 255
        || matches!(directory, "." | "..")
        || directory
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'))
    {
        return Err(());
    }
    let install_directory = library.join("steamapps/common").join(directory);
    match fs::metadata(&install_directory) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    }
    let kind = app.field("type").and_then(Value::text).ok();
    let lower = name.to_ascii_lowercase();
    let tool = kind.is_some_and(|kind| {
        !kind.eq_ignore_ascii_case("game") && !kind.eq_ignore_ascii_case("application")
    }) || matches!(
        id,
        228980 | 1070560 | 1391110 | 1628350 | 1824220 | 1493710 | 4183110
    ) || lower.starts_with("proton ")
        || lower.starts_with("steam linux runtime")
        || lower == "steamworks common redistributables";
    let last_played = app
        .field("lastplayed")
        .and_then(Value::text)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value != 0);
    Ok(Some(Game {
        app_id: id,
        name: name.to_owned(),
        install_directory,
        kind: if tool {
            LibraryEntryKind::Tool
        } else {
            LibraryEntryKind::Game
        },
        last_played,
    }))
}

/// Discover local installed apps. Configured roots may be Steam roots or steamapps.
/// An unreadable or malformed inventory returns `complete = false` so the caller
/// can preserve prior entries, and emits a log-safe warning through the SDK.
pub fn discover(roots: &[PathBuf], logger: &Logger) -> Scan {
    // An explicitly configured root has no parent index proving its scope.
    // A secondary library reached from an index need not have its own index.
    let mut pending: VecDeque<(PathBuf, bool)> =
        roots.iter().cloned().map(|root| (root, true)).collect();
    let mut seen = BTreeSet::new();
    let mut games = BTreeMap::<u32, Game>::new();
    let mut complete = true;
    let mut visited = 0usize;
    while let Some((mut root, index_required)) = pending.pop_front() {
        if root
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("steamapps"))
            && let Some(parent) = root.parent()
        {
            root = parent.to_path_buf();
        }
        let Ok(root) = root.canonicalize() else {
            complete = false;
            warn(logger, "A configured Steam library was unavailable");
            continue;
        };
        if !seen.insert(root.clone()) {
            continue;
        }
        if seen.len() > MAX_LIBRARIES {
            complete = false;
            warn(
                logger,
                "The Steam library count exceeded the discovery limit",
            );
            break;
        }
        let apps = root.join("steamapps");
        let folders = apps.join("libraryfolders.vdf");
        let has_index = match folders.try_exists() {
            Ok(true) => true,
            Ok(false) => {
                if index_required {
                    complete = false;
                    warn(
                        logger,
                        "The configured Steam library folder index was unavailable",
                    );
                }
                false
            }
            Err(_) => {
                complete = false;
                warn(
                    logger,
                    "The Steam library folder index could not be inspected",
                );
                false
            }
        };
        if has_index {
            match read_document(&folders).and_then(|doc| library_paths(&doc)) {
                Ok(paths) => {
                    if index_required && paths.is_empty() {
                        complete = false;
                        warn(
                            logger,
                            "The configured Steam library folder index contained no libraries",
                        );
                    }
                    for path in paths {
                        let normalized = path.canonicalize().unwrap_or(path);
                        if !seen.contains(&normalized)
                            && !pending.iter().any(|(path, _)| path == &normalized)
                        {
                            if seen.len() + pending.len() >= MAX_LIBRARIES {
                                complete = false;
                                warn(
                                    logger,
                                    "The Steam library count exceeded the discovery limit",
                                );
                                break;
                            }
                            pending.push_back((normalized, false));
                        }
                    }
                }
                Err(()) => {
                    complete = false;
                    warn(logger, "Steam library folders could not be read or parsed");
                }
            }
        }
        let directory = match fs::read_dir(&apps) {
            Ok(dir) => dir,
            Err(_) => {
                complete = false;
                warn(logger, "A Steam library directory could not be read");
                continue;
            }
        };
        for entry in directory {
            visited += 1;
            if visited > MAX_ENTRIES {
                complete = false;
                warn(logger, "Steam library entries exceeded the discovery limit");
                break;
            }
            let Ok(entry) = entry else {
                complete = false;
                warn(logger, "A Steam library directory entry could not be read");
                continue;
            };
            let filename = entry.file_name();
            let filename = filename.to_string_lossy();
            let Some(id) = manifest_id(&filename) else {
                if filename.starts_with("appmanifest_") && filename.ends_with(".acf") {
                    complete = false;
                    warn(logger, "A Steam app manifest had an invalid application ID");
                }
                continue;
            };
            match game(&entry.path(), &root, id) {
                Ok(Some(game)) => {
                    games
                        .entry(id)
                        .and_modify(|old| {
                            if game.install_directory < old.install_directory {
                                *old = game.clone();
                            }
                        })
                        .or_insert(game);
                }
                Ok(None) => {}
                Err(()) => {
                    complete = false;
                    warn(logger, "A Steam app manifest could not be read or parsed");
                }
            }
        }
        if visited > MAX_ENTRIES {
            break;
        }
    }
    let mut games: Vec<Game> = games.into_values().collect();
    complete &= metadata::augment(&mut games, roots, logger);
    Scan { games, complete }
}

/// No desktop Steam installation to discover. Explicit library roots still work.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn default_roots() -> Vec<PathBuf> {
    Vec::new()
}

/// Current-user Steam locations. Existing roots are canonicalized and deduplicated.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub fn default_roots() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    #[cfg(target_os = "linux")]
    {
        // Do not infer an interactive user's Steam library in a machine service.
        let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
        let user = status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|id| id.parse::<u32>().ok());
        let capabilities = status
            .lines()
            .find_map(|line| line.strip_prefix("CapEff:"))
            .and_then(|s| u64::from_str_radix(s.trim(), 16).ok());
        if user.is_some_and(|id| id != 0)
            && capabilities.is_some_and(|caps| caps & (1 << 21) == 0)
            && std::env::var_os("STREAMING_MACHINE_HOST").is_none()
        {
            if let Some(home) = std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
            {
                for name in [
                    ".local/share/Steam",
                    ".steam/steam",
                    ".steam/root",
                    ".steam/debian-installation",
                    ".var/app/com.valvesoftware.Steam/data/Steam",
                    ".var/app/com.valvesoftware.Steam/.local/share/Steam",
                    "snap/steam/common/.local/share/Steam",
                ] {
                    candidates.push(home.join(name));
                }
            }
            if let Some(data) = std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
            {
                candidates.push(data.join("Steam"));
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        candidates.push(home.join("Library/Application Support/Steam"));
    }
    #[cfg(windows)]
    if let Some(root) = windows_registered_root() {
        candidates.push(root);
    }
    #[cfg(windows)]
    for variable in ["ProgramFiles(x86)", "ProgramFiles", "LocalAppData"] {
        if let Some(path) = std::env::var_os(variable)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            candidates.push(path.join("Steam"));
        }
    }
    let mut seen = BTreeSet::new();
    candidates
        .into_iter()
        .filter_map(|path| path.canonicalize().ok())
        .filter(|path| path.join("steamapps").is_dir() && seen.insert(path.clone()))
        .collect()
}

#[cfg(windows)]
fn windows_registered_root() -> Option<PathBuf> {
    // Use the OS-provided registry utility without a shell. Only the current
    // user's SteamPath value is read; configured roots remain authoritative.
    let system = PathBuf::from(std::env::var_os("SystemRoot")?).join("System32/reg.exe");
    if !system.is_absolute() {
        return None;
    }
    let output = std::process::Command::new(system)
        .args(["query", r"HKCU\Software\Valve\Steam", "/v", "SteamPath"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let output = String::from_utf8_lossy(&output.stdout);
    let value = output.lines().find_map(|line| {
        let (name, value) = line.trim().split_once("REG_SZ")?;
        name.trim()
            .eq_ignore_ascii_case("SteamPath")
            .then_some(value.trim())
    })?;
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}

/// Steam owns discovery and artwork resolution; the host owns synchronization.
#[derive(Default)]
pub struct SteamProvider {
    roots: Option<Vec<PathBuf>>,
    known_default_roots: std::sync::Mutex<BTreeSet<PathBuf>>,
}
impl SteamProvider {
    /// Use only the roots selected by the embedding host. The default provider
    /// rediscovers this user's Steam installation at each request.
    pub fn new(roots: Vec<PathBuf>) -> Self {
        Self {
            roots: Some(roots),
            known_default_roots: Default::default(),
        }
    }

    fn roots(&self) -> std::borrow::Cow<'_, [PathBuf]> {
        match &self.roots {
            Some(roots) => std::borrow::Cow::Borrowed(roots),
            None => {
                let mut known = self
                    .known_default_roots
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                known.extend(default_roots());
                std::borrow::Cow::Owned(known.iter().cloned().collect())
            }
        }
    }
}
impl LibraryProvider for SteamProvider {
    fn discover(
        &self,
        logger: &Logger,
        decision: &mut Decision,
    ) -> ProviderResult<LibrarySnapshot> {
        let roots = self.roots();
        let scan = discover(&roots, logger);
        let coverage = if roots.is_empty() {
            LibraryCoverage::Absent
        } else if scan.complete {
            LibraryCoverage::Complete
        } else {
            LibraryCoverage::Partial
        };
        let snapshot = LibrarySnapshot {
            coverage,
            source_location: roots.first().cloned(),
            entries: scan
                .games
                .into_iter()
                .map(|game| LibraryEntry {
                    id: game.app_id.to_string(),
                    name: game.name,
                    kind: game.kind,
                    last_played: game.last_played,
                    install_dir: Some(game.install_directory),
                })
                .collect(),
        };
        if coverage == LibraryCoverage::Complete {
            *decision = Decision::fulfilled();
        } else {
            *decision = Decision::explained(
                logger,
                Warning::new(
                    "Steam library discovery was incomplete",
                    "A Steam library was unavailable or could not be fully inspected",
                    "Existing entries remain until a complete refresh",
                )
                .for_operation("library.discover", FailureAction::Degrade),
            );
        }
        Ok(snapshot)
    }
    fn artwork(
        &self,
        id: &str,
        max_bytes: usize,
        logger: &Logger,
        decision: &mut Decision,
    ) -> ProviderResult<Option<Artwork>> {
        self.artwork_with_provenance(id, max_bytes, logger, decision)
            .map(|value| value.map(|value| value.artwork))
    }

    fn artwork_with_provenance(
        &self,
        id: &str,
        max_bytes: usize,
        logger: &Logger,
        decision: &mut Decision,
    ) -> ProviderResult<Option<streaming_host_sdk::library::ArtworkWithProvenance>> {
        let parsed = id
            .parse::<u32>()
            .ok()
            .filter(|value| *value != 0 && value.to_string() == id);
        let result = parsed.ok_or("Invalid Steam artwork ID").and_then(|id| {
            if max_bytes == 0 {
                return Err("The Steam artwork byte limit is zero");
            }
            let (roots, root_issue) = artwork_roots(&self.roots());
            let (image, artwork_issue) = artwork::lookup(id, &roots, max_bytes);
            Ok((image, root_issue.or(artwork_issue)))
        });
        match result {
            Ok((image, issue)) => {
                *decision = if let Some(cause) = issue {
                    let effect = if image.is_some() {
                        "The host receives a verified cover from the available local images"
                    } else {
                        "The host can try a remote cover or display its placeholder"
                    };
                    Decision::explained(
                        logger,
                        Warning::new("Steam artwork search was incomplete", cause, effect)
                            .for_operation("library.artwork", FailureAction::UseFallback),
                    )
                } else {
                    Decision::fulfilled()
                };
                Ok(image)
            }
            Err(reason) => {
                *decision = Decision::explained(
                    logger,
                    Warning::new(
                        "Steam artwork could not be loaded",
                        reason,
                        "No local cover is returned; the host can try a remote cover or display its placeholder",
                    )
                    .for_operation("library.artwork", FailureAction::FailOperation),
                );
                Err(reason.into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    // Steam escapes Windows path separators in quoted KeyValues strings.
    pub(crate) fn vdf_path(path: &Path) -> String {
        path.to_str()
            .unwrap()
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    }

    #[test]
    fn index_fixture_preserves_windows_path_separators() {
        let path = r"C:\test\new\release\third";
        let doc = keyvalues::parse(&format!("path \"{}\"", vdf_path(Path::new(path)))).unwrap();
        assert_eq!(doc.field("path").unwrap().text().unwrap(), path);
    }

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            // Concurrent tests can observe the same clock tick on macOS.
            // Own a new directory before any fixture can write or remove it.
            let root = std::env::temp_dir();
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            for attempt in 0..1024 {
                let path = root.join(format!(
                    "vibeshine-steam-test-{}-{stamp}-{attempt}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create Steam fixture: {error}"),
                }
            }
            panic!("could not allocate a unique Steam fixture")
        }
        fn library(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(path.join("steamapps/common")).unwrap();
            fs::write(
                path.join("steamapps/libraryfolders.vdf"),
                format!("libraryfolders {{ 0 {{ path \"{}\" }} }}", vdf_path(&path)),
            )
            .unwrap();
            path
        }
        fn game(&self, root: &Path, id: u32, name: &str, flags: u32) {
            fs::create_dir_all(root.join("steamapps/common").join(name)).unwrap();
            fs::write(root.join(format!("steamapps/appmanifest_{id}.acf")), format!("\"AppState\" {{ \"appid\" \"{id}\" \"name\" \"{name}\" \"installdir\" \"{name}\" \"StateFlags\" \"{flags}\" }}")).unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn logger() -> Logger {
        Logger::new(|_| Ok(()))
    }

    fn record_warnings() -> (Logger, std::sync::Arc<std::sync::Mutex<Vec<Warning>>>) {
        use std::sync::{Arc, Mutex};
        use streaming_host_sdk::logging::Diagnostic;
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let recorded = warnings.clone();
        let logger = Logger::with_diagnostics(move |event| {
            if let Diagnostic::Warning(warning) = event {
                recorded.lock().unwrap().push(warning.clone());
            }
            Ok(())
        });
        (logger, warnings)
    }

    #[test]
    fn unavailable_indexed_library_keeps_per_request_warnings_until_it_recovers() {
        use streaming_host_sdk::outcome::Disposition;
        let fixture = Fixture::new();
        let primary = fixture.library("primary");
        let secondary = fixture.0.join("unavailable");
        fs::write(
            primary.join("steamapps/libraryfolders.vdf"),
            format!(
                "libraryfolders {{ 1 {{ path \"{}\" }} }}",
                vdf_path(&secondary)
            ),
        )
        .unwrap();
        let cover = primary.join("appcache/librarycache/42_library_600x900.png");
        fs::create_dir_all(cover.parent().unwrap()).unwrap();
        image::DynamicImage::new_rgb8(5, 7).save(&cover).unwrap();
        let provider = SteamProvider::new(vec![primary]);
        let (logger, warnings) = record_warnings();
        let mut decision = Decision::default();
        for id in ["42", "43", "42"] {
            let artwork = provider
                .artwork(id, 100_000, &logger, &mut decision)
                .unwrap();
            assert_eq!(
                decision.disposition(),
                Disposition::Changed(FailureAction::UseFallback)
            );
            let warning = decision.explanation().unwrap();
            assert_eq!(warning.warning, "Steam artwork search was incomplete");
            assert_eq!(warning.operation, "library.artwork");
            assert_eq!(
                warning.reason,
                "A configured or indexed Steam library root was unavailable"
            );
            if id == "42" {
                let verified = image::load_from_memory(&artwork.unwrap().bytes).unwrap();
                assert_eq!((verified.width(), verified.height()), (5, 7));
                assert_eq!(
                    warning.outcome,
                    "The host receives a verified cover from the available local images"
                );
            } else {
                assert!(artwork.is_none());
                assert_eq!(
                    warning.outcome,
                    "The host can try a remote cover or display its placeholder"
                );
            }
            assert_eq!(warnings.lock().unwrap().last(), Some(warning));
        }
        // A secondary root need not provide another index or any artwork.
        fs::create_dir_all(secondary.join("steamapps")).unwrap();
        assert!(
            provider
                .artwork("43", 100_000, &logger, &mut decision)
                .unwrap()
                .is_none()
        );
        assert_eq!(decision.disposition(), Disposition::Fulfilled);
        assert!(
            provider
                .artwork("42", 100_000, &logger, &mut decision)
                .unwrap()
                .is_some()
        );
        assert_eq!(decision.disposition(), Disposition::Fulfilled);
        assert_eq!(warnings.lock().unwrap().len(), 3);
    }

    #[test]
    #[cfg(unix)]
    fn absent_index_is_ordinary_but_dangling_index_does_not_look_absent() {
        use streaming_host_sdk::outcome::Disposition;
        let fixture = Fixture::new();
        let root = fixture.library("primary");
        let index = root.join("steamapps/libraryfolders.vdf");
        fs::remove_file(&index).unwrap();
        let provider = SteamProvider::new(vec![root]);
        let (logger, warnings) = record_warnings();
        let mut decision = Decision::default();
        assert!(
            provider
                .artwork("42", 100_000, &logger, &mut decision)
                .unwrap()
                .is_none()
        );
        assert_eq!(decision.disposition(), Disposition::Fulfilled);
        assert!(warnings.lock().unwrap().is_empty());
        std::os::unix::fs::symlink("missing-index", &index).unwrap();
        assert!(
            provider
                .artwork("42", 100_000, &logger, &mut decision)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            decision.disposition(),
            Disposition::Changed(FailureAction::UseFallback)
        );
        assert_eq!(
            decision.explanation().unwrap().reason,
            "A Steam library folder index could not be inspected or parsed"
        );
        let warnings = warnings.lock().unwrap();
        assert_eq!(
            warnings.as_slice(),
            &[decision.explanation().unwrap().clone()]
        );
    }

    #[test]
    #[cfg(unix)]
    fn artwork_resolves_the_index_of_an_aliased_steamapps_root() {
        let fixture = Fixture::new();
        let primary = fixture.library("primary");
        let secondary = fixture.library("secondary");
        fs::write(
            primary.join("steamapps/libraryfolders.vdf"),
            format!(
                "libraryfolders {{ 1 {{ path \"{}\" }} }}",
                vdf_path(&secondary)
            ),
        )
        .unwrap();
        let cover = secondary.join("appcache/librarycache/42_library_600x900.png");
        fs::create_dir_all(cover.parent().unwrap()).unwrap();
        image::DynamicImage::new_rgb8(5, 7).save(&cover).unwrap();
        let alias = fixture.0.join("alias");
        std::os::unix::fs::symlink(primary.join("steamapps"), &alias).unwrap();
        let provider = SteamProvider::new(vec![alias]);
        let (logger, warnings) = record_warnings();
        let mut decision = Decision::default();
        let art = provider
            .artwork("42", 100_000, &logger, &mut decision)
            .unwrap()
            .unwrap();
        assert_eq!(image::load_from_memory(&art.bytes).unwrap().width(), 5);
        assert_eq!(
            decision.disposition(),
            streaming_host_sdk::outcome::Disposition::Fulfilled
        );
        assert!(warnings.lock().unwrap().is_empty());
    }

    #[test]
    fn verified_override_and_flat_cover_do_not_inspect_lower_ranked_locations() {
        use streaming_host_sdk::{library::ArtworkProvenance, outcome::Disposition};
        let fixture = Fixture::new();
        let root = fixture.library("primary");
        let grid = root.join("userdata/100/config/grid/42p.png");
        let cache = root.join("appcache/librarycache");
        fs::create_dir_all(grid.parent().unwrap()).unwrap();
        fs::create_dir_all(&cache).unwrap();
        // The nested cache cannot be inspected, but is strictly below a
        // verified custom grid or flat cache portrait in preference.
        fs::write(cache.join("42"), "not an app directory").unwrap();
        let portrait = cache.join("42_library_600x900.png");
        let header = cache.join("42_header.png");
        for (path, width) in [(&grid, 5), (&portrait, 6), (&header, 7)] {
            image::DynamicImage::new_rgb8(width, 7).save(path).unwrap();
        }
        let provider = SteamProvider::new(vec![root]);
        let (logger, warnings) = record_warnings();
        let mut decision = Decision::default();
        for (path, width, provenance) in [
            (&grid, 5, ArtworkProvenance::UserOverride),
            (&portrait, 6, ArtworkProvenance::Provider),
        ] {
            let art = provider
                .artwork_with_provenance("42", 100_000, &logger, &mut decision)
                .unwrap()
                .unwrap();
            assert_eq!(art.provenance, provenance);
            assert_eq!(
                image::load_from_memory(&art.artwork.bytes).unwrap().width(),
                width
            );
            assert_eq!(decision.disposition(), Disposition::Fulfilled);
            fs::remove_file(path).unwrap();
        }
        assert!(warnings.lock().unwrap().is_empty());
        let art = provider
            .artwork("42", 100_000, &logger, &mut decision)
            .unwrap()
            .unwrap();
        assert_eq!(image::load_from_memory(&art.bytes).unwrap().width(), 7);
        // The nested location might have supplied a preferred portrait now.
        assert_eq!(
            decision.disposition(),
            Disposition::Changed(FailureAction::UseFallback)
        );
        assert_eq!(warnings.lock().unwrap().len(), 1);
    }

    #[test]
    fn inaccessible_grid_reports_fallback_then_recovers() {
        let fixture = Fixture::new();
        let root = fixture.library("steam");
        let user = root.join("userdata/100");
        fs::create_dir_all(&user).unwrap();
        fs::write(user.join("config"), "not a directory").unwrap();
        let cache = root.join("appcache/librarycache");
        fs::create_dir_all(&cache).unwrap();
        let mut image = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(5, 7)
            .write_to(&mut image, image::ImageFormat::Png)
            .unwrap();
        let png = image.into_inner();
        fs::write(cache.join("42_library_600x900.png"), &png).unwrap();
        let provider = SteamProvider::new(vec![root]);
        let logger = Logger::new(|_| Err(std::io::Error::other("sink unavailable")));
        let mut decision = Decision::default();
        assert!(
            provider
                .artwork("42", 100_000, &logger, &mut decision)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            decision.disposition(),
            streaming_host_sdk::outcome::Disposition::Changed(FailureAction::UseFallback)
        );
        fs::remove_file(user.join("config")).unwrap();
        // No grid is an ordinary cache hit. A grid that is a file blocks
        // inspection just like an invalid config directory.
        fs::create_dir(user.join("config")).unwrap();
        assert!(
            provider
                .artwork("42", 100_000, &logger, &mut decision)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            decision.disposition(),
            streaming_host_sdk::outcome::Disposition::Fulfilled
        );
        fs::write(user.join("config/grid"), "not a directory").unwrap();
        assert!(
            provider
                .artwork("42", 100_000, &logger, &mut decision)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            decision.disposition(),
            streaming_host_sdk::outcome::Disposition::Changed(FailureAction::UseFallback)
        );
        fs::remove_file(user.join("config/grid")).unwrap();
        fs::create_dir_all(user.join("config/grid")).unwrap();
        fs::write(user.join("config/grid/42p.png"), &png).unwrap();
        let art = provider
            .artwork_with_provenance("42", 100_000, &logger, &mut decision)
            .unwrap()
            .unwrap();
        assert_eq!(
            art.provenance,
            streaming_host_sdk::library::ArtworkProvenance::UserOverride
        );
        assert_eq!(
            decision.disposition(),
            streaming_host_sdk::outcome::Disposition::Fulfilled
        );
    }

    #[test]
    fn artwork_resolves_secondary_library_before_discovery_and_skips_corrupt_cover() {
        let fixture = Fixture::new();
        let primary = fixture.library("primary");
        let secondary = fixture.library("secondary");
        fs::write(
            primary.join("steamapps/libraryfolders.vdf"),
            format!(
                "\"libraryfolders\" {{ \"1\" {{ \"path\" \"{}\" }} }}",
                vdf_path(&secondary)
            ),
        )
        .unwrap();
        // A malformed manifest must not prevent artwork lookup or trigger a scan.
        fs::write(primary.join("steamapps/appmanifest_42.acf"), "broken").unwrap();
        let primary_cache = primary.join("appcache/librarycache");
        let secondary_cache = secondary.join("appcache/librarycache/42");
        fs::create_dir_all(&primary_cache).unwrap();
        fs::create_dir_all(&secondary_cache).unwrap();
        fs::write(
            primary_cache.join("42_library_600x900.png"),
            b"\x89PNG\r\n\x1a\ncorrupt",
        )
        .unwrap();
        let mut image = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(5, 7)
            .write_to(&mut image, image::ImageFormat::Jpeg)
            .unwrap();
        fs::write(
            secondary_cache.join("library_600x900.jpg"),
            image.into_inner(),
        )
        .unwrap();
        let provider = SteamProvider::new(vec![primary]);
        let failing_logger = Logger::new(|_| Err(std::io::Error::other("sink unavailable")));
        let mut decision = Decision::default();
        let cover = provider
            .artwork("42", 100_000, &failing_logger, &mut decision)
            .unwrap()
            .unwrap();
        assert_eq!(cover.mime, streaming_host_sdk::library::ArtworkMime::Jpeg);
        assert_eq!(image::load_from_memory(&cover.bytes).unwrap().width(), 5);
        assert!(decision.validate().is_ok());
        assert_eq!(
            decision.disposition(),
            streaming_host_sdk::outcome::Disposition::Changed(FailureAction::UseFallback)
        );
        fs::remove_file(primary_cache.join("42_library_600x900.png")).unwrap();
        assert!(
            provider
                .artwork("42", 100_000, &failing_logger, &mut decision)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            decision.disposition(),
            streaming_host_sdk::outcome::Disposition::Fulfilled
        );
    }

    #[test]
    fn provider_reports_partial_then_recovers_even_if_logging_fails() {
        let fixture = Fixture::new();
        let root = fixture.library("steam");
        fs::write(root.join("steamapps/appmanifest_7.acf"), "broken").unwrap();
        let provider = SteamProvider::new(vec![root.clone()]);
        let failing_logger = Logger::new(|_| Err(std::io::Error::other("sink unavailable")));
        let mut decision = Decision::default();
        let partial = provider.discover(&failing_logger, &mut decision).unwrap();
        assert_eq!(partial.coverage, LibraryCoverage::Partial);
        assert!(decision.validate().is_ok());
        fixture.game(&root, 7, "Recovered", 4);
        let recovered = provider.discover(&failing_logger, &mut decision).unwrap();
        assert_eq!(recovered.coverage, LibraryCoverage::Complete);
        assert_eq!(recovered.entries[0].id, "7");
        assert!(decision.validate().is_ok());
    }

    #[test]
    #[ignore = "requires a real Steam installation"]
    fn real_user_steam_inventory() {
        let roots = default_roots();
        assert!(!roots.is_empty(), "no current-user Steam roots");
        let scan = discover(&roots, &Logger::stderr("steam-test"));
        eprintln!(
            "Steam roots: {}, entries: {}, complete: {}",
            roots.len(),
            scan.games.len(),
            scan.complete
        );
        assert!(
            !scan.games.is_empty(),
            "no installed Steam entries discovered"
        );
    }

    #[test]
    fn scans_modern_and_legacy_libraries_and_installed_manifests() {
        let fixture = Fixture::new();
        let first = fixture.library("first");
        let second = fixture.library("second");
        let third = fixture.library("third");
        fs::write(
            first.join("steamapps/libraryfolders.vdf"),
            format!(
                "\"libraryfolders\" {{ \"1\" {{ \"path\" \"{}\" }} \"2\" \"{}\" }}",
                vdf_path(&second),
                vdf_path(&third)
            ),
        )
        .unwrap();
        fixture.game(&first, 1, "First", 4);
        fixture.game(&second, 2, "Second", 4);
        fixture.game(&third, 3, "Incomplete", 2);
        let result = discover(&[first], &logger());
        assert!(result.complete);
        assert_eq!(
            result.games.iter().map(|g| g.app_id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn missing_primary_index_is_partial_across_restart_and_recovers() {
        let fixture = Fixture::new();
        let primary = fixture.library("primary");
        let secondary = fixture.library("secondary");
        fs::remove_file(secondary.join("steamapps/libraryfolders.vdf")).unwrap();
        let index = primary.join("steamapps/libraryfolders.vdf");
        let contents = format!(
            "libraryfolders {{ 1 {{ path \"{}\" }} }}",
            vdf_path(&secondary)
        );
        fs::write(&index, &contents).unwrap();
        fixture.game(&primary, 42, "First", 4);
        fixture.game(&secondary, 77, "Second", 4);
        let logger = Logger::new(|_| Err(std::io::Error::other("sink unavailable")));
        let provider = SteamProvider::new(vec![primary.clone()]);
        let mut decision = Decision::default();
        let full = provider.discover(&logger, &mut decision).unwrap();
        assert_eq!(full.coverage, LibraryCoverage::Complete);
        assert_eq!(full.entries.len(), 2);
        fs::write(&index, "libraryfolders { }").unwrap();
        for current in [&provider, &SteamProvider::new(vec![primary.clone()])] {
            let partial = current.discover(&logger, &mut decision).unwrap();
            assert_eq!(partial.coverage, LibraryCoverage::Partial);
            assert_eq!(partial.entries.len(), 1);
            assert_eq!(
                decision.disposition(),
                streaming_host_sdk::outcome::Disposition::Changed(FailureAction::Degrade)
            );
        }
        fs::remove_file(&index).unwrap();
        for current in [&provider, &SteamProvider::new(vec![primary])] {
            let partial = current.discover(&logger, &mut decision).unwrap();
            assert_eq!(partial.coverage, LibraryCoverage::Partial);
            assert_eq!(partial.entries.len(), 1);
            assert!(decision.validate().is_ok());
            assert_eq!(
                decision.disposition(),
                streaming_host_sdk::outcome::Disposition::Changed(FailureAction::Degrade)
            );
        }
        // A standalone secondary root cannot establish the other libraries either.
        let standalone = SteamProvider::new(vec![secondary]);
        assert_eq!(
            standalone
                .discover(&logger, &mut decision)
                .unwrap()
                .coverage,
            LibraryCoverage::Partial
        );
        fs::write(index, contents).unwrap();
        let recovered = provider.discover(&logger, &mut decision).unwrap();
        assert_eq!(recovered.coverage, LibraryCoverage::Complete);
        assert_eq!(recovered.entries.len(), 2);
        assert!(decision.validate().is_ok());
        assert_eq!(
            decision.disposition(),
            streaming_host_sdk::outcome::Disposition::Fulfilled
        );
    }

    #[test]
    fn partial_inventory_and_recovery_do_not_look_like_empty_success() {
        let fixture = Fixture::new();
        let root = fixture.library("steam");
        fs::write(root.join("steamapps/appmanifest_7.acf"), "broken").unwrap();
        assert!(!discover(std::slice::from_ref(&root), &logger()).complete);
        fixture.game(&root, 7, "Recovered", 4);
        let recovered = discover(&[root], &logger());
        assert!(recovered.complete);
        assert_eq!(recovered.games[0].name, "Recovered");
    }

    #[test]
    fn malformed_metadata_is_partial_and_recovers_with_a_failed_logger() {
        let fixture = Fixture::new();
        let root = fixture.library("steam");
        fixture.game(&root, 7, "Example", 2);
        fs::create_dir_all(root.join("appcache")).unwrap();
        let sidecar = root.join("appcache/appinfo.vdf");
        fs::write(&sidecar, b"broken").unwrap();
        let provider = SteamProvider::new(vec![root]);
        let logger = Logger::new(|_| Err(std::io::Error::other("sink unavailable")));
        let mut decision = Decision::default();
        let result = provider.discover(&logger, &mut decision).unwrap();
        assert_eq!(result.coverage, LibraryCoverage::Partial);
        assert_eq!(result.entries.len(), 1);
        assert!(decision.validate().is_ok());
        fs::remove_file(sidecar).unwrap();
        let result = provider.discover(&logger, &mut decision).unwrap();
        assert_eq!(result.coverage, LibraryCoverage::Complete);
        assert!(decision.validate().is_ok());
    }

    #[test]
    fn previously_detected_default_root_is_retained_after_disappearance() {
        let fixture = Fixture::new();
        let root = fixture.library("lost").canonicalize().unwrap();
        let provider = SteamProvider::default();
        provider
            .known_default_roots
            .lock()
            .unwrap()
            .insert(root.clone());
        fs::remove_dir_all(&root).unwrap();
        assert!(provider.roots().contains(&root));
        assert!(!discover(&provider.roots(), &logger()).complete);
    }

    #[test]
    fn runtime_id_is_classified_as_tool_without_metadata() {
        let fixture = Fixture::new();
        let root = fixture.library("steam");
        fixture.game(&root, 1391110, "Soldier", 2);
        let result = discover(&[root], &logger());
        assert!(result.complete);
        assert_eq!(result.games[0].kind, LibraryEntryKind::Tool);
    }

    #[test]
    fn rejects_path_escape_and_mismatched_manifest() {
        let fixture = Fixture::new();
        let root = fixture.library("steam");
        fs::write(root.join("steamapps/appmanifest_7.acf"), "\"AppState\" { \"appid\" \"8\" \"name\" \"bad\" \"installdir\" \"../escape\" \"StateFlags\" \"4\" }").unwrap();
        let result = discover(&[root], &logger());
        assert!(!result.complete);
        assert!(result.games.is_empty());
    }
}
pub fn indexed_roots(root: &Path) -> Option<Vec<PathBuf>> {
    let doc = read_document(&root.join("steamapps/libraryfolders.vdf")).ok()?;
    library_paths(&doc)
        .ok()
        .filter(|paths| paths.len() <= MAX_LIBRARIES)
}
