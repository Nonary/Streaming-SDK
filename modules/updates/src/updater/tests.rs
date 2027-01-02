use super::*;
use ed25519_dalek::{Signer, SigningKey};

const ITEM: Module = Module {
    id: "demo",
    contract: "test/1",
    target: "any",
    bundled: "1.0.0",
    limit: 8,
    validate: |data| {
        if data == b"ok" {
            Ok(())
        } else {
            Err("bad data".into())
        }
    },
};

#[test]
fn unconfigured_inventory_is_inert_and_commands_are_scoped() {
    let run = |action, arg| run_at("host", &[&ITEM], action, arg, None, 1);
    for action in ["status", "tick"] {
        let report = run(action, None).unwrap();
        assert_eq!(report["mode"], "off");
        assert_eq!(report["modules"][0]["configured"], false);
        assert_eq!(report["modules"][0]["selected"], "1.0.0");
    }
    for (action, arg) in [
        ("update", Some("demo")),
        ("check", Some("")),
        ("rollback", None),
        ("status", Some("x")),
        ("tick", Some("install")),
        ("policy", Some("install")),
        ("policy", Some("on")),
        ("anything", None),
    ] {
        assert!(run(action, arg).is_err());
    }
    assert!(run_at("host", &[&ITEM, &ITEM], "status", None, None, 0).is_err());
}

#[test]
fn due_time_and_operator_changes_are_durable_and_scoped() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let config = tmp.path().join("modules.json");
    let key = SigningKey::from_bytes(&[8; 32]);
    let pins = |repo: &Path| {
        fs::write(
            &config,
            json!({
                "demo": {"repository":repo,"key":hex::encode(key.verifying_key().to_bytes())}
            })
            .to_string(),
        )
    };
    pins(tmp.path())?;
    let run = |action, arg, now| run_at("client", &[&ITEM], action, arg, Some(&config), now);
    let offer = |version, data: &[u8]| -> Result<()> {
        let hash = hex::encode(Sha256::digest(data));
        let manifest = json!({"id":ITEM.id, "target":ITEM.target, "contract":ITEM.contract,
                              "version":version, "sha256":hash, "size":data.len()})
        .to_string();
        fs::write(tmp.path().join(hash), data)?;
        fs::write(tmp.path().join("latest.json"), json!({
            "manifest":manifest, "signature":hex::encode(key.sign(manifest.as_bytes()).to_bytes())
        }).to_string())?;
        Ok(())
    };
    offer("1.0.0", b"no")?;
    let current = run("update", None, 100)?;
    assert!(current["modules"][0]["error"].is_null());
    assert_eq!(current["modules"][0]["changed"], false);
    assert_eq!(run("policy", Some("check"), 101)?["next_check"], 101);
    offer("1.0.1", b"ok")?;
    let mut tick = run("tick", None, 101)?;
    assert_eq!(
        tick.as_object_mut().unwrap().remove("scheduled_action"),
        Some(json!("check"))
    );
    assert_eq!(tick["modules"][0]["available"], "1.0.1");
    assert_eq!(tick["next_check"], 101 + INTERVAL);
    assert_eq!(
        run_at("host", &[&ITEM], "tick", None, Some(&config), 102)?["mode"],
        "off"
    );
    assert_eq!(
        run("policy", Some("check"), 103)?["next_check"],
        101 + INTERVAL
    );
    let lock = File::open(tmp.path().join("modules.installed/updater-client/lock"))?;
    lock.try_lock()?;
    assert!(run("tick", None, 101 + INTERVAL).is_err());
    assert_eq!(run("tick", None, 100 + INTERVAL)?, tick);
    drop(lock);
    offer("1.0.2", b"ok")?;
    assert_eq!(
        run("tick", None, 101 + INTERVAL)?["modules"][0]["available"],
        "1.0.2"
    );
    pins(&tmp.path().join("private-source"))?;
    assert!(run("status", None, 102 + INTERVAL)?["modules"][0]["available"].is_null());
    let failed = run("check", None, 103 + INTERVAL)?;
    assert!(failed["modules"][0]["error"].is_string());
    assert!(!failed.to_string().contains("private-source"));
    pins(tmp.path())?;
    run("policy", Some("install"), 104 + INTERVAL)?;
    let installed = run("tick", None, 104 + INTERVAL)?;
    assert_eq!(installed["scheduled_action"], "update");
    assert_eq!(installed["modules"][0]["changed"], true);
    assert_eq!(installed["modules"][0]["selected"], "1.0.2");
    let blob = tmp
        .path()
        .join("modules.installed/demo/any")
        .join(format!("{}.json", hex::encode(Sha256::digest(b"ok"))));
    fs::write(blob, b"no")?;
    let damaged = run("status", None, 105 + INTERVAL)?;
    assert_eq!(damaged["modules"][0]["can_rollback"], true);
    assert!(damaged["modules"][0]["error"].is_string());
    let restored = run("rollback", Some("demo"), 106 + INTERVAL)?;
    assert_eq!(restored["modules"][0]["selected"], "1.0.0");
    assert_eq!(restored["modules"][0]["changed"], true);
    Ok(())
}

