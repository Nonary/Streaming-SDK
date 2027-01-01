//! Exercise the registered provider through the normal paired web service.
use super::*;
use serde_json::{Value, json};
use std::sync::Mutex;
use streaming_host_apollo as compat;
use streaming_host_sdk::{
    client::ServiceGrant, state::config::ConfigRecord, stream::ProviderResult,
};
use streaming_redirection::clipboard::{Clipboard, TextAction, TextService};

const ARTEMIS: &str =
    "uniqueid=abc&devicename=My%20Device&uuid=054a8513-7858-4df4-a032-f98d8011b755";
const APP: &str = "effa5c41-a725-4dfe-8cea-74f94b690b7c";
const CREDENTIALS: &str = "rikey=81818181818181818181818181818181&rikeyid=-7&localAudioPlayMode=0";
const CLIP: &str = "/actions/clipboard?type=text";

#[derive(Default)]
struct Desktop(Mutex<String>);
impl Clipboard for Desktop {
    fn available(&self) -> bool {
        true
    }
    fn transfer(&self, action: TextAction<'_>) -> ProviderResult<String> {
        let mut text = self.0.lock().unwrap();
        match action {
            TextAction::Read if *text == "offline" => Err("desktop unavailable".into()),
            TextAction::Read => Ok(text.clone()),
            TextAction::Write(s) => {
                *text = s.into();
                Ok(String::new())
            }
        }
    }
}

fn configured(pairing: Pairing) -> (Pairing, String) {
    #[cfg(target_os = "linux")]
    if let Some(worker) = std::env::var_os("VIBESHINE_TEST_APOLLO_WORKER") {
        return super::client_protocol::signed::install(pairing, &worker, compat::MODULE_ID, false);
    }
    (
        pairing
            .with_client_protocol(compat::MODULE_ID, compat::Apollo)
            .unwrap(),
        compat::MODULE_ID.into(),
    )
}

pub(crate) fn install(pairing: Pairing) -> Pairing {
    configured(pairing).0
}

fn service(db: &Database) -> Service {
    service_with(db, std::convert::identity)
}

fn service_with(db: &Database, extensions: impl FnOnce(Pairing) -> Pairing) -> Service {
    let mut s = Service::configure(db, |pairing| {
        let (pairing, owner) = configured(pairing);
        extensions(
            pairing
                .with_client_service(
                    TextService(Desktop::default()),
                    [ServiceGrant::new(owner, &["read", "write"])],
                )
                .unwrap(),
        )
    });
    s.enable_streaming();
    s
}

fn policy(s: &Service, device: &Device, perm: u32) {
    let id = HEXLOWER.encode(&crate::identity::hash(&[&device.cert]));
    let key = format!("client-settings/{id}");
    let profile = json!({"enabled":true,"name":"My Device","perm":perm});
    s.pairing
        .update_client(
            &device.cert,
            true,
            s.pairing.protocol.grants(&profile),
            || {
                s.pairing
                    .host
                    .records
                    .put(&key, profile.to_string().as_bytes())
            },
        )
        .unwrap();
}

fn settings(s: &Service, edits: Value) {
    configure_plugin(&s.pairing, edits)
}

pub(crate) fn configure_plugin(pairing: &Pairing, edits: Value) {
    let provider = pairing.protocol.console()["provider"]
        .as_str()
        .unwrap()
        .to_owned();
    let registry = pairing.plugin_settings();
    let catalog = serde_json::to_value(registry.catalog().unwrap()).unwrap();
    let entry = catalog
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == provider)
        .unwrap();
    registry
        .save(
            &provider,
            entry["revision"].as_u64().unwrap(),
            serde_json::from_value(edits).unwrap(),
        )
        .unwrap();
}

fn tls(s: &Service, device: &Device, target: &str) -> String {
    https(&s.server, &s.pairing.host.cert, Some(device), target)
}

fn raw(s: &Service, device: &Device, request: &[u8]) -> Vec<u8> {
    let service = &s.server;
    thread::scope(|scope| {
        let server = scope.spawn(|| service.serve_https().unwrap());
        let bytes = request_tls(
            s.server.https_addr(),
            &s.pairing.host.cert,
            Some(device),
            request,
        );
        server.join().unwrap();
        bytes
    })
}

