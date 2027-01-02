use super::*;
use crate::{
    tests::{Database, TestVault},
    web::complete_connection,
};
use std::{
    io::{self, Read, Write},
    net::Ipv4Addr,
    num::NonZeroUsize,
    sync::mpsc,
};
use streaming_host_sdk::logging::Diagnostic;
use streaming_host_services::{
    MemoryAuditRecorder, NetworkHost, PluginNetworkGrants, StderrEmergencyLog,
};

#[test]
fn management_tls_read_failure_is_not_a_malformed_request() {
    struct RejectedTls;
    impl Read for RejectedTls {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                rustls::Error::General("private TLS detail".into()),
            ))
        }
    }
    impl Write for RejectedTls {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            panic!("transport failure is not a management response")
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let db = Database::new();
    let protected = Arc::new(TestVault::default());
    let pairing =
        Arc::new(Pairing::open_with_protected(&db.0, protected.as_ref(), |_| {}).unwrap());
    let assets = db.0.with_extension("admin-assets");
    fs::create_dir(&assets).unwrap();
    fs::write(assets.join("index.html"), "test").unwrap();
    let host = NetworkHost::new(
        Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(16).unwrap())),
        Arc::new(StderrEmergencyLog),
    );
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let mut grants = PluginNetworkGrants::default();
    grants.allow_tcp_listen(bind, [Ipv4Addr::LOCALHOST.into()]);
    let network = host.plugin_network("management test", grants);
    let Some(admin) = crate::admin::test_console(AdminService::start(
        pairing, protected, &network, bind, &assets, 0,
    )) else {
        return;
    };

    let (send, warnings) = mpsc::channel();
    let logger = Logger::with_diagnostics(move |record| {
        if let Diagnostic::Warning(w) = record {
            send.send(w.clone()).unwrap();
        }
        Ok(())
    });
    let result = admin.console.serve(
        Box::new(RejectedTls),
        &logger,
        None,
        Ipv4Addr::LOCALHOST.into(),
    );
    let error = complete_connection(&logger, result).unwrap_err();
    let error = error.downcast_ref::<io::Error>().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.get_ref().unwrap().is::<rustls::Error>());
    let warning = warnings.try_recv().unwrap();
    assert_eq!(warning.operation, "web.connection");
    assert_eq!(warning.reason, "TLS handshake or record processing failed");
    assert!(warnings.try_recv().is_err());

    drop(admin);
    fs::remove_dir_all(assets).unwrap();
}