#[test]
fn retired_feeds_keep_policy_and_discard_old_offers() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("schedule.json");
    for (old, new) in [("canary", "pre-release"), ("nightly", "pre-release")] {
        let state = json!({"channel":old, "mode":"check", "last_check":1, "next_check":2,
            "results":{"old":{"available":"2.0.0","error":null}}});
        fs::write(&file, state.to_string()).unwrap();
        let schedule = Schedule::read(&file, Mode::Install).unwrap();
        assert_eq!(schedule.channel.as_deref(), Some(new));
        assert!(schedule.mode == Mode::Check && schedule.due(0, INTERVAL));
        assert!(schedule.results.is_empty() && schedule.last_check.is_none());
    }
}

#[test]
fn protocol_update_waits_for_exact_permission_review() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let config = tmp.path().join("modules.json");
    let key = SigningKey::from_bytes(&[8; 32]);
    // Use the runtime protocol validator, not a stub: every sample below
    // must parse as a real client-protocol declaration, and the selected
    // bytes are re-parsed at the end to prove the approved plan is live.
    use streaming_client_plugins::client_protocol::Protocol;
    let module = Module {
        contract: "client-protocol/1",
        limit: 16384,
        validate: |data| Protocol::from_declaration(data, &[]).map(|_| ()),
        ..ITEM
    };
    fs::write(
        &config,
        json!({"demo":{"repository":tmp.path(),"key":hex::encode(key.verifying_key().to_bytes())}})
            .to_string(),
    )?;
    let run = |action, arg, now| run_at("client", &[&module], action, arg, Some(&config), now);
    let offer = |version: &str, data: Value| -> Result<()> {
        let data = serde_json::to_vec(&data)?;
        let hash = hex::encode(Sha256::digest(&data));
        let manifest=json!({"id":"demo","target":"any","contract":module.contract,"version":version,"sha256":hash,"size":data.len()}).to_string();
        fs::write(tmp.path().join(hash), data)?;
        fs::write(tmp.path().join("latest.json"),json!({"manifest":manifest,"signature":hex::encode(key.sign(manifest.as_bytes()).to_bytes())}).to_string())?;
        Ok(())
    };
    run("policy", Some("install"), 1)?;
    // A first install with a viewer grant is held until approved: the
    // grant is a permission, not just a declaration.
    offer(
        "2.0.0",
        json!({"extensions":{"transport":{"viewer":["video.frame.read"],"poll_ms":50}}}),
    )?;
    let held = run("tick", None, 1)?;
    assert_eq!(held["modules"][0]["selected"], "1.0.0");
    let token = held["modules"][0]["approval"].as_str().unwrap();
    assert_eq!(
        run("approve", Some(token), 2)?["modules"][0]["selected"],
        "2.0.0"
    );
    let route = |path: &str| json!({"extensions":{"routes":[{"operation":"stats","path":path,"method":"GET","scope":"paired","write":false,"max_reply":128}]}});
    offer("3.0.0", route("stats"))?;
    let held = run("tick", None, 1 + INTERVAL)?;
    assert_eq!(held["modules"][0]["selected"], "2.0.0");
    let token = held["modules"][0]["approval"].as_str().unwrap();
    assert_eq!(
        run("status", None, 2 + INTERVAL)?["modules"][0]["approval"],
        token
    );
    assert_eq!(
        run("check", None, 2 + INTERVAL)?["modules"][0]["approval"],
        token
    );
    offer("3.1.0", route("other"))?;
    let changed = run("approve", Some(token), 3 + INTERVAL)?;
    assert_eq!(changed["modules"][0]["selected"], "2.0.0");
    let approved = run(
        "approve",
        changed["modules"][0]["approval"].as_str(),
        4 + INTERVAL,
    )?;
    assert_eq!(approved["modules"][0]["selected"], "3.1.0");
    let mut smaller = route("other");
    smaller["extensions"]["routes"][0]["max_reply"] = json!(64);
    offer("4.0.0", smaller)?;
    assert_eq!(
        run("update", None, 5 + INTERVAL)?["modules"][0]["selected"],
        "4.0.0"
    );
    // Adding a playback capability holds the update until approved, even
    // when the route is unchanged.
    let with_grant = json!({
        "extensions": {
            "routes": [{"operation":"stats","path":"other","method":"GET","scope":"paired","write":false,"max_reply":64}],
            "transport": {"viewer": ["video.frame.read", "audio.samples"], "poll_ms": 50},
        }
    });
    offer("5.0.0", with_grant.clone())?;
    let held = run("update", None, 6 + INTERVAL)?;
    assert_eq!(held["modules"][0]["selected"], "4.0.0");
    let token = held["modules"][0]["approval"].as_str().unwrap();
    assert_eq!(
        run("approve", Some(token), 7 + INTERVAL)?["modules"][0]["selected"],
        "5.0.0"
    );
    // The same capabilities in a new version install without approval.
    offer("6.0.0", with_grant)?;
    assert_eq!(
        run("update", None, 8 + INTERVAL)?["modules"][0]["selected"],
        "6.0.0"
    );
    // Read the persisted selection the way a next launch would: the
    // signed state in the store beside the config, then the blob it names.
    // The bytes must be a real runtime declaration carrying both approved
    // grants, so the viewer's auto-allow has a verified basis. (Going
    // through `crate::selected` would need STREAMING_MODULES, which the
    // `run_at` calls above take explicitly instead.)
    let store_root = config
        .with_extension("installed")
        .join(module.id)
        .join(module.target);
    let state: Value = serde_json::from_slice(&fs::read(store_root.join("state.json"))?)?;
    let current = &state["current"];
    let manifest: Value =
        serde_json::from_str(current["manifest"].as_str().ok_or("no selected manifest")?)?;
    assert_eq!(manifest["version"], "6.0.0");
    assert_eq!(manifest["contract"], module.contract);
    // The signature, digest and validator all bind the blob to this offer.
    let signature = ed25519_dalek::Signature::from_slice(&hex::decode(
        current["signature"]
            .as_str()
            .ok_or("no selected signature")?,
    )?)?;
    key.verifying_key()
        .verify_strict(current["manifest"].as_str().unwrap().as_bytes(), &signature)?;
    let sha256 = manifest["sha256"].as_str().ok_or("no selected digest")?;
    let bytes = fs::read(store_root.join(format!("{sha256}.json")))?;
    assert_eq!(bytes.len(), manifest["size"].as_u64().unwrap() as usize);
    assert_eq!(hex::encode(Sha256::digest(&bytes)), sha256);
    (module.validate)(&bytes)?;
    let declaration = Protocol::from_declaration(&bytes, &[])?;
    let plan = declaration.transport();
    assert!(
        plan.viewer
            .contains(&streaming_client_plugins::negotiation::ViewerGrant::FrameRead)
    );
    assert!(
        plan.viewer
            .contains(&streaming_client_plugins::negotiation::ViewerGrant::AudioSamples)
    );
    // A declaration the runtime would reject is never selected, even with
    // no new rights: viewer grants without a poll interval are invalid.
    offer(
        "7.0.0",
        json!({"extensions":{"transport":{"viewer":["audio.samples"]}}}),
    )?;
    let rejected = run("update", None, 9 + INTERVAL)?;
    assert_eq!(rejected["modules"][0]["selected"], "6.0.0");
    assert!(rejected["modules"][0]["error"].is_string());
    Ok(())
}

#[test]
fn custom_inventory_reports_stale_pins_without_disclosing_source_data() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = root.path().join("modules.json");
    let src = json!({"repository":"/private-source","key":"ab".repeat(32)});
    fs::write(
        &config,
        json!({
            "host.current":src, "host.old":src, "client.other":src,
        })
        .to_string(),
    )?;
    let current = Module {
        id: "host.current",
        ..ITEM
    };
    let report = run_at("host", &[&current], "status", None, Some(&config), 1)?;
    assert_eq!(report["unmatched_sources"], 1);
    assert_eq!(report["modules"][0]["configured"], true);
    assert!(!report.to_string().contains("private-source"));
    assert!(!report.to_string().contains("host.old"));
    Ok(())
}
