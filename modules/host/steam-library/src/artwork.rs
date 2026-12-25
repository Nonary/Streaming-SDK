//! Bounded local Steam artwork lookup. No filesystem path leaves the provider.
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};
use vibeshine_sdk::library::{Artwork, ArtworkMime, ArtworkProvenance, ArtworkWithProvenance};

type ArtworkLookup = (Option<ArtworkWithProvenance>, Option<&'static str>);
type SearchStep = std::ops::ControlFlow<Option<ArtworkWithProvenance>>;

const IMAGE_EXTENSIONS: [&str; 4] = ["png", "jpg", "jpeg", "webp"];
const PORTRAIT_NAMES: [&str; 6] = [
    "library_600x900_2x.png",
    "library_600x900_2x.jpg",
    "library_600x900.png",
    "library_600x900.jpg",
    "library_600x900_2x.webp",
    "library_600x900.webp",
];
const UNREADABLE_DIRECTORY: &str = "A Steam artwork directory could not be inspected";

// The provider already resolves and deduplicates the roots while reading indexes.
pub(crate) fn lookup(id: u32, roots: &[PathBuf], max_bytes: usize) -> ArtworkLookup {
    let mut search = Search {
        max_bytes: max_bytes.min(16 * 1024 * 1024),
        attempts: 0,
        issue: None,
    };
    let image = search.ranked(id, roots).break_value().flatten();
    (image, search.issue)
}

struct Search {
    max_bytes: usize,
    attempts: usize,
    issue: Option<&'static str>,
}

impl Search {
    fn ranked(&mut self, id: u32, roots: &[PathBuf]) -> SearchStep {
        // Rank all roots together. Once a tier produces a verified cover,
        // errors in lower-priority locations cannot affect the chosen image.
        for root in roots {
            for user in bounded_entries(&root.join("userdata"), &mut self.issue) {
                if !user
                    .file_name()
                    .to_string_lossy()
                    .bytes()
                    .all(|b| b.is_ascii_digit())
                {
                    continue;
                }
                let Some(grid) = self.grid_directory(user.path()) else {
                    continue;
                };
                for ext in IMAGE_EXTENSIONS {
                    self.candidate(
                        root,
                        &grid.join(format!("{id}p.{ext}")),
                        ArtworkProvenance::UserOverride,
                    )?;
                }
            }
        }
        let mut headers = Vec::new();
        let app_id = id.to_string();
        for root in roots {
            for cache in [
                root.join("appcache/librarycache"),
                root.join("librarycache"),
            ] {
                for suffix in ["_library_600x900_2x", "_library_600x900"] {
                    for ext in IMAGE_EXTENSIONS {
                        self.candidate(
                            root,
                            &cache.join(format!("{id}{suffix}.{ext}")),
                            ArtworkProvenance::Provider,
                        )?;
                    }
                }
                for ext in IMAGE_EXTENSIONS {
                    headers.push((root, cache.join(format!("{id}_header.{ext}"))));
                }
                let app = cache.join(&app_id);
                self.portraits(root, &app)?;
                headers.push((root, app.join("header.jpg")));
                for entry in bounded_entries(&app, &mut self.issue) {
                    match entry.file_type() {
                        Ok(kind) if kind.is_dir() => {}
                        Ok(_) => continue,
                        Err(_) => {
                            self.issue.get_or_insert(UNREADABLE_DIRECTORY);
                            continue;
                        }
                    }
                    let directory = entry.path();
                    self.portraits(root, &directory)?;
                    // Retain the header candidates without listing app directories twice.
                    headers.push((root, directory.join("header.jpg")));
                }
            }
        }
        for (root, path) in headers {
            self.candidate(root, &path, ArtworkProvenance::Provider)?;
        }
        std::ops::ControlFlow::Continue(())
    }

    fn grid_directory(&mut self, user: PathBuf) -> Option<PathBuf> {
        // Windows can report a missing child when a parent is a file.
        // Only an absent optional directory is an ordinary cache miss.
        let config = user.join("config");
        let grid = config.join("grid");
        for path in [&user, &config, &grid] {
            match fs::metadata(path) {
                Ok(info) if info.is_dir() => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
                _ => {
                    self.issue.get_or_insert(UNREADABLE_DIRECTORY);
                    return None;
                }
            }
        }
        Some(grid)
    }

    fn portraits(&mut self, root: &Path, directory: &Path) -> SearchStep {
        for name in PORTRAIT_NAMES {
            self.candidate(root, &directory.join(name), ArtworkProvenance::Provider)?;
        }
        std::ops::ControlFlow::Continue(())
    }

    fn candidate(&mut self, root: &Path, path: &Path, provenance: ArtworkProvenance) -> SearchStep {
        use std::ops::ControlFlow::{Break, Continue};
        match fs::metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Continue(()),
            Err(_) => {
                self.issue
                    .get_or_insert("A Steam artwork candidate could not be inspected");
                return Continue(());
            }
            Ok(_) => {}
        }
        if self.attempts == 32 {
            self.issue
                .get_or_insert("The Steam artwork search reached its image candidate limit");
            return Break(None);
        }
        self.attempts += 1;
        if let Some((bytes, mime)) = read_candidate(root, path, self.max_bytes) {
            return Break(Some(ArtworkWithProvenance {
                artwork: Artwork { bytes, mime },
                provenance,
            }));
        }
        self.issue.get_or_insert(
            "A Steam artwork candidate was unreadable, invalid or outside the allowed bounds",
        );
        Continue(())
    }
}