#[test]
fn admitted_lan_browser_is_limited_and_does_not_inherit_owner_authority() {
    use auth::{Audience, Role, SessionPolicy, cookie_id};
    let db = Database::new();
    let vault = Arc::new(TestVault::default());
    let pairing = Arc::new(
        Pairing::open_with_protected(&db.0, vault.as_ref(), |_| {})
            .unwrap()
            .with_console_preferences("fixture.one", &["gain"])
            .with_console_preferences("fixture.two", &["label"]),
    );
    let assets = db.0.with_extension("limited");
    fs::create_dir(&assets).unwrap();
    fs::write(assets.join("index.html"), "test").unwrap();
    let host = NetworkHost::new(
        Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(16).unwrap())),
        Arc::new(StderrEmergencyLog),
    );
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let mut grants = PluginNetworkGrants::default();
    grants.allow_tcp_listen(bind, [bind.ip()]);
    let network = host.plugin_network("limited console test", grants);
    let Some(service) = crate::admin::test_console(AdminService::start(
        pairing, vault, &network, bind, &assets, 0,
    )) else {
        return;
    };
    let console = &service.console;
    let peer = "192.0.2.4".parse().unwrap();
    let audience = Audience {
        role: Role::Lan,
        peer: Some(peer),
        host: format!("192.0.2.3:{}", service.addr.port()),
    };
    let password = "dedicated laboratory credential";
    console
        .auth
        .password(
            false,
            &json!({"newUsername":"operator","newPassword":password,"confirmNewPassword":password}),
        )
        .unwrap();
    let cookie = console
        .auth
        .login(
            "operator",
            password,
            "",
            "fixture",
            SessionPolicy {
                audience: audience.clone(),
                remember: false,
                ttl: 3600,
                pairing_only: false,
            },
        )
        .unwrap();
    let id = cookie_id(&cookie);
    let (_, session, _) = console.auth.context(id, &audience).unwrap();
    assert!(session);
    let check = |method: &str, path: &str, body: Value| {
        let body = body.to_string();
        let bytes = format!(
            "{method} {path} HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let request = Request::read(bytes.as_bytes()).unwrap().unwrap();
        console.guarded(
            &request,
            &audience,
            peer,
            guard::Authentication {
                session,
                bearer: false,
                configured: true,
            },
            id,
        )
    };
    for (method, path, body) in [
        (
            "PATCH",
            "/api/config",
            json!({"locale":"es","max_bitrate":20000}),
        ),
        (
            "PUT",
            "/api/plugins/settings/fixture.one",
            json!({"values":{"gain":1}}),
        ),
        (
            "PUT",
            "/api/plugins/settings/fixture.two",
            json!({"values":{"label":"test"}}),
        ),
    ] {
        assert!(matches!(
            check(method, path, body),
            Ok(guard::Gate::Allowed(_))
        ))
    }
    for (method, path, body) in [
        (
            "PUT",
            "/api/plugins/settings/fixture.two",
            json!({"values":{"gain":1}}),
        ),
        (
            "PUT",
            "/api/plugins/settings/fixture.one",
            json!({"values":{"gain":1,"access":true}}),
        ),
        ("PATCH", "/api/config", json!({"locale":"es","upnp":true})),
        ("POST", "/api/apps/launch", json!({})),
        ("POST", "/api/pin", json!({})),
        ("POST", "/api/clients/update", json!({})),
        ("POST", "/api/token", json!({})),
        ("PUT", "/api/plugins/permissions", json!({})),
        ("POST", "/api/core-updates", json!({"action":"policy"})),
        ("POST", "/api/security/enroll", json!({})),
        ("POST", "/api/security/recover", json!({})),
    ] {
        assert!(matches!(
            check(method, path, body),
            Err(Fault::OwnerRequired)
        ))
    }
    // Give a transport the *entire* legitimate local browser session.
    // The broker must still require independent proof for a sensitive write.
    use transport::protocol::{Call, Operation};
    let local = Audience {
        role: Role::Local,
        peer: Some(bind.ip()),
        host: service.addr.to_string(),
    };
    let cookie = console
        .auth
        .login(
            "operator",
            password,
            "",
            "fixture",
            SessionPolicy {
                audience: local.clone(),
                remember: false,
                ttl: 3600,
                pairing_only: false,
            },
        )
        .unwrap();
    let id = cookie_id(&cookie);
    let (_, valid, csrf) = console.auth.context(id, &local).unwrap();
    assert!(valid);
    let mut moved = local.clone();
    moved.peer = Some("127.0.0.2".parse().unwrap());
    assert!(!console.auth.context(id, &moved).unwrap().1);
    let invoke = |operation, value: Value| {
        let body = serde_json::to_vec(&value).unwrap();
        let call = Call {
            operation,
            length: body.len(),
            query: String::new(),
            headers: [
                ("host".into(), local.host.clone()),
                ("cookie".into(), cookie.clone()),
                ("content-type".into(), "application/json".into()),
                ("x-csrf-token".into(), csrf.clone()),
            ]
            .into(),
        };
        let ipc = serde_json::to_vec(&call).unwrap();
        let req = transport::validated(serde_json::from_slice(&ipc).unwrap(), body).unwrap();
        console.management(&req, None, bind.ip())
    };
    assert!(
        invoke(Operation::PatchConfig, json!({"locale":"es"}))
            .unwrap()
            .status
            .starts_with("200")
    );
    for (operation, data) in [
        (Operation::PostAppsLaunch, json!({})),
        (Operation::PatchConfig, json!({"upnp":true})),
        (Operation::PostPin, json!({})),
    ] {
        assert!(invoke(operation, data).unwrap().status.starts_with("428"));
    }
    console.auth.logout(id).unwrap();
    assert!(invoke(Operation::PatchConfig, json!({"locale":"fr"})).is_err());
    // Machine-issued recovery is separate from the user's saved codes.
    // Exercise the same typed broker and real account store, substituting
    // only the OS-owned file/registry value for this test thread.
    let (_, _, recovery_csrf) = console.auth.context("", &local).unwrap();
    let recover = |challenge: &str, code: &str, account: &str| {
        let body = serde_json::to_vec(
            &json!({"newUsername":account,"newPassword":password,"confirmNewPassword":password}),
        )
        .unwrap();
        let call = Call {
            operation: Operation::PostSecurityRecover,
            length: body.len(),
            query: String::new(),
            headers: [
                ("host".into(), local.host.clone()),
                ("content-type".into(), "application/json".into()),
                ("x-csrf-token".into(), recovery_csrf.clone()),
                ("x-owner-challenge".into(), challenge.into()),
                ("x-owner-code".into(), code.into()),
            ]
            .into(),
        };
        let req = transport::validated(call, body).unwrap();
        console.management(&req, None, bind.ip())
    };
    let next = || {
        let reply = recover("", "", "successor").unwrap();
        assert!(reply.status.starts_with("428"));
        serde_json::from_slice::<Value>(&reply.body).unwrap()["challenge"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let code = "c".repeat(32);
    let approve = |challenge: &str, user: &str| {
        let hash = |s: &str| {
            data_encoding::HEXLOWER.encode(
                aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, s.as_bytes()).as_ref(),
            )
        };
        let value = format!(
            "recover-owner-v1\n{challenge}\n{}\n{}\n",
            hash(user),
            hash(&code)
        );
        operator::MACHINE_RECORD.set(Some(value.into_bytes()));
    };
    let ticket = next();
    approve(&ticket, "other");
    assert!(matches!(
        recover(&ticket, &code, "successor"),
        Err(Fault::ProofFailed)
    ));
    let ticket = next();
    approve(&ticket, "successor");
    operator::MACHINE_RECORD.set(None);
    assert!(matches!(
        recover(&ticket, &code, "successor"),
        Err(Fault::ProofFailed)
    ));
    let ticket = next();
    approve(&ticket, "successor");
    assert!(matches!(
        recover(&ticket, &code, "different"),
        Err(Fault::ProofFailed)
    ));
    let ticket = next();
    approve(&ticket, "successor");
    let recovered = recover(&ticket, &code, "successor").unwrap();
    assert!(recovered.status.starts_with("200"));
    assert_eq!(
        serde_json::from_slice::<Value>(&recovered.body).unwrap()["ownerCodes"]
            .as_array()
            .unwrap()
            .len(),
        32
    );
    assert!(matches!(
        recover(&ticket, &code, "successor"),
        Err(Fault::ProofFailed)
    ));
    let ticket = next();
    approve(&ticket, "successor");
    assert!(matches!(
        recover(&ticket, &code, "successor"),
        Err(Fault::ProofFailed)
    ));
    operator::MACHINE_RECORD.set(None);
    drop(service);
    fs::remove_dir_all(assets).unwrap();
}
