//! Snapshot a session generation per display transaction, never per mutation.
use super::Failure;
use std::{
    env, fs,
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Debug, Default)]
pub(super) enum Desktop {
    #[default]
    Inherited,
    Pending,
    Published(PathBuf),
}
impl Desktop {
    pub(super) fn current() -> Self {
        if env::var_os("VIBESHINE_DISPLAY_HANDOFF").is_none() {
            return Self::Inherited;
        }
        env::var_os("XDG_RUNTIME_DIR").map_or(Self::Pending, |dir| {
            Self::read(&PathBuf::from(dir).join("vibeshine2-display"))
        })
    }
    fn read(dir: &Path) -> Self {
        let Ok(name) = fs::read_link(dir.join("current")) else {
            return Self::Pending;
        };
        if !name
            .to_str()
            .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Self::Pending;
        }
        Self::Published(dir.join(name))
    }
    pub(super) fn retired(&self) -> bool {
        matches!(self, Self::Published(path) if fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound))
    }
    pub(super) fn command(&self, program: &str) -> Result<Command, Failure> {
        let mut cmd = Command::new(program);
        match self {
            Self::Inherited => (),
            Self::Published(path)
                if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) =>
            {
                cmd.env_remove("WAYLAND_SOCKET")
                    .env_remove("DISPLAY")
                    .env("WAYLAND_DISPLAY", path)
                    .env("QT_QPA_PLATFORM", "wayland")
                    .env("XDG_SESSION_TYPE", "wayland");
            }
            _ => return Err(Failure::DesktopUnavailable),
        }
        Ok(cmd)
    }
}

impl super::Session {
    /// Use the desktop pinned at preparation, even when Core runs before login
    /// and inherits no display variables from the selected user session.
    pub fn is_wayland(&self) -> bool {
        self.desktop.is_wayland()
    }
}

impl Desktop {
    fn is_wayland(&self) -> bool {
        match self {
            Desktop::Published(path) => {
                fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket())
            }
            Desktop::Pending => false,
            Desktop::Inherited => {
                env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
                    || env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland")
                    || env::var("VIBESHINE_SESSION_TYPE").as_deref() == Ok("wayland")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::{fs::symlink, net::UnixListener};

    #[test]
    fn prelogin_and_two_handoffs_do_not_retarget_an_old_operation() {
        let dir = env::temp_dir().join(format!("vshandoff-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        assert!(!Desktop::read(&dir).is_wayland());
        assert!(Desktop::read(&dir).command("true").is_err());
        let first = "1".repeat(32);
        let second = "2".repeat(32);
        let _one = UnixListener::bind(dir.join(&first)).unwrap();
        symlink(&first, dir.join("current")).unwrap();
        let old = Desktop::read(&dir);
        assert!(old.is_wayland());
        assert!(old.command("true").is_ok());
        fs::remove_file(dir.join("current")).unwrap();
        fs::remove_file(dir.join(first)).unwrap();
        let _two = UnixListener::bind(dir.join(&second)).unwrap();
        symlink(&second, dir.join("current")).unwrap();
        assert!(old.retired());
        assert!(!old.is_wayland());
        assert!(Desktop::read(&dir).is_wayland());
        assert!(old.command("true").is_err());
        let command = Desktop::read(&dir).command("true").unwrap();
        assert!(command.get_envs().any(
            |(k, v)| k == "WAYLAND_DISPLAY" && v == Some(dir.join(second.clone()).as_os_str())
        ));
        fs::remove_dir_all(dir).unwrap();
    }
}
