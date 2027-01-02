//! Decide before creating the private namespace. The console and its profile
//! are observations only; never switch or stop someone else's Steam client.
use super::*;
use streaming_host_sdk::settings::{Choice, Field, FieldKind, Reader};

const KEY: &str = "steam_connectivity";

pub fn fields() -> impl Iterator<Item = Field> {
    let kind = FieldKind::Choice {
        default: "automatic".into(),
        options: vec![
            Choice {
                value: "automatic".into(),
                label: "Automatic".into(),
            },
            Choice {
                value: "offline".into(),
                label: "Always offline".into(),
            },
        ],
    };
    let steam = Field::new(KEY, "Steam connectivity", kind).with_description(
        "Automatic starts Steam online when the console is idle, even if Steam is signed in. An active online game, another online seat or unknown activity selects offline mode. Offline mode blocks network access for Steam games. Applies to new isolated desktops only.",
    );
    viewer::fields().into_iter().chain([steam])
}

pub(super) fn automatic(reader: &Reader) -> bool {
    reader
        .snapshot()
        .and_then(|s| s.get::<String>(KEY))
        .is_ok_and(|v| v == "automatic")
}

// Lock the common private state directory, not a pairing's own directory.
// This also covers the interval before the first Steam process appears.
pub(super) fn reserve(root: &Path, home: &Path) -> Option<fs::File> {
    reserve_at(root, home, Path::new("/proc"))
}

fn reserve_at(root: &Path, home: &Path, proc: &Path) -> Option<fs::File> {
    let lease = fs::File::open(root).ok()?;
    lease.try_lock().ok()?;
    if busy(proc, home).unwrap_or(true) {
        return None;
    }
    Some(lease)
}

// A signed-in Steam UI is not a game. Consult only the current client run,
// ignore exited helpers and require a still-live process for a tracked title.
fn console_playing(proc: &Path, events: &str) -> Option<bool> {
    let mut seen_client = false;
    let mut games = std::collections::BTreeSet::new();
    for line in events.lines() {
        let Some((_, event)) = line.split_once("] ") else {
            continue;
        };
        if event.starts_with("Client version:") {
            games.clear();
            seen_client = true;
            continue;
        }
        let mut fields = event.split_ascii_whitespace();
        match (fields.next(), fields.next(), fields.next(), fields.next()) {
            (Some("AppID"), Some(app), Some("adding"), Some("PID")) => {
                let pid = fields.next()?.parse::<u32>().ok()?;
                games.insert((app, pid));
            }
            (Some("AppID"), Some(app), Some("no"), Some("longer")) => {
                if fields.next() == Some("tracking") && fields.next() == Some("PID") {
                    let pid = fields.next()?.trim_end_matches(',').parse::<u32>().ok()?;
                    games.remove(&(app, pid));
                }
            }
            (Some("Remove"), Some(app), Some("from"), Some("running")) => {
                games.retain(|(id, _)| *id != app)
            }
            _ => {}
        }
    }
    if !seen_client && games.is_empty() {
        return None;
    }
    for (_, pid) in games {
        if proc.join(pid.to_string()).try_exists().ok()? {
            return Some(true);
        }
    }
    Some(false)
}

// Native Steam can run both a supervisor and a nested runtime client. Never
// exempt a second, unrelated Steam client based on the console's activity.
fn idle_console(proc: &Path, home: &Path) -> Option<Vec<u32>> {
    let pid_file = home.join(".steam/steam.pid");
    let mut pid: u32 = fs::read_to_string(&pid_file).ok()?.trim().parse().ok()?;
    if fs::read_to_string(proc.join(pid.to_string()).join("comm"))
        .ok()?
        .trim()
        != "steam"
    {
        return None;
    }
    let path = home.join(".local/share/Steam/logs/steamui_login.txt");
    let started = fs::metadata(pid_file).ok()?.modified().ok()?;
    let log = fs::metadata(&path).ok()?;
    if log.modified().ok()? < started || log.len() > 1024 * 1024 {
        return None;
    }
    let login = fs::read_to_string(&path).ok()?;
    if !session::offline_login(&login) {
        if !session::online_login(&login) {
            return None;
        }
        let games = path.with_file_name("gameprocess_log.txt");
        let metadata = fs::metadata(&games).ok()?;
        if metadata.modified().ok()? < started || metadata.len() > 16 * 1024 * 1024 {
            return None;
        }
        if console_playing(proc, &fs::read_to_string(games).ok()?)? {
            return None;
        }
    }
    let mut chain = Vec::new();
    while pid > 1 && chain.len() < 32 {
        chain.push(pid);
        let Some(parent) = fs::read_to_string(proc.join(pid.to_string()).join("status"))
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|line| line.strip_prefix("PPid:")?.trim().parse().ok())
            })
        else {
            break;
        };
        pid = parent;
    }
    Some(chain)
}

