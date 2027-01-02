//! Common TLS client for the loopback management test fixtures.
use super::*;
use serde_json::{Value, json};

pub(super) struct Client {
    pub(super) addr: SocketAddr,
    pub(super) pin: CertificateDer<'static>,
    pub(super) cookie: String,
    pub(super) csrf: String,
    pub(super) codes: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
}
impl Client {
    pub(super) fn call(&self, method: &str, path: &str, data: Option<Value>) -> (String, Vec<u8>) {
        let result = self.raw(method, path, data.clone(), "");
        if result.0.starts_with("HTTP/1.1 428") {
            if self.codes.borrow().len() == 1 && path != "/api/security/codes" {
                let rotated = self.json("POST", "/api/security/codes", Some(json!({})));
                *self.codes.borrow_mut() =
                    serde_json::from_value(rotated["ownerCodes"].clone()).unwrap();
            }
            let challenge: Value = serde_json::from_slice(&result.1).unwrap();
            let code = self
                .codes
                .borrow_mut()
                .pop()
                .expect("missing fixture owner code");
            let proof = format!(
                "X-Owner-Challenge: {}\r\nX-Owner-Code: {code}\r\n",
                challenge["challenge"].as_str().unwrap()
            );
            return self.raw(method, path, data, &proof);
        }
        if path == "/api/password"
            && let Ok(value) = serde_json::from_slice::<Value>(&result.1)
            && let Some(codes) = value.get("ownerCodes")
        {
            *self.codes.borrow_mut() = serde_json::from_value(codes.clone()).unwrap();
        }
        result
    }
    pub(super) fn raw(
        &self,
        method: &str,
        path: &str,
        data: Option<Value>,
        extra: &str,
    ) -> (String, Vec<u8>) {
        let body = data.map(|v| v.to_string()).unwrap_or_default();
        let request = format!(
            "{method} {path} HTTP/1.1\r\n{extra}Host: {}\r\nCookie: {}\r\nX-CSRF-Token: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            self.addr,
            self.cookie,
            self.csrf,
            body.len(),
            body
        );
        let bytes = request_tls(self.addr, &self.pin, None, request.as_bytes());
        let split = bytes.windows(4).position(|v| v == b"\r\n\r\n").unwrap();
        (
            String::from_utf8(bytes[..split].to_vec()).unwrap(),
            bytes[split + 4..].to_vec(),
        )
    }
    pub(super) fn json(&self, method: &str, path: &str, data: Option<Value>) -> Value {
        let (headers, body) = self.call(method, path, data);
        assert!(
            headers.starts_with("HTTP/1.1 200"),
            "{method} {path} {headers}: {}",
            String::from_utf8_lossy(&body)
        );
        serde_json::from_slice(&body).unwrap()
    }
    pub(super) fn login(&mut self) {
        self.csrf = self.json("GET", "/api/csrf-token", None)["csrf_token"]
            .as_str()
            .unwrap()
            .to_owned();
        let (headers, body) = self.call(
            "POST",
            "/api/auth/login",
            Some(json!({"username":"operator","password":"integration-test-password"})),
        );
        assert!(
            headers.starts_with("HTTP/1.1 200"),
            "{headers}: {}",
            String::from_utf8_lossy(&body)
        );
        self.cookie = headers
            .lines()
            .find_map(|line| {
                line.strip_prefix("Set-Cookie: ")
                    .or_else(|| line.strip_prefix("set-cookie: "))
            })
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        self.csrf = self.json("GET", "/api/csrf-token", None)["csrf_token"]
            .as_str()
            .unwrap()
            .to_owned();
    }
}

