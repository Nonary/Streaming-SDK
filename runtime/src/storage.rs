//! Backend storage boundaries. Never persist these resolved paths: the portable tree can move.
//! Pairing is a different domain: even a portable installation keeps its existing user identity
//! (which on Windows is DPAPI-bound). Looking up or moving plugin data never migrates profiles.
use crate::control::Result;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy)]
enum Platform {
    Windows,
    Mac,
    Xdg,
}
impl Platform {
    fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::Mac
        } else {
            Self::Xdg
        }
    }
}
type GetPath<'a> = &'a dyn Fn(&str) -> Option<PathBuf>;
fn var(name: &str) -> Option<PathBuf> {
    env::var_os(name).map(PathBuf::from)
}

fn profile_dir(os: Platform, get: GetPath<'_>) -> Result<PathBuf> {
    // Preserve the historical config location exactly (including on macOS and in portable mode).
    let base = match os {
        Platform::Windows => get("LOCALAPPDATA").ok_or("LOCALAPPDATA unavailable")?,
        _ => match get("XDG_CONFIG_HOME").filter(|p| !p.as_os_str().is_empty()) {
            Some(base) => base,
            None => get("HOME").ok_or("HOME unavailable")?.join(".config"),
        },
    };
    Ok(base.join(crate::application().id))
}
pub(crate) fn pairing_root() -> Result<PathBuf> {
    profile_dir(Platform::current(), &var)
}

fn user_data(os: Platform, get: GetPath<'_>) -> Result<PathBuf> {
    let absolute = |name| get(name).filter(|p| p.is_absolute());
    let home = || absolute("HOME").ok_or("no absolute application home is available");
    Ok(match os {
        Platform::Windows => absolute("LOCALAPPDATA")
            .ok_or("no absolute local application data directory is available")?,
        Platform::Mac => home()?.join("Library/Application Support"),
        // This is also the Flatpak path: the sandbox supplies its own XDG data directory. Do not
        // inspect ~/.var/app or construct an external host-home path from a package ID.
        Platform::Xdg => match absolute("XDG_DATA_HOME") {
            Some(base) => base,
            None => home()?.join(".local/share"),
        },
    })
}

fn plain(m: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        // Junctions and other reparse points need not be reported as Rust symlinks.
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    !m.file_type().is_symlink()
}

fn create_directory(path: &Path, recursive: bool) -> io::Result<()> {
    let mut b = fs::DirBuilder::new();
    #[cfg(unix)]
    b.mode(0o700);
    b.recursive(recursive).create(path)
}

fn protected_directory(m: &fs::Metadata) -> Result<bool> {
    if !plain(m) || !m.is_dir() {
        return Err(
            "plugin storage must use ordinary directories, not links or reparse points".into(),
        );
    }
    #[cfg(unix)]
    {
        Ok(
            (m.uid() == 0 || m.uid() == rustix::process::geteuid().as_raw())
                && m.mode() & 0o022 == 0,
        )
    }
    #[cfg(not(unix))]
    Ok(true)
}

