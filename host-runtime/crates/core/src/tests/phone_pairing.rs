use super::*;
use crate::identity::hash;
use serde_json::json;

fn serve(
    s: &mut Service,
    assets: &std::path::Path,
) -> Option<(AdminService, management::Client, SocketAddr)> {
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let mut grants = PluginNetworkGrants::default();
    grants.allow_tcp_listen(bind, [bind.ip()]);
    let network = NetworkHost::new(s.audit.clone(), Arc::new(StderrEmergencyLog))
        .plugin_network("phone-test", grants);
    let mut admin = crate::admin::test_console(AdminService::start(
        s.pairing.clone(),
        Arc::new(TestVault::default()),
        &network,
        bind,
        assets,
        s.server.http_addr().port(),
    ))?;
    assert_eq!(
        s.pairing
            .config
            .snapshot()
            .unwrap()
            .value
            .option("origin_web_ui_allowed"),
        Some(&json!("pc"))
    );
    let phone = admin
        .start_phone_pairing(&mut s.server, &network, bind)
        .unwrap();
    let client = setup(s, &admin);
    Some((admin, client, phone))
}

fn setup(s: &Service, admin: &AdminService) -> management::Client {
    let mut client = management::Client {
        addr: admin.local_addr(),
        pin: s.pairing.host.cert.clone(),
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
    client
}

fn hello(s: &Service, device: &Device, secret: &[u8; 32]) -> (String, [u8; 16]) {
    let digest = hash(&[
        b"Streaming-QR-v1",
        &hash(&[&s.pairing.host.cert]),
        &hash(&[&device.cert]),
        secret,
    ]);
    let salt: [u8; 16] = digest[..16].try_into().unwrap();
    (
        device
            .hello("test")
            .replace(&HEXLOWER.encode(&SALT), &HEXLOWER.encode(&salt)),
        salt,
    )
}

fn post(client: &management::Client, body: serde_json::Value) -> (String, serde_json::Value) {
    let body = body.to_string();
    let request = format!(
        "POST /api/pairing/qr HTTP/1.1\r\nHost: {0}\r\nOrigin: https://{0}\r\nCookie: {1}\r\nX-CSRF-Token: {2}\r\nContent-Type: application/json\r\nContent-Length: {3}\r\n\r\n{body}",
        client.addr,
        client.cookie,
        client.csrf,
        body.len()
    );
    let result = String::from_utf8(request_tls(
        client.addr,
        &client.pin,
        None,
        request.as_bytes(),
    ))
    .unwrap();
    let (headers, body) = result.split_once("\r\n\r\n").unwrap();
    (headers.to_owned(), serde_json::from_str(body).unwrap())
}

#[test]
fn phone_approval_requires_session_name_and_exact_pending_request() {
    let db = Database::new();
    let mut s = Service::open(&db);
    let device = Device::new();
    let assets = db.0.with_extension("qr-assets");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "test").unwrap();
    assert!(!http(&s.server, "/serverinfo").contains("PairingQR"));
    let Some((admin, mut browser, phone)) = serve(&mut s, &assets) else {
        return;
    };
    let info = http(&s.server, "/serverinfo");
    assert_eq!(field(&info, "PairingQRVersion"), "1");
    assert_eq!(field(&info, "PairingQRPort"), phone.port().to_string());
    assert_eq!(
        field(&info, "PairingQRCert"),
        HEXLOWER.encode(&hash(&[&s.pairing.host.cert]))
    );
    browser.addr = phone;
    let secret = [0x49; 32];
    let id = HEXLOWER.encode(&secret);
    let review = json!({"action":"review","request":id});
    assert!(post(&browser, review.clone()).0.starts_with("HTTP/1.1 401"));
    browser.addr = admin.local_addr();
    browser.login();
    assert_eq!(
        browser.json("GET", "/api/pairing/pending", None)["certificate_sha256"],
        field(&info, "PairingQRCert")
    );
    browser.addr = phone;
    assert!(
        browser
            .call("GET", "/api/config", None)
            .0
            .starts_with("HTTP/1.1 403")
    );
    assert!(
        browser
            .call("POST", "/api/password", Some(json!({})))
            .0
            .starts_with("HTTP/1.1 403")
    );
    assert!(
        browser
            .call("POST", "/api/pairing/qr", Some(review.clone()))
            .0
            .starts_with("HTTP/1.1 403")
    );
    let (path, salt) = hello(&s, &device, &secret);
    let server = &s.server;
    let first = thread::scope(|scope| {
        let pending = scope.spawn(|| http(server, &path));
        let ticket = s
            .approval
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .ticket;
        let mut phone_client = management::Client {
            addr: phone,
            pin: browser.pin.clone(),
            csrf: String::new(),
            cookie: String::new(),
            codes: Default::default(),
        };
        phone_client.csrf = phone_client.json("GET", "/api/csrf-token", None)["csrf_token"]
            .as_str()
            .unwrap()
            .to_owned();
        let login =
            json!({"username":"operator","password":"integration-test-password","request":id});
        let (headers, _) = phone_client.raw(
            "POST",
            "/api/auth/login",
            Some(login),
            &format!("Origin: https://{phone}\r\n"),
        );
        phone_client.cookie = headers
            .lines()
            .find_map(|v| v.strip_prefix("Set-Cookie: "))
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        phone_client.csrf = phone_client.json("GET", "/api/csrf-token", None)["csrf_token"]
            .as_str()
            .unwrap()
            .to_owned();
        browser.addr = admin.local_addr();
        let owner = &browser;
        let browser = &mut phone_client;
        assert_eq!(post(browser, review.clone()).1["ticket"], ticket);
        assert_eq!(post(browser, review.clone()).1["ticket"], ticket);
        assert!(!s.pairing.host.trusted(&device.cert).unwrap());
        let approve = json!({"action":"approve","request":id,"ticket":ticket,"name":"  Deck  "});
        for (key, value) in [
            ("name", json!(" ")),
            ("name", json!(null)),
            ("name", json!("x".repeat(129))),
            ("name", json!("x\n")),
            ("request", json!("00".repeat(32))),
            ("ticket", json!(ticket + 1)),
        ] {
            let mut invalid = approve.clone();
            invalid[key] = value;
            assert!(post(browser, invalid).0.starts_with("HTTP/1.1 4"));
        }
        let csrf = std::mem::take(&mut browser.csrf);
        assert!(post(browser, approve.clone()).0.starts_with("HTTP/1.1 400"));
        browser.csrf = csrf;
        assert!(post(browser, approve.clone()).0.starts_with("HTTP/1.1 403"));
        owner.json(
            "POST",
            "/api/security/phone",
            Some(json!({"ticket":ticket})),
        );
        assert_eq!(post(browser, approve.clone()).1["status"], true);
        assert!(!s.pairing.submit_named_pin(ticket, PIN, Some("Late")));
        assert!(post(browser, approve).0.starts_with("HTTP/1.1 403"));
        pending.join().unwrap()
    });
    assert_eq!(field(&first, "PairingQRApproved"), "1");
    let (pin, proof, matched) = continue_with_secret(&s, &device, first, &salt, &secret);
    assert!(matched);
    assert_eq!(
        field(
            &pair_command(&s.server, "clientpairingsecret", &proof),
            "paired"
        ),
        "1"
    );
    assert!(!s.pairing.host.trusted(&device.cert).unwrap());
    assert_eq!(
        field(&https(&s.server, &pin, Some(&device), CONFIRM), "paired"),
        "1"
    );
    assert!(s.pairing.host.trusted(&device.cert).unwrap());
    browser.addr = admin.local_addr();
    assert_eq!(
        browser.json("GET", "/api/clients/list", None)["named_certs"][0]["name"],
        "Deck"
    );
    drop(admin);
    std::fs::remove_dir_all(assets).unwrap();
}