fn bounded_entries(path: &Path, issue: &mut Option<&'static str>) -> Vec<fs::DirEntry> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(_) => {
            issue.get_or_insert(UNREADABLE_DIRECTORY);
            return Vec::new();
        }
    };
    let mut result = Vec::new();
    for entry in entries.take(257) {
        if result.len() == 256 {
            issue.get_or_insert("The Steam artwork search reached its directory entry limit");
            break;
        }
        match entry {
            Ok(entry) => result.push(entry),
            Err(_) => {
                issue.get_or_insert(UNREADABLE_DIRECTORY);
            }
        }
    }
    result.sort_by_key(|e| e.file_name());
    result
}

fn read_candidate(root: &Path, path: &Path, limit: usize) -> Option<(Vec<u8>, ArtworkMime)> {
    let path = path.canonicalize().ok()?;
    if !path.starts_with(root) {
        return None;
    }
    let file = crate::open_regular(&path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > limit as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > limit {
        return None;
    }
    let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        ArtworkMime::Png
    } else if bytes.starts_with(b"\xff\xd8\xff") && bytes.ends_with(b"\xff\xd9") {
        ArtworkMime::Jpeg
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        ArtworkMime::Webp
    } else {
        return None;
    };
    if !valid_image(&bytes) {
        return None;
    }
    Some((bytes, mime))
}

fn valid_image(bytes: &[u8]) -> bool {
    use std::io::Cursor;
    use std::sync::{Condvar, Mutex, OnceLock};
    static GATE: OnceLock<(Mutex<usize>, Condvar)> = OnceLock::new();
    let gate = GATE.get_or_init(|| (Mutex::new(0), Condvar::new()));
    let mut count = gate.0.lock().unwrap_or_else(|e| e.into_inner());
    while *count >= 4 {
        count = gate.1.wait(count).unwrap_or_else(|e| e.into_inner());
    }
    *count += 1;
    drop(count);
    struct Permit(&'static (Mutex<usize>, Condvar));
    impl Drop for Permit {
        fn drop(&mut self) {
            let mut count = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
            *count -= 1;
            self.0.1.notify_one();
        }
    }
    let _permit = Permit(gate);
    let reader = || {
        image::ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .ok()
    };
    let Some((w, h)) = reader().and_then(|r| r.into_dimensions().ok()) else {
        return false;
    };
    if w == 0 || h == 0 || w > 4096 || h > 4096 || u64::from(w) * u64::from(h) > 4_194_304 {
        return false;
    }
    let Some(mut reader) = reader() else {
        return false;
    };
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn image(format: image::ImageFormat) -> Vec<u8> {
        let mut output = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(5, 7)
            .write_to(&mut output, format)
            .unwrap();
        output.into_inner()
    }
    #[test]
    fn bounded_lookup_prefers_valid_art_and_skips_corruption() {
        let root = std::env::temp_dir().join(format!("steam-artwork-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let grid = root.join("userdata/100/config/grid");
        let cache = root.join("appcache/librarycache");
        fs::create_dir_all(&grid).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::write(grid.join("42p.png"), b"\x89PNG\r\n\x1a\ncorrupt").unwrap();
        let jpeg = image(image::ImageFormat::Jpeg);
        fs::write(cache.join("42_library_600x900.jpg"), &jpeg).unwrap();
        let root = root.canonicalize().unwrap();
        let (found, issue) = lookup(42, std::slice::from_ref(&root), 100_000);
        assert!(issue.is_some());
        assert_eq!(found.unwrap().artwork.bytes, jpeg);
        let png = image(image::ImageFormat::Png);
        fs::write(grid.join("42p.png"), &png).unwrap();
        assert_eq!(
            lookup(42, std::slice::from_ref(&root), 100_000)
                .0
                .unwrap()
                .artwork
                .bytes,
            png
        );
        assert!(lookup(42, std::slice::from_ref(&root), 2).0.is_none());
        fs::remove_file(grid.join("42p.png")).unwrap();
        fs::remove_file(cache.join("42_library_600x900.jpg")).unwrap();
        fs::write(cache.join("42_header.png"), &png).unwrap();
        fs::create_dir_all(cache.join("42")).unwrap();
        let webp = image(image::ImageFormat::WebP);
        fs::write(cache.join("42/library_600x900.webp"), &webp).unwrap();
        let art = lookup(42, std::slice::from_ref(&root), 100_000).0.unwrap();
        assert_eq!(art.artwork.mime, ArtworkMime::Webp);
        assert_eq!(art.artwork.bytes, webp);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cross_root_priority_prefers_user_grid_then_portrait_then_header() {
        let root =
            std::env::temp_dir().join(format!("steam-artwork-ranking-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir_all(first.join("appcache/librarycache")).unwrap();
        fs::create_dir_all(second.join("appcache/librarycache/42")).unwrap();
        let header = image(image::ImageFormat::Png);
        let portrait = image(image::ImageFormat::Jpeg);
        fs::write(first.join("appcache/librarycache/42_header.png"), &header).unwrap();
        fs::write(
            second.join("appcache/librarycache/42/library_600x900.jpg"),
            &portrait,
        )
        .unwrap();
        let roots = vec![
            first.canonicalize().unwrap(),
            second.canonicalize().unwrap(),
        ];
        assert_eq!(
            lookup(42, &roots, 100_000).0.unwrap().artwork.bytes,
            portrait
        );
        fs::create_dir_all(second.join("userdata/100/config/grid")).unwrap();
        fs::write(second.join("userdata/100/config/grid/42p.png"), &header).unwrap();
        let art = lookup(42, &roots, 100_000).0.unwrap();
        assert_eq!(art.artwork.bytes, header);
        assert_eq!(art.provenance, ArtworkProvenance::UserOverride);
        fs::remove_dir_all(root).unwrap();
    }
}
