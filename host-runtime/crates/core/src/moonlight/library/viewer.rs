//! A console application, never a game that can launch inside its own viewer.
//! Only the host supplies the executable, bound listener port and public identity.
use super::{App, Value, desktop};
use crate::{Pairing, catalog_store::moonlight_app_id};
use std::path::Path;

#[derive(Clone)]
pub(in crate::moonlight) struct Viewer {
    pub(in crate::moonlight) route: String,
    pub(in crate::moonlight) provider: streaming_host_sdk::session::LocalViewer,
}

fn launcher(path: &str) -> Option<String> {
    if path.chars().any(char::is_control) || !Path::new(path).is_absolute() {
        return None;
    }
    #[cfg(windows)]
    {
        // Reject UNC and device paths before probing the filesystem. cmd.exe
        // can expand variables even inside double quotes.
        use std::path::{Component, Prefix};
        if !matches!(Path::new(path).components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
            || path.contains(['"', '%', '!'])
            || !path.to_ascii_lowercase().ends_with(".exe")
        {
            return None;
        }
    }
    let metadata = Path::new(path).metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return None;
        }
        Some(format!("exec '{}'", path.replace('\'', "'\\''")))
    }
    #[cfg(target_os = "macos")]
    return None;
    #[cfg(windows)]
    {
        Some(format!(r#""{path}""#))
    }
}

impl Viewer {
    pub(super) fn id(&self) -> u32 {
        moonlight_app_id(self.provider.uuid)
    }
    pub(super) fn append(&self, pairing: &Pairing, records: &[Value], apps: &mut Vec<App>) {
        let Some(path) = (self.provider.executable)() else {
            return;
        };
        let warn = |reason: &str| {
            let _ = streaming_host_module_state::diagnostic_logger("moonlight-library")
                .log_warning(
                    "Hosted viewer unavailable",
                    reason,
                    "The viewer is omitted from the library",
                );
        };
        let id = self.id();
        let buttons = &pairing.protocol.buttons;
        if buttons.by_id(id).is_some()
            || buttons.reserved_uuid(self.provider.uuid)
            || records.iter().any(|r| {
                r["uuid"].as_str().is_some_and(|uuid| {
                    uuid.eq_ignore_ascii_case(self.provider.uuid) || moonlight_app_id(uuid) == id
                })
            })
        {
            return warn("The launcher identity conflicts with an existing Library entry");
        }

        let Some(command) = launcher(&path) else {
            return warn("Select an installed launcher by its absolute executable path");
        };
        apps.push(App {
            id,
            uuid: self.provider.uuid.into(),
            order: records.len(),
            name: self.provider.name.into(),
            hosted_viewer: true,
            command: format!("{command} {}", self.provider.switch),
            auto_detach: false,
            ..desktop()
        });
    }
}
impl App {
    pub(in crate::moonlight) fn bind_viewer(&mut self, port: u16, host: &str) {
        if self.hosted_viewer {
            // Host IDs are validated at identity load. The Qt bridge compares
            // its authenticated library identity as hex-encoded UTF-8.
            let identity = data_encoding::HEXLOWER.encode(host.as_bytes());
            self.command
                .push_str(&format!(" {port} {identity} {}", self.id));
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::moonlight::{application, library};
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::{Arc, atomic::AtomicBool};
    use std::time::{Duration, Instant};
    use streaming_host_sdk::application::{ApplicationExit, LaunchRequest};
    use streaming_host_sdk::logging::Logger;

    #[test]
    fn owned_tsuki_launcher_receives_only_the_bound_host_and_exits_normally() {
        use std::io::Write;
        let (db, _) = crate::tests::moonlight_pairing_fixture();
        let file = db.0.with_extension("Viewer user's $launcher");
        let mut script = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o700)
            .open(&file)
            .unwrap();
        writeln!(script, "#!/bin/sh\ntest -n \"$STREAMING_LOCAL_VIDEO_V1\" || exit 1\nprintf '%s\\n' \"$@\" > \"$0.args\"").unwrap();
        drop(script);
        let id = moonlight_app_id("test-viewer");
        let mut app = App {
            id,
            hosted_viewer: true,
            command: format!(
                "{} --amaterasu-service",
                launcher(file.to_str().unwrap()).unwrap()
            ),
            auto_detach: false,
            ..desktop()
        };
        app.bind_viewer(48089, "example");
        app.local_video = Some(crate::moonlight::local::Source::new(640, 480).unwrap());
        let logger = Logger::stderr("host.viewer.launch");
        let mut running = application::launch(
            library::Provider::new(app.clone(), vec![], logger.clone(), None),
            LaunchRequest::new(id, Arc::new(AtomicBool::new(false))),
            logger,
            library::resource(&app),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        let exit = loop {
            if let Some(exit) = running.poll_exit() {
                break exit;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(exit, ApplicationExit::Success);
        let args = file.with_added_extension("args");
        assert_eq!(
            std::fs::read_to_string(&args).unwrap(),
            format!("--amaterasu-service\n48089\n6578616d706c65\n{}\n", id)
        );
        std::fs::remove_file(args).unwrap();
        std::fs::remove_file(file).unwrap();
    }
}