#[test]
fn console_shares_live_log_policy_receipts_and_export_with_the_host() {
    struct Directory(PathBuf);
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let db = Database::new();
    let path = db.0.with_extension("log-console");
    std::fs::create_dir(&path).unwrap();
    let dir = Directory(path);
    let assets = dir.0.join("web");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "test").unwrap();
    let logs = Arc::new(logging::LogStore::new(dir.0.join("store")).unwrap());
    let logger = logs.logger("fixture.capture").unwrap();
    logger.info("Before policy change").unwrap();
    logs.flush().unwrap();

    let pairing = Arc::new(Pairing::open_with_protected(&db.0, &db.1, |_| {}).unwrap());
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let mut grants = PluginNetworkGrants::default();
    grants.allow_tcp_listen(bind, [bind.ip()]);
    let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(32).unwrap()));
    let network = NetworkHost::new(audit, Arc::new(StderrEmergencyLog))
        .plugin_network("log-console-test", grants);
    let Some(admin) = crate::admin::test_console(AdminService::start_managed(
        pairing.clone(),
        Arc::new(TestVault::default()),
        &network,
        bind,
        &assets,
        0,
        AdminRuntime {
            logs: Some(logs.clone()),
            ..Default::default()
        },
    )) else {
        return;
    };
    let mut client = Client {
        addr: admin.local_addr(),
        pin: pairing.host.cert.clone(),
        cookie: String::new(),
        csrf: String::new(),
        codes: Default::default(),
    };
    client.csrf = client.json("GET", "/api/csrf-token", None)["csrf_token"]
        .as_str()
        .unwrap()
        .to_owned();
    client.json(
        "POST",
        "/api/password",
        Some(json!({
            "newUsername":"operator",
            "newPassword":"integration-test-password",
            "confirmNewPassword":"integration-test-password"
        })),
    );
    client.login();
    let changed = client.json("PATCH", "/api/config", Some(json!({"min_log_level":"off"})));
    assert_eq!(changed["appliedNow"], true);
    logger.info("Filtered ordinary event").unwrap();
    logger
        .record(&json!({
            "warning":"Screen offline",
            "operation":"capture",
            "reason":"Device unavailable",
            "action":"UseFallback",
            "outcome":"Switched displays",
            "audit_id":37
        }))
        .unwrap();
    logs.flush().unwrap();

    let tail = client.json(
        "GET",
        "/api/logs?format=json&plugin=fixture.capture&tail=1",
        None,
    );
    assert_eq!(tail["truncated"], true);
    assert_eq!(tail["healthy"], true);
    assert_eq!(tail["dropped"], 0);
    assert_eq!(tail["drop_scope"], "writer");
    assert_eq!(tail["records"].as_array().unwrap().len(), 1);
    assert_eq!(tail["records"][0]["audit_id"], 37);
    assert_eq!(tail["records"][0]["reason"], "Device unavailable");
    assert_eq!(tail["records"][0]["outcome"], "Switched displays");

    let (headers, bytes) = client.call(
        "GET",
        "/api/logs/export?format=json&plugin=fixture.capture",
        None,
    );
    assert!(headers.starts_with("HTTP/1.1 200") && headers.contains("application/x-ndjson"));
    let records: Vec<Value> = serde_json::Deserializer::from_slice(&bytes)
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["message"], "Before policy change");
    assert_eq!(records[1], tail["records"][0]);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires the embedding app's built console, local Chromium, Playwright and certutil"]
fn owner_passkey_browser() {
    // Run just this ignored test in its own process when supplying the
    // release-format fixture, since deployment selection is process-wide.
    if let Some(path) = std::env::var_os("STREAMING_TEST_OWNER_BUNDLE") {
        crate::install_host_data(
            br#"{"version":1,"pending":2}"#,
            std::fs::read(path).unwrap(),
        )
        .unwrap();
    }
    let db = Database::new();
    let vault = Arc::new(TestVault::default());
    let pairing = Arc::new(Pairing::open_with_protected(&db.0, vault.as_ref(), |_| {}).unwrap());
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let mut grants = PluginNetworkGrants::default();
    grants.allow_tcp_listen(bind, [bind.ip()]);
    let host = NetworkHost::new(
        Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(16).unwrap())),
        Arc::new(StderrEmergencyLog),
    );
    let network = host.plugin_network("owner-browser", grants);
    let web = crate::tests::app_web();
    let assets = std::env::var_os("STREAMING_WEB_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| web.join("dist"));
    let admin = AdminService::start(pairing.clone(), vault, &network, bind, &assets, 0).unwrap();
    let cert = db.0.with_extension("owner.der");
    std::fs::write(&cert, &pairing.host.cert).unwrap();
    let result = std::process::Command::new("node")
        .arg("scripts/owner-browser.mjs")
        .arg(format!("https://localhost:{}", admin.local_addr().port()))
        .arg(&cert)
        .current_dir(web)
        .status();
    std::fs::remove_file(cert).unwrap();
    assert!(result.unwrap().success());
}