fn resolve(exe: &Path, os: Platform, get: GetPath<'_>, create: bool) -> Result<Option<PathBuf>> {
    // Use the actual executable, not cwd (nor argv[0], launcher path, or a path in metadata).
    let exe = exe.canonicalize()?;
    let package = exe.parent().ok_or("backend directory unavailable")?;
    let portable = match fs::symlink_metadata(package.join("portable.dat")) {
        Ok(m) if m.is_file() && plain(&m) => true,
        Ok(_) => return Err("portable.dat must be an ordinary marker file".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    let (mut path, components) = if portable {
        (package.to_owned(), ["data", "plugins"])
    } else {
        (user_data(os, get)?, [crate::application().id, "plugins"])
    };
    if create && !portable {
        create_directory(&path, true)?;
    }
    // The absolute base comes from the OS/user (who may intentionally redirect ~/ or XDG data).
    // From *that boundary onward*, only our fixed names are accepted. Check each with lstat,
    // including existing parents on reads; recursive mkdir here would silently follow links.
    let mut protected = match fs::metadata(&path) {
        Ok(m) => protected_directory(&m)?,
        Err(e) if !create && e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    const UNSAFE_DIR: &str = "plugin storage requires a directory owned by this user or the system and not writable by other users";
    for name in components {
        path.push(name);
        if create {
            if !protected {
                return Err(UNSAFE_DIR.into());
            }
            match create_directory(&path, false) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        match fs::symlink_metadata(&path) {
            Ok(m) => protected &= protected_directory(&m)?,
            // A stock launch requires neither a writable XDG base nor an existing plugin tree.
            // Return *absence*, not an unvalidated path that a caller could later open.
            Err(e) if !create && e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
    if !protected {
        return Err(UNSAFE_DIR.into());
    }
    Ok(Some(path))
}

/// Validate a snapshot location without writing anything to disk. None is a stock installation.
pub fn existing_plugin_root() -> Result<Option<PathBuf>> {
    resolve(&env::current_exe()?, Platform::current(), &var, false)
}
/// Validate and create the location for a transaction. Never fall back silently if it fails.
pub fn ensure_plugin_root() -> Result<PathBuf> {
    resolve(&env::current_exe()?, Platform::current(), &var, true)?
        .ok_or_else(|| "plugin storage unavailable".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(dir: &Path) -> PathBuf {
        let exe = dir.join("backend");
        create_directory(dir, false).unwrap();
        fs::write(&exe, []).unwrap();
        exe
    }

    #[test]
    fn personal_data_locations_are_absolute_and_snapshot_reads_do_not_create_them() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let exe = package(&root.join("package"));
        let sandbox = root.join("sandbox").join("private-data");
        let get = |key: &str| match key {
            "XDG_DATA_HOME" => Some(sandbox.clone()),
            "LOCALAPPDATA" => Some(root.join("localapp")),
            "HOME" => Some(root.join("home")),
            _ => None,
        };
        for (os, base) in [
            (Platform::Xdg, sandbox.clone()),
            (Platform::Windows, root.join("localapp")),
            (Platform::Mac, root.join("home/Library/Application Support")),
        ] {
            assert!(resolve(&exe, os, &get, false).unwrap().is_none());
            assert!(!base.exists());
            let created = resolve(&exe, os, &get, true).unwrap().unwrap();
            assert_eq!(created, base.join("moonlight-7/plugins"));
            assert_eq!(Some(created), resolve(&exe, os, &get, false).unwrap());
        }
        let relative_data = |key: &str| match key {
            "HOME" => Some(root.to_owned()),
            _ => Some(PathBuf::from("not-an-absolute-directory")),
        };
        assert_eq!(
            user_data(Platform::Xdg, &relative_data).unwrap(),
            root.join(".local/share")
        );
        assert!(user_data(Platform::Windows, &relative_data).is_err());
        assert!(user_data(Platform::Xdg, &|_| Some("relative".into())).is_err());
    }

    #[test]
    fn legacy_profile_base_is_distinct_from_new_user_data_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let get = |key: &str| Some(root.join(key));
        assert_eq!(
            profile_dir(Platform::Windows, &get).unwrap(),
            root.join("LOCALAPPDATA/moonlight-7")
        );
        for os in [Platform::Xdg, Platform::Mac] {
            assert_eq!(
                profile_dir(os, &get).unwrap(),
                root.join("XDG_CONFIG_HOME/moonlight-7")
            );
            let home_only = |key: &str| (key == "HOME").then(|| root.join("HOME"));
            assert_eq!(
                profile_dir(os, &home_only).unwrap(),
                root.join("HOME/.config/moonlight-7")
            );
        }
    }

    #[test]
    fn portable_state_moves_with_executable_without_relocating_or_copying_pairing() {
        let tmp = tempfile::tempdir().unwrap();
        let pkg = tmp.path().join("installed");
        let exe = package(&pkg);
        let personal = tmp.path().join("per-user");
        let get = |_: &str| Some(personal.clone());
        // The existing pairing root is preserved rather than migrated, on every platform.
        let profile = personal.join("moonlight-7");
        create_directory(&profile, true).unwrap();
        for os in [Platform::Xdg, Platform::Windows, Platform::Mac] {
            assert_eq!(profile_dir(os, &get).unwrap(), profile);
        }
        let pair = profile.join("192.0.2.1_47989.pair");
        let pending = pair.with_extension("pending");
        fs::write(&pair, b"existing identity").unwrap();
        fs::write(&pending, b"pending approval").unwrap();
        let installed = resolve(&exe, Platform::Xdg, &get, true).unwrap().unwrap();
        fs::write(installed.join("fixture"), b"installed copy").unwrap();

        fs::write(pkg.join("portable.dat"), []).unwrap();
        // Neither personal data nor a home variable is required for portable plugin state.
        let portable = resolve(&exe, Platform::Xdg, &|_| None, true)
            .unwrap()
            .unwrap();
        assert_eq!(portable, pkg.canonicalize().unwrap().join("data/plugins"));
        fs::write(portable.join("fixture"), b"portable copy").unwrap();
        let moved = tmp.path().join("moved package");
        fs::rename(pkg, &moved).unwrap();
        let after = resolve(&moved.join("backend"), Platform::Xdg, &get, false)
            .unwrap()
            .unwrap();
        assert_eq!(fs::read(after.join("fixture")).unwrap(), b"portable copy");
        assert_eq!(
            fs::read(installed.join("fixture")).unwrap(),
            b"installed copy"
        );
        assert_eq!(fs::read(pair).unwrap(), b"existing identity");
        assert_eq!(fs::read(pending).unwrap(), b"pending approval");
        assert_eq!(fs::read_dir(moved.join("data")).unwrap().count(), 1);
    }

    #[test]
    fn invalid_marker_fails_closed_without_falling_back_to_personal_data() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = package(&tmp.path().join("package"));
        fs::create_dir(exe.with_file_name("portable.dat")).unwrap();
        let personal = tmp.path().join("personal");
        assert!(resolve(&exe, Platform::Xdg, &|_| Some(personal.clone()), true).is_err());
        assert!(!personal.exists());
    }

    #[cfg(unix)]
    #[test]
    fn app_owned_components_and_portable_marker_never_follow_links() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let pkg = tmp.path().join("package");
        let exe = package(&pkg);
        let outside = tmp.path().join("unrelated");
        fs::create_dir(&outside).unwrap();
        let base = tmp.path().join("private-data");
        fs::create_dir(&base).unwrap();
        let get = |_: &str| Some(base.clone());
        let marker = pkg.join("portable.dat");
        symlink(&outside, base.join("moonlight-7")).unwrap();
        for create in [true, false] {
            assert!(resolve(&exe, Platform::Xdg, &get, create).is_err());
        }
        fs::remove_file(base.join("moonlight-7")).unwrap();
        symlink(&outside, &marker).unwrap();
        assert!(resolve(&exe, Platform::Xdg, &get, true).is_err());
        fs::remove_file(&marker).unwrap();
        fs::write(marker, []).unwrap();
        for dir in [pkg.join("data"), pkg.join("data/plugins")] {
            symlink(&outside, &dir).unwrap();
            for create in [true, false] {
                assert!(resolve(&exe, Platform::Xdg, &get, create).is_err());
            }
            fs::remove_file(&dir).unwrap();
            create_directory(&dir, false).unwrap();
        }
        assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn shared_base_without_a_plugin_tree_is_stock_but_never_writable() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let exe = package(&tmp.path().join("package"));
        let base = tmp.path().join("shared");
        fs::create_dir(&base).unwrap();
        fs::set_permissions(&base, fs::Permissions::from_mode(0o775)).unwrap();
        let get = |_: &str| Some(base.clone());
        assert!(resolve(&exe, Platform::Xdg, &get, false).unwrap().is_none());
        assert!(resolve(&exe, Platform::Xdg, &get, true).is_err());
        assert!(!base.join("moonlight-7").exists());
        create_directory(&base.join("moonlight-7/plugins"), true).unwrap();
        assert!(resolve(&exe, Platform::Xdg, &get, false).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn portable_data_cannot_use_directory_junctions() {
        // Directory junctions do not require developer mode / the symbolic-link privilege.
        let tmp = tempfile::tempdir().unwrap();
        let pkg = tmp.path().join("package");
        let exe = package(&pkg);
        fs::write(pkg.join("portable.dat"), []).unwrap();
        fs::create_dir(pkg.join("unrelated")).unwrap();
        assert!(
            std::process::Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J", "data", "unrelated"])
                .current_dir(&pkg)
                .status()
                .unwrap()
                .success()
        );
        for create in [true, false] {
            assert!(resolve(&exe, Platform::Windows, &|_| None, create).is_err());
        }
        assert!(!pkg.join("unrelated/plugins").exists());
    }
}
