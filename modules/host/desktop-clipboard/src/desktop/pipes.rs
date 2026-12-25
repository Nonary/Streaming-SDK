//! Narrow desktop capability. Clipboard contents only travel over pipes.
//! No shell interpolation, process arguments, logs or filesystem staging.
use crate::{Clipboard, TEXT_LIMIT, TextAction};
use std::{
    io::{self, Read, Write},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use vibeshine_sdk::stream::ProviderResult;

use super::Desktop;

impl Clipboard for Desktop {
    fn available(&self) -> bool {
        helper(false).is_some() && helper(true).is_some()
    }

    fn transfer(&self, action: TextAction<'_>) -> ProviderResult<String> {
        exchange(action, helper)
    }
}

fn exchange(
    action: TextAction<'_>,
    select: impl FnOnce(bool) -> Option<Command>,
) -> ProviderResult<String> {
    let body = match action {
        TextAction::Read => None,
        TextAction::Write(s) if s.len() <= TEXT_LIMIT && !s.contains('\0') => {
            Some(s.as_bytes().to_vec())
        }
        TextAction::Write(_) => return Err("Invalid clipboard data".into()),
    };
    let command = select(body.is_some()).ok_or("Desktop clipboard service unavailable")?;
    run(command, body)
}

fn run(mut command: Command, body: Option<Vec<u8>>) -> ProviderResult<String> {
    let mut child = command
        .stdin(Stdio::piped())
        // wl-copy and xclip can keep a background owner after acknowledging
        // a write. Waiting for that owner's stdout would hang a valid write.
        .stdout(if body.is_some() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("No clipboard input")?;
    let stdout = child.stdout.take();
    let (send, recv) = std::sync::mpsc::sync_channel(1);
    let pump = thread::Builder::new()
        .name("clipboard-pipe".into())
        .spawn(move || {
            let exchange = || -> io::Result<String> {
                if let Some(input) = body {
                    stdin.write_all(&input)?;
                }
                drop(stdin);
                let mut output = String::new();
                if let Some(stdout) = stdout {
                    stdout
                        .take(TEXT_LIMIT as u64 + 1)
                        .read_to_string(&mut output)?;
                }
                Ok(output)
            };
            let _ = send.send(exchange());
        });
    let deadline = Instant::now() + Duration::from_secs(2);
    while pump.is_ok() && Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                let text =
                    recv.recv_timeout(deadline.saturating_duration_since(Instant::now()))??;
                if text.len() > TEXT_LIMIT || text.contains('\0') {
                    return Err("Invalid clipboard data".into());
                }
                return Ok(text);
            }
            Ok(Some(_)) => return Err("Clipboard operation failed".into()),
            Err(_) => break,
            Ok(None) => thread::sleep(Duration::from_millis(5)),
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Err("Clipboard helper unavailable or timed out".into())
}

#[cfg(any(target_os = "macos", test))]
fn pasteboard_command(write: bool) -> Command {
    let mut command = Command::new(if write {
        "/usr/bin/pbcopy"
    } else {
        "/usr/bin/pbpaste"
    });
    // The pasteboard tools choose an encoding from the locale. A service
    // launched outside Terminal may have no user locale at all.
    command
        .env("LC_ALL", "en_US.UTF-8")
        .env("LANG", "en_US.UTF-8");
    if !write {
        command.args(["-Prefer", "txt"]);
    }
    command
}

#[cfg(target_os = "macos")]
fn helper(write: bool) -> Option<Command> {
    let command = pasteboard_command(write);
    std::path::Path::new(command.get_program())
        .is_file()
        .then_some(command)
}

#[cfg(target_os = "linux")]
fn helper(write: bool) -> Option<Command> {
    use std::path::Path;
    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && Path::new("/usr/bin/wl-copy").is_file()
        && Path::new("/usr/bin/wl-paste").is_file()
    {
        let mut cmd = Command::new(if write {
            "/usr/bin/wl-copy"
        } else {
            "/usr/bin/wl-paste"
        });
        if !write {
            cmd.arg("--no-newline");
        }
        return Some(cmd);
    }
    if std::env::var_os("DISPLAY").is_some() && Path::new("/usr/bin/xclip").is_file() {
        let mut cmd = Command::new("/usr/bin/xclip");
        cmd.args([
            "-selection",
            "clipboard",
            if write { "-in" } else { "-out" },
        ]);
        return Some(cmd);
    }
    // Plasma also exposes a clipboard on the interactive user's session bus.
    if std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|s| s.split(':').any(|s| s == "KDE"))
        && std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
        && Path::new("/usr/bin/python3").is_file()
    {
        let mut cmd = Command::new("/usr/bin/python3");
        cmd.args([
            "-I",
            "-c",
            r#"import sys
from gi.repository import Gio, GLib
bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
write = sys.argv[1] == "write"
result = bus.call_sync("org.kde.klipper", "/klipper", "org.kde.klipper.klipper",
    "setClipboardContents" if write else "getClipboardContents",
    GLib.Variant("(s)", (sys.stdin.buffer.read().decode("utf-8"),)) if write else None,
    None, Gio.DBusCallFlags.NO_AUTO_START, 1500, None)
if not write:
    sys.stdout.buffer.write(result.unpack()[0].encode("utf-8"))
"#,
            if write { "write" } else { "read" },
        ]);
        return Some(cmd);
    }
    None
}

#[cfg(test)]
mod tests;