#[test]
fn least_privilege_and_owner_approval_through_tls() {
    let db = Database::new();
    let vault = Arc::new(TestVault::default());
    let pairing = Arc::new(Pairing::open_with_protected(&db.0, vault.as_ref(), |_| {}).unwrap());
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let mut grants = PluginNetworkGrants::default();
    grants.allow_tcp_listen(bind, [bind.ip()]);
    let host = NetworkHost::new(
        Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(16).unwrap())),
        Arc::new(StderrEmergencyLog),
    );
    let network = host.plugin_network("owner-policy", grants);
    let assets = db.0.with_extension("owner-assets");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "fixture").unwrap();
    let Some(admin) = crate::admin::test_console(AdminService::start(
        pairing.clone(),
        vault.clone(),
        &network,
        bind,
        &assets,
        0,
    )) else {
        return;
    };
    let mut c = Client {
        addr: admin.local_addr(),
        pin: pairing.host.cert.clone(),
        cookie: String::new(),
        csrf: String::new(),
        codes: Default::default(),
    };
    c.csrf = c.json("GET", "/api/csrf-token", None)["csrf_token"]
        .as_str()
        .unwrap()
        .to_owned();
    c.json("POST","/api/password",Some(json!({"newUsername":"operator","newPassword":"integration-test-password","confirmNewPassword":"integration-test-password"})));
    c.login();
    let config = "/api/config";
    let routine = Some(json!({"max_bitrate":25000}));
    let policy = Some(json!({"upnp":true}));
    assert!(
        c.raw("PATCH", config, routine.clone(), "")
            .0
            .starts_with("HTTP/1.1 200")
    );
    assert!(
        c.raw("PATCH", config, policy.clone(), "")
            .0
            .starts_with("HTTP/1.1 428")
    );
    assert!(
        c.raw(
            "PATCH",
            config,
            Some(json!({"web_ui_access":"internet"})),
            ""
        )
        .0
        .starts_with("HTTP/1.1 403")
    );
    assert!(
        c.raw("PUT", "/api/plugins/permissions", Some(json!({})), "")
            .0
            .starts_with("HTTP/1.1 428")
    );
    assert!(
        c.raw("POST", "/api/apps", Some(json!({})), "")
            .0
            .starts_with("HTTP/1.1 428")
    );
    assert!(!AdminService::internet_ready(&pairing, vault.clone()).unwrap());
    let minted = c.json(
        "POST",
        "/api/token",
        Some(json!({"scopes":[{"path":config,"methods":["PATCH"]}]})),
    );
    let token = format!(
        "Authorization: Bearer {}\r\n",
        minted["token"].as_str().unwrap()
    );
    assert!(
        c.raw("PATCH", config, routine, &token)
            .0
            .starts_with("HTTP/1.1 200")
    );
    assert!(
        c.raw("PATCH", config, policy, &token)
            .0
            .starts_with("HTTP/1.1 403")
    );
    assert_eq!(c.json("GET", config, None)["upnp"], false);
    assert!(!pairing.network_options().unwrap().upnp);
    c.json("POST", "/api/security/revoke-all", Some(json!({})));
    assert!(c.raw("GET", config, None, "").0.starts_with("HTTP/1.1 401"));
    assert!(
        c.raw("PATCH", config, Some(json!({"max_bitrate":25000})), &token)
            .0
            .starts_with("HTTP/1.1 401")
    );
    drop(admin);
    std::fs::remove_dir_all(assets).unwrap();
}