fn busy(proc: &Path, home: &Path) -> io::Result<bool> {
    let idle = idle_console(proc, home).unwrap_or_default();
    for entry in fs::read_dir(proc)? {
        let entry = entry?;
        let pid = entry.file_name();
        let Ok(pid) = pid.to_string_lossy().parse::<u32>() else {
            continue;
        };
        if idle.contains(&pid) {
            continue;
        }
        let path = entry.path();
        match fs::read_to_string(path.join("comm")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Ok(name) if name.trim() != "steam" => continue,
            result => {
                result?;
            }
        }
        // An offline worker's Steam runtime can hide the seat marker in
        // another mount namespace. Check loopback isolation directly.
        if fs::read_link(path.join("ns/net"))? != fs::read_link(proc.join("self/ns/net"))? {
            let devices = fs::read_to_string(path.join("net/dev"))?;
            if devices
                .lines()
                .skip(2)
                .filter_map(|line| line.split_whitespace().next())
                .eq(["lo:"])
            {
                continue;
            }
        }
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use streaming_host_sdk::settings::{Schema, Snapshot};

    #[test]
    fn automatic_default_and_offline_override() {
        let schema = Schema::from_fields("Multiuser", fields()).unwrap();
        let field = schema.fields.iter().find(|f| f.key == KEY).unwrap();
        let reader = |value: &str| {
            let value = value.to_owned();
            Reader::new(move || {
                Ok(Snapshot {
                    revision: 1,
                    values: [(KEY.into(), value.clone().into())].into(),
                })
            })
        };
        assert!(automatic(&reader(
            field.kind.default_value().as_str().unwrap()
        )));
        assert!(field.kind.accepts_value(&"offline".into()));
        assert!(!automatic(&reader("offline")));
        assert!(!automatic(&reader("unknown")));
    }

    #[test]
    fn loopback_only_worker_does_not_block_online_start() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir()?;
        let proc = tmp.path();
        fs::create_dir_all(proc.join("self/ns"))?;
        fs::create_dir_all(proc.join("77/ns"))?;
        fs::create_dir_all(proc.join("77/net"))?;
        fs::write(proc.join("77/comm"), "steam\n")?;
        symlink("net:[1]", proc.join("self/ns/net"))?;
        symlink("net:[2]", proc.join("77/ns/net"))?;
        let devices = proc.join("77/net/dev");
        fs::write(&devices, "header\nheader\n lo: 0")?;
        assert!(!busy(proc, proc)?);
        fs::write(&devices, "header\nheader\n lo: 0\n eth0: 0")?;
        assert!(busy(proc, proc)?);
        Ok(())
    }

    #[test]
    fn simultaneous_clients_and_console_activity() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path();
        let proc = home.join("proc");
        fs::create_dir(&proc)?;
        let launch = || reserve_at(home, home, &proc);
        let lease = launch().unwrap();
        assert!(launch().is_none());
        drop(lease);
        assert!(launch().is_some());
        use std::os::unix::fs::symlink;
        for pid in ["self", "42", "41"] {
            let dir = proc.join(pid).join("ns");
            fs::create_dir_all(&dir)?;
            symlink("net:[1]", dir.join("net"))?;
        }
        fs::write(proc.join("42/comm"), "steam\n")?;
        assert!(launch().is_none());
        fs::create_dir(home.join(".steam"))?;
        fs::write(home.join(".steam/steam.pid"), "42\n")?;
        assert!(launch().is_none());
        let log = home.join(".local/share/Steam/logs/steamui_login.txt");
        fs::create_dir_all(log.parent().unwrap())?;
        fs::write(&log, "Start offline - 1\nSetLoginState: Success - OK")?;
        assert!(launch().is_some());

        fs::write(proc.join("41/comm"), "steam\n")?;
        assert!(launch().is_none());
        fs::write(proc.join("42/status"), "PPid:\t41\n")?;
        assert!(launch().is_some());
        fs::write(&log, "Start offline - 0\nSetLoginState: Success - OK")?;
        assert!(launch().is_none());
        fs::write(
            &log,
            "SetLoginState: WaitingForServerResponse - OK\nSetLoginState: Success - OK",
        )?;
        let games = log.with_file_name("gameprocess_log.txt");
        let idle = "[now] Client version: 123\n";
        fs::write(&games, idle)?;
        assert!(launch().is_some(), "signed in with no game");
        let playing = format!("{idle}[now] AppID 55 adding PID 77 as a tracked process\n");
        fs::create_dir(proc.join("77"))?;
        fs::write(&games, &playing)?;
        assert!(launch().is_none(), "online game running");
        fs::write(
            &games,
            format!("{playing}[now] AppID 55 no longer tracking PID 77, exit code 0\n"),
        )?;
        assert!(launch().is_some(), "game exited but Steam stayed open");
        fs::write(
            &games,
            format!("{playing}[now] Remove 55 from running list\n"),
        )?;
        assert!(launch().is_some());
        fs::write(&games, &playing)?;
        fs::remove_dir(proc.join("77"))?;
        assert!(launch().is_some(), "stale process");
        Ok(())
    }
}
