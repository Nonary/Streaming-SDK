//! Signed local repository, real management HTTPS and a fresh runtime after install.
use super::{management::Client, *};
use ed25519_dalek::{
    SigningKey,
    pkcs8::{EncodePrivateKey, EncodePublicKey, KeypairBytes},
};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};
use streaming_host_module_state::updates::{BUNDLE_ID, Package};

#[path = "permissions.rs"]
mod permissions;

const API: &str = "/api/plugins/updates";
const WORKER: &str = "example.observer";

struct Fixture {
    db: Database,
    root: PathBuf,
    vault: Arc<TestVault>,
    codes: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    host: NetworkHost,
}

impl Fixture {
    fn new() -> Self {
        let db = Database::new();
        let root = db.0.with_extension("packages");
        fs::create_dir(&root).unwrap();
        let key = SigningKey::from_bytes(&[27; 32]);
        fs::write(
            root.join("publisher.key"),
            // OpenSSL 3.0 reads the original PKCS#8 format without the
            // optional public key. Publish the verification key separately.
            KeypairBytes {
                secret_key: key.to_bytes(),
                public_key: None,
            }
            .to_pkcs8_pem(Default::default())
            .unwrap()
            .as_bytes(),
        )
        .unwrap();
        fs::write(
            root.join("publisher.pem"),
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();
        let config = json!({
            "pinned_key":"publisher.pem",
            "updates":{"version":"1.9.0", "directory":"store", "repository":root.join("repository")}
        });
        fs::write(root.join("bundle.json"), config.to_string()).unwrap();
        let mut worker = config;
        worker["id"] = json!(WORKER);
        worker["signature"] = json!("original.sig");
        worker["executable"] = json!("original.worker");
        fs::write(
            root.join("capture.json"),
            json!({"hooks":[worker]}).to_string(),
        )
        .unwrap();
        // Same identity in the session graph and in the observer configuration.
        fs::write(
            root.join("providers.json"),
            json!({"providers":[{
                "interface":"example", "major":1, "package":worker,
                "layers":[{"operations":["read"],"package":{
                    "id":"example.unmanaged", "pinned_key":"layer.pem",
                    "signature":"layer.sig","executable":"layer.worker"
                }}]
            }]})
            .to_string(),
        )
        .unwrap();
        fs::write(root.join("index.html"), "fixture").unwrap();
        let host = NetworkHost::new(
            Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(64).unwrap())),
            Arc::new(StderrEmergencyLog),
        );
        Self {
            db,
            root,
            vault: Arc::new(TestVault::default()),
            codes: Default::default(),
            host,
        }
    }

    fn publish(&self, id: &str, version: &str, image: &[u8]) -> PathBuf {
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../host-plugins/tools/publish_plugin_update.py");
        let target = format!("linux-{}", std::env::consts::ARCH);
        fs::write(self.root.join("image"), image).unwrap();
        assert!(
            Command::new("python3")
                .current_dir(&self.root)
                .arg(script)
                .args(["repository", id, &target, version, "image", "publisher.key"])
                .status()
                .unwrap()
                .success()
        );
        self.root.join("repository").join(id).join(target)
    }

    fn original(&self, image: &[u8]) {
        use ed25519_dalek::Signer;
        let input = streaming_host_module_state::signing_message(WORKER, image).unwrap();
        let signature = SigningKey::from_bytes(&[27; 32]).sign(&input);
        fs::write(self.root.join("original.worker"), image).unwrap();
        fs::write(self.root.join("original.sig"), signature.to_bytes()).unwrap();
    }

    fn login(&self, client: &mut Client) {
        client.csrf = client.json("GET", "/api/csrf-token", None)["csrf_token"]
            .as_str()
            .unwrap()
            .into();
        client.json("POST", "/api/password", Some(json!({
            "newUsername":"operator","newPassword":"integration-test-password","confirmNewPassword":"integration-test-password"
        })));
        client.login();
    }

    fn serve(&self, assets: &Path) -> (AdminService, PackageUpdates, Client) {
        let (admin, queue, client, _) = self.serve_with_manager(assets);
        (admin, queue, client)
    }

    fn serve_with_manager(
        &self,
        assets: &Path,
    ) -> (AdminService, PackageUpdates, Client, crate::PluginManager) {
        let pairing = Arc::new(
            Pairing::open_with_protected(&self.db.0, self.vault.as_ref(), |_| {}).unwrap(),
        );
        let queue = PackageUpdates::new(
            &pairing,
            self.host.clone(),
            Some(&self.root.join("bundle.json")),
            &[self.root.join("providers.json")],
            Some(&self.root.join("capture.json")),
        )
        .unwrap();
        let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let mut grants = PluginNetworkGrants::default();
        grants.allow_tcp_listen(bind, [Ipv4Addr::LOCALHOST.into()]);
        let network = self.host.plugin_network("package-test", grants);
        let admin = AdminService::start_managed(
            pairing.clone(),
            self.vault.clone(),
            &network,
            bind,
            assets,
            0,
            AdminRuntime {
                updates: Some(queue.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let client = Client {
            addr: admin.local_addr(),
            pin: pairing.host.cert.clone(),
            cookie: String::new(),
            csrf: String::new(),
            codes: self.codes.clone(),
        };
        (admin, queue, client, pairing.plugin_manager().clone())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn core_updates_share_one_authenticated_background_job_and_recover() {
    const ROUTE: &str = "/api/core-updates";
    let fixture = Fixture::new();
    let pairing = Arc::new(
        Pairing::open_with_protected(&fixture.db.0, fixture.vault.as_ref(), |_| {}).unwrap(),
    );
    let (send, receive) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let wait = std::sync::Mutex::new(wait);
    let updates = CoreUpdates::new(move |action, argument| {
        send.send((action.to_owned(), argument.map(str::to_owned)))
            .unwrap();
        match action {
            "check" => wait
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap(),
            "update" => return Err("private directory and feed URL".into()),
            _ => (),
        }
        Ok(json!({
            "mode":argument.filter(|_| action == "policy").unwrap_or("off"),
            "channel":argument.filter(|_| action == "channel").unwrap_or("stable"),
            "modules":[{"id":"host.management.console","configured":true,"available":(action == "check").then_some("1.2.3"),"error":null}]
        }))
    });
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let mut grants = PluginNetworkGrants::default();
    grants.allow_tcp_listen(bind, [Ipv4Addr::LOCALHOST.into()]);
    let network = fixture.host.plugin_network("core-update-test", grants);
    let admin = AdminService::start_managed(
        pairing.clone(),
        fixture.vault.clone(),
        &network,
        bind,
        &fixture.root,
        0,
        AdminRuntime {
            core_updates: Some(updates.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let mut client = Client {
        addr: admin.local_addr(),
        pin: pairing.host.cert.clone(),
        cookie: String::new(),
        csrf: String::new(),
        codes: Default::default(),
    };
    let settled = |client: &Client| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snapshot = client.json("GET", ROUTE, None);
            if snapshot["busy"] == false {
                break snapshot;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
    };
    let next = || receive.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        client
            .call("GET", ROUTE, None)
            .0
            .starts_with("HTTP/1.1 401")
    );
    updates.tick();
    assert_eq!(next(), ("tick".into(), None));
    fixture.login(&mut client);
    assert_eq!(settled(&client)["report"]["mode"], "off");
    let check = Some(json!({"action":"check"}));
    let token = std::mem::take(&mut client.csrf);
    assert!(
        client
            .call("POST", ROUTE, check.clone())
            .0
            .starts_with("HTTP/1.1 400")
    );
    client.csrf = token;
    for invalid in [
        json!({"action":"check","repository":"https://untrusted.example"}),
        json!({"action":"policy","mode":"install","id":"host.management.console"}),
        json!({"action":"policy","mode":"unsupported"}),
        json!({"action":"channel","channel":"canary"}),
        json!({"action":"channel","channel":"stable","repository":"https://untrusted.example"}),
        json!({"action":"channel","channel":"pre-release","id":"host.management.console"}),
        json!({"action":"channel","channel":null}),
        json!({"action":"tick"}),
        json!({"action":"rollback"}),
        json!({"action":"update","id":null}),
        json!({"action":"update","id":"unknown"}),
    ] {
        assert!(
            client
                .call("POST", ROUTE, Some(invalid))
                .0
                .starts_with("HTTP/1.1 400")
        );
    }
    for channel in ["pre-release", "stable"] {
        client.json(
            "POST",
            ROUTE,
            Some(json!({"action":"channel","channel":channel})),
        );
        assert_eq!(next(), ("channel".into(), Some(channel.into())));
        assert_eq!(settled(&client)["report"]["channel"], channel);
    }
    assert_eq!(client.json("POST", ROUTE, check.clone())["busy"], true);
    assert_eq!(next(), ("check".into(), None));
    // The task deliberately waits for us while the listener remains usable.
    updates.tick();
    assert!(
        client
            .call("POST", ROUTE, check)
            .0
            .starts_with("HTTP/1.1 409")
    );
    assert_eq!(client.json("GET", ROUTE, None)["busy"], true);
    release.send(()).unwrap();
    assert_eq!(
        settled(&client)["report"]["modules"][0]["available"],
        "1.2.3"
    );
    assert_eq!(client.json("GET", "/api/metadata", None)["coreUpdates"], 1);
    client.json(
        "POST",
        ROUTE,
        Some(json!({"action":"update","id":"host.management.console"})),
    );
    assert_eq!(
        next(),
        ("update".into(), Some("host.management.console".into()))
    );
    let failed = settled(&client);
    assert!(failed["error"].is_string());
    assert!(!failed.to_string().contains("private directory"));
    assert_eq!(
        client.json("GET", "/api/metadata", None)["coreUpdateIssue"],
        true
    );
    client.json(
        "POST",
        ROUTE,
        Some(json!({"action":"policy","mode":"check"})),
    );
    assert_eq!(next(), ("policy".into(), Some("check".into())));
    let recovered = settled(&client);
    assert_eq!(recovered["report"]["mode"], "check");
    assert!(recovered["error"].is_null());
    client.json(
        "POST",
        ROUTE,
        Some(json!({"action":"rollback","id":"host.management.console"})),
    );
    assert_eq!(
        next(),
        ("rollback".into(), Some("host.management.console".into()))
    );
    assert!(settled(&client)["error"].is_null());
}

fn settled(client: &Client) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = client.json("GET", API, None);
        if status["busy"].is_null() {
            return status;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
}

fn onboard(client: &mut Client) {
    client.csrf = client.json("GET", "/api/csrf-token", None)["csrf_token"]
        .as_str()
        .unwrap()
        .into();
    client.json("POST", "/api/password", Some(json!({
        "newUsername":"operator","newPassword":"integration-test-password","confirmNewPassword":"integration-test-password"
    })));
    client.login();
}

#[test]
fn console_and_the_sdk_share_a_live_catalog_and_freeze_each_stream() {
    use streaming_host_sdk::{outcome::Decision, settings::Field};

    let fixture = Fixture::new();
    let (_admin, _queue, mut client, manager) = fixture.serve_with_manager(&fixture.root);
    let mut stage = manager.stage::<[u8]>();
    let id = "example.brightness";
    stage
        .register(
            id,
            "Brightness",
            [Field::integer("gain", "Gain", 1, 1..=8)],
            |snapshot, _| {
                let gain = snapshot.get::<u8>("gain")?;
                Ok(move |frame: &mut [u8], decision: &mut Decision| {
                    for byte in frame {
                        *byte = byte.saturating_add(gain);
                    }
                    decision.fulfill(Ok(()))
                })
            },
        )
        .unwrap();
    let mut original = stage.open();
    let path = "/api/plugins/settings";
    assert!(client.call("GET", path, None).0.starts_with("HTTP/1.1 401"));
    onboard(&mut client);
    let catalog = client.json("GET", path, None);
    let plugin = catalog["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == id)
        .unwrap();
    assert_eq!(plugin["values"], json!({"enabled":false, "gain":1}));
    let uri = format!("{path}/{id}");
    let edit = Some(json!({"revision":plugin["revision"],"values":{"enabled":true,"gain":7}}));
    let saved = client.json("PUT", &uri, edit.clone());
    assert!(client.call("PUT", &uri, edit).0.starts_with("HTTP/1.1 409"));
    assert_eq!(saved["revision"], manager.snapshot(id).unwrap().revision);
    let mut active = stage.open();
    manager
        .set_enabled(id, saved["revision"].as_u64().unwrap(), false)
        .unwrap();
    let catalog = client.json("GET", path, None);
    let plugin = catalog["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == id)
        .unwrap();
    assert_eq!(plugin["values"], json!({"enabled":false, "gain":7}));
    let mut frame = [10, 252];
    original.process(&mut frame).unwrap();
    assert_eq!(frame, [10, 252]);
    active.process(&mut frame).unwrap();
    assert_eq!(frame, [17, 255]);
    stage.open().process(&mut frame).unwrap();
    assert_eq!(frame, [17, 255]);
}

#[test]
fn console_selects_wrapped_application_or_alternate_for_the_next_stream() {
    use streaming_host_module_state::operation::Next;
    use streaming_host_sdk::outcome::Decision;
    let fixture = Fixture::new();
    let (_admin, _updates, mut client, manager) = fixture.serve_with_manager(&fixture.root);
    let mut builder = manager.operation::<u32, u32>("example.rate", "Rate");
    builder
        .decorate("example.limit", "Limit", [], |_, _| {
            Ok(
                |rate: &mut u32, next: Next<'_, u32, u32>, _: &mut Decision| {
                    Ok(next.call(rate)?.min(35_000))
                },
            )
        })
        .unwrap();
    builder
        .replace("example.economy", "Economy", [], |_, _| {
            Ok(|rate: &mut u32, decision: &mut Decision| decision.fulfill(Ok(*rate / 2)))
        })
        .unwrap();
    let rate = builder.register().unwrap();
    let start = || rate.bind(|value| Ok(*value)).unwrap();
    let mut original = start();
    onboard(&mut client);
    let path = "/api/plugins/settings";
    let catalog = client.json("GET", path, None);
    let page = |id: &str| {
        catalog["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == id)
            .unwrap()
    };
    assert_eq!(page("example.rate")["values"]["provider"], "example.rate");
    let limiter =
        Some(json!({"revision":page("example.limit")["revision"],"values":{"enabled":true}}));
    client.json("PUT", &format!("{path}/example.limit"), limiter);
    let mut wrapped = start();
    let uri = format!("{path}/example.rate");
    let edit = Some(
        json!({"revision":page("example.rate")["revision"],"values":{"provider":"example.economy"}}),
    );
    let new = client.json("PUT", &uri, edit.clone());
    assert!(client.call("PUT", &uri, edit).0.starts_with("HTTP/1.1 409"));
    let mut alternate = start();
    client.json(
        "PUT",
        &uri,
        Some(json!({"revision":new["revision"],"values":{"provider":"example.rate"}})),
    );
    let mut restored = start();
    for (stream, expected) in [
        (&mut original, 40_000),
        (&mut wrapped, 35_000),
        (&mut alternate, 20_000),
        (&mut restored, 35_000),
    ] {
        assert_eq!(stream.call(&mut 40_000).unwrap().result, expected);
    }
}

#[test]
fn capture_only_update_does_not_request_a_host_restart() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join("providers.json"), br#"{"providers":[]}"#).unwrap();
    let (_admin, updates, mut client) = fixture.serve(&fixture.root);
    onboard(&mut client);
    fixture.publish(WORKER, "2.0.0", b"next observer");
    client.json("PUT", API, Some(json!({"mode":"install","revision":0})));
    updates.tick_at(u64::MAX);
    let status = settled(&client);
    assert_eq!(status["packages"][1]["installed"], "2.0.0");
    assert_eq!(status["packages"][1]["restartRequired"], false);
    assert!(updates.activate(|restart| !restart));
}

#[test]
fn signed_updates_persist_reject_tampering_and_continue_independently() {
    let fixture = Fixture::new();
    let bundle = fixture.publish(BUNDLE_ID, "1.10.0", b"new distribution");
    let worker = fixture.publish(WORKER, "1.11.0", b"new worker");
    let (admin, updates, mut client) = fixture.serve(&fixture.root);
    assert!(client.call("GET", API, None).0.starts_with("HTTP/1.1 401"));
    onboard(&mut client);
    let policy = |mode: &str, revision: u64| Some(json!({"mode":mode,"revision":revision}));
    let install = Some(json!({"action":"install"}));
    let check = Some(json!({"action":"check"}));
    let token = std::mem::take(&mut client.csrf);
    assert!(
        client
            .call("POST", API, check.clone())
            .0
            .starts_with("HTTP/1.1 400")
    );
    client.csrf = token;
    assert!(
        client
            .call("PUT", API, policy("invalid", 0))
            .0
            .starts_with("HTTP/1.1 400")
    );
    assert!(
        client
            .call(
                "POST",
                API,
                Some(json!({"action":"check","repository":"/tmp"}))
            )
            .0
            .starts_with("HTTP/1.1 400")
    );
    assert!(
        client
            .call("POST", API, install.clone())
            .0
            .starts_with("HTTP/1.1 409")
    );
    let initial = settled(&client);
    assert_eq!(initial["mode"], "off");
    assert!(initial["progress"].is_null());
    assert_eq!(initial["packages"].as_array().unwrap().len(), 3);
    assert!(initial["packages"][0].get("settingsId").is_none());
    let settings_id = initial["packages"][1]["settingsId"].as_str().unwrap();
    assert!(settings_id.starts_with("publisher-") && settings_id.ends_with(".example.observer"));
    assert_eq!(initial["packages"][2]["id"], "example.unmanaged");
    assert_eq!(initial["packages"][2]["managed"], false);
    assert!(!initial.to_string().contains("publisher.pem"));
    assert!(!initial.to_string().contains(fixture.root.to_str().unwrap()));
    assert!(initial["nextCheck"].is_null());
    updates.tick_at(u64::MAX);
    assert!(settled(&client)["lastCheck"].is_null());
    let saved = client.json("PUT", API, policy("check", 0));
    assert!(
        client
            .call("PUT", API, policy("install", 0))
            .0
            .starts_with("HTTP/1.1 409")
    );
    let due = saved["nextCheck"].as_u64().unwrap();
    updates.tick_at(due - 1);
    assert!(settled(&client)["lastCheck"].is_null());
    updates.tick_at(due);
    let status = settled(&client);
    assert_eq!(status["packages"][0]["available"], "1.10.0");
    assert_eq!(status["packages"][1]["available"], "1.11.0");
    assert_eq!(status["packages"][0]["downloaded"], false);
    assert_eq!(
        status["nextCheck"].as_u64().unwrap() - status["lastCheck"].as_u64().unwrap(),
        21600
    );
    let notices = client.json("GET", "/api/metadata", None);
    assert_eq!(notices["pluginUpdates"], 2);
    assert_eq!(notices["pluginUpdateIssue"], false);
    assert_eq!(notices["pluginRestartRequired"], false);

    let index = bundle.join("latest.json");
    let mut forged: Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
    forged["version"] = json!("99.0.0");
    fs::write(&index, forged.to_string()).unwrap();
    let queued = client.json("POST", API, check.clone());
    assert_eq!(queued["busy"], "check");
    assert_eq!(queued["processing"], BUNDLE_ID);
    assert_eq!(
        queued["progress"],
        json!({"phase":"check","position":1,"total":2})
    );
    assert_eq!(settled(&client)["packages"][0]["error"], "metadata");
    fixture.publish(BUNDLE_ID, "1.10.0", b"new distribution");
    fs::write(
        bundle.join(format!("{}.bin", forged["sha256"].as_str().unwrap())),
        b"tampered",
    )
    .unwrap();
    client.json("POST", API, check.clone());
    settled(&client);
    client.json("POST", API, install.clone());
    let mixed = settled(&client);
    assert_eq!(mixed["packages"][0]["error"], "stage");
    assert_eq!(mixed["packages"][0]["installed"], "1.9.0");
    assert_eq!(mixed["packages"][1]["installed"], "1.11.0");
    assert_eq!(mixed["packages"][1]["restartRequired"], true);
    assert!(mixed["progress"].is_null());
    let notices = client.json("GET", "/api/metadata", None);
    assert_eq!(notices["pluginUpdates"], 1);
    assert_eq!(notices["pluginUpdateIssue"], true);
    assert_eq!(notices["pluginRestartRequired"], true);
    let config = crate::capture_plugins::packages(&fixture.root.join("capture.json")).unwrap();
    // No original files exist. Only the verified update can satisfy this load.
    config[0].verify(&fixture.root).unwrap();

    fixture.publish(BUNDLE_ID, "1.10.0", b"new distribution");
    fixture.publish(WORKER, "1.2.0", b"older worker");
    client.json("PUT", API, policy("download", 1));
    updates.tick_at(u64::MAX);
    let status = settled(&client);
    assert_eq!(status["packages"][0]["downloaded"], true);
    assert!(status["packages"][1]["available"].is_null());
    assert_eq!(status["packages"][1]["installed"], "1.11.0");
    drop(admin);
    drop(updates);
    fs::remove_dir_all(bundle).unwrap();
    let (_admin, updates, mut client) = fixture.serve(&fixture.root);
    client.login();
    let status = settled(&client);
    assert_eq!(status["mode"], "download");
    assert_eq!(
        client.json("GET", "/api/metadata", None)["pluginRestartRequired"],
        false
    );
    assert_eq!(status["packages"][0]["downloaded"], true);
    client.json("POST", API, check);
    let offline = settled(&client);
    assert_eq!(offline["packages"][0]["error"], "repository");
    assert_eq!(offline["packages"][0]["downloaded"], true);
    let queued = client.json(
        "POST",
        API,
        Some(json!({"action":"install","id":BUNDLE_ID})),
    );
    assert_eq!(
        queued["progress"],
        json!({"phase":"verify","position":1,"total":1})
    );
    assert_eq!(queued["processing"], BUNDLE_ID);
    assert_eq!(settled(&client)["packages"][0]["installed"], "1.10.0");
    let notices = client.json("GET", "/api/metadata", None);
    assert_eq!(notices["pluginUpdates"], 0);
    assert_eq!(notices["pluginUpdateIssue"], false);
    assert_eq!(notices["pluginRestartRequired"], true);
    let package = Package::bundle(&fixture.root.join("bundle.json")).unwrap();
    let path = package.installed_bundle().unwrap().unwrap();
    assert_eq!(fs::read(path).unwrap(), b"new distribution");

    // The unavailable distribution repository does not prevent worker upgrades.
    fixture.publish(WORKER, "2.0.0", b"second worker");
    client.json("PUT", API, policy("install", 2));
    updates.tick_at(u64::MAX);
    let status = settled(&client);
    assert_eq!(status["packages"][0]["error"], "repository");
    assert_eq!(status["packages"][1]["installed"], "2.0.0");
    assert!(worker.join("latest.json").is_file());
    config[0].verify(&fixture.root).unwrap();
}

#[test]
#[ignore = "requires the built console, Chromium and Playwright"]
fn package_updates_in_browser() {
    let fixture = Fixture::new();
    fixture.publish(BUNDLE_ID, "1.10.0", b"new distribution");
    fixture.publish(WORKER, "2.0.0", b"new worker");
    let web = crate::tests::app_web();
    let (admin, _updates, _client) = fixture.serve(&web.join("dist"));
    let result = Command::new(web.join("node_modules/.bin/playwright"))
        .args(["test", "packages.spec.ts", "--reporter=line", "--output"])
        .arg(fixture.root.join("playwright"))
        .current_dir(&web)
        .env(
            "VIBESHINE_PACKAGE_TEST_URL",
            format!("https://{}", admin.local_addr()),
        )
        .status()
        .unwrap();
    assert!(result.success());
}

#[test]
fn signed_download_is_bound_to_the_module_key_and_stored_bytes() {
    let fixture = Fixture::new();
    let directory = fixture.publish(WORKER, "2.0.0", b"worker");
    let metadata = fs::read(directory.join("latest.json")).unwrap();
    let mut configs = crate::capture_plugins::packages(&fixture.root.join("capture.json")).unwrap();
    let package = configs[0].update_package(&fixture.root).unwrap().unwrap();
    let release = package.verify_release(&metadata).unwrap();
    assert!(
        Package::bundle(&fixture.root.join("bundle.json"))
            .unwrap()
            .verify_release(&metadata)
            .is_err()
    );
    configs[0].id = "example.other".into();
    assert!(
        configs[0]
            .update_package(&fixture.root)
            .unwrap()
            .unwrap()
            .verify_release(&metadata)
            .is_err()
    );
    configs[0].id = WORKER.into();
    fs::write(
        fixture.root.join("publisher.pem"),
        SigningKey::from_bytes(&[12; 32])
            .verifying_key()
            .to_public_key_pem(Default::default())
            .unwrap(),
    )
    .unwrap();
    let different_publisher = configs[0].update_package(&fixture.root).unwrap().unwrap();
    assert_ne!(different_publisher.settings_id(), package.settings_id());
    assert!(different_publisher.verify_release(&metadata).is_err());
    package.stage(&release, b"worker".to_vec()).unwrap();
    let store = fs::read_dir(fixture.root.join("store"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(
        store.join(release.filename().trim_end_matches(".bin")),
        b"changed",
    )
    .unwrap();
    assert!(package.install(&release).is_err());
    assert_eq!(package.verified_version().unwrap(), "1.9.0");
    package.stage(&release, b"worker".to_vec()).unwrap();
    package.install(&release).unwrap();
    assert_eq!(package.verified_version().unwrap(), "2.0.0");
    assert!(package.installed_bundle().is_err());
    assert!(package.stage(&release, b"worker".to_vec()).is_err());
}

#[test]
fn staged_privileges_need_approval_before_manual_or_automatic_selection() {
    use streaming_host_module_state::{package_worker, updates::PermissionRequired};

    const PERMISSIONS: &str = "/api/plugins/permissions";
    let fixture = Fixture::new();
    let config = crate::capture_plugins::packages(&fixture.root.join("capture.json")).unwrap();
    let package = config[0].update_package(&fixture.root).unwrap().unwrap();
    let legacy = b"fixture legacy worker".as_slice();
    let path = fixture.publish(WORKER, "2.0.0", legacy);
    let old = package
        .verify_release(&fs::read(path.join("latest.json")).unwrap())
        .unwrap();
    package.stage(&old, legacy.to_vec()).unwrap();
    package.install(&old).unwrap();
    let store = fs::read_dir(fixture.root.join("store"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();

    let (_admin, queue, mut client) = fixture.serve(&fixture.root);
    fixture.login(&mut client);
    let db = streaming_host_module_state::Database::open(&fixture.db.0).unwrap();
    // Record the actual configured deployment, even when the test stub (not
    // an ELF executable) cannot start. No privileges are inferred from it.
    assert!(config[0].verify(&fixture.root).unwrap().run(&db).is_err());
    let image = package_worker(
        b"fixture declared worker".to_vec(),
        br#"{"version":2,"drivers":[],"privileges":{"level":"user"}}"#,
    )
    .unwrap();
    fixture.publish(WORKER, "2.1.0", &image);
    fixture.publish(BUNDLE_ID, "1.10.0", b"independent host bundle");
    client.json("PUT", API, Some(json!({"mode":"install","revision":0})));
    queue.tick_at(u64::MAX);
    let held = settled(&client);
    assert_eq!(held["packages"][0]["installed"], "1.10.0");
    let entry = &held["packages"][1];
    assert_eq!(entry["installed"], "2.0.0");
    assert_eq!(entry["error"], "permissions");
    assert_eq!(entry["downloaded"], true);
    assert_eq!(entry["restartRequired"], false);
    let staged = package.downloaded().unwrap().unwrap();
    assert!(
        package
            .install(&staged)
            .unwrap_err()
            .is::<PermissionRequired>()
    );
    let retry = || Some(json!({"action":"install","id":WORKER}));
    client.json("POST", API, retry());
    assert_eq!(settled(&client)["packages"][1]["error"], "permissions");
    assert_eq!(package.verified_version().unwrap(), "2.0.0");

    let catalog = client.json("GET", PERMISSIONS, None);
    let review = &catalog["reviews"][0];
    assert_eq!(review["status"], "pending");
    assert_eq!(review["request"]["level"], "user");
    let decision = |review: &Value, action: &str| {
        Some(json!({
            "owner":review["owner"], "artifact":review["artifact"], "scope":review["scope"],
            "revision":review["revision"], "action":action, "optional":[]
        }))
    };
    let approval = client.json("PUT", PERMISSIONS, decision(review, "approve"));
    let revoked = client.json("PUT", PERMISSIONS, decision(&approval, "revoke"));
    client.json("POST", API, retry());
    assert_eq!(settled(&client)["packages"][1]["error"], "permissions");
    assert_eq!(package.verified_version().unwrap(), "2.0.0");

    client.json("PUT", PERMISSIONS, decision(&revoked, "approve"));
    client.json("POST", API, retry());
    let selected = settled(&client);
    assert_eq!(selected["packages"][1]["installed"], "2.1.0");
    assert!(selected["packages"][1]["error"].is_null());
    let backup = package
        .verify_release(&fs::read(store.join("previous.json")).unwrap())
        .unwrap();
    assert_eq!(backup, old);
    assert_eq!(
        fs::read(store.join(old.filename().trim_end_matches(".bin"))).unwrap(),
        legacy
    );

    // A higher semver carrying an undeclared image cannot drop the policy.
    fixture.publish(WORKER, "2.2.0", b"legacy again");
    queue.tick_at(u64::MAX);
    assert_eq!(settled(&client)["packages"][1]["error"], "permissions");
    let downgrade = package.downloaded().unwrap().unwrap();
    assert!(
        package
            .install(&downgrade)
            .unwrap_err()
            .is::<PermissionRequired>()
    );
    assert_eq!(package.verified_version().unwrap(), "2.1.0");

    // Even a valid legacy original must not be substituted on a damaged update.
    fixture.original(legacy);
    fs::write(
        store.join(staged.filename().trim_end_matches(".bin")),
        b"changed",
    )
    .unwrap();
    assert!(config[0].verify(&fixture.root).is_err());
}

#[test]
fn signed_updates_carry_only_current_grants_from_original_through_automatic_install() {
    use streaming_host_module_state::{
        package_worker,
        permissions::{self, Action, Decision, Status},
    };
    let fixture = Fixture::new();
    let (_admin, queue, mut client) = fixture.serve(&fixture.root);
    fixture.login(&mut client);
    let db = streaming_host_module_state::Database::open(&fixture.db.0).unwrap();
    let configs = crate::capture_plugins::packages(&fixture.root.join("capture.json")).unwrap();
    let package = configs[0].update_package(&fixture.root).unwrap().unwrap();
    let operation = |name: &str| json!({"interface":"streaming.worker","major":1,"operation":name});
    let image = |v, required: &[&str], optional: &[&str]| {
        let manifest = json!({"version":2,"drivers":[],"privileges":{
            "level":"user",
            "required":required.iter().copied().map(operation).collect::<Vec<_>>(),
            "optional":optional.iter().copied().map(operation).collect::<Vec<_>>()
        }});
        package_worker(vec![v], &serde_json::to_vec(&manifest).unwrap()).unwrap()
    };
    fixture.original(&image(1, &[], &["settings"]));
    let current = || {
        configs[0]
            .verify(&fixture.root)
            .unwrap()
            .review_standalone(&db, false)
            .unwrap()
            .unwrap()
    };
    let original = current();
    permissions::decide(
        &db,
        Decision {
            owner: original.owner,
            artifact: original.artifact,
            scope: original.scope,
            revision: original.revision,
            action: Action::Approve,
            optional: original.request.optional,
            confirm_combinations: vec![],
        },
    )
    .unwrap();
    // A selected option can become mandatory without gaining access. A
    // previously unseen option stays off, including after a fresh launch.
    let changed = image(2, &["settings"], &["state"]);
    let path = fixture.publish(WORKER, "2.0.0", &changed);
    let release = package
        .verify_release(&fs::read(path.join("latest.json")).unwrap())
        .unwrap();
    package.stage(&release, changed).unwrap();
    package.review_download(&release, &db).unwrap();
    assert_eq!(permissions::list(&db).unwrap().len(), 1);
    package.install_with_policy(&release, &db).unwrap();
    let renewed = current();
    assert_eq!(renewed.status, Status::Approved);
    assert_eq!(renewed.approved, renewed.request.required);
    assert_eq!(renewed.approved.len(), 1);
    let reopened = streaming_host_module_state::Database::open(&fixture.db.0).unwrap();
    assert_eq!(
        configs[0]
            .verify(&fixture.root)
            .unwrap()
            .review_standalone(&reopened, false)
            .unwrap()
            .unwrap()
            .approved,
        renewed.approved
    );
    // The automatic queue must consult the selected digest on every update.
    client.json("PUT", API, Some(json!({"mode":"install","revision":0})));
    let update = |version, bytes: &[u8]| {
        fixture.publish(WORKER, version, bytes);
        queue.tick_at(u64::MAX);
        settled(&client)["packages"][1].clone()
    };
    let same = update("2.0.1", &image(3, &["settings"], &["state"]));
    assert_eq!(same["installed"], "2.0.1");
    assert!(same["error"].is_null());
    assert_ne!(current().artifact, renewed.artifact);
    assert_eq!(current().approved, renewed.approved);
    // Simulate loss of the new image after selection. A verified, approved
    // worker must survive, without lowering the installation replay floor.
    let store = fs::read_dir(fixture.root.join("store"))
        .unwrap()
        .map(|dir| dir.unwrap().path())
        .find(|dir| dir.join("previous.json").is_file())
        .unwrap();
    let latest = package
        .verify_release(&fs::read(store.join("installed.json")).unwrap())
        .unwrap();
    let file = store.join(latest.filename().trim_end_matches(".bin"));
    let saved = fs::read(&file).unwrap();
    fs::write(&file, b"incomplete").unwrap();
    let recovered = current();
    assert_eq!(recovered.artifact, renewed.artifact);
    assert_eq!(recovered.status, Status::Approved);
    assert_eq!(recovered.approved, renewed.approved);
    assert_eq!(package.verified_version().unwrap(), "2.0.0");
    assert!(!package.newer(&latest).unwrap());
    fs::write(file, saved).unwrap();

    let reduced = update("2.0.2", &image(4, &[], &[]));
    assert_eq!(reduced["installed"], "2.0.2");
    assert!(current().approved.is_empty());
    // Reintroducing private settings is safe. An unselected option that
    // becomes required still needs review, even if the image is replayed.
    let local = update("2.0.3", &image(5, &["settings"], &["state"]));
    assert_eq!(local["installed"], "2.0.3");
    assert_eq!(current().approved, renewed.approved);
    let withheld = update("2.0.4", &image(6, &[], &["state"]));
    assert_eq!(withheld["installed"], "2.0.4");
    assert!(current().approved.is_empty());
    let held = update("2.1.0", &image(7, &["state"], &[]));
    assert_eq!(held["error"], "permissions");
    assert_eq!(held["installed"], "2.0.4");
    assert_eq!(package.verified_version().unwrap(), "2.0.4");
    assert_eq!(
        permissions::list(&db)
            .unwrap()
            .iter()
            .filter(|r| r.status == Status::Pending)
            .count(),
        1
    );
    let replay = update("2.1.1", &image(2, &["settings"], &["state"]));
    assert_eq!(replay["error"], "permissions");
    assert_eq!(replay["installed"], "2.0.4");
    assert!(current().approved.is_empty());
}

#[test]
fn standard_updates_show_optional_reads_and_hold_new_required_files() {
    use streaming_host_module_state::{Database, package_worker, session_config};
    let fixture = Fixture::new();
    let (_admin, queue, mut client) = fixture.serve(&fixture.root);
    fixture.login(&mut client);
    let db = Database::open(&fixture.db.0).unwrap();
    let package: Value =
        serde_json::from_slice(&fs::read(fixture.root.join("capture.json")).unwrap()).unwrap();
    let graph = fixture.root.join("reader.json");
    let profile = fixture.root.join("profile.txt");
    let report = fixture.root.join("report.txt");
    fs::write(&profile, b"profile").unwrap();
    fs::write(&report, b"report").unwrap();
    fs::write(
        &graph,
        json!({
            "worker_account":{"uid":65534,"gid":65534},
            "files":[{"name":"profile","path":profile,"access":"read"},
                     {"name":"report","path":report,"access":"read"}],
            "providers":[], "consumers":[{"grants":[], "package":package["hooks"][0]}]
        })
        .to_string(),
    )
    .unwrap();
    let read = |name: &str| {
        json!({"interface":"streaming.worker","major":1,
        "operation":format!("file.read.{name}")})
    };
    let image = |v, required: Value, optional: Value| {
        let manifest = json!({"version":3,"drivers":[],"privileges":{
            "required":required, "optional":optional
        }});
        package_worker(vec![v], &serde_json::to_vec(&manifest).unwrap()).unwrap()
    };
    fixture.original(&image(1, json!([]), json!([])));
    let current = || session_config::review(&db, &graph).unwrap().pop().unwrap();
    let original = current();
    assert!(original.private_defaults);
    assert_eq!(original.approved.len(), 2);
    assert!(original.files.is_empty());
    // A deployment from an earlier host already binds both files in its
    // scope, but has no structured paths for future approval prompts.
    db.initialize_builtin("fixture", |tx, _| {
        tx.execute(
            "UPDATE worker_deployments SET available=json_remove(available,'$.files')",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(current().revision, original.revision);
    client.json("PUT", API, Some(json!({"mode":"install","revision":0})));
    let update = |version, bytes: Vec<u8>| {
        fixture.publish(WORKER, version, &bytes);
        queue.tick_at(u64::MAX);
        settled(&client)["packages"][1].clone()
    };
    let optional = update("2.0.0", image(2, json!([]), json!([read("profile")])));
    assert_eq!(optional["installed"], "2.0.0");
    let installed = current();
    assert_eq!(installed.approved, original.approved);
    assert_eq!(installed.files.len(), 1);
    assert_eq!(installed.files["profile"], profile);
    const REVIEWS: &str = "/api/plugins/permissions";
    let extended = client.json(
        "PUT",
        REVIEWS,
        Some(json!({
            "owner":installed.owner,"artifact":installed.artifact,"scope":installed.scope,
            "revision":installed.revision,"action":"extend","optional":[read("profile")]
        })),
    );
    let same = update("2.0.1", image(3, json!([read("profile")]), json!([])));
    assert_eq!(same["installed"], "2.0.1");
    let approved = current();
    assert_eq!(json!(approved.approved), extended["approved"]);
    let held = update(
        "2.1.0",
        image(4, json!([read("profile"), read("report")]), json!([])),
    );
    assert_eq!(held["installed"], "2.0.1");
    assert_eq!(held["error"], "permissions");
    assert_eq!(current().artifact, approved.artifact);
    let catalog = client.json("GET", REVIEWS, None);
    let pending = catalog["reviews"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["status"] == "pending")
        .unwrap();
    assert_eq!(pending["files"]["report"], json!(report));
    assert_eq!(pending["previous_grants"], extended["approved"]);
}

#[test]
fn damaged_original_does_not_supply_consent_or_prevent_reviewed_recovery() {
    use streaming_host_module_state::{
        package_worker,
        permissions::{self, Action, Decision, Status},
    };
    let fixture = Fixture::new();
    let configs = crate::capture_plugins::packages(&fixture.root.join("capture.json")).unwrap();
    let package = configs[0].update_package(&fixture.root).unwrap().unwrap();
    let db = streaming_host_module_state::Database::open(&fixture.db.0).unwrap();
    let manifest = br#"{"version":2,"drivers":[],"privileges":{"level":"user"}}"#;
    fixture.original(&package_worker(vec![1], manifest).unwrap());
    let original = configs[0]
        .verify(&fixture.root)
        .unwrap()
        .review_standalone(&db, false)
        .unwrap()
        .unwrap();
    let approve = |review: permissions::Review| {
        permissions::decide(
            &db,
            Decision {
                owner: review.owner,
                artifact: review.artifact,
                scope: review.scope,
                revision: review.revision,
                action: Action::Approve,
                optional: vec![],
                confirm_combinations: vec![],
            },
        )
        .unwrap()
    };
    approve(original);
    fs::write(fixture.root.join("original.sig"), b"invalid").unwrap();
    let replacement = package_worker(vec![2], manifest).unwrap();
    let path = fixture.publish(WORKER, "2.0.0", &replacement);
    let release = package
        .verify_release(&fs::read(path.join("latest.json")).unwrap())
        .unwrap();
    package.stage(&release, replacement).unwrap();
    assert!(package.install_with_policy(&release, &db).is_err());
    assert_eq!(package.verified_version().unwrap(), "1.9.0");
    let pending = permissions::list(&db)
        .unwrap()
        .into_iter()
        .find(|r| r.status == Status::Pending)
        .unwrap();
    assert!(pending.previous_grants.is_none());
    approve(pending);
    package.install_with_policy(&release, &db).unwrap();
    assert_eq!(package.verified_version().unwrap(), "2.0.0");
}

#[test]
fn direct_updates_cannot_remove_a_configured_request_before_first_launch() {
    let fixture = Fixture::new();
    let image = streaming_host_module_state::package_worker(
        b"configured worker".to_vec(),
        br#"{"version":2,"drivers":[],"privileges":{"level":"admin"}}"#,
    )
    .unwrap();
    fixture.original(&image);
    let config = crate::capture_plugins::packages(&fixture.root.join("capture.json")).unwrap();
    let package = config[0].update_package(&fixture.root).unwrap().unwrap();
    let path = fixture.publish(WORKER, "2.0.0", b"undeclared");
    let candidate = package
        .verify_release(&fs::read(path.join("latest.json")).unwrap())
        .unwrap();
    package.stage(&candidate, b"undeclared".to_vec()).unwrap();
    let error = package.install(&candidate).unwrap_err();
    assert!(error.is::<streaming_host_module_state::updates::PermissionRequired>());
    assert_eq!(package.verified_version().unwrap(), "1.9.0");
    assert_eq!(package.downloaded().unwrap(), Some(candidate));
}

#[test]
fn plugin_channels_are_independent_durable_and_reject_cached_previews_on_stable() {
    let fixture = Fixture::new();
    fixture.publish(BUNDLE_ID, "1.10.0", b"host");
    fixture.publish(WORKER, "1.11.0", b"worker");
    let folder = fixture.publish(WORKER, "1.12.0-rc.2", b"preview");
    let set =
        |channel: &str, revision| Some(json!({"id":WORKER,"channel":channel,"revision":revision}));
    let check = || Some(json!({"action":"check"}));
    {
        let (_admin, updates, mut client) = fixture.serve(&fixture.root);
        onboard(&mut client);
        client.json("POST", API, check());
        let first = settled(&client);
        assert_eq!(first["packages"][1]["available"], "1.11.0");
        assert!(
            client
                .call("PUT", API, set("nightly", 0))
                .0
                .starts_with("HTTP/1.1 400")
        );
        let saved = client.json("PUT", API, set("pre-release", 0));
        assert_eq!(saved["packages"][1]["channel"], "pre-release");
        assert_eq!(saved["packages"][0]["channel"], "stable");
        assert!(saved["packages"][1]["available"].is_null());
        assert!(
            client
                .call("PUT", API, set("stable", 0))
                .0
                .starts_with("HTTP/1.1 409")
        );
        client.json("PUT", API, Some(json!({"revision":1,"mode":"download"})));
        updates.tick_at(u64::MAX - 100000);
        let status = settled(&client);
        assert_eq!(status["packages"][1]["available"], "1.12.0-rc.2");
        assert_eq!(status["packages"][1]["downloaded"], true);
        assert_eq!(status["packages"][0]["available"], "1.10.0");
    }
    let (_admin, _updates, mut client) = fixture.serve(&fixture.root);
    client.login();
    let restored = settled(&client);
    assert_eq!(restored["packages"][1]["channel"], "pre-release");
    assert_eq!(restored["packages"][1]["downloaded"], true);
    let saved = client.json("PUT", API, set("stable", 2));
    assert_eq!(saved["mode"], "download");
    assert!(saved["packages"][1]["available"].is_null());
    assert!(
        client
            .call("POST", API, Some(json!({"id":WORKER,"action":"install"})))
            .0
            .starts_with("HTTP/1.1 409")
    );
    fs::copy(folder.join("pre-release.json"), folder.join("latest.json")).unwrap();
    client.json("POST", API, check());
    let status = settled(&client);
    assert_eq!(status["packages"][1]["error"], "metadata");
    assert!(status["packages"][1]["available"].is_null());
}
