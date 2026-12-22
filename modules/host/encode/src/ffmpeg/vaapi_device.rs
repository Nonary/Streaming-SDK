//! Resolve the default VA-API renderer from Canary's cached DRM topology.

use std::{
    ffi::OsString,
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
};
use vibeshine_sdk::encoder::{EncoderError, EncoderErrorKind, EncoderResult};

pub(super) fn default_render_node() -> EncoderResult<String> {
    choose_render_node(Path::new("/sys/class/drm"), Path::new("/dev/dri"), |path| {
        let Some(minor) = render_minor(path.file_name().and_then(|name| name.to_str())) else {
            return false;
        };
        // The FFmpeg bridge also verifies the descriptor after opening it.
        fs::metadata(path).is_ok_and(|metadata| {
            metadata.file_type().is_char_device()
                && metadata.rdev() == libc::makedev(226, minor) as u64
        })
    })
    .and_then(|path| path.into_os_string().into_string().ok())
    .ok_or_else(|| {
        EncoderError::new(
            EncoderErrorKind::Interrupted,
            "The default VA-API renderer has no verifiable DRM render node",
        )
    })
}

fn choose_render_node(
    drm_class: &Path,
    dri: &Path,
    available: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let mut entries = entry_names(drm_class).unwrap_or_default();
    entries.sort_unstable();
    for name in entries.iter().filter_map(|name| name.to_str()) {
        if !name.strip_prefix("card").is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        }) {
            continue;
        }
        let prefix = format!("{name}-");
        if !entries.iter().any(|entry| {
            entry
                .to_str()
                .is_some_and(|entry| entry.starts_with(&prefix))
                && fs::read_to_string(drm_class.join(entry).join("status"))
                    .is_ok_and(|status| status.trim() == "connected")
        }) {
            continue;
        }
        // A connected virtual output has no sibling render node.
        let Ok(nodes) = entry_names(&drm_class.join(name).join("device/drm")) else {
            continue;
        };
        if let Some(node) = nodes
            .into_iter()
            .filter(|node| render_minor(node.to_str()).is_some())
            .map(|node| dri.join(node))
            .filter(|node| available(node))
            .min()
        {
            return Some(node);
        }
    }
    let preferred = dri.join("renderD128");
    if available(&preferred) {
        return Some(preferred);
    }
    let mut nodes = entry_names(dri).unwrap_or_default();
    nodes.sort_unstable_by_key(|name| render_minor(name.to_str()));
    nodes
        .into_iter()
        .filter(|name| render_minor(name.to_str()).is_some())
        .map(|name| dri.join(name))
        .find(|node| available(node))
}

fn entry_names(directory: &Path) -> io::Result<Vec<OsString>> {
    fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect()
}

fn render_minor(name: Option<&str>) -> Option<u32> {
    let name = name?;
    let minor = name.strip_prefix("renderD")?.parse().ok()?;
    (minor >= 128 && name == format!("renderD{minor}")).then_some(minor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    struct Topology(PathBuf);

    impl Topology {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "vibeshine-vaapi-topology-{}-{}",
                std::process::id(),
                NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            fs::create_dir(root.join("class")).unwrap();
            fs::create_dir(root.join("dri")).unwrap();
            Self(root)
        }

        fn card(&self, name: &str, status: &str, render: Option<&str>) {
            let card = self.0.join("class").join(name).join("device/drm");
            fs::create_dir_all(&card).unwrap();
            let connector = self.0.join("class").join(format!("{name}-DP-1"));
            fs::create_dir(&connector).unwrap();
            fs::write(connector.join("status"), status).unwrap();
            if let Some(render) = render {
                fs::create_dir(card.join(render)).unwrap();
                fs::write(self.0.join("dri").join(render), b"").unwrap();
            }
        }

        fn selected(&self) -> Option<PathBuf> {
            choose_render_node(&self.0.join("class"), &self.0.join("dri"), Path::is_file)
        }
    }

    impl Drop for Topology {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn connected_physical_renderer_precedes_headless_default() {
        let topology = Topology::new();
        topology.card("card0", "connected\n", None);
        topology.card("card1", "disconnected\n", Some("renderD128"));
        topology.card("card10", "connected\n", Some("renderD129"));
        topology.card("card0fake", "connected\n", Some("renderD130"));
        assert_eq!(topology.selected(), Some(topology.0.join("dri/renderD129")));
    }

    #[test]
    fn headless_default_requires_an_available_render_node() {
        let topology = Topology::new();
        topology.card("card0", "disconnected\n", Some("renderD128"));
        topology.card("card1", "connected\n", Some("renderD0129"));
        let headless = topology.0.join("dri/renderD128");
        assert_eq!(topology.selected(), Some(headless.clone()));

        fs::remove_file(headless).unwrap();
        assert_eq!(topology.selected(), None);
    }

    #[test]
    fn headless_default_uses_another_available_render_node() {
        let topology = Topology::new();
        topology.card("card0", "disconnected\n", Some("renderD129"));
        topology.card("card1", "disconnected\n", Some("renderD130"));
        assert_eq!(topology.selected(), Some(topology.0.join("dri/renderD129")));
    }
}
