//! Exercise the public API and its CLI adapter with the same isolated local pin.
//! A fresh process keeps the pin out of other tests and lets us inspect stdout.
#![cfg(not(target_os = "android"))]

use openssl::{pkey::PKey, sha::sha256, sign::Signer};
use serde_json::json;
use std::{env, fs, path::Path, process::Command};
use streaming_plugins::{Descriptor, Manager, Paths, Result, core, packaged};
use streaming_updates::TARGET;

const ID: &str = "client.vrr";
const FIXTURE: &str = "STREAMING_MODULE_TEST_ROOT";

fn fixture(root: &Path) -> Result<()> {
    let package = root.join("package");
    let repo = root.join("repository");
    fs::create_dir(&package)?;
    fs::create_dir(&repo)?;
    let binding = json!({
        "id":"core.vrr", "name":"Pacing", "version":"1.0.0", "contract":"video-pacing/1"
    });
    fs::write(package.join("video-pacing.json"), binding.to_string())?;
    fs::write(
        package.join(format!("core.vrr.{}", env::consts::DLL_EXTENSION)),
        [],
    )?;
    // Only metadata and a platform header are needed. Never load a library.
    let bytes: &[u8] = match env::consts::OS {
        "windows" => b"MZ",
        "macos" => b"\xcf\xfa\xed\xfe",
        _ => b"\x7fELF",
    };
    let digest = hex::encode(sha256(bytes));
    let manifest = json!({
        "id":ID, "contract":"video-pacing/1", "target":TARGET, "version":"2.0.0",
        "sha256":digest, "size":bytes.len()
    })
    .to_string();
    let key = PKey::generate_ed25519()?;
    let signature = Signer::new_without_digest(&key)?.sign_oneshot_to_vec(manifest.as_bytes())?;
    let offer = json!({"manifest":manifest, "signature":hex::encode(signature)});
    let pins = json!({(ID): {"repository":repo, "key":hex::encode(key.raw_public_key()?)}});
    fs::write(repo.join(digest), bytes)?;
    fs::write(repo.join("latest.json"), offer.to_string())?;
    fs::write(root.join("modules.json"), pins.to_string())?;
    Ok(())
}

fn exercise(root: &Path) -> Result<()> {
    let manager = Manager::new(
        "example.viewer",
        "1.0.0",
        Paths {
            private_data: Some(root.into()),
            bundled_plugins: Some(root.join("package")),
        },
    )?;
    println!("API begin");
    let rows = manager.module("list", "")?;
    assert_eq!(rows["modules"].as_array().unwrap().len(), 1);
    assert_eq!(rows["modules"][0]["id"], ID);
    let action = |cmd, version, status| -> Result<()> {
        assert_eq!(
            manager.module(cmd, ID)?,
            json!({"id":ID,"version":version,"status":status})
        );
        Ok(())
    };
    let active = || {
        core(&manager)
            .find(|d| d.id == "core.vrr")
            .unwrap()
            .version
            .unwrap()
    };
    action("status", "1.0.0", "current")?;
    action("check", "2.0.0", "available")?;
    assert_eq!(active(), "1.0.0");
    action("update", "2.0.0", "selected")?;
    action("update", "2.0.0", "already_installed")?;
    assert_eq!(active(), "2.0.0");
    assert_eq!(manager.module("list", "")?, rows);
    println!("CLI begin");
    packaged::module_command(&manager, "list", "")?;
    packaged::module_command(&manager, "status", ID)?;
    packaged::module_command(&manager, "check", ID)?;
    println!("CLI end");
    action("rollback", "1.0.0", "selected")?;
    assert_eq!(active(), "1.0.0");
    assert!(manager.module("update", ID).is_err());
    let package = root.join("package");
    let launcher = "core.launcher-ui";
    fs::write(
        package.join("launcher-ui.json"),
        json!({"id":launcher,"contract":"launcher-ui/1","name":"Launcher","version":"1.0.0"})
            .to_string(),
    )?;
    fs::write(package.join("core.launcher-ui.rcc"), b"qres")?;
    assert_eq!(
        manager.module("launcher-path", launcher)?,
        json!({"id":launcher, "path":null})
    );
    packaged::module_command(&manager, "launcher-path", launcher)?;
    assert!(manager.module("status", launcher).is_err());

    // The player's linked modules are exposed only when the feature and builtins are present.
    let with_builtin = manager.with_builtins([Descriptor {
        id: "core.video-filter.builtin",
        name: "Filter",
        contract: "video-filter/1",
        version: Some("1.0.0"),
        packaged: false,
        fields: None,
    }]);
    let list = with_builtin.module("list", "")?;
    let includes = |id: &str| {
        list["modules"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == id)
    };
    assert!(includes("core.video-filter.builtin"));
    for id in ["client.input", "client.redirection"] {
        assert_eq!(includes(id), cfg!(feature = "player-modules"));
    }
    println!("API end");
    Ok(())
}

#[test]
fn signed_module_updates_share_cli_selection_without_stdout() -> Result<()> {
    if let Some(root) = env::var_os(FIXTURE) {
        return exercise(Path::new(&root));
    }
    let dir = tempfile::tempdir()?;
    fixture(dir.path())?;
    let output = Command::new(env::current_exe()?)
        .args([
            "--exact",
            "signed_module_updates_share_cli_selection_without_stdout",
            "--nocapture",
        ])
        .env(FIXTURE, dir.path())
        .env("STREAMING_MODULES", dir.path().join("modules.json"))
        .env_remove("STREAMING_MODULAR_CLIENT")
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout)?.replace("\r\n", "\n");
    let expected = format!(
        "API begin\nCLI begin\n{ID}\tvideo-pacing/1\t{TARGET}\t1.0.0\n\
         {ID} 2.0.0\n{ID} 2.0.0 already installed\nCLI end\nAPI end\n"
    );
    assert!(stdout.contains(&expected), "{stdout}");
    Ok(())
}
