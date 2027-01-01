//! Storage for an application and its plugin manager. A portable package can move.
//! Resolve its paths at startup and keep its settings separate from executable providers.
//! A portable installation retains the existing pairing identity. Moving plugin
//! data leaves pairing profiles in their per-user location.
use crate::Result;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

/// Optional application directories for a standalone manager or embedded player.
///
/// Pass existing absolute directories owned by the application or system.
/// Each omitted path keeps its platform default. No environment changes are
/// needed. The application must supply the same paths to any worker process.
#[derive(Clone, Debug, Default)]
pub struct Paths {
    /// Private base for pairing and managed settings. The SDK creates a
    /// private subdirectory named after the application ID. This takes
    /// precedence over desktop profile paths and the portable marker.
    /// Supply this base when several apps share a portable executable.
    /// Otherwise portable installs use the package's shared `data/plugins`.
    pub private_data: Option<PathBuf>,
    /// Trusted package directory containing the bindings and their libraries,
    /// equivalent to the desktop package's `core-plugins` directory. Native
    /// code runs with your app's privileges. Never use downloaded user data.
    pub bundled_plugins: Option<PathBuf>,
}

/// A storage ID is a single, stable ASCII directory name.
pub fn valid_id(id: &str) -> bool {
    id.len() <= 64
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !id.ends_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn check_id(id: &str) -> Result<()> {
    if !valid_id(id) {
        return Err("invalid application storage ID".into());
    }
    Ok(())
}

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

fn profile_dir(id: &str, os: Platform, get: GetPath<'_>) -> Result<PathBuf> {
    // Pairings stay in the user profile even in portable mode.
    let base = match os {
        Platform::Windows => get("LOCALAPPDATA").ok_or("LOCALAPPDATA unavailable")?,
        _ => match get("XDG_CONFIG_HOME").filter(|p| !p.as_os_str().is_empty()) {
            Some(base) => base,
            None => get("HOME").ok_or("HOME unavailable")?.join(".config"),
        },
    };
    Ok(base.join(id))
}

/// Return the pairing location for the supplied application without creating it.
pub fn pairing_root(paths: &Paths, id: &str) -> Result<PathBuf> {
    check_id(id)?;
    if let Some(base) = paths.private_data.as_deref() {
        return private_profile(base, id);
    }
    profile_dir(id, Platform::current(), &var)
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

enum Root {
    PrivateData,
    BundledPlugins,
}

// Resolve ancestors once, reject links at each caller-provided boundary and
// recheck before use. Do not change the application's own directory modes.
fn check_directory(path: &Path, root: Root) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if protected_directory(&metadata)? {
        return Ok(());
    }
    // Context.getFilesDir() can be 0771 with Android's app-specific group.
    // Only the app's own files root gets this exception. The SDK creates its
    // own 0700 profile under it and never uses this rule for native code.
    #[cfg(target_os = "android")]
    if matches!(root, Root::PrivateData)
        && metadata.mode() & 0o777 == 0o771
        && metadata.uid() == rustix::process::geteuid().as_raw()
        && metadata.gid() == rustix::process::getegid().as_raw()
        && metadata.uid() == metadata.gid()
    {
        return Ok(());
    }
    let name = match root {
        Root::PrivateData => "private data",
        Root::BundledPlugins => "bundled plugin",
    };
    Err(format!("the {name} directory must be owned by this user or the system and not writable by other users").into())
}

fn private_profile(base: &Path, id: &str) -> Result<PathBuf> {
    check_directory(base, Root::PrivateData)?;
    let profile = base.join(id);
    match fs::symlink_metadata(&profile) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
        Ok(m) => {
            if !protected_directory(&m)? {
                return Err("invalid private profile directory".into());
            }
            #[cfg(unix)]
            if m.uid() != rustix::process::geteuid().as_raw() || m.mode() & 0o077 != 0 {
                return Err("pairing directory must be private (mode 0700)".into());
            }
        }
    }
    Ok(profile)
}

