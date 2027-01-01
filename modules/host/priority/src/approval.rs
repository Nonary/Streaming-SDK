//! The OS operator grants one scheduling handoff to an exact service image.
//! There is deliberately no arbitrary command, shell, PID or capability field.
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    process::Command,
};

const APPROVAL: &str = "/etc/streaming-host/priority-v1.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    version: u32,
    operation: Operation,
    uid: u32,
    executable: String,
    sha256: String,
    arguments: Vec<String>,
    environment: BTreeMap<String, String>,
}
#[derive(Deserialize)]
enum Operation {
    #[serde(rename = "streaming_priority")]
    StreamingPriority,
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "no matching protected streaming priority approval",
    )
}

fn protected(path: &Path) -> io::Result<File> {
    if !path.is_absolute() || fs::canonicalize(path)?.as_os_str() != path.as_os_str() {
        return Err(denied());
    }
    for dir in path.parent().ok_or_else(denied)?.ancestors() {
        let m = fs::symlink_metadata(dir)?;
        if !m.is_dir() || m.uid() != 0 || m.mode() & 0o022 != 0 {
            return Err(denied());
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = file.metadata()?;
    if !m.is_file() || m.uid() != 0 || m.mode() & 0o6022 != 0 {
        return Err(denied());
    }
    Ok(file)
}

fn approved(bytes: &[u8], user: u32, program: &Path, args: &[OsString]) -> io::Result<Command> {
    if user == 0 || bytes.len() > 16384 {
        return Err(denied());
    }
    let grant: Approval = serde_json::from_slice(bytes).map_err(|_| denied())?;
    let Operation::StreamingPriority = grant.operation;
    if grant.version != 1
        || grant.uid != user
        || program.as_os_str() != std::ffi::OsStr::new(&grant.executable)
        || grant.arguments.first().map(String::as_str) != Some("serve")
        || !grant
            .arguments
            .iter()
            .map(OsString::from)
            .eq(args.iter().cloned())
        || !grant.environment.keys().all(|key| {
            matches!(
                key.as_str(),
                "HOME"
                    | "USER"
                    | "LOGNAME"
                    | "LANG"
                    | "XDG_RUNTIME_DIR"
                    | "DBUS_SESSION_BUS_ADDRESS"
                    | "VIBESHINE_USER_SERVICE"
                    | "STREAMING_DISPLAY_HANDOFF"
                    | "STREAMING_ADMIN_DNS"
                    | "STREAMING_ADMIN_KEY"
                    | "STREAMING_ADMIN_CERT"
            )
        })
    {
        return Err(denied());
    }
    let mut image = protected(program)?;
    let mut digest = Sha256::new();
    io::copy(&mut image, &mut digest)?;
    if format!("{:x}", digest.finalize()) != grant.sha256 {
        return Err(denied());
    }
    // Every directory and the file itself are non-writable to this user.
    // Preserve argv[0] and the installed path used by the frozen shell.
    let mut command = Command::new(program);
    command
        .args(&grant.arguments)
        .env_clear()
        .envs(grant.environment)
        .env("PATH", "/usr/bin:/bin")
        .current_dir("/");
    Ok(command)
}

pub(super) fn launch(program: &Path, args: &[OsString]) -> io::Result<Command> {
    // One-shot local recovery runs without scheduling privilege. Do not
    // accept an elevated launch with additional inherited service settings.
    if std::env::var_os("STREAMING_ADMIN_RECOVERY_SHA256").is_some() {
        return Err(denied());
    }
    let mut bytes = Vec::new();
    protected(Path::new(APPROVAL))?
        .take(16385)
        .read_to_end(&mut bytes)?;
    approved(&bytes, rustix::process::getuid().as_raw(), program, args)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_operator_approval_is_typed_and_ignores_caller_environment() {
        // Harmless OS-owned fixture. Exercise all bindings without privileges.
        let program = fs::canonicalize("/usr/bin/true").unwrap();
        let hash = format!("{:x}", Sha256::digest(fs::read(&program).unwrap()));
        let grant = serde_json::json!({"version":1,"operation":"streaming_priority","uid":501,
            "executable":program,"sha256":hash,"arguments":["serve"],"environment":{"LANG":"C"}});
        let args = [OsString::from("serve")];
        let matches =
            |v: &serde_json::Value| approved(&serde_json::to_vec(v).unwrap(), 501, &program, &args);
        let mut command = matches(&grant).unwrap();
        assert!(command.status().unwrap().success());
        assert_eq!(command.get_envs().count(), 2);
        for (key, value) in [
            ("uid", serde_json::json!(999)),
            ("version", serde_json::json!(2)),
            ("operation", serde_json::json!("unsupported")),
            ("sha256", serde_json::json!("changed")),
            ("arguments", serde_json::json!(["serve", "extra"])),
            ("command", serde_json::json!("invalid")),
            ("environment", serde_json::json!({"UNAPPROVED":"no"})),
        ] {
            let mut changed = grant.clone();
            changed[key] = value;
            assert!(matches(&changed).is_err());
        }
        assert!(protected(&std::env::current_exe().unwrap()).is_err());
        assert!(protected(Path::new("/dev/null")).is_err());
    }
}