#[test]
fn denial_and_pin_each_consume_the_same_request() {
    let db = Database::new();
    let s = Service::open(&db);
    let device = Device::new();
    let server = &s.server;
    for deny in [true, false] {
        let secret = [u8::from(deny); 32];
        let (path, salt) = hello(&s, &device, &secret);
        let first = thread::scope(|scope| {
            let pending = scope.spawn(|| http(server, &path));
            let ticket = s
                .approval
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .ticket;
            assert!(s.pairing.qr_request(&secret).is_some());
            if deny {
                assert!(s.pairing.decide_qr(ticket, &secret, None));
            } else {
                assert!(s.pairing.submit_pin(ticket, PIN));
            }
            assert!(s.pairing.qr_request(&secret).is_none());
            assert!(!s.pairing.decide_qr(ticket, &secret, Some("Late")));
            pending.join().unwrap()
        });
        if deny {
            assert!(!first.contains("<plaincert>"));
        } else {
            assert!(!first.contains("PairingQRApproved"));
            assert!(continue_with_secret(&s, &device, first, &salt, PIN.as_bytes()).2);
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires built web assets, Chromium and Playwright"]
fn phone_in_browser() {
    let db = Database::new();
    let mut s = Service::open(&db);
    let web = crate::tests::app_web();
    let assets = std::env::var_os("STREAMING_WEB_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| web.join("dist"));
    let (admin, _client, phone) = serve(&mut s, &assets).unwrap();
    let secret = [0x55; 32];
    let device = Device::new();
    let (path, _) = hello(&s, &device, &secret);
    let server = &s.server;
    thread::scope(|scope| {
        let pending = scope.spawn(|| server.serve_http().unwrap());
        let mut wire = socket(server.http_addr());
        write!(wire, "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let ticket = s
            .approval
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .ticket;
        let result = std::process::Command::new(web.join("node_modules/.bin/playwright"))
            .args(["test", "phone-pair.spec.ts", "--reporter=line", "--output"])
            .arg(db.0.with_extension("playwright"))
            .current_dir(&web)
            .env(
                "STREAMING_LOCAL_CONSOLE",
                format!("https://{}", admin.local_addr()),
            )
            .env(
                "STREAMING_PAIR_FIXTURE",
                format!("https://{phone}/pair/qr#{}", HEXLOWER.encode(&secret)),
            )
            .status();
        let unclaimed = s.pairing.decide_qr(ticket, &secret, None);
        pending.join().unwrap();
        assert!(result.unwrap().success());
        assert!(!unclaimed);
        let mut reply = String::new();
        wire.read_to_string(&mut reply).unwrap();
        assert_eq!(field(&reply, "PairingQRApproved"), "1");
    });
}

// Run only inside a disposable network namespace. Exercise the actual UI
// backend, QR encoder, optical decode, browser and final client-authenticated TLS.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires isolated lo, STREAMING_TEST_CLIENT, zbarimg and Chromium"]
fn client_phone_roundtrip() -> Result<(), Error> {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    let ip = Ipv4Addr::new(192, 168, 100, 100);
    let interfaces = if_addrs::get_if_addrs()?;
    assert!(interfaces.iter().all(|interface| interface.name == "lo"));
    assert!(interfaces.iter().any(|interface| interface.ip() == ip));
    let db = Database::new();
    let mut s = Service::open(&db);
    let bind = |port| SocketAddr::from((ip, port));
    let mut grants = PluginNetworkGrants::default();
    for port in [48984, 48989] {
        grants.allow_tcp_listen(bind(port), [ip.into()]);
    }
    // Only the client is listed. The browser connects from .101 on the
    // same subnet. The phone listener uses the production wildcard bind.
    let phone = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 48991));
    grants.allow_tcp_lan(phone, crate::lan_netmask, Some(&[ip.into()]));
    let local = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    grants.allow_tcp_listen(local, [local.ip()]);
    let host = NetworkHost::new(s.audit.clone(), Arc::new(StderrEmergencyLog));
    let network = host.plugin_network("pairing-test", grants);
    s.server = PairingService::bind(s.pairing.clone(), host, &network, bind(48989), bind(48984))?;
    let web = crate::tests::app_web();
    let assets = std::env::var_os("STREAMING_WEB_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| web.join("dist"));
    let mut admin = AdminService::start(
        s.pairing.clone(),
        Arc::new(TestVault::default()),
        &network,
        local,
        &assets,
        48989,
    )?;
    admin.start_phone_pairing(&mut s.server, &network, phone)?;
    // An unrelated private subnet must be refused before TLS. The same
    // listener must remain available to the real browser afterwards.
    let other = Ipv4Addr::new(192, 168, 101, 2);
    let fd = rustix::net::socket(
        rustix::net::AddressFamily::INET,
        rustix::net::SocketType::STREAM,
        None,
    )?;
    rustix::net::bind(&fd, &SocketAddr::from((other, 0)))?;
    rustix::net::connect(&fd, &bind(48991))?;
    let mut denied = TcpStream::from(fd);
    denied.set_read_timeout(Some(Duration::from_secs(2)))?;
    assert_eq!(denied.read(&mut [0])?, 0);
    assert!(s.audit.snapshot().unwrap().iter().any(|event| matches!(event.evidence,
        streaming_host_services::Evidence::Host(streaming_host_services::HostEvidence::PluginNetwork {
            operation: streaming_host_services::PluginNetworkOperation::AcceptTcp { peer: Some(addr), .. },
            finding: streaming_host_services::PluginNetworkFinding::GrantMissing, ..
        }) if addr.ip() == other
    )));
    let mut browser = setup(&s, &admin);
    let _listeners = s.server.start()?;
    let client = PathBuf::from(
        std::env::var_os("STREAMING_TEST_CLIENT").ok_or("set STREAMING_TEST_CLIENT")?,
    );
    let profiles = db.0.with_extension("qr-profiles");
    std::fs::create_dir(&profiles)?;
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(profiles.clone());
    let start = |profile: &str| {
        Command::new(&client)
            .args(["ui-pair-v1", "192.168.100.100:48989"])
            .env("XDG_CONFIG_HOME", profiles.join(profile))
            .stderr(Stdio::piped())
            .spawn()
    };
    let mut child = start("qr")?;
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let matrix = lines
        .by_ref()
        .map_while(Result::ok)
        .find_map(|line| line.strip_prefix("ui-pair-qr ").map(str::to_string))
        .ok_or("no QR prompt")?;
    let side = matrix.len().isqrt();
    let size = (side + 8) * 6;
    let mut image = format!("P5\n{size} {size}\n255\n").into_bytes();
    for y in 0..size {
        for x in 0..size {
            let module = 4..side + 4;
            let ink = module.contains(&(x / 6))
                && module.contains(&(y / 6))
                && matrix.as_bytes()[(y / 6 - 4) * side + x / 6 - 4] == b'1';
            image.push(if ink { 0 } else { 255 });
        }
    }
    let mut scanner = Command::new("zbarimg")
        .args(["--quiet", "--nodbus", "--raw", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    scanner.stdin.take().unwrap().write_all(&image)?;
    let result = scanner.wait_with_output()?;
    assert!(result.status.success());
    let link = String::from_utf8(result.stdout)?;
    assert!(link.starts_with("https://192.168.100.100:48991/pair/qr#"));
    let result = Command::new(web.join("node_modules/.bin/playwright"))
        .args(["test", "phone-pair.spec.ts", "--reporter=line", "--output"])
        .arg(db.0.with_extension("playwright"))
        .current_dir(&web)
        .env("STREAMING_PAIR_FIXTURE", link.trim())
        .status()?;
    if !result.success() {
        let _ = child.kill();
    }
    assert!(child.wait()?.success());
    assert!(result.success());
    assert!(s.audit.snapshot().unwrap().iter().any(|event| matches!(event.evidence,
        streaming_host_services::Evidence::Host(streaming_host_services::HostEvidence::PluginNetwork {
            operation: streaming_host_services::PluginNetworkOperation::AcceptTcp { local, peer: Some(addr) },
            finding: streaming_host_services::PluginNetworkFinding::GrantMatched, ..
        }) if local.port() == 48991 && addr.ip() == Ipv4Addr::new(192,168,100,101)
    )));
    browser.login();
    assert_eq!(
        browser.json("GET", "/api/clients/list", None)["named_certs"][0]["name"],
        "Living room Deck"
    );

    // With QR still advertised, a fresh client can choose the local PIN form.
    let _completed = s.approval.recv_timeout(Duration::from_secs(3))?;
    let mut child = start("pin")?;
    let request = s.approval.recv_timeout(Duration::from_secs(10))?;
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let pin = lines
        .by_ref()
        .map_while(Result::ok)
        .find_map(|line| {
            Some(
                line.strip_prefix("Enter PIN ")?
                    .split_whitespace()
                    .next()?
                    .to_owned(),
            )
        })
        .ok_or("missing PIN")?;
    assert!(
        lines
            .next()
            .ok_or("missing QR")??
            .starts_with("ui-pair-qr ")
    );
    let result = browser.json(
        "POST",
        "/api/pin",
        Some(json!({"ticket":request.ticket, "pin":pin, "name":"Manual client"})),
    );
    assert_eq!(result["status"], true);
    assert!(child.wait()?.success());
    let clients = browser.json("GET", "/api/clients/list", None);
    let paired = clients["named_certs"].as_array().unwrap();
    assert_eq!(paired.len(), 2);
    assert!(paired.iter().any(|entry| entry["name"] == "Manual client"));
    Ok(())
}

#[test]
fn phone_permission_is_independent_of_console_and_upnp() {
    let db = Database::new();
    let s = Service::open(&db);
    assert!(s.pairing.qr_allowed());
    s.pairing
        .config
        .save(
            &json!({"phone_pairing":false,"origin_web_ui_allowed":"lan","upnp":true}),
            false,
            None,
        )
        .unwrap();
    assert!(!s.pairing.qr_allowed());
}
