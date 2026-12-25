//! Vibeshine retains the accepted display mode with the paused application,
//! but does not advertise it in serverinfo. This is a hint, not session authority.
use crate::{
    control::{Endpoint, Result},
    video::Mode,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
};

#[derive(Deserialize, Serialize)]
struct Record {
    host: String,
    app: u32,
    mode: String,
}

pub(super) fn path(endpoint: Endpoint) -> Result<PathBuf> {
    Ok(crate::storage::pairing_root()?.join(format!(
        "{}_{}.resume.json",
        endpoint.0.ip(),
        endpoint.0.port()
    )))
}

fn read(path: &Path, host: &str, app: u32) -> Option<Mode> {
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes).ok()?;
    if bytes.len() > 4096 {
        return None;
    }
    let r: Record = serde_json::from_slice(&bytes).ok()?;
    if r.host != host || r.app != app {
        return None;
    }
    Mode::parse(&r.mode).ok()
}

pub(super) fn select(
    path: Option<&Path>,
    host: &str,
    app: u32,
    resume: bool,
    requested: Mode,
) -> Mode {
    if resume && let Some(mode) = path.and_then(|p| read(p, host, app)) {
        mode
    } else {
        requested
    }
}

pub(super) fn save(path: &Path, host: &str, app: u32, mode: Mode) -> Result<()> {
    let mut f = tempfile::NamedTempFile::new_in(path.parent().ok_or("missing state directory")?)?;
    serde_json::to_writer(
        &mut f,
        &Record {
            host: host.into(),
            app,
            mode: format!("{}x{}x{}", mode.width, mode.height, mode.fps),
        },
    )?;
    f.flush()?;
    f.persist(path)?;
    Ok(())
}

pub(super) fn forget_if_matches(path: &Path, host: &str, app: u32, mode: Mode) {
    if read(path, host, app) == Some(mode) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_matching_resumes_use_the_accepted_mode() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("resume.json");
        let old = Mode::parse("2560x1440x60").unwrap();
        let new = Mode::parse("2560x1440x116").unwrap();
        let pick = |host, app, resume| select(Some(&p), host, app, resume, new);
        assert_eq!(pick("a", 1, true), new);
        save(&p, "a", 1, old).unwrap();
        assert_eq!(pick("a", 1, true), old);
        assert_eq!(pick("a", 1, false), new);
        assert_eq!(pick("b", 1, true), new);
        assert_eq!(pick("a", 2, true), new);
        forget_if_matches(&p, "a", 1, new);
        assert_eq!(pick("a", 1, true), old);
        forget_if_matches(&p, "a", 1, old);
        assert_eq!(pick("a", 1, true), new);
        std::fs::write(&p, r#"{"host":"a","app":1,"mode":"8192x8192x120"}"#).unwrap();
        assert_eq!(pick("a", 1, true), new);
    }
}
