//! Exercise real management TLS routes with an isolated Steam provider and stores.
use super::*;
use image::GenericImageView;
use serde_json::{Value, json};
use std::fs;

use super::management::Client;

#[test]
fn steam_real_admin_routes_preserve_entries_and_cover_across_restart() {
    let db = Database::new();
    let fixture = db.0.with_extension("steam-fixture");
    let steam = fixture.join("steam");
    let apps = steam.join("steamapps");
    let assets = fixture.join("web");
    fs::create_dir_all(&assets).unwrap();
    fs::write(assets.join("index.html"), "test").unwrap();
    fs::create_dir_all(apps.join("common/First")).unwrap();
    fs::create_dir_all(apps.join("common/Second")).unwrap();
    fs::write(
        apps.join("libraryfolders.vdf"),
        format!(
            "\"libraryfolders\" {{ \"0\" {{ \"path\" \"{}\" }} }}",
            steam.display()
        ),
    )
    .unwrap();
    let manifest = |id, name| {
        format!(
            "\"AppState\" {{ \"appid\" \"{id}\" \"name\" \"{name}\" \"installdir\" \"{name}\" \"StateFlags\" \"4\" \"LastPlayed\" \"1\" }}"
        )
    };
    fs::write(apps.join("appmanifest_1001.acf"), manifest(1001, "First")).unwrap();
    fs::write(apps.join("appmanifest_1002.acf"), manifest(1002, "Second")).unwrap();
    let art = steam.join("appcache/librarycache/1001");
    fs::create_dir_all(&art).unwrap();
    // A solid red JPEG lets us distinguish a decoded provider image from the default PNG.
    let red =
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(2, 2, image::Rgb([255, 0, 0])));
    red.save_with_format(art.join("library_600x900.jpg"), image::ImageFormat::Jpeg)
        .unwrap();
    let protected = Arc::new(TestVault::default());
    let make_pairing = || {
        let provider = streaming_host_steam_library::SteamProvider::new(vec![steam.clone()]);
        let pairing = Pairing::open_with_protected(&db.0, protected.as_ref(), |_| {}).unwrap();
        Arc::new(pairing.with_steam_library_source(Box::new(provider)))
    };
    let host = NetworkHost::new(
        Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(128).unwrap())),
        Arc::new(StderrEmergencyLog),
    );
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let mut grants = PluginNetworkGrants::default();
    grants.allow_tcp_listen(bind, [Ipv4Addr::LOCALHOST.into()]);
    let network = host.plugin_network("steam-admin-test", grants);
    let pairing = make_pairing();
    let Some(admin) = crate::admin::test_console(AdminService::start(
        pairing.clone(),
        protected.clone(),
        &network,
        bind,
        &assets,
        0,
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
    assert!(
        client
            .call("GET", "/api/steam/status", None)
            .0
            .starts_with("HTTP/1.1 401")
    );
    client.csrf = client.json("GET", "/api/csrf-token", None)["csrf_token"]
        .as_str()
        .unwrap()
        .to_owned();
    client.json("POST", "/api/password", Some(json!({"newUsername":"operator","newPassword":"integration-test-password","confirmNewPassword":"integration-test-password"})));
    client.login();
    client.json(
        "PATCH",
        "/api/config",
        Some(json!({"lutris_enabled":false,"steam_auto_sync":false})),
    );
    // The same method is invoked at startup and by the host's periodic loop.
    // An integration that has not been enabled must leave the library alone.
    admin.sync_game_libraries().unwrap();
    assert!(
        client.json("GET", "/api/apps", None)["apps"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    client.json("PATCH", "/api/config", Some(json!({"steam_enabled":true,"steam_sync_all_installed":false,"steam_recent_games":1,"steam_recent_max_age_days":0})));
    assert_eq!(
        client.json("GET", "/api/steam/status", None)["importable_game_count"],
        1
    );
    assert_eq!(
        client.json("POST", "/api/steam/force_sync", Some(json!({})))["added"],
        1
    );
    client.json("PATCH", "/api/config", Some(json!({"steam_auto_sync":true,"steam_sync_all_installed":true,"steam_autosync_remove_uninstalled":true})));
    assert_eq!(
        client.json("GET", "/api/steam/status", None)["complete"],
        true
    );
    assert_eq!(
        client.json("GET", "/api/steam/status", None)["importable_game_count"],
        2
    );
    let games = client.json("GET", "/api/steam/games", None);
    assert_eq!(games["games"].as_array().unwrap().len(), 2);
    admin.sync_game_libraries().unwrap();
    assert_eq!(
        client.json("GET", "/api/apps", None)["apps"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let sync = || client.json("POST", "/api/steam/force_sync", Some(json!({})));
    assert_eq!(sync()["added"], 0);
    let list = || {
        client.json("GET", "/api/apps", None)["apps"]
            .as_array()
            .unwrap()
            .clone()
    };
    let records = list();
    let mut first = records
        .iter()
        .find(|v| v["steam-id"] == "1001")
        .unwrap()
        .clone();
    let id = first["uuid"].as_str().unwrap().to_owned();
    let cover_path = format!("/api/apps/{id}/cover");
    let (headers, cover) = client.call("GET", &cover_path, None);
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("content-type: image/png")
    );
    let image = image::load_from_memory_with_format(&cover, image::ImageFormat::Png).unwrap();
    let pixel = image.get_pixel(0, 0).0;
    assert!(
        pixel[0] > 200 && pixel[2] < 50,
        "unexpected provider artwork pixel: {pixel:?}"
    );
    let blue =
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(2, 2, image::Rgb([0, 0, 255])));
    let mut png = std::io::Cursor::new(Vec::new());
    blue.write_to(&mut png, image::ImageFormat::Png).unwrap();
    let png = png.into_inner();
    let upload = client.json(
        "POST",
        "/api/covers/upload",
        Some(json!({"data": data_encoding::BASE64.encode(&png)})),
    );
    first["image-path"] = upload["path"].clone();
    client.json("POST", "/api/apps", Some(first));
    let mut oversized = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(4097, 1)
        .write_to(&mut oversized, image::ImageFormat::Png)
        .unwrap();
    for invalid in [oversized.into_inner(), b"\x89PNG\r\n\x1a\ninvalid".to_vec()] {
        let (headers, body) = client.call(
            "POST",
            "/api/covers/upload",
            Some(json!({"data": data_encoding::BASE64.encode(&invalid)})),
        );
        assert!(headers.starts_with("HTTP/1.1 400"));
        let error: Value = serde_json::from_slice(&body).unwrap();
        assert!(error["error"].as_str().unwrap().contains("decodable PNG"));
        assert!(error.get("path").is_none());
    }
    sync();
    assert_eq!(client.call("GET", &cover_path, None).1, png);
    fs::remove_file(apps.join("appmanifest_1002.acf")).unwrap();
    fs::write(apps.join("appmanifest_9999.acf"), "broken").unwrap();
    fs::create_dir_all(apps.join("common/Third")).unwrap();
    fs::write(apps.join("appmanifest_1003.acf"), manifest(1003, "Third")).unwrap();
    client.json(
        "PATCH",
        "/api/config",
        Some(json!({"steam_exclude_games":["1001"]})),
    );
    assert_eq!(
        client.json("GET", "/api/steam/status", None)["complete"],
        false
    );
    let partial = sync();
    assert_eq!(partial["removed"], 0);
    assert_eq!(partial["added"], 1);
    assert!(list().iter().any(|v| v["steam-id"] == "1002"));
    assert!(list().iter().any(|v| v["steam-id"] == "1001"));
    assert!(list().iter().any(|v| v["steam-id"] == "1003"));
    drop(admin);
    drop(pairing);
    let pairing = make_pairing();
    let admin = AdminService::start(
        pairing.clone(),
        protected.clone(),
        &network,
        bind,
        &assets,
        0,
    )
    .unwrap();
    client.addr = admin.local_addr();
    client.cookie.clear();
    client.login();
    // Reopening the host retains the autosync policy. A later periodic pass
    // imports newly discovered entries while the scan is still partial.
    fs::create_dir_all(apps.join("common/Fourth")).unwrap();
    fs::write(apps.join("appmanifest_1004.acf"), manifest(1004, "Fourth")).unwrap();
    admin.sync_game_libraries().unwrap();
    assert!(
        client.json("GET", "/api/apps", None)["apps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["steam-id"] == "1004")
    );
    assert!(
        client.json("GET", "/api/apps", None)["apps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["steam-id"] == "1002")
    );
    assert_eq!(client.call("GET", &cover_path, None).1, png);
    fs::remove_file(apps.join("appmanifest_9999.acf")).unwrap();
    client.json(
        "PATCH",
        "/api/config",
        Some(json!({"steam_exclude_games":[]})),
    );
    assert_eq!(
        client.json("POST", "/api/steam/force_sync", Some(json!({})))["removed"],
        1
    );
    drop(admin);
    drop(pairing);
    fs::remove_dir_all(fixture).unwrap();
}
