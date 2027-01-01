//! Load the same C contract used by Windows without requiring a VHF driver.
use super::Provider;
use crate::VHF;
use std::{fs, path::Path, process::Command};
use streaming_updates::execute;

fn check() {
    execute(&VHF, "update").unwrap();
    let provider = Provider::selected().unwrap();
    assert!(provider.is_updated());
    let first = provider.candidate(0).unwrap().unwrap();
    let second = provider.candidate(1).unwrap().unwrap();
    assert!(provider.candidate(2).unwrap().is_none());
    drop(provider);
    let request = [1; 12];
    let mut reply = [0; 48];
    // The implementation's count is independently bounded. Reject an
    // overlong reply and continue to service both existing sessions.
    assert_eq!(first.exchange(0x800, &request, &mut reply), Err(13));
    assert_eq!(first.exchange(0x804, &request, &mut reply), Err(259));
    first.exchange(0x803, &request, &mut []).unwrap();
    assert_eq!(second.exchange(0x804, &request, &mut reply), Err(259));
    second.exchange(0x803, &[2; 12], &mut []).unwrap();
    // A signed shared object with missing exports passes header validation.
    // Loading it must restore the prior provider without closing either device.
    assert!(
        Command::new("cc")
            .args(["-shared", "-fPIC", "broken.c", "-o", "broken.so"])
            .status()
            .unwrap()
            .success()
    );
    // Two installs occur before the next device is opened.
    for version in ["1.2.4", "1.2.5"] {
        assert!(
            Command::new("python3")
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../publish.py"))
                .args([
                    "feed",
                    "key",
                    "broken.so",
                    VHF.id,
                    VHF.contract,
                    VHF.target,
                    version
                ])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(execute(&VHF, "update").unwrap().version, version);
    }
    assert!(Provider::selected().unwrap().is_updated());
    assert_eq!(execute(&VHF, "status").unwrap().version, "1.2.3");
    assert!(execute(&VHF, "update").is_err());
    execute(&VHF, "rollback").unwrap();
    assert!(Provider::selected().is_err());
    assert_eq!(first.exchange(0x804, &request, &mut reply), Ok(1));
    assert_eq!(reply[0], 1);
    drop(first);
    assert_eq!(second.exchange(0x804, &request, &mut reply), Ok(1));
    assert_eq!(reply[0], 2);
    drop(second);
}

#[test]
fn signed_ports_outlive_rollback_and_keep_feedback_separate() {
    if std::env::var_os("SDK_VHF_TEST_CHILD").is_some() {
        check();
        return;
    }
    let temp = std::env::temp_dir().join(format!("streaming-vhf-{}", std::process::id()));
    fs::create_dir(&temp).unwrap();
    let run = |exe: &str, args: &[&str]| {
        let out = Command::new(exe)
            .current_dir(&temp)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    fs::write(
        temp.join("driver.c"),
        r#"
#include <stdint.h>
#include <stdio.h>
static uint8_t feedback[3];
int32_t streaming_vhf_open_v1(uint32_t index, uintptr_t *result) {
    *result = index < 2 ? index + 1 : 0;
    return 0;
}
int32_t streaming_vhf_exchange_v1(uintptr_t handle, uint32_t function,
        const uint8_t *request, uint32_t n, uint8_t *reply, uint32_t capacity,
        uint32_t *written) {
    *written = 0;
    if (function == 0x800) { *written = capacity + 1; return 0; }
    if (function == 0x803 && n) { feedback[handle] = request[0]; return 0; }
    if (function == 0x804 && capacity) {
        if (!feedback[handle]) return 259;
        reply[0] = feedback[handle];
        *written = 1;
        return 0;
    }
    return 87;
}
void streaming_vhf_close_v1(uintptr_t handle) {
    FILE *f = fopen("closed", "a");
    if (f) { fprintf(f, "%zu", (size_t)handle); fclose(f); }
}
"#,
    )
    .unwrap();
    fs::write(temp.join("broken.c"), "int unrelated(void) { return 0; }").unwrap();
    run("cc", &["-shared", "-fPIC", "driver.c", "-o", "driver.so"]);
    run(
        "openssl",
        &["genpkey", "-algorithm", "Ed25519", "-out", "key"],
    );
    let public = run(
        "openssl",
        &["pkey", "-in", "key", "-pubout", "-outform", "DER"],
    );
    let key: String = public[public.len() - 32..]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    run(
        "python3",
        &[
            root.join("../publish.py").to_str().unwrap(),
            "feed",
            "key",
            "driver.so",
            VHF.id,
            VHF.contract,
            VHF.target,
            "1.2.3",
        ],
    );
    let config = temp.join("sources.json");
    fs::write(
        &config,
        format!(
            r#"{{"host.input.controller":{{"repository":{:?},"key":"{}"}}}}"#,
            temp.join("feed"),
            key
        ),
    )
    .unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .current_dir(&temp)
        .env("STREAMING_MODULES", config)
        .env("SDK_VHF_TEST_CHILD", "1")
        .arg("signed_ports_outlive_rollback_and_keep_feedback_separate")
        .output()
        .unwrap();
    let closed = fs::read_to_string(temp.join("closed"));
    fs::remove_dir_all(&temp).unwrap();
    assert!(
        child.status.success(),
        "{} {}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert_eq!(closed.unwrap(), "12");
}
