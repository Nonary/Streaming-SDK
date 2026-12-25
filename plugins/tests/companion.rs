//! A desktop launcher and an app using the library see each other's edits.
#![cfg(not(target_os = "android"))]
use std::process::Command;
use streaming_plugins::{Manager, Paths, Result, repository::OFFICIAL};

const TOOL: &str = env!("CARGO_BIN_EXE_streaming-plugin-manager");
const ID: &str = "org.example.companion";
const VERSION: &str = "1.0.0";
const FILTER: &str = "moonlight.shadow-lift";

#[test]
fn cli_reuses_library_and_requires_an_explicit_identity() -> Result<()> {
    let data = tempfile::tempdir()?;
    let package = tempfile::tempdir()?;
    let manager = Manager::new(
        ID,
        VERSION,
        Paths {
            private_data: Some(data.path().into()),
            bundled_plugins: Some(package.path().into()),
        },
    )?;
    let launch = |args: &[&str]| {
        Command::new(TOOL)
            .arg("--private-data")
            .arg(data.path())
            .arg("--bundled-plugins")
            .arg(package.path())
            .args(args)
            .output()
    };
    for args in [
        &["plugins", "manage", "state"][..],
        &["--app-id", ID, "plugins", "list"],
        &["--app-version", VERSION, "plugins", "list"],
        &[
            "--app-id",
            ID,
            "--app-version",
            VERSION,
            "--app-id",
            "other",
            "plugins",
            "list",
        ],
        &[
            "--app-id",
            ID,
            "--app-version",
            VERSION,
            "stream",
            "host",
            "game",
        ],
    ] {
        assert!(!launch(args)?.status.success());
    }
    let run = |tail: &[&str]| -> Result<serde_json::Value> {
        let mut args = vec![
            "--app-id",
            ID,
            "--app-version",
            VERSION,
            "plugins",
            "manage",
        ];
        args.extend_from_slice(tail);
        let result = launch(&args)?;
        assert!(result.status.success(), "{:?}", result.stderr);
        let output = std::str::from_utf8(&result.stdout)?;
        let mut lines = output
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let last = lines.pop().expect("terminal reply");
        assert!(
            lines
                .iter()
                .all(|e| e["phase"].is_string() && e.get("ok").is_none())
        );
        Ok(last)
    };
    assert_eq!(run(&["state"])?["state"], manager.state()?);
    assert_eq!(run(&["install", OFFICIAL, FILTER])?["ok"], true);
    let enabled = manager.set_enabled(FILTER, true)?;
    assert_eq!(run(&["state"])?["state"], enabled);
    assert_eq!(run(&["install", OFFICIAL, FILTER])?["ok"], false);
    manager.set_enabled(FILTER, false)?;
    manager.uninstall(FILTER)?;
    assert!(
        run(&["state"])?["state"]["installed"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    Ok(())
}