fn write(s: &Service, device: &Device, body: &[u8]) -> String {
    let mut message = format!(
        "POST {CLIP} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    message.extend_from_slice(body);
    String::from_utf8(raw(s, device, &message)).unwrap()
}

#[test]
fn auto_discovery_uses_the_authenticated_certificate_and_survives_restart() {
    let db = Database::new();
    let device = Device::new();
    let other = Device::new();
    let s = service(&db);
    for d in [&device, &other] {
        s.pairing.host.trust(&d.cert, Some("My Device")).unwrap();
    }
    let public = http(&s.server, &format!("/serverinfo?{ARTEMIS}"));
    assert_eq!(field(&public, "Permission"), "0");
    assert!(!public.contains("ServerCommand"));
    let native = tls(&s, &device, "/serverinfo");
    assert!(!native.contains("<Permission>"));
    assert_eq!(field(&native, "state"), "STREAMING_SERVER_FREE");
    assert!(!tls(&s, &device, "/applist").contains("<IDX>"));
    let query = format!("/serverinfo?{ARTEMIS}");
    let info = tls(&s, &device, &query);
    assert_eq!(field(&info, "PairStatus"), "1");
    assert_eq!(field(&info, "VirtualDisplayCapable"), "true");
    assert_eq!(field(&info, "ServerCodecModeSupport"), "1");
    assert_eq!(
        field(&info, "Permission").parse::<u32>().unwrap() & compat::LAUNCH,
        compat::LAUNCH
    );
    assert!(tls(&s, &device, &format!("/applist?{ARTEMIS}")).contains(compat::DESKTOP_UUID));
    let tile = |id| {
        let reply = raw(&s,&device, format!("GET /appasset?appid={id}&AssetType=2&AssetIdx=0&{ARTEMIS} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes());
        let split = reply.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        assert!(reply.starts_with(b"HTTP/1.1 200"));
        let bytes = &reply[split + 4..];
        assert_eq!(bytes, compat::tile_png(id).unwrap());
        let image = image::load_from_memory(bytes).unwrap();
        assert_eq!((image.width(), image.height()), (300, 420));
    };
    tile(compat::DESKTOP);
    // A stock client may send a model. It does not persist detection.
    assert!(!tls(&s, &device, "/serverinfo").contains("<Permission>"));
    let launch = format!(
        "/launch?appuuid={}&mode=1280x720x59940&scaleFactor=125&{CREDENTIALS}",
        compat::DESKTOP_UUID
    );
    let reply = tls(&s, &device, &launch);
    assert_eq!(field(&reply, "gamesession"), "1");
    assert!(field(&reply, "sessionUrl0").starts_with("rtspenc://127.0.0.1:"));
    assert_eq!(field(&tls(&s, &device, "/cancel"), "cancel"), "1");
    assert!(tls(&s, &device, "/serverinfo").contains("<Permission>"));
    assert!(!tls(&s, &other, "/serverinfo").contains("<Permission>"));
    drop(s);
    let s = service(&db);
    assert!(tls(&s, &device, "/applist").contains(compat::DESKTOP_UUID));
    settings(&s, json!({"mode":"disabled"}));
    assert!(!tls(&s, &device, &query).contains("<Permission>"));
    assert!(tls(&s, &device, CLIP).starts_with("HTTP/1.1 404"));
    settings(&s, json!({"mode":"enabled","input_only":true}));
    assert!(tls(&s, &other, "/applist").contains(compat::INPUT_UUID));
    let art = raw(
        &s,
        &other,
        format!(
            "GET /appasset?appid={} HTTP/1.1\r\nHost: localhost\r\n\r\n",
            compat::INPUT
        )
        .as_bytes(),
    );
    assert!(art.ends_with(compat::tile_png(compat::INPUT).unwrap()));
    assert!(!tls(&s, &other, "/applist").contains(compat::TERMINATE_UUID));
    s.pairing.forget(&device.cert).unwrap();
    s.pairing.host.trust(&device.cert, None).unwrap();
    settings(&s, json!({"mode":"auto"}));
    assert!(!tls(&s, &device, "/serverinfo").contains("<Permission>"));
}

#[test]
fn uuid_selects_the_real_catalog_and_failures_leave_another_pairing_usable() {
    let db = Database::new();
    let s = service(&db);
    let owner = Device::new();
    let restricted = Device::new();
    for d in [&owner, &restricted] {
        s.pairing.host.trust(&d.cert, None).unwrap();
    }
    policy(&s, &owner, compat::SUPPORTED);
    policy(&s, &restricted, compat::LIST);
    settings(
        &s,
        json!({"mode":"enabled","server_commands":r#"[{"name":"A & B","cmd":"host-only"}]"#}),
    );
    let info = tls(&s, &owner, "/serverinfo");
    assert_eq!(field(&info, "ServerCommand"), "A &amp; B");
    assert!(!info.contains("host-only"));
    assert!(!tls(&s, &restricted, "/serverinfo").contains("<ServerCommand>"));
    let key = format!("library/covers/{}", "a".repeat(64));
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(5, 7)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    s.pairing.host.records.put(&key, &png.into_inner()).unwrap();
    ConfigRecord::<Vec<Value>>::new(s.pairing.host.records.clone(),"library/apps-v1").unwrap()
        .update(None,|_|Ok(vec![json!({"uuid":APP,"name":"My & Game","cmd":"test","image-path":key,"scale-factor":150})])).unwrap();
    let list = tls(&s, &restricted, "/applist");
    assert!(list.contains("My &amp; Game"));
    let (_, app) = list.split_once(&format!("<UUID>{APP}</UUID>")).unwrap();
    let id = field(app, "ID");
    assert_eq!(field(app, "IDX"), "1");
    let asset = raw(
        &s,
        &owner,
        format!(
            "GET /appasset?appuuid={APP}&AssetType=2&AssetIdx=0 HTTP/1.1\r\nHost: localhost\r\n\r\n"
        )
        .as_bytes(),
    );
    let split = asset.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    assert_eq!(
        image::load_from_memory(&asset[split + 4..])
            .unwrap()
            .width(),
        5
    );
    // Artemis ShortcutTrampoline sends -1 for an application identified by UUID.
    for ids in [
        "appid=-1",
        "appid=-1&appuuid=bad",
        "appid=-2&appuuid=effa5c41-a725-4dfe-8cea-74f94b690b7c",
    ] {
        let invalid = format!("/launch?{ids}&mode=1280x720x60&{CREDENTIALS}");
        assert_audited(
            &s,
            &tls(&s, &owner, &invalid),
            400,
            ReasonCode::HttpInvalidRequest,
        );
    }
    let launch = format!("/launch?appuuid={APP}&mode=1280x720x59.94&scaleFactor=75&{CREDENTIALS}");
    assert_audited(
        &s,
        &tls(&s, &owner, &format!("{launch}&appid=1")),
        404,
        ReasonCode::StreamTargetUnavailable,
    );
    assert_audited(
        &s,
        &tls(&s, &restricted, &format!("{launch}&appid=-1")),
        403,
        ReasonCode::AuthorizationDenied,
    );
    assert_eq!(
        field(
            &tls(&s, &owner, &format!("{launch}&appid={id}")),
            "gamesession"
        ),
        "1"
    );
    assert_audited(
        &s,
        &tls(&s, &restricted, "/cancel"),
        403,
        ReasonCode::AuthorizationDenied,
    );
    let sessions = s.server.handler.sessions.as_ref().unwrap();
    let live = sessions.connect_fixture();
    let session = sessions.connected(&owner.cert).unwrap();
    assert_eq!(session.environment["APOLLO_CLIENT_WIDTH"], "1920");
    assert_eq!(session.environment["APOLLO_CLIENT_FPS"], "59.940");
    assert_eq!(
        field(&tls(&s, &owner, "/serverinfo"), "currentgameuuid"),
        APP
    );
    assert_eq!(field(&tls(&s, &owner, "/serverinfo"), "currentgame"), id);
    drop(live);
    assert!(!session.live());
    policy(&s, &restricted, 0);
    let list = tls(&s, &restricted, "/applist");
    assert!(list.contains("Permission Denied") && !list.contains(APP));
    assert_audited(
        &s,
        &tls(&s, &restricted, &format!("/appasset?appuuid={APP}")),
        403,
        ReasonCode::AuthorizationDenied,
    );
    assert_eq!(
        field(
            &tls(&s, &owner, &format!("{launch}&appid=-1")),
            "gamesession"
        ),
        "1"
    );
    assert_eq!(
        field(
            &tls(&s, &owner, &format!("/cancel?appuuid={APP}")),
            "cancel"
        ),
        "1"
    );
}

#[test]
fn additional_device_rules_apply_to_discovery_actions_and_both_ways_to_quit() {
    use streaming_host_sdk::client::{self as api, Protocol, operations};
    use streaming_host_sdk::settings::{Field, FieldKind, Schema};
    struct Site;
    impl Protocol for Site {
        fn manifest(&self) -> api::Manifest {
            let mut m = api::Manifest::default();
            m.device.schema = Some(
                Schema::from_fields(
                    "Site access",
                    [Field::new(
                        "site_access",
                        "Extra privileges",
                        FieldKind::Boolean { default: false },
                    )],
                )
                .unwrap(),
            );
            for operation in [
                "text.write",
                operations::CANCEL,
                operations::RESUME,
                operations::INPUT,
            ] {
                m.device.rules.push(api::Rule {
                    operation: operation.into(),
                    field: "site_access".into(),
                    require: api::Check::Equals(true.into()),
                });
            }
            m
        }
    }
    let db = Database::new();
    let s = service_with(&db, |p| {
        p.with_client_extension("example.site", Site).unwrap()
    });
    settings(&s, json!({"mode":"enabled","input_only":true}));
    let device = Device::new();
    s.pairing.host.trust(&device.cert, None).unwrap();
    let edit = |approved| {
        super::client_protocol::save(
            &s,
            &device,
            json!({
                "perm":compat::NATIVE|compat::READ_TEXT|compat::WRITE_TEXT, "site_access":approved
            }),
        )
    };
    let advertised = || {
        field(&tls(&s, &device, "/serverinfo"), "Permission")
            .parse::<u32>()
            .unwrap()
            & (compat::READ_TEXT | compat::WRITE_TEXT)
    };
    edit(false);
    assert_eq!(advertised(), compat::READ_TEXT);
    let launch = |uuid| format!("/launch?appuuid={uuid}&mode=1280x720x60&{CREDENTIALS}");
    assert_eq!(
        field(
            &tls(&s, &device, &launch(compat::DESKTOP_UUID)),
            "gamesession"
        ),
        "1"
    );
    let sessions = s.server.handler.sessions.as_ref().unwrap();
    let live = sessions.connect_fixture();
    assert_audited(
        &s,
        &write(&s, &device, b"denied"),
        401,
        ReasonCode::AuthorizationDenied,
    );
    assert!(tls(&s, &device, CLIP).ends_with("\r\n\r\n"));
    edit(true);
    assert_eq!(advertised(), compat::READ_TEXT | compat::WRITE_TEXT);
    assert!(write(&s, &device, b"confirmed").starts_with("HTTP/1.1 200"));
    assert!(tls(&s, &device, CLIP).ends_with("\r\n\r\nconfirmed"));
    live.pause();
    edit(false);
    for request in [
        "/cancel".to_owned(),
        launch(compat::TERMINATE_UUID),
        launch(compat::INPUT_UUID),
        launch(compat::DESKTOP_UUID),
        format!("/resume?appid=0&mode=1280x720x60&{CREDENTIALS}"),
    ] {
        s.assert_denial(&tls(&s, &device, &request), ReasonCode::AuthorizationDenied);
        assert_eq!(sessions.current_app(), Some(1));
    }
    edit(true);
    assert_eq!(
        field(
            &tls(&s, &device, &launch(compat::DESKTOP_UUID)),
            "gamesession"
        ),
        "1"
    );
    sessions.pause_fixture(false);
    assert!(tls(&s, &device, &launch(compat::TERMINATE_UUID)).contains("status_code=\"410\""));
    assert_eq!(sessions.current_app(), None);
}

#[test]
#[ignore = "uses the real clipboard of a disposable desktop"]
fn paired_clipboard_route_roundtrips_through_the_separate_desktop_service() {
    use streaming_redirection::clipboard::{Desktop as SystemClipboard, READ, WRITE};
    assert_eq!(
        std::env::var("STREAMING_DISPOSABLE_CLIPBOARD").as_deref(),
        Ok("1")
    );
    assert!(SystemClipboard.available());
    let db = Database::new();
    let mut s = Service::configure(&db, |p| {
        let (p, owner) = configured(p);
        p.with_client_service(
            TextService(SystemClipboard),
            [ServiceGrant::new(owner, &[READ, WRITE])],
        )
        .unwrap()
    });
    s.enable_streaming();
    let device = Device::new();
    s.pairing.host.trust(&device.cert, None).unwrap();
    policy(
        &s,
        &device,
        compat::NATIVE | compat::READ_TEXT | compat::WRITE_TEXT,
    );
    let launch = format!("/launch?appid=1&mode=1280x720x60&{CREDENTIALS}");
    assert_eq!(field(&tls(&s, &device, &launch), "gamesession"), "1");
    let live = s
        .server
        .handler
        .sessions
        .as_ref()
        .unwrap()
        .connect_fixture();
    let sample = "日本語 🎮\r\nhello <&> + %20";
    assert!(write(&s, &device, sample.as_bytes()).starts_with("HTTP/1.1 200"));
    assert_eq!(SystemClipboard.transfer(TextAction::Read).unwrap(), sample);
    let local = "Updated locally ✓";
    SystemClipboard.transfer(TextAction::Write(local)).unwrap();
    let response = tls(&s, &device, CLIP);
    assert_eq!(response.split_once("\r\n\r\n").unwrap().1, local);
    policy(&s, &device, compat::NATIVE | compat::READ_TEXT);
    assert_audited(
        &s,
        &write(&s, &device, b"skipped"),
        401,
        ReasonCode::AuthorizationDenied,
    );
    assert_eq!(SystemClipboard.transfer(TextAction::Read).unwrap(), local);
    live.pause();
    assert_audited(
        &s,
        &tls(&s, &device, CLIP),
        403,
        ReasonCode::AuthorizationDenied,
    );
    SystemClipboard.transfer(TextAction::Write("")).unwrap();
}

#[test]
fn clipboard_is_raw_bounded_and_bound_to_the_connected_generation() {
    let db = Database::new();
    let s = service(&db);
    let owner = Device::new();
    let other = Device::new();
    for device in [&owner, &other] {
        s.pairing.host.trust(&device.cert, None).unwrap();
    }
    assert_audited(
        &s,
        &http(&s.server, CLIP),
        401,
        ReasonCode::EncryptionRequired,
    );
    assert_audited(
        &s,
        &tls(&s, &other, CLIP),
        401,
        ReasonCode::AuthorizationDenied,
    );
    let grants = compat::NATIVE | compat::WRITE_TEXT | compat::READ_TEXT;
    policy(&s, &owner, grants);
    policy(&s, &other, grants);
    let launch = format!("/launch?appid=1&mode=1280x720x60&{CREDENTIALS}");
    assert_eq!(field(&tls(&s, &owner, &launch), "gamesession"), "1");
    assert_audited(
        &s,
        &tls(&s, &owner, CLIP),
        403,
        ReasonCode::AuthorizationDenied,
    );
    let sessions = s.server.handler.sessions.as_ref().unwrap();
    let live = sessions.connect_fixture();
    assert_audited(
        &s,
        &tls(&s, &other, CLIP),
        403,
        ReasonCode::AuthorizationDenied,
    );
    assert!(write(&s, &owner, b"\xff").starts_with("HTTP/1.1 400"));
    assert!(write(&s, &owner, b"two\0strings").starts_with("HTTP/1.1 400"));
    assert!(write(&s, &owner, b"offline").starts_with("HTTP/1.1 200"));
    assert!(tls(&s, &owner, CLIP).starts_with("HTTP/1.1 500"));
    let sample = "αβ\n<&>hello + %20\r\n";
    let ack = write(&s, &owner, sample.as_bytes());
    assert!(ack.starts_with("HTTP/1.1 200") && ack.ends_with("\r\n\r\n"));
    let read = tls(&s, &owner, CLIP);
    assert_eq!(read.split_once("\r\n\r\n").unwrap().1, sample);
    assert!(read.contains("Cache-Control: no-store"));
    policy(&s, &owner, compat::VIEW | compat::READ_TEXT);
    assert_audited(
        &s,
        &write(&s, &owner, b"denied"),
        401,
        ReasonCode::AuthorizationDenied,
    );
    assert_eq!(
        tls(&s, &owner, CLIP).split_once("\r\n\r\n").unwrap().1,
        sample
    );
    for header in [
        "Content-Length: 1048577",
        "Content-Length: 0\r\nContent-Length: 0",
        "Transfer-Encoding: chunked",
    ] {
        let reply = raw(
            &s,
            &owner,
            format!("POST {CLIP} HTTP/1.1\r\n{header}\r\n\r\n").as_bytes(),
        );
        assert_audited(
            &s,
            std::str::from_utf8(&reply).unwrap(),
            400,
            ReasonCode::HttpInvalidRequest,
        );
    }
    let session = sessions.connected(&owner.cert).unwrap();
    policy(&s, &owner, compat::LIST);
    assert!(!session.live());
    assert!(
        s.audit
            .snapshot()
            .unwrap()
            .iter()
            .any(|e| e.target.kind() == TargetKind::Session
                && e.condition.reason == ReasonCode::AuthorizationDenied)
    );
    drop(live);
    policy(&s, &owner, grants);
    assert_audited(
        &s,
        &tls(&s, &owner, CLIP),
        403,
        ReasonCode::AuthorizationDenied,
    );
    assert_eq!(field(&tls(&s, &other, &launch), "gamesession"), "1");
    assert_eq!(field(&tls(&s, &other, "/cancel"), "cancel"), "1");
}

#[test]
fn pairing_switch_covers_pin_invitation_and_confirmation_without_revoking_existing_devices() {
    let db = Database::new();
    let s = service(&db);
    let owner = Device::new();
    let guest = Device::new();
    s.pairing.host.trust(&owner.cert, None).unwrap();
    let (pin, proof, matched) = transcript(&s, &guest, PIN);
    assert!(matched);
    assert_eq!(
        field(
            &pair_command(&s.server, "clientpairingsecret", &proof),
            "paired"
        ),
        "1"
    );
    settings(&s, json!({"enable_pairing": false}));
    for reply in [
        http(&s.server, &guest.hello("test")),
        https(&s.server, &pin, Some(&guest), CONFIRM),
    ] {
        assert_audited(&s, &reply, 403, ReasonCode::AuthorizationDenied);
        assert_eq!(field(&reply, "paired"), "0");
    }
    assert!(s.pairing.protocol.invite("passphrase", None).is_err());
    assert!(!s.pairing.host.trusted(&guest.cert).unwrap());
    assert_eq!(field(&tls(&s, &owner, "/serverinfo"), "PairStatus"), "1");
    s.pairing.stop_pairing();
    settings(&s, json!({"enable_pairing": true}));
    assert!(!https(&s.server, &pin, Some(&guest), CONFIRM).contains("<paired>1"));
    assert!(transcript(&s, &guest, PIN).2);
}

#[test]
fn invitation_is_single_use_and_still_needs_the_signed_pairing_transcript() {
    let db = Database::new();
    let s = service(&db);
    let device = Device::new();
    let otp = s
        .pairing
        .protocol
        .invite("passphrase", Some("Tablet".into()))
        .unwrap();
    let salt = HEXLOWER.encode(&SALT);
    let digest = crate::identity::hash(&[otp.as_bytes(), salt.as_bytes(), b"passphrase"]);
    let hello = device.hello("test");
    s.assert_denial(
        &http(&s.server, &format!("{hello}&otpauth=wrong")),
        ReasonCode::AuthInvalid,
    );
    let request = format!(
        "{hello}&otpauth={}",
        HEXLOWER.encode(&digest).to_uppercase()
    );
    let first = http(&s.server, &request);
    assert!(s.approval.try_recv().is_err());
    assert!(!s.pairing.host.trusted(&device.cert).unwrap());
    let (pin, proof, matched) = continue_transcript(&s, &device, first, &otp);
    assert!(matched);
    assert_eq!(
        field(
            &pair_command(&s.server, "clientpairingsecret", &proof),
            "paired"
        ),
        "1"
    );
    assert_eq!(
        field(&https(&s.server, &pin, Some(&device), CONFIRM), "paired"),
        "1"
    );
    assert!(tls(&s, &device, "/serverinfo").contains("<Permission>"));
    assert_eq!(
        s.pairing
            .client(Some(&device.cert), compat::Signal::Ordinary)
            .unwrap()
            .name,
        "Tablet"
    );
    s.assert_denial(&http(&s.server, &request), ReasonCode::AuthInvalid);
}

pub(super) fn admin(s: &Service, assets: &std::path::Path) -> AdminService {
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let mut grants = PluginNetworkGrants::default();
    grants.allow_tcp_listen(bind, [bind.ip()]);
    let network = NetworkHost::new(s.audit.clone(), Arc::new(StderrEmergencyLog))
        .plugin_network("apollo-admin-test", grants);
    AdminService::start(
        s.pairing.clone(),
        Arc::new(TestVault::default()),
        &network,
        bind,
        assets,
        s.server.http_addr().port(),
    )
    .unwrap()
}

#[test]
fn console_requires_login_validates_commands_and_preserves_grants_on_legacy_edits() {
    let db = Database::new();
    let s = service(&db);
    let device = Device::new();
    s.pairing.host.trust(&device.cert, Some("Tablet")).unwrap();
    let assets = db.0.with_extension("apollo-web");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "test").unwrap();
    let admin = admin(&s, &assets);
    let mut client = management::Client {
        addr: admin.local_addr(),
        pin: s.pairing.host.cert.clone(),
        cookie: String::new(),
        csrf: String::new(),
        codes: Default::default(),
    };
    let invitation = json!({"passphrase":"test phrase","deviceName":"Tablet"});
    assert!(
        client
            .call("POST", "/api/otp", Some(invitation.clone()))
            .0
            .starts_with("HTTP/1.1 400")
    );
    client.csrf = client.json("GET", "/api/csrf-token", None)["csrf_token"]
        .as_str()
        .unwrap()
        .into();
    assert!(
        client
            .call("POST", "/api/otp", Some(invitation.clone()))
            .0
            .starts_with("HTTP/1.1 401")
    );
    client.json("POST","/api/password",Some(json!({"newUsername":"operator","newPassword":"integration-test-password","confirmNewPassword":"integration-test-password"})));
    client.login();
    assert!(
        client
            .call("POST", "/api/otp", Some(json!({"passphrase":"abc"})))
            .0
            .starts_with("HTTP/1.1 400")
    );
    let reply = client.json("POST", "/api/otp", Some(invitation.clone()));
    assert!(
        reply["otp"]
            .as_str()
            .is_some_and(|s| s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()))
    );
    assert!(reply.get("passphrase").is_none());
    assert_eq!(reply["ip"], "127.0.0.1");
    assert_eq!(reply["port"], s.server.http_addr().port());
    let plugins = client.json("GET", "/api/plugins/settings", None);
    let plugin = plugins["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == plugins["client"]["provider"])
        .unwrap();
    assert_eq!(plugin["values"]["mode"], "auto");
    let uri = format!("/api/plugins/settings/{}", plugin["id"].as_str().unwrap());
    let update = |cmd: &str| json!({"revision":plugin["revision"],"values":{"mode":"enabled","server_commands":cmd}});
    assert!(
        client
            .call(
                "PUT",
                &uri,
                Some(update(r#"[{"name":"Bad","cmd":"local","elevated":true}]"#))
            )
            .0
            .starts_with("HTTP/1.1 400")
    );
    let saved = client.json(
        "PUT",
        &uri,
        Some(update(r#"[{"name":"Host action","cmd":"local"}]"#)),
    );
    // Exercise the operator's real save path while an ordinary Moonlight
    // approval and a separate Apollo invitation are both outstanding.
    let guest = Device::new();
    let server = &s.server;
    let disable =
        |revision: &Value| Some(json!({"revision":revision,"values":{"enable_pairing":false}}));
    let disabled = thread::scope(|scope| {
        let pending = scope.spawn(|| http(server, &guest.hello("pending")));
        let ticket = s
            .approval
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .ticket;
        assert!(
            client
                .call("PUT", &uri, disable(&plugin["revision"]))
                .0
                .starts_with("HTTP/1.1 409")
        );
        assert_eq!(s.pairing.pending()[0].ticket, ticket);
        let disabled = client.json("PUT", &uri, disable(&saved["revision"]));
        assert!(pending.join().unwrap().contains("status_code=\"409\""));
        assert!(s.pairing.pending().is_empty());
        assert!(!s.pairing.submit_pin(ticket, PIN));
        disabled
    });
    assert!(
        client
            .call("POST", "/api/otp", Some(invitation))
            .0
            .starts_with("HTTP/1.1 503")
    );
    client.json(
        "PUT",
        &uri,
        Some(json!({"revision":disabled["revision"],"values":{"enable_pairing":true}})),
    );
    let salt = HEXLOWER.encode(&SALT);
    let proof = crate::identity::hash(&[
        reply["otp"].as_str().unwrap().as_bytes(),
        salt.as_bytes(),
        b"test phrase",
    ]);
    let expired = format!(
        "{}&otpauth={}",
        guest.hello("test"),
        HEXLOWER.encode(&proof)
    );
    s.assert_denial(&http(server, &expired), ReasonCode::AuthInvalid);
    assert!(s.approval.try_recv().is_err());
    let mut old = client.json("GET", "/api/clients/list", None)["named_certs"][0].clone();
    old["allow_sleep"] = json!(false);
    let mut edit = old.clone();
    edit["perm"] = json!(compat::VIEW | compat::SERVER_COMMAND);
    edit["allow_client_commands"] = json!(true);
    edit["do"] = json!([{"cmd":"local-setup"}]);
    edit["undo"] = json!([{"cmd":"local-cleanup"}]);
    client.json("POST", "/api/clients/update", Some(edit.clone()));
    edit["do"][0]["elevated"] = json!(true);
    assert!(
        client
            .call("POST", "/api/clients/update", Some(edit))
            .0
            .starts_with("HTTP/1.1 400")
    );
    old["name"] = json!("New name");
    client.json("POST", "/api/clients/update", Some(old));
    let current = client.json("GET", "/api/clients/list", None);
    assert_eq!(current["named_certs"][0]["name"], "New name");
    assert_eq!(current["named_certs"][0]["do"][0]["cmd"], "local-setup");
    assert_eq!(current["named_certs"][0]["undo"][0]["cmd"], "local-cleanup");
    let info = tls(&s, &device, "/serverinfo");
    assert_eq!(field(&info, "ServerCommand"), "Host action");
    assert_eq!(
        field(&info, "Permission"),
        (compat::VIEW | compat::SERVER_COMMAND).to_string()
    );
    let id = &current["named_certs"][0]["uuid"];
    // An Apollo editor may leave host-specific access fields out altogether.
    client.json(
        "POST",
        "/api/clients/update",
        Some(json!({
            "uuid":id, "perm":compat::NATIVE,"allow_client_commands":false,"connected":true
        })),
    );
    let status = || {
        let devices = client.json("GET", "/api/clients/list", None);
        devices["named_certs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["uuid"] == *id)
            .unwrap()
            .clone()
    };
    assert_eq!(status()["connected"], false);
    assert_eq!(status()["name"], "New name");
    assert_eq!(status()["allow_sleep"], false);
    let other = Device::new();
    s.pairing.host.trust(&other.cert, Some("Other")).unwrap();
    let disconnect = |uuid: &Value| {
        client.json(
            "POST",
            "/api/clients/disconnect",
            Some(json!({"uuid":uuid})),
        )["status"]
            .clone()
    };
    let launch = format!("/launch?appid=1&mode=1280x720x60&{CREDENTIALS}");
    assert_eq!(field(&tls(&s, &device, &launch), "gamesession"), "1");
    assert_eq!(status()["connected"], false);
    let sessions = s.server.handler.sessions.as_ref().unwrap();
    let live = sessions.connect_fixture();
    assert_eq!(status()["connected"], true);
    let unrelated = HEXLOWER.encode(&crate::identity::hash(&[&other.cert]));
    assert_eq!(disconnect(&json!(unrelated)), false);
    assert_eq!(status()["connected"], true);
    assert_eq!(disconnect(id), true);
    assert_eq!(status()["connected"], false);
    assert_eq!(disconnect(id), false);
    let events = s.audit.snapshot().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.decision == Decision::Terminate
                && e.target.kind() == TargetKind::Session
                && e.condition.reason == ReasonCode::AuthorizationDenied)
            .count(),
        1
    );
    drop(live);
    assert_eq!(field(&tls(&s, &device, &launch), "gamesession"), "1");
    let active = sessions.connect_fixture();
    assert_eq!(field(&tls(&s, &other, &launch), "gamesession"), "1");
    let guest = sessions.connect_fixture();
    let close = || client.json("POST", "/api/apps/close", None)["status"].clone();
    assert_eq!(close(), true);
    assert!(!s.pairing.connected(&other.cert) && !s.pairing.connected(&device.cert));
    assert_eq!(
        s.audit
            .snapshot()
            .unwrap()
            .iter()
            .filter(|e| {
                e.decision == Decision::Terminate
                    && e.target.kind() == TargetKind::Session
                    && e.condition.reason == ReasonCode::AuthorizationDenied
            })
            .count(),
        3
    );
    // A racing media pause must not bring back a closed application.
    active.pause();
    drop(guest);
    assert_eq!(sessions.current_app(), None);
    assert_eq!(field(&tls(&s, &device, &launch), "gamesession"), "1");
    sessions.pause_fixture(false);
    assert_eq!(sessions.current_app(), Some(1));
    assert_eq!(close(), true);
    assert_eq!(close(), true);
    assert_eq!(sessions.current_app(), None);
    assert_eq!(field(&tls(&s, &device, &launch), "gamesession"), "1");
    assert_eq!(field(&tls(&s, &device, "/cancel"), "cancel"), "1");

    for name in ["Blue", "Green", "Red"] {
        client.json(
            "POST",
            "/api/apps",
            Some(json!({"uuid":name,"name":name,"cmd":"test"})),
        );
    }
    assert!(
        client
            .call(
                "POST",
                "/api/apps/reorder",
                Some(json!({"order":["Green",42]}))
            )
            .0
            .starts_with("HTTP/1.1 400")
    );
    client.json(
        "POST",
        "/api/apps/reorder",
        Some(json!({"order":["Red","Red","Deleted"]})),
    );
    let list = tls(&s, &device, "/applist");
    for (index, name) in ["Red", "Blue", "Green"].into_iter().enumerate() {
        let tag = format!("<UUID>{name}</UUID><IDX>{}</IDX>", index + 1);
        assert!(list.contains(&tag), "{list}");
    }
    let stale = json!({"order":["Blue","Red","Green"],"expected":["Blue","Green","Red"]});
    assert!(
        client
            .call("POST", "/api/apps/reorder", Some(stale))
            .0
            .starts_with("HTTP/1.1 409")
    );
    let apps = client.json("GET", "/api/apps", None);
    assert_eq!(apps["apps"].as_array().unwrap().len(), 3);
    assert_eq!(apps["apps"][0]["uuid"], "Red");
    assert_eq!(apps["host_uuid"], s.pairing.host.id);
    assert_eq!(apps["current_app"], "");
    #[cfg(unix)]
    let record = r#"echo "$APOLLO_APP_STATUS.$APOLLO_CLIENT_WIDTH" >> phases"#;
    #[cfg(windows)]
    let record = "echo %APOLLO_APP_STATUS%.%APOLLO_CLIENT_WIDTH%>>phases";
    #[cfg(unix)]
    let _serial = crate::moonlight::lock_test_preparation();
    let preset = json!({"uuid":APP,"name":"Local desktop","working-dir":assets,
        "prep-cmd":[{"do":record,"undo":record,"resource":"test.apollo.local-desktop"}]});
    client.json("POST", "/api/apps", Some(preset));
    let local = "/api/apps/launch?mode=1280x720x60";
    let launch_local = || client.call("POST", local, Some(json!({"uuid":APP}))).0;
    assert!(
        client
            .call("POST", local, Some(json!({"uuid":"missing"})))
            .0
            .starts_with("HTTP/1.1 404")
    );
    assert!(launch_local().starts_with("HTTP/1.1 200"));
    assert!(launch_local().starts_with("HTTP/1.1 409"));
    assert!(
        client
            .call("POST", "/api/apps/close?uuid=Green", None)
            .0
            .starts_with("HTTP/1.1 409")
    );
    assert_eq!(client.json("GET", "/api/apps", None)["current_app"], APP);
    assert_eq!(
        field(&tls(&s, &device, "/serverinfo"), "currentgameuuid"),
        APP
    );
    let resume = format!("/resume?appid=-1&appuuid={APP}&mode=640x480x60&{CREDENTIALS}");
    assert_eq!(field(&tls(&s, &device, &resume), "resume"), "1");
    let viewer = sessions.connect_fixture();
    assert!(viewer.has_application());
    viewer.pause();
    let phases = || {
        std::fs::read_to_string(assets.join("phases"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(phases(), ["STARTING.1280"]);
    assert_eq!(close(), true);
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    while phases().len() == 1 {
        assert!(
            std::time::Instant::now() < deadline,
            "missing cleanup after console close"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(phases(), ["STARTING.1280", "TERMINATING.1280"]);
    #[cfg(unix)]
    crate::moonlight::wait_for_test_preparation_cleanup();
    for removed in [1, 0] {
        assert_eq!(
            client.json("POST", "/api/apps/delete", Some(json!({"uuid":APP})))["removed"],
            removed
        );
    }
    drop(admin);
    std::fs::remove_dir_all(assets).unwrap();
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "requires the built console, Playwright and Chromium"]
fn console_in_browser() {
    let db = Database::new();
    let s = service_with(&db, super::client_protocol::install_example);
    let device = Device::new();
    s.pairing
        .host
        .trust(&device.cert, Some("Apollo Tablet"))
        .unwrap();
    let web = crate::tests::app_web();
    let assets = std::env::var_os("STREAMING_WEB_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| web.join("dist"));
    let admin = admin(&s, &assets);
    let result = std::process::Command::new(web.join("node_modules/.bin/playwright"))
        .args(["test", "apollo.spec.ts", "--reporter=line"])
        .arg("--output")
        .arg(db.0.with_extension("playwright"))
        .current_dir(&web)
        .env(
            "VIBESHINE_APOLLO_TEST_URL",
            format!("https://{}", admin.local_addr()),
        )
        .status()
        .unwrap();
    assert!(result.success());
    assert!(tls(&s, &device, "/studio/status").ends_with("\r\n\r\nready"));
    let info = tls(&s, &device, "/serverinfo");
    let perm = field(&info, "Permission").parse::<u32>().unwrap();
    assert_eq!(
        perm & (compat::READ_TEXT | compat::WRITE_TEXT),
        compat::WRITE_TEXT
    );
    assert_eq!(perm & compat::KEYBOARD, 0);
    assert_eq!(field(&info, "ServerCommand"), "Example");
    let list = tls(&s, &device, "/applist");
    let preset = list.find("Handheld preset").expect(&list);
    let renamed = list.find("Renamed Apollo test entry").expect(&list);
    assert!(preset < renamed, "{list}");
    assert_eq!(
        field(
            &tls(&s, &device, "/serverinfo?workshop=1"),
            "WorkshopTiming"
        ),
        "1"
    );
}

#[test]
fn remote_input_leaves_the_game_resumable_and_terminate_is_idempotent() {
    let db = Database::new();
    let s = service(&db);
    let owner = Device::new();
    let viewer = Device::new();
    for device in [&owner, &viewer] {
        s.pairing.host.trust(&device.cert, None).unwrap();
    }
    policy(&s, &viewer, compat::VIEW | compat::MOUSE);
    settings(&s, json!({"input_only":true}));
    let sessions = s.server.handler.sessions.as_ref().unwrap();
    let launch = |uuid| format!("/launch?appuuid={uuid}&mode=1280x720x60&{CREDENTIALS}");
    let game = launch(compat::DESKTOP_UUID);
    let input = launch(compat::INPUT_UUID);
    let stop = launch(compat::TERMINATE_UUID);
    assert_audited(
        &s,
        &tls(&s, &viewer, &input),
        403,
        ReasonCode::AuthorizationDenied,
    );
    assert_eq!(field(&tls(&s, &owner, &game), "gamesession"), "1");
    sessions.pause_fixture(false);
    let check_retained = || {
        let info = tls(&s, &owner, "/serverinfo");
        assert_eq!(field(&info, "currentgame"), "0");
        assert_eq!(field(&info, "currentgameuuid"), compat::DESKTOP_UUID);
        let list = tls(&s, &owner, "/applist");
        for uuid in [
            compat::DESKTOP_UUID,
            compat::INPUT_UUID,
            compat::TERMINATE_UUID,
        ] {
            assert!(list.contains(uuid), "{list}");
        }
    };
    check_retained();
    assert_eq!(field(&tls(&s, &viewer, &input), "gamesession"), "1");
    sessions.pause_fixture(true);
    check_retained();
    assert_audited(
        &s,
        &tls(&s, &viewer, &stop),
        403,
        ReasonCode::AuthorizationDenied,
    );
    assert_eq!(field(&tls(&s, &viewer, &game), "gamesession"), "1");
    sessions.pause_fixture(false);
    let resume = format!("/resume?appid=0&mode=640x480x59.94&virtualDisplay=1&{CREDENTIALS}");
    #[cfg(target_os = "macos")]
    let resume = {
        assert_audited(
            &s,
            &tls(&s, &owner, &resume),
            404,
            ReasonCode::StreamTargetUnavailable,
        );
        resume.replace("virtualDisplay=1", "virtualDisplay=0")
    };
    assert_eq!(field(&tls(&s, &owner, &resume), "resume"), "1");
    let resumed = sessions.connect_fixture();
    assert_eq!(
        sessions.connected(&owner.cert).unwrap().environment["APOLLO_CLIENT_WIDTH"],
        "640"
    );
    resumed.pause();
    for _ in 0..2 {
        let result = tls(&s, &owner, &stop);
        assert!(result.contains("status_code=\"410\""), "{result}");
        assert_eq!(field(&result, "resume"), "0");
        assert_eq!(sessions.current_app(), None);
    }
    assert_eq!(field(&tls(&s, &owner, &input), "gamesession"), "1");
    sessions.pause_fixture(true);
    assert_eq!(sessions.current_app(), None);
    assert_eq!(field(&tls(&s, &owner, &game), "gamesession"), "1");
    assert_eq!(field(&tls(&s, &owner, "/cancel"), "cancel"), "1");
}

mod receiver;

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires the Artemis Common C receiver built with VIBESHINE_TEST_ARTEMIS and FFmpeg"]
fn artemis_native_command_selects_only_the_requested_action() {
    let db = Database::new();
    let s = service(&db);
    let device = Device::new();
    s.pairing.host.trust(&device.cert, None).unwrap();
    let marker = db.0.with_extension("command");
    let action = |name: &str| {
        let path = marker.display().to_string().replace('\'', "'\\''");
        json!({"name":name, "cmd":format!("printf '%s' '{name}' >> '{path}'")})
    };
    settings(
        &s,
        json!({
            "input_only":true,
            "server_commands":json!([action("first"), action("second")]).to_string()
        }),
    );
    receiver::software(&s, true);
    policy(
        &s,
        &device,
        compat::LIST | compat::LAUNCH | compat::SERVER_COMMAND,
    );
    let reply = tls(
        &s,
        &device,
        &format!(
            "/launch?{ARTEMIS}&appid=-1&appuuid={}&mode=640x480x59940&virtualDisplay=0&localAudioPlayMode=0&rikey={}&rikeyid=7",
            compat::INPUT_UUID,
            "81".repeat(16)
        ),
    );
    assert_eq!(field(&reply, "gamesession"), "1", "{reply}");
    let receiver = receiver::Receiver::start(&db, &reply, "81", "artemis-command", "640x480x60");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !marker.metadata().is_ok_and(|m| m.len() > 0) && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(s.pairing.disconnect(&device.cert));
    assert!(receiver.decode(640, 480).iter().all(|c| *c <= 3));
    let result = std::fs::read_to_string(&marker);
    let _ = std::fs::remove_file(marker);
    assert_eq!(result.as_deref().ok(), Some("second"));
}

#[test]
fn operator_can_select_apollo_pairing_defaults_without_replacing_existing_permissions() {
    let db = Database::new();
    let s = service(&db);
    let first = Device::new();
    let second = Device::new();
    let pair = |device: &Device| {
        let (pin, proof, matched) = transcript(&s, device, PIN);
        assert!(matched);
        assert_eq!(
            field(
                &pair_command(&s.server, "clientpairingsecret", &proof),
                "paired"
            ),
            "1"
        );
        assert_eq!(
            field(&https(&s.server, &pin, Some(device), CONFIRM), "paired"),
            "1"
        );
        s.pairing
            .client(Some(&device.cert), compat::Signal::Ordinary)
            .unwrap()
            .profile
            .attributes["perm"]
            .as_u64()
            .unwrap() as u32
    };
    settings(
        &s,
        json!({"mode":"enabled","pairing_permissions":true,"headless_mode":true,"double_refreshrate":true,"forward_rumble":false,"envvar_compatibility_mode":true,"fallback_mode":"1600x900x59.94"}),
    );
    assert_eq!(pair(&first), compat::SUPPORTED);
    assert_eq!(pair(&second), compat::LIST | compat::VIEW);
    let launch = format!("/launch?appid=1&{CREDENTIALS}");
    assert_audited(
        &s,
        &tls(&s, &second, &launch),
        403,
        ReasonCode::AuthorizationDenied,
    );
    #[cfg(target_os = "macos")]
    {
        assert_audited(
            &s,
            &tls(&s, &first, &launch),
            404,
            ReasonCode::StreamTargetUnavailable,
        );
        settings(&s, json!({"headless_mode":false}));
    }
    assert_eq!(field(&tls(&s, &first, &launch), "gamesession"), "1");
    let sessions = s.server.handler.sessions.as_ref().unwrap();
    let live = sessions.connect_fixture();
    let session = sessions.connected(&first.cert).unwrap();
    let plan = session.plan.as_ref().unwrap();
    assert_eq!(
        plan.virtual_display,
        (!cfg!(target_os = "macos")).then_some(true)
    );
    assert_eq!(plan.virtual_mode().refresh_millihz, 119_880);
    assert_eq!(plan.display.refresh_millihz, 59_940);
    assert!(session.client.profile.suppress_rumble);
    assert_eq!(session.environment["APOLLO_CLIENT_WIDTH"], "1600");
    assert_eq!(session.environment["APOLLO_CLIENT_FPS"], "59.940");
    assert_eq!(session.environment["SUNSHINE_CLIENT_FPS"], "60");
    drop(live);
    policy(&s, &first, compat::LIST);
    assert_eq!(pair(&first), compat::LIST);
    settings(&s, json!({"mode":"disabled"}));
    assert_eq!(pair(&Device::new()), compat::NATIVE);
    assert_audited(
        &s,
        &tls(&s, &first, &launch),
        403,
        ReasonCode::AuthorizationDenied,
    );
}

#[cfg(windows)]
#[test]
fn windows_desktop_switches_limit_discovery_and_live_permission_changes() {
    use crate::client::access;
    use streaming_host_sdk::stream::InputEvent;

    let db = Database::new();
    let s = service(&db);
    let device = Device::new();
    s.pairing.host.trust(&device.cert, None).unwrap();
    settings(&s, json!({"mode":"enabled"}));
    policy(&s, &device, compat::SUPPORTED);
    let permitted = || {
        let reply = tls(&s, &device, "/serverinfo");
        field(&reply, "Permission").parse::<u32>().unwrap()
    };
    assert_eq!(
        permitted() & (compat::MOUSE | compat::KEYBOARD),
        compat::MOUSE | compat::KEYBOARD
    );
    let disabled = json!({
        "keyboard": false, "mouse": false, "native_pen_touch": false, "controller": true
    });
    s.pairing.config.save(&disabled, false, None).unwrap();
    assert_eq!(
        permitted() & (compat::MOUSE | compat::KEYBOARD | compat::TOUCH | compat::PEN),
        0
    );
    let sessions = s.server.handler.sessions.as_ref().unwrap();
    let launch = format!("/launch?appid=1&mode=1280x720x60&{CREDENTIALS}");
    assert_eq!(field(&tls(&s, &device, &launch), "gamesession"), "1");
    let primary = sessions.connect_fixture();
    let client = sessions.connected(&device.cert).unwrap();
    assert!(client.controller_allowed());
    let logger = streaming_host_sdk::logging::Logger::new(|_| Ok(()));
    for grants in [compat::VIEW, compat::SUPPORTED] {
        policy(&s, &device, grants);
        assert!(client.live());
        assert!(!client.direct_allowed(access::MOUSE));
        assert!(!client.direct_allowed(access::PEN));
        assert!(!client.direct_allowed(access::TOUCH));
        assert!(!client.input(&InputEvent::PointerMove { dx: 1, dy: 2 }, &logger));
        assert!(!client.input(
            &InputEvent::Key {
                usage: 4,
                pressed: true
            },
            &logger
        ));
    }
    assert!(client.controller_allowed());
    primary.pause();
    assert_eq!(field(&tls(&s, &device, "/cancel"), "cancel"), "1");
}

#[cfg(windows)]
#[test]
fn windows_resume_detection_preserves_the_original_desktop_and_allows_shared_viewers() {
    let db = Database::new();
    let s = service(&db);
    let owner = Device::new();
    let viewer = Device::new();
    for device in [&owner, &viewer] {
        s.pairing.host.trust(&device.cert, None).unwrap();
    }
    let sessions = s.server.handler.sessions.as_ref().unwrap();
    let launch = format!("/launch?appid=1&mode=1280x720x60&{CREDENTIALS}");
    let resume = format!("/resume?mode=1280x720x60&{CREDENTIALS}");
    let different = format!("{resume}&virtualDisplay=1");
    assert_eq!(field(&tls(&s, &owner, &launch), "gamesession"), "1");
    sessions.pause_fixture(false);
    // A virtual display flag alone activates automatic Apollo detection.
    // It cannot convert an ordinary paused physical desktop into a virtual one.
    assert_audited(
        &s,
        &tls(&s, &owner, &different),
        404,
        ReasonCode::StreamTargetUnavailable,
    );
    assert_eq!(sessions.current_app(), Some(1));
    assert_eq!(field(&tls(&s, &viewer, &resume), "resume"), "1");
    let primary = sessions.connect_fixture();
    assert_eq!(field(&tls(&s, &owner, &different), "resume"), "1");
    let guest = sessions.connect_fixture();
    assert!(sessions.connected(&viewer.cert).is_some());
    assert!(sessions.connected(&owner.cert).is_some());
    primary.pause();
    assert!(sessions.connected(&owner.cert).is_some());
    assert_eq!(field(&tls(&s, &viewer, &different), "resume"), "1");
    let reattached = sessions.connect_fixture();
    guest.pause();
    reattached.pause();
    assert_eq!(field(&tls(&s, &viewer, "/cancel"), "cancel"), "1");
}

#[test]
fn simultaneous_viewer_and_remote_input_keep_the_owners_display_and_authority() {
    use crate::moonlight::{TestDirection, TestOpener, TestSealer};
    let db = Database::new();
    let s = service(&db);
    let owner = Device::new();
    let viewer = Device::new();
    let remote = Device::new();
    for device in [&owner, &viewer, &remote] {
        s.pairing.host.trust(&device.cert, None).unwrap();
    }
    settings(&s, json!({"input_only":true}));
    policy(&s, &viewer, compat::VIEW);
    policy(&s, &remote, compat::VIEW | compat::KEYBOARD);
    let sessions = s.server.handler.sessions.as_ref().unwrap();
    let game = format!(
        "/launch?appuuid={}&mode=1280x720x60&{CREDENTIALS}",
        compat::DESKTOP_UUID
    );
    let input = format!(
        "/launch?appuuid={}&mode=320x240x30&{CREDENTIALS}",
        compat::INPUT_UUID
    );
    let join = format!(
        "/resume?appid=1&mode=640x480x59.94&scaleFactor=200&virtualDisplay=1&rikey={}&rikeyid=1&localAudioPlayMode=1",
        "82".repeat(16)
    );
    let reply = tls(&s, &owner, &game);
    assert_eq!(field(&reply, "gamesession"), "1");
    let primary = sessions.connect_fixture();
    let owner_session = sessions.connected(&owner.cert).unwrap();
    #[cfg(target_os = "macos")]
    let join = {
        assert_audited(
            &s,
            &tls(&s, &viewer, &join),
            404,
            ReasonCode::StreamTargetUnavailable,
        );
        join.replace("virtualDisplay=1", "virtualDisplay=0")
    };
    let viewer_reply = tls(&s, &viewer, &join);
    assert_eq!(field(&viewer_reply, "resume"), "1", "{viewer_reply}");
    // Same IP and a pending encrypted exchange. A third request cannot
    // steal the viewer's next RTSP transaction.
    assert_audited(
        &s,
        &tls(&s, &remote, &input),
        409,
        ReasonCode::StreamCapacityExhausted,
    );
    let handshake = |reply: &str, byte: u8| {
        let address: SocketAddr = field(reply, "sessionUrl0")
            .strip_prefix("rtspenc://")
            .unwrap()
            .parse()
            .unwrap();
        let mut seal = TestSealer::new(&[byte; 16], TestDirection::ClientToHost).unwrap();
        let mut open = TestOpener::new(&[byte; 16], TestDirection::HostToClient).unwrap();
        let mut rtsp = |method: &str, seq: u8| {
            let mut wire = TcpStream::connect(address).unwrap();
            wire.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let packet = seal
                .seal(
                    format!("{method} RTSP/1.0\r\nCSeq: {seq}\r\nContent-Length: 0\r\n\r\n")
                        .as_bytes(),
                )
                .unwrap();
            wire.write_all(&packet).unwrap();
            let mut reply = Vec::new();
            wire.read_to_end(&mut reply).unwrap();
            let plain = String::from_utf8(open.open(&reply).unwrap().plaintext).unwrap();
            assert!(plain.starts_with("RTSP/1.0 200"), "{plain}");
            plain
        };
        rtsp("OPTIONS *", 1);
        rtsp("DESCRIBE /", 2);
        let setup = rtsp("SETUP streamid=audio/0/0", 3);
        setup
            .split_once("server_port=")
            .unwrap()
            .1
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap()
            .parse::<u16>()
            .unwrap()
    };
    let viewer_port = handshake(&viewer_reply, 0x82);
    let secondary = sessions.connect_fixture();
    let viewer_session = sessions.connected(&viewer.cert).unwrap();
    assert!(viewer_session.source.is_some());
    assert_eq!(
        viewer_session.environment["APOLLO_CLIENT_HOST_AUDIO"],
        "false"
    );
    assert_audited(
        &s,
        &tls(&s, &viewer, "/cancel"),
        403,
        ReasonCode::AuthorizationDenied,
    );
    let control_reply = tls(&s, &remote, &input);
    assert_eq!(field(&control_reply, "gamesession"), "1");
    let control_port = handshake(&control_reply, 0x81);
    assert_ne!(control_port, viewer_port);
    let control = sessions.connect_fixture();
    let input_session = sessions.connected(&remote.cert).unwrap();
    assert!(input_session.input_only);
    assert!(input_session.live() && owner_session.live() && viewer_session.live());
    assert!(sessions.try_calibration().is_none());
    assert_eq!(sessions.current_app(), Some(1));
    assert!(s.pairing.disconnect(&remote.cert));
    assert!(!input_session.live());
    assert!(viewer_session.live() && owner_session.live());
    drop(control);
    policy(&s, &viewer, compat::LIST);
    assert!(!viewer_session.live());
    assert!(owner_session.live());
    drop(secondary);
    policy(&s, &viewer, compat::VIEW);
    assert_eq!(field(&tls(&s, &viewer, &game), "gamesession"), "1");
    let again = sessions.connect_fixture();
    let guest = sessions.connected(&viewer.cert).unwrap();
    assert!(owner_session.live() && guest.live());
    drop(primary);
    assert!(
        !guest.live(),
        "a joining viewer cannot follow the next desktop"
    );
    drop(again);
    assert_eq!(field(&tls(&s, &owner, &game), "gamesession"), "1");
    let primary = sessions.connect_fixture();
    let pending = tls(&s, &viewer, &join);
    assert_eq!(field(&pending, "resume"), "1");
    drop(primary);
    let address: SocketAddr = field(&pending, "sessionUrl0")
        .strip_prefix("rtspenc://")
        .unwrap()
        .parse()
        .unwrap();
    let mut connection = TcpStream::connect(address).unwrap();
    connection
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut seal = TestSealer::new(&[0x82; 16], TestDirection::ClientToHost).unwrap();
    let mut open = TestOpener::new(&[0x82; 16], TestDirection::HostToClient).unwrap();
    connection
        .write_all(&seal.seal(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n").unwrap())
        .unwrap();
    let mut reply = Vec::new();
    connection.read_to_end(&mut reply).unwrap();
    let denial = String::from_utf8(open.open(&reply).unwrap().plaintext).unwrap();
    assert!(denial.starts_with("RTSP/1.0 403"), "{denial}");
    assert!(denial.contains("X-Vibeshine-Reason: AUTHORIZATION_DENIED"));
    assert!(denial.contains("X-Vibeshine-Audit"));
    // The refused transaction retires its channel before the next launch.
    assert_eq!(field(&tls(&s, &owner, &game), "gamesession"), "1");
    assert_eq!(field(&tls(&s, &owner, "/cancel"), "cancel"), "1");
}

#[cfg(windows)]
#[test]
fn monitor_identity_is_stable_across_reconnects_and_scoped_to_the_selected_device_or_app() {
    use crate::client::stream::Session;
    use std::sync::atomic::AtomicBool;
    let db = Database::new();
    let s = service(&db);
    let first = Device::new();
    let second = Device::new();
    for device in [&first, &second] {
        s.pairing
            .host
            .trust(&device.cert, Some("Same name"))
            .unwrap();
    }
    let identity = |device: &Device, app: bool, per_client: bool| {
        let client = s
            .pairing
            .client(Some(&device.cert), compat::Signal::Exclusive)
            .unwrap();
        let mut session = Session::new(client, Arc::new(AtomicBool::new(false)));
        let profile = &session.client.profile;
        let facts = compat::Launch {
            app: compat::Entry {
                id: 3,
                uuid: APP.into(),
                name: "Game".into(),
            },
            tile: None,
            preferences: compat::AppPreferences {
                use_app_identity: app,
                per_client_app_identity: per_client,
                ..Default::default()
            },
            device: profile.policy.preferences(),
            attributes: Default::default(),
            requested: compat::parse_mode("1280x720x59940").unwrap(),
            virtual_display: Some(true),
            hdr: false,
            local_audio: false,
            active: true,
            fields: Default::default(),
            context: profile.context.clone(),
        };
        let plan = profile
            .provider
            .as_ref()
            .unwrap()
            .call(compat::PLAN, &facts)
            .unwrap();
        s.server
            .handler
            .sessions
            .as_ref()
            .unwrap()
            .configure_monitor_fixture(&mut session, &facts, plan);
        let monitor = session.monitor().unwrap();
        assert_eq!(monitor.name, if app { "Game" } else { "Same name" });
        let console_member = session.input_member();
        session.parallel_display = true;
        assert_ne!(session.input_member(), console_member);
        let other = session.monitor().unwrap().display_id;
        assert_ne!(other, monitor.display_id);
        assert_eq!(other, session.monitor().unwrap().display_id);
        session.parallel_display = false;
        assert_eq!(monitor.display_id, session.monitor().unwrap().display_id);
        monitor.display_id
    };
    assert_eq!(
        identity(&first, false, false),
        identity(&first, false, false)
    );
    assert_ne!(
        identity(&first, false, false),
        identity(&second, false, false)
    );
    assert_eq!(
        identity(&first, true, false),
        identity(&second, true, false)
    );
    assert_ne!(identity(&first, true, true), identity(&second, true, true));
    assert_ne!(identity(&first, true, false), identity(&first, true, true));
}

#[test]
fn desktop_presets_require_compatibility_and_terminate_on_the_last_pause() {
    let db = Database::new();
    let s = service(&db);
    let owner = Device::new();
    let guest = Device::new();
    s.pairing.host.trust(&owner.cert, Some("Primary")).unwrap();
    s.pairing.host.trust(&guest.cert, Some("Viewer")).unwrap();
    let sessions = s.server.handler.sessions.as_ref().unwrap();
    ConfigRecord::<Vec<Value>>::new(s.pairing.host.records.clone(), "library/apps-v1")
        .unwrap()
        .update(None, |_| {
            Ok(vec![
                json!({"uuid":APP,"name":"Handheld","scale-factor":125,"terminate-on-pause":true,"gamepad":"disabled"}),
            ])
        })
        .unwrap();
    assert!(!tls(&s, &guest, "/applist").contains("Handheld"));
    let list = tls(&s, &owner, &format!("/applist?{ARTEMIS}"));
    assert!(list.contains("Handheld"));
    let (_, entry) = list.split_once(&format!("<UUID>{APP}</UUID>")).unwrap();
    let id = field(entry, "ID");
    let by_id = format!("/launch?appid={id}&mode=1280x720x60&{CREDENTIALS}");
    assert!(!tls(&s, &guest, &by_id).contains("<gamesession>1"));
    let launch = format!("{by_id}&appuuid={APP}");
    assert_eq!(field(&tls(&s, &owner, &launch), "gamesession"), "1");
    sessions.pause_fixture(false);
    assert_eq!(sessions.current_app(), None);
    assert_eq!(field(&tls(&s, &owner, &launch), "gamesession"), "1");
    let active = sessions.connect_fixture();
    let session = sessions.connected(&owner.cert).unwrap();
    assert!(session.terminate_on_pause);
    assert_eq!(session.gamepad, compat::GamepadMode::Disabled);
    assert!(!session.grants().allows(crate::client::access::CONTROLLER));
    session.update(
        s.pairing
            .protocol
            .grants(&json!({"perm":compat::SUPPORTED})),
    );
    assert!(!session.grants().allows(crate::client::access::CONTROLLER));
    let plan = session.plan.as_ref().unwrap();
    assert_eq!(plan.virtual_display, None);
    assert_eq!(plan.virtual_mode().refresh_millihz, 60_000);
    assert!(!session.client.profile.suppress_rumble);
    assert_eq!(session.environment["APOLLO_CLIENT_WIDTH"], "1600");
    assert_eq!(field(&tls(&s, &guest, &launch), "gamesession"), "1");
    let watching = sessions.connect_fixture();
    assert!(s.pairing.connected(&guest.cert));
    active.pause();
    assert!(s.pairing.connected(&guest.cert));
    assert_eq!(sessions.current_app(), Some(id.parse().unwrap()));
    watching.pause();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while sessions.current_app().is_some() {
        assert!(
            std::time::Instant::now() < deadline,
            "last pause should retire this desktop preset"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!s.pairing.connected(&guest.cert));
}

#[test]
fn forgetting_the_original_device_keeps_only_an_authorized_viewers_game() {
    let db = Database::new();
    let s = service(&db);
    let owner = Device::new();
    let viewer = Device::new();
    s.pairing.host.trust(&viewer.cert, None).unwrap();
    policy(&s, &viewer, compat::VIEW);
    let sessions = s.server.handler.sessions.as_ref().unwrap();
    let launch = format!(
        "/launch?appuuid={}&mode=1280x720x60&{CREDENTIALS}",
        compat::DESKTOP_UUID
    );
    for paused in [false, true] {
        s.pairing.host.trust(&owner.cert, None).unwrap();
        assert_eq!(field(&tls(&s, &owner, &launch), "gamesession"), "1");
        let primary = sessions.connect_fixture();
        assert_eq!(field(&tls(&s, &viewer, &launch), "gamesession"), "1");
        let watching = sessions.connect_fixture();
        if paused {
            primary.pause();
            s.pairing.forget(&owner.cert).unwrap();
        } else {
            s.pairing.forget(&owner.cert).unwrap();
            primary.pause();
        }
        assert!(s.pairing.connected(&viewer.cert));
        assert_eq!(sessions.current_app(), Some(1));
        assert_audited(&s, &tls(&s, &owner, &launch), 401, ReasonCode::AuthInvalid);
        assert!(s.pairing.close_application(Some(compat::DESKTOP_UUID)));
        assert!(!s.pairing.connected(&viewer.cert));
        watching.pause();
        assert_eq!(sessions.current_app(), None);
    }

    // A pending guest has no right to keep a revoked desktop open.
    s.pairing.host.trust(&owner.cert, None).unwrap();
    assert_eq!(field(&tls(&s, &owner, &launch), "gamesession"), "1");
    let primary = sessions.connect_fixture();
    assert_eq!(field(&tls(&s, &viewer, &launch), "gamesession"), "1");
    policy(&s, &owner, compat::LIST);
    primary.pause();
    assert_eq!(sessions.current_app(), None);
}

#[test]
fn a_viewer_can_resume_remote_input_only_while_its_source_is_live() {
    let db = Database::new();
    let s = service(&db);
    let owner = Device::new();
    let guest = Device::new();
    let another = Device::new();
    for device in [&owner, &guest, &another] {
        s.pairing.host.trust(&device.cert, None).unwrap();
    }
    settings(&s, json!({"input_only":true}));
    for device in [&guest, &another] {
        policy(&s, device, compat::VIEW | compat::READ_TEXT);
    }
    let sessions = s.server.handler.sessions.as_ref().unwrap();
    let input = format!(
        "appuuid={}&mode=640x480x59940&{CREDENTIALS}",
        compat::INPUT_UUID
    );
    let resume = format!("/resume?{input}");
    let launch = format!("/launch?{input}");
    assert_audited(
        &s,
        &tls(&s, &guest, &resume),
        404,
        ReasonCode::StreamTargetUnavailable,
    );
    assert_eq!(field(&tls(&s, &owner, &launch), "gamesession"), "1");
    let primary = sessions.connect_fixture();
    assert_eq!(
        field(&tls(&s, &guest, "/serverinfo"), "currentgameuuid"),
        compat::INPUT_UUID
    );
    assert_audited(
        &s,
        &tls(&s, &guest, &format!("{resume}&pairedSessionApp=1")),
        404,
        ReasonCode::StreamTargetUnavailable,
    );
    assert_eq!(field(&tls(&s, &guest, &resume), "resume"), "1");
    let viewer = sessions.connect_fixture();
    let borrowed = sessions.connected(&guest.cert).unwrap();
    assert!(borrowed.input_only && borrowed.source.is_some());
    let legacy = format!("/resume?appid=0&scaleFactor=100&{CREDENTIALS}");
    assert_eq!(field(&tls(&s, &another, &legacy), "resume"), "1");
    let last = sessions.connect_fixture();
    let second = sessions.connected(&another.cert).unwrap();
    assert!(second.input_only && second.live());
    drop(primary);
    assert!(!borrowed.live() && !second.live());
    assert_eq!(sessions.current_app(), None);
    drop((last, viewer));
    assert_audited(
        &s,
        &tls(&s, &guest, &launch),
        403,
        ReasonCode::AuthorizationDenied,
    );
    assert_eq!(field(&tls(&s, &owner, &launch), "gamesession"), "1");
    sessions.pause_fixture(true);
    assert_eq!(sessions.current_app(), None);
}

#[test]
fn multiseat_advertisement_and_launch_follow_device_permissions() {
    let db = Database::new();
    let service = service_with(&db, |p| {
        p.with_client_feature(ClientFeature {
            provider: "multiuser",
            exclusive: Some(streaming_host_sdk::session::ExclusiveLaunch {
                namespace: "seat-v1",
                selector: "pairedSeatV1",
            }),
            feature: "multiseat",
            client: "core.multiseat",
            version: 1,
            capability: || Some("console"),
        })
        .unwrap()
    });
    let device = Device::new();
    let other = Device::new();
    service.pairing.host.trust(&device.cert, None).unwrap();
    settings(&service, json!({"mode":"enabled"}));
    let path = format!("/seat-v1/console/launch?appid=1&mode=1280x720x60&{CREDENTIALS}");
    policy(&service, &device, compat::SUPPORTED);
    assert!(tls(&service, &device, "/serverinfo").contains("VibeshinePlugins"));
    service.assert_denial(&tls(&service, &other, &path), ReasonCode::AuthInvalid);
    policy(&service, &device, compat::LIST | compat::VIEW);
    assert!(!tls(&service, &device, "/serverinfo").contains("VibeshinePlugins"));
    assert_audited(
        &service,
        &tls(&service, &device, &path),
        403,
        ReasonCode::AuthorizationDenied,
    );
    policy(&service, &device, compat::SUPPORTED);
    assert_eq!(field(&tls(&service, &device, &path), "gamesession"), "1");
}