/// Validate and normalize application roots once before keeping them in a manager.
/// A private settings directory must never become a source of native libraries.
pub fn prepare_paths(paths: &mut Paths, id: &str) -> Result<()> {
    check_id(id)?;
    for (path, root) in [
        (&mut paths.private_data, Root::PrivateData),
        (&mut paths.bundled_plugins, Root::BundledPlugins),
    ] {
        let Some(path) = path else { continue };
        if !path.is_absolute()
            || path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(
                "application directories require absolute paths without parent traversal".into(),
            );
        }
        // Remove a trailing separator before checking the final component.
        *path = path.components().collect();
        check_directory(path, root)?;
        *path = path.canonicalize()?;
    }
    if let Some(base) = &paths.private_data {
        let profile = private_profile(base, id)?;
        if paths
            .bundled_plugins
            .as_ref()
            .is_some_and(|p| p.starts_with(&profile))
        {
            return Err("bundled plugins must be outside the private profile".into());
        }
    }
    Ok(())
}

/// Recheck the trusted package directory supplied to [`prepare_paths`].
pub fn bundled_plugins(paths: &Paths) -> Result<Option<PathBuf>> {
    let Some(dir) = paths.bundled_plugins.as_ref() else {
        return Ok(None);
    };
    check_directory(dir, Root::BundledPlugins)?;
    Ok(Some(dir.clone()))
}

/// An Android activity may run in an OS launcher. Ignore that executable's
/// directory when resolving native providers and portable storage markers.
pub fn system_launcher(exe: &Path) -> bool {
    cfg!(target_os = "android") && android_launcher(exe)
}

fn android_launcher(exe: &Path) -> bool {
    exe.starts_with("/system")
        || exe.starts_with("/apex")
        || exe
            .file_name()
            .is_some_and(|name| name.as_encoded_bytes().starts_with(b"app_process"))
}

// A frozen portable install keeps all generations under its own data
// directory. Only derive this from the canonical executable, never metadata.
fn portable_root(package: &Path) -> Option<&Path> {
    let id = package.parent()?;
    let store = id.parent()?;
    let data = store.parent()?;
    let digest = id.file_name()?.to_str()?;
    (package.file_name()? == "image"
        && matches!(digest.len(), 16 | 64)
        && digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && store.file_name()? == ".generations"
        && data.file_name()? == "data")
        .then(|| data.parent())
        .flatten()
}

