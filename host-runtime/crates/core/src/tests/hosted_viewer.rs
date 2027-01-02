use super::*;
use streaming_host_linux_seat::{ID, viewer};
use streaming_host_sdk::settings::{PeerEdits, Schema};

#[test]
fn hosted_tsuki_is_opt_in_and_never_a_worker_target() {
    use serde_json::json;
    let db = Database::new();
    let feature = ClientFeature {
        provider: ID,
        feature: "multiseat",
        version: 1,
        client: "core.multiseat",
        capability: || Some("console"),
        exclusive: Some(streaming_host_sdk::session::ExclusiveLaunch {
            namespace: "seat-v1",
            selector: "pairedSeatV1",
        }),
    };
    let mut service = Service::configure(&db, |p| {
        let pairing = p
            .with_client_feature(feature)
            .unwrap()
            .with_session_worker(
                feature.provider,
                "seat-v1",
                "isolated",
                Box::new(move |_, _, _, _| simulated_desktop(feature)),
            )
            .unwrap();
        let reader = pairing
            .register_plugin_settings_with_peer_edits(
                ID,
                Schema::from_fields("Multiuser", viewer::fields()).unwrap(),
                PeerEdits::Deny,
            )
            .unwrap();
        pairing
            .with_local_viewer(ID, "seat-v1", "isolated", viewer::launcher(reader))
            .unwrap()
    });
    service.enable_streaming();
    let remote = Device::new();
    service.pairing.host.trust(&remote.cert, None).unwrap();
    let get = |device: &Device, url: &str| {
        https(
            &service.server,
            &service.pairing.host.cert,
            Some(device),
            url,
        )
    };
    let mut revision = 1;
    let mut save = |enabled: bool, path: &str| {
        service
            .pairing
            .plugin_settings()
            .save(
                ID,
                revision,
                [
                    ("tsuki_as_a_service".into(), json!(enabled)),
                    ("tsuki_launcher_path".into(), json!(path)),
                ]
                .into(),
            )
            .unwrap();
        revision += 1;
    };
    let store = crate::catalog_store::CatalogStore::new(service.pairing.host.database.clone());
    store
        .update(None, |_| {
            Ok(vec![json!({"name":"Example", "uuid":"game", "cmd":"true"})])
        })
        .unwrap();
    let list = || get(&remote, "/applist");
    assert!(!list().contains("Tsuki"));
    save(true, "relative/launcher");
    assert!(!list().contains("Tsuki"));
    save(true, "/bin/true");
    let enabled = list();
    let tsuki = field(
        enabled.split_once("<AppTitle>Tsuki</AppTitle>").unwrap().1,
        "ID",
    );
    assert!(enabled.contains("Example") && enabled.contains("Remote Monitor"));
    store.update(None, |records| {
        let mut records = records.clone();
        records.push(json!({"name":"Existing", "uuid":"4577649f-0b9c-4fca-9ac9-55b6aa057629", "cmd":"true"}));
        Ok(records)
    }).unwrap();
    let conflict = list();
    assert!(conflict.contains("Existing") && !conflict.contains("Tsuki"));
    store
        .update(None, |records| {
            let mut records = records.clone();
            records.pop();
            Ok(records)
        })
        .unwrap();
    let launch = |prefix: &str, app: &str| {
        format!(
            "{prefix}/launch?appid={app}&mode=1280x720x60&rikey=88888888888888888888888888888888&rikeyid=5"
        )
    };
    let worker = "/seat-v1/isolated";
    let rejected = get(&remote, &launch(worker, tsuki));
    assert_audited(
        &service,
        &rejected,
        404,
        ReasonCode::StreamTargetUnavailable,
    );
    assert!(
        !service
            .pairing
            .extensions
            .broker
            .as_ref()
            .unwrap()
            .owns_seat(&remote.cert)
    );
    save(false, "/bin/true");
    let stale = get(&remote, &launch("", tsuki));
    assert_audited(&service, &stale, 404, ReasonCode::StreamTargetUnavailable);
    save(true, "/bin/true");
    let console = get(&remote, &launch("", tsuki));
    assert!(console.contains("sessionUrl0"), "{console}");
    let sessions = service.server.handler.sessions.as_ref().unwrap();
    let active = sessions.connect_fixture();
    let grant = active.launcher_grant(&service.pairing).unwrap();
    let pieces: Vec<_> = grant.split(':').collect();
    let local = Device {
        cert: HEXLOWER.decode(pieces[3].as_bytes()).unwrap().into(),
        key: HEXLOWER.decode(pieces[4].as_bytes()).unwrap().into(),
    };
    assert!(!service.pairing.host.trusted(&local.cert).unwrap());
    assert!(
        sessions
            .launcher_client("192.0.2.1".parse().unwrap(), &local.cert, "/applist")
            .is_none()
    );
    for path in [
        "/cancel",
        "/launch?appid=1",
        "/resume",
        "/seat-v1/other/launch",
    ] {
        service.assert_denial(&get(&local, path), ReasonCode::AuthInvalid);
    }
    let key = format!(
        "client-settings/{}",
        HEXLOWER.encode(&crate::moonlight::certificate_id(&remote.cert))
    );
    let records = &service.pairing.host.records;
    let saved = records.get(&key).unwrap().unwrap_or_else(|| b"{}".to_vec());
    records.put(&key, br#"{"enabled":false}"#).unwrap();
    service.assert_denial(&get(&local, "/applist"), ReasonCode::AuthInvalid);
    records.put(&key, &saved).unwrap();
    let games = get(&local, "/applist");
    assert!(
        games.contains("Example") && games.contains("Desktop"),
        "{games}"
    );
    assert!(!games.contains("Tsuki") && !games.contains("Remote Monitor"));
    let no_recursion = get(&local, &launch(worker, tsuki));
    assert_audited(
        &service,
        &no_recursion,
        404,
        ReasonCode::StreamTargetUnavailable,
    );
    let game = crate::catalog_store::moonlight_app_id("game").to_string();
    let inner = get(&local, &launch(worker, &game));
    assert!(inner.contains("sessionUrl0"), "{inner}");
    assert_ne!(field(&inner, "sessionUrl0"), field(&console, "sessionUrl0"));
    assert_eq!(sessions.current_app().unwrap().to_string(), tsuki);
    assert!(
        service
            .pairing
            .extensions
            .broker
            .as_ref()
            .unwrap()
            .owns_seat(&remote.cert)
    );
    assert!(
        !service
            .pairing
            .extensions
            .broker
            .as_ref()
            .unwrap()
            .owns_seat(&local.cert)
    );
    drop(active);
    service.assert_denial(&get(&local, "/applist"), ReasonCode::AuthInvalid);
    assert!(list().contains("Tsuki"));
}

#[test]
#[ignore = "requires a built viewer client, seat worker and private Virtual Screen"]
fn hosted_tsuki_playback() -> Result<(), Error> {
    playback(true)
}

#[test]
#[ignore = "requires a built viewer client, seat worker and private Virtual Screen"]
fn hosted_tsuki_encoded_fallback() -> Result<(), Error> {
    playback(false)
}

fn playback(shared: bool) -> Result<(), Error> {
    use std::os::unix::fs::DirBuilderExt;
    let binary = std::env::var_os("STREAMING_TEST_CLIENT_BINARY")
        .ok_or("Set STREAMING_TEST_CLIENT_BINARY")?;
    let script = std::env::var_os("STREAMING_TEST_MULTISEAT_SCRIPT")
        .ok_or("Set STREAMING_TEST_MULTISEAT_SCRIPT")?;
    let worker =
        std::env::var_os("STREAMING_TEST_SEAT_HOST").ok_or("Set STREAMING_TEST_SEAT_HOST")?;
    let console = Database::new();
    let root = console.0.with_extension("viewer");
    std::fs::DirBuilder::new().mode(0o700).create(&root)?;
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    // test-multiseat.py reads the paired client's deployed profile layout.
    const CLIENT_PROFILE: &str = "config/tsuki";
    std::fs::create_dir_all(root.join(CLIENT_PROFILE))?;

    let mut s = Service::configure(&console, |p| {
        let p = apollo::install(p);
        let reader = p
            .register_plugin_settings_with_peer_edits(
                ID,
                Schema::from_fields("Multiuser", streaming_host_linux_seat::fields()).unwrap(),
                PeerEdits::Deny,
            )
            .unwrap();
        p.plugin_settings()
            .save(
                ID,
                1,
                [
                    ("steam_connectivity".into(), serde_json::json!("offline")),
                    ("tsuki_as_a_service".into(), serde_json::json!(true)),
                    ("tsuki_launcher_path".into(), serde_json::json!("/bin/true")),
                ]
                .into(),
            )
            .unwrap();
        let r = streaming_host_linux_seat::configure_with_settings(
            crate::serve_desktop_verification,
            reader.clone(),
            "1".as_ref(),
            worker.into(),
            Some(root.join("seat-profiles")),
        )
        .unwrap();
        p.with_client_feature(r.feature)
            .unwrap()
            .with_device_status(r.status, r.device_status)
            .unwrap()
            .with_desktop_worker_retention(ID, "seat-v1", r.target, r.factory, r.replace_idle)
            .unwrap()
            .with_local_viewer(ID, "seat-v1", r.target, viewer::launcher(reader))
            .unwrap()
    });
    s.enable_streaming();
    client_integration::disable_capture(&s.pairing)?;
    let device = Device::new();
    s.pairing.host.trust(&device.cert, None)?;
    let pin = s.pairing.host.cert.clone();
    crate::catalog_store::CatalogStore::new(s.pairing.host.database.clone()).update(
        None,
        |_| {
            Ok(vec![serde_json::json!({
                "name":"Hosted game", "uuid":"7c9ae9f7-b60e-4327-85ea-caae2d9697a8",
                "cmd":"exec xmessage -timeout 12 -bg red -center 'Hosted game'"
            })])
        },
    )?;
    let get = |path: &str| https(&s.server, &pin, Some(&device), path);
    let list = get("/applist");
    let id = field(
        list.split_once("<AppTitle>Tsuki</AppTitle>").unwrap().1,
        "ID",
    );
    let launch = get(&format!(
        "/launch?appid={id}&mode=1280x720x60&rikey=88888888888888888888888888888888&rikeyid=5"
    ));
    assert!(launch.contains("sessionUrl0"), "{launch}");

    let active = s
        .server
        .handler
        .sessions
        .as_ref()
        .unwrap()
        .connect_fixture();
    let grant = active.launcher_grant(&s.pairing)?;
    let local = s.server.start()?;
    let mut command = std::process::Command::new("python3");
    command.env("STREAMING_LAUNCH_V1", grant);
    let viewer = if shared {
        Some(active.local_viewer()?)
    } else {
        command.env_remove("STREAMING_LOCAL_VIDEO_V1");
        None
    };
    if let Some(source) = &viewer {
        command.env("STREAMING_LOCAL_VIDEO_V1", source.environment());
    }
    let port = local.http_addr().port().to_string();
    let mut process = command
        .arg(script)
        .arg(binary)
        .arg("--hosted")
        .arg(&root)
        .arg(&port)
        .arg(&port)
        .spawn()?;
    if let Some(source) = viewer {
        let encoder = active.video_encoder()?;
        let mut pictures = 0;
        let mut coded = 0;
        let mut bytes = Vec::new();
        while process.try_wait()?.is_none() {
            if let Some(Some(frame)) = source.poll() {
                pictures += 1;
                let units =
                    encoder.encode(streaming_host_sdk::encoder::EncoderFrame::DmaBuf(frame))?;
                for unit in units.into_iter().flatten() {
                    coded += 1;
                    bytes.extend_from_slice(&unit.bytes);
                }
            } else {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        assert!(process.wait()?.success());
        assert!(
            source.poll().is_none(),
            "console capture must resume on viewer exit"
        );
        eprintln!(
            "Outgoing encoder received {pictures} processed pictures and emitted {coded} units"
        );
        assert!(coded > 30 && coded <= pictures);
        let path = root.join("outgoing.h264");
        std::fs::write(&path, bytes)?;
        let sample = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args([
                "-vf",
                "select=eq(n\\,30)",
                "-frames:v",
                "1",
                "-pix_fmt",
                "rgb24",
                "-f",
                "rawvideo",
                "-",
            ])
            .output()?;
        assert!(
            sample.status.success(),
            "{}",
            String::from_utf8_lossy(&sample.stderr)
        );
        assert_eq!(sample.stdout.len(), 640 * 480 * 3);
        let mut lit = 0;
        let mut red = 0;
        for p in sample.stdout.as_chunks::<3>().0 {
            if p[0] > 40 {
                lit += 1;
            }
            if p[0].saturating_sub(p[1]) > 60 {
                red += 1;
            }
        }
        eprintln!("Decoded outgoing sample has {lit} lit and {red} red pixels");
        assert!(
            lit > 100 && red < 1000,
            "expected visible grayscale game and HUD"
        );
    }
    assert!(process.wait()?.success());
    Ok(())
}
