//! Steam's host launcher projection. User data never becomes shell syntax.

/// Construct a stable launch command for this host's supported application
/// launcher. The only substituted value is a canonical, nonzero decimal app ID.
/// The Linux shell checks launchers at launch time so an installation change
/// does not make previously synchronized applications stale.
pub fn launch_command(id: &str) -> Option<String> {
    let app_id = id
        .parse::<u32>()
        .ok()
        .filter(|n| *n != 0 && n.to_string() == id)?;
    #[cfg(target_os = "linux")]
    {
        Some(format!(
            concat!(
                "if command -v steam >/dev/null 2>&1; then exec steam -applaunch {0}; ",
                "elif command -v flatpak >/dev/null 2>&1 && flatpak info com.valvesoftware.Steam >/dev/null 2>&1; then exec flatpak run com.valvesoftware.Steam -applaunch {0}; ",
                "elif command -v snap >/dev/null 2>&1 && snap list steam >/dev/null 2>&1; then exec snap run steam -applaunch {0}; ",
                "elif command -v xdg-open >/dev/null 2>&1; then exec xdg-open steam://rungameid/{0}; ",
                "else exit 127; fi"
            ),
            app_id
        ))
    }
    #[cfg(target_os = "windows")]
    {
        Some(format!("steam.exe -applaunch {app_id}"))
    }
    #[cfg(target_os = "macos")]
    {
        Some(format!("/usr/bin/open steam://rungameid/{app_id}"))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = app_id;
        None
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        process::Command,
        time::{SystemTime, UNIX_EPOCH},
    };
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "steam-launch-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn fake(&self, name: &str, script: &str) {
            let path = self.0.join(name);
            fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fn run(&self, id: &str) -> String {
            let output = self.0.join("args");
            let result = Command::new("/bin/sh")
                .arg("-c")
                .arg(launch_command(id).unwrap())
                .env("PATH", &self.0)
                .env("RECORD", &output)
                .status()
                .unwrap();
            assert!(result.success());
            fs::read_to_string(output).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn native_and_flatpak_launchers_receive_exact_arguments() {
        let native = Fixture::new();
        native.fake("steam", "printf '%s\\n' \"$@\" > \"$RECORD\"");
        native.fake("flatpak", "exit 99");
        assert_eq!(native.run("123"), "-applaunch\n123\n");
        let flatpak = Fixture::new();
        flatpak.fake(
            "flatpak",
            "if [ \"$1\" = info ]; then exit 0; fi\nprintf '%s\\n' \"$@\" > \"$RECORD\"",
        );
        assert_eq!(
            flatpak.run("42"),
            "run\ncom.valvesoftware.Steam\n-applaunch\n42\n"
        );
    }
    #[test]
    fn rejects_shell_text_and_noncanonical_ids() {
        for bad in [
            "0",
            "00",
            "01",
            "-1",
            "1; touch /tmp/bad",
            "4294967296",
            " 2",
            "",
        ] {
            assert!(launch_command(bad).is_none());
        }
    }
    #[test]
    fn snap_and_uri_fallbacks_receive_exact_arguments() {
        let snap = Fixture::new();
        snap.fake("flatpak", "exit 1");
        snap.fake(
            "snap",
            "if [ \"$1\" = list ]; then exit 0; fi\nprintf '%s\\n' \"$@\" > \"$RECORD\"",
        );
        assert_eq!(snap.run("9"), "run\nsteam\n-applaunch\n9\n");
        let uri = Fixture::new();
        uri.fake("xdg-open", "printf '%s\\n' \"$@\" > \"$RECORD\"");
        assert_eq!(uri.run("9"), "steam://rungameid/9\n");
    }
}