fn resolve(
    id: &str,
    exe: &Path,
    os: Platform,
    get: GetPath<'_>,
    create: bool,
) -> Result<Option<PathBuf>> {
    // Use the actual executable, not cwd (nor argv[0], launcher path, or a path in metadata).
    let exe = exe.canonicalize()?;
    let package = exe.parent().ok_or("backend directory unavailable")?;
    let package = portable_root(package).unwrap_or(package);
    let portable = !system_launcher(&exe)
        && match fs::symlink_metadata(package.join("portable.dat")) {
            Ok(m) if m.is_file() && plain(&m) => true,
            Ok(_) => return Err("portable.dat must be an ordinary marker file".into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
    let (path, components) = if portable {
        (package.to_owned(), ["data", "plugins"])
    } else {
        (user_data(os, get)?, [id, "plugins"])
    };
    if create && !portable {
        create_directory(&path, true)?;
    }
    // The OS/user may intentionally redirect ~/ or XDG data.
    let protected = match fs::metadata(&path) {
        Ok(m) => protected_directory(&m)?,
        Err(e) if !create && e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    resolve_components(path, protected, components, create)
}

fn explicit_plugins(base: &Path, id: &str, create: bool) -> Result<Option<PathBuf>> {
    private_profile(base, id)?;
    resolve_components(base.to_owned(), true, [id, "plugins"], create)
}

fn resolve_components(
    mut path: PathBuf,
    mut protected: bool,
    components: [&str; 2],
    create: bool,
) -> Result<Option<PathBuf>> {
    // From the validated boundary onward, only fixed names are accepted.
    // Check each with lstat even on reads. Recursive mkdir would follow links.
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

fn managed_plugins(paths: &Paths, id: &str, create: bool) -> Result<Option<PathBuf>> {
    check_id(id)?;
    if let Some(base) = &paths.private_data {
        return explicit_plugins(base, id, create);
    }
    resolve(id, &env::current_exe()?, Platform::current(), &var, create)
}

/// Resolve a snapshot without creating directories. A stock installation returns `None`.
pub fn existing_plugin_root(paths: &Paths, id: &str) -> Result<Option<PathBuf>> {
    managed_plugins(paths, id, false)
}

/// Validate and create the location for a transaction. Never fall back silently if it fails.
pub fn ensure_plugin_root(paths: &Paths, id: &str) -> Result<PathBuf> {
    managed_plugins(paths, id, true)?.ok_or_else(|| "plugin storage unavailable".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP_ID: &str = "example-client";

    fn package(dir: &Path) -> PathBuf {
        let exe = dir.join("backend");
        create_directory(dir, false).unwrap();
        fs::write(&exe, []).unwrap();
        exe
    }

    #[test]
    fn storage_ids_are_single_components_even_outside_the_player() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("private");
        create_directory(&base, false).unwrap();
        let mut paths = Paths {
            private_data: Some(base.clone()),
            ..Paths::default()
        };
        assert!(valid_id("A.b-c_42"));
        assert!(valid_id(&"x".repeat(64)));
        for id in [
            "",
            ".",
            "..",
            "../other",
            "app/dir",
            r"app\dir",
            "app.",
            "app ",
            &"x".repeat(65),
        ] {
            assert!(!valid_id(id));
            assert!(prepare_paths(&mut paths, id).is_err());
            assert!(pairing_root(&paths, id).is_err());
            assert!(existing_plugin_root(&paths, id).is_err());
            assert!(ensure_plugin_root(&paths, id).is_err());
        }
        assert_eq!(fs::read_dir(&base).unwrap().count(), 0);
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn managers_can_share_a_base_without_sharing_state_or_native_packages() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let base = tmp.path().join("private");
        create_directory(&base, false)?;
        let manager = |id: &str| -> Result<Paths> {
            let package = tmp.path().join(id);
            create_directory(&package, false)?;
            let mut paths = Paths {
                private_data: Some(base.clone()),
                bundled_plugins: Some(package),
            };
            prepare_paths(&mut paths, id)?;
            Ok(paths)
        };
        let first = manager("first")?;
        let second = manager("second")?;
        let a = ensure_plugin_root(&first, "first")?;
        fs::write(a.join("settings"), b"one")?;
        assert!(existing_plugin_root(&second, "second")?.is_none());
        assert!(!pairing_root(&second, "second")?.exists());
        let b = ensure_plugin_root(&second, "second")?;
        assert_eq!(a, pairing_root(&first, "first")?.join("plugins"));
        assert_eq!(b, pairing_root(&second, "second")?.join("plugins"));
        assert_ne!(a, b);
        assert!(!b.join("settings").exists());
        assert_eq!(fs::read(a.join("settings"))?, b"one");
        assert_eq!(
            bundled_plugins(&first)?,
            Some(tmp.path().join("first").canonicalize()?)
        );
        assert_eq!(
            bundled_plugins(&second)?,
            Some(tmp.path().join("second").canonicalize()?)
        );
        Ok(())
    }

    #[test]
    fn android_system_binary_is_not_the_app_package() {
        for file in [
            "/system/bin/app_process64",
            "/apex/com.android.runtime/bin/launcher",
            "/other/bin/app_process32",
        ] {
            assert!(android_launcher(Path::new(file)));
        }
        assert!(!android_launcher(Path::new(
            "/data/local/tmp/client/standalone-client"
        )));
    }

    #[cfg(unix)]
    #[test]
    fn android_files_group_is_allowed_only_for_its_own_private_base() {
        use std::os::unix::fs::PermissionsExt;
        let sandbox = tempfile::tempdir().unwrap();
        let base = sandbox.path().join("files");
        create_directory(&base, false).unwrap();
        fs::set_permissions(&base, fs::Permissions::from_mode(0o771)).unwrap();
        assert!(check_directory(&base, Root::BundledPlugins).is_err());
        let managed = explicit_plugins(&base, "viewer", true);
        let owner = fs::metadata(&base).unwrap();
        if cfg!(target_os = "android")
            && owner.uid() == owner.gid()
            && owner.gid() == rustix::process::getegid().as_raw()
        {
            let managed = managed.unwrap().unwrap();
            for dir in [&managed, managed.parent().unwrap()] {
                assert_eq!(fs::metadata(dir).unwrap().mode() & 0o777, 0o700);
            }
        } else {
            assert!(managed.is_err());
            assert!(!base.join("viewer").exists());
        }
        assert_eq!(fs::metadata(&base).unwrap().mode() & 0o777, 0o771);
    }

    #[test]
    fn custom_bases_keep_native_code_separate_without_creating_state_on_reads() {
        let sandbox = tempfile::tempdir().unwrap();
        let base = sandbox.path().join("private");
        let bundle = sandbox.path().join("bundled");
        for dir in [&base, &bundle] {
            create_directory(dir, false).unwrap();
        }
        let mut paths = Paths {
            private_data: Some(base.clone()),
            bundled_plugins: Some(bundle),
        };
        let id = "org.example.viewer";
        prepare_paths(&mut paths, id).unwrap();
        assert_eq!(private_profile(&base, id).unwrap(), base.join(id));
        assert!(explicit_plugins(&base, id, false).unwrap().is_none());
        assert!(!base.join(id).exists());
        let managed = explicit_plugins(&base, id, true).unwrap().unwrap();
        assert_eq!(managed, base.join(id).join("plugins"));
        #[cfg(unix)]
        for dir in [&managed, managed.parent().unwrap()] {
            assert_eq!(fs::metadata(dir).unwrap().mode() & 0o777, 0o700);
        }
        paths.bundled_plugins = Some(managed);
        assert!(prepare_paths(&mut paths, id).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn custom_storage_rejects_links_and_unsafe_permissions_without_changing_them() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let sandbox = tempfile::tempdir().unwrap();
        let base = sandbox.path().join("base");
        let link = sandbox.path().join("link");
        create_directory(&base, false).unwrap();
        symlink(&base, &link).unwrap();
        let mut paths = Paths {
            private_data: Some(base.clone()),
            bundled_plugins: Some(link.join("")),
        };
        assert!(prepare_paths(&mut paths, "test").is_err());
        paths.bundled_plugins = None;
        paths.private_data = Some(link);
        assert!(prepare_paths(&mut paths, "test").is_err());
        let profile = base.join("test");
        symlink(sandbox.path(), &profile).unwrap();
        assert!(private_profile(&base, "test").is_err());
        fs::remove_file(&profile).unwrap();
        create_directory(&profile, false).unwrap();
        fs::set_permissions(&profile, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(private_profile(&base, "test").is_err());
        assert_eq!(fs::metadata(&profile).unwrap().mode() & 0o777, 0o755);
        fs::set_permissions(&base, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(check_directory(&base, Root::PrivateData).is_err());
        assert_eq!(fs::metadata(&base).unwrap().mode() & 0o777, 0o775);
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
            assert!(resolve(APP_ID, &exe, os, &get, false).unwrap().is_none());
            assert!(!base.exists());
            let created = resolve(APP_ID, &exe, os, &get, true).unwrap().unwrap();
            assert_eq!(created, base.join("example-client/plugins"));
            assert_eq!(
                Some(created),
                resolve(APP_ID, &exe, os, &get, false).unwrap()
            );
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
            profile_dir(APP_ID, Platform::Windows, &get).unwrap(),
            root.join("LOCALAPPDATA/example-client")
        );
        for os in [Platform::Xdg, Platform::Mac] {
            assert_eq!(
                profile_dir(APP_ID, os, &get).unwrap(),
                root.join("XDG_CONFIG_HOME/example-client")
            );
            let home_only = |key: &str| (key == "HOME").then(|| root.join("HOME"));
            assert_eq!(
                profile_dir(APP_ID, os, &home_only).unwrap(),
                root.join("HOME/.config/example-client")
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
        let profile = personal.join("example-client");
        create_directory(&profile, true).unwrap();
        for os in [Platform::Xdg, Platform::Windows, Platform::Mac] {
            assert_eq!(profile_dir(APP_ID, os, &get).unwrap(), profile);
        }
        let pair = profile.join("192.0.2.1_47989.pair");
        let pending = pair.with_extension("pending");
        fs::write(&pair, b"existing identity").unwrap();
        fs::write(&pending, b"pending approval").unwrap();
        let installed = resolve(APP_ID, &exe, Platform::Xdg, &get, true)
            .unwrap()
            .unwrap();
        fs::write(installed.join("fixture"), b"installed copy").unwrap();

        fs::write(pkg.join("portable.dat"), []).unwrap();
        // Neither personal data nor a home variable is required for portable plugin state.
        let portable = resolve(APP_ID, &exe, Platform::Xdg, &|_| None, true)
            .unwrap()
            .unwrap();
        assert_eq!(portable, pkg.canonicalize().unwrap().join("data/plugins"));
        let image = pkg
            .join("data/.generations")
            .join("a".repeat(64))
            .join("image");
        fs::create_dir_all(&image).unwrap();
        let backend = image.join("backend");
        fs::write(&backend, []).unwrap();
        assert_eq!(
            resolve(APP_ID, &backend, Platform::Xdg, &|_| None, true)
                .unwrap()
                .unwrap(),
            portable
        );
        assert!(portable_root(&image.join("subdir")).is_none());
        assert_eq!(
            portable_root(&pkg.join("data/.generations/0000000000000001/image")),
            Some(pkg.as_path())
        );
        fs::write(portable.join("fixture"), b"portable copy").unwrap();
        let moved = tmp.path().join("moved package");
        fs::rename(pkg, &moved).unwrap();
        let after = resolve(APP_ID, &moved.join("backend"), Platform::Xdg, &get, false)
            .unwrap()
            .unwrap();
        assert_eq!(fs::read(after.join("fixture")).unwrap(), b"portable copy");
        assert_eq!(
            fs::read(installed.join("fixture")).unwrap(),
            b"installed copy"
        );
        assert_eq!(fs::read(pair).unwrap(), b"existing identity");
        assert_eq!(fs::read(pending).unwrap(), b"pending approval");
        assert_eq!(fs::read_dir(moved.join("data")).unwrap().count(), 2);
    }

    #[test]
    fn invalid_marker_fails_closed_without_falling_back_to_personal_data() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = package(&tmp.path().join("package"));
        fs::create_dir(exe.with_file_name("portable.dat")).unwrap();
        let personal = tmp.path().join("personal");
        let get = |_: &str| Some(personal.clone());
        assert!(resolve(APP_ID, &exe, Platform::Xdg, &get, true).is_err());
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
        symlink(&outside, base.join("example-client")).unwrap();
        for create in [true, false] {
            assert!(resolve(APP_ID, &exe, Platform::Xdg, &get, create).is_err());
        }
        fs::remove_file(base.join("example-client")).unwrap();
        symlink(&outside, &marker).unwrap();
        assert!(resolve(APP_ID, &exe, Platform::Xdg, &get, true).is_err());
        fs::remove_file(&marker).unwrap();
        fs::write(marker, []).unwrap();
        for dir in [pkg.join("data"), pkg.join("data/plugins")] {
            symlink(&outside, &dir).unwrap();
            for create in [true, false] {
                assert!(resolve(APP_ID, &exe, Platform::Xdg, &get, create).is_err());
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
        assert!(
            resolve(APP_ID, &exe, Platform::Xdg, &get, false)
                .unwrap()
                .is_none()
        );
        assert!(resolve(APP_ID, &exe, Platform::Xdg, &get, true).is_err());
        assert!(!base.join("example-client").exists());
        create_directory(&base.join("example-client/plugins"), true).unwrap();
        assert!(resolve(APP_ID, &exe, Platform::Xdg, &get, false).is_err());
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
            assert!(resolve(APP_ID, &exe, Platform::Windows, &|_| None, create).is_err());
        }
        assert!(!pkg.join("unrelated/plugins").exists());
    }
}
