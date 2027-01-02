use super::*;

#[test]
fn worker_panics_release_only_the_failed_reservation() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let db = Database::new();
    struct FailedCleanup;
    impl Drop for FailedCleanup {
        fn drop(&mut self) {
            panic!("channel cleanup failed");
        }
    }
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let feature = ClientFeature {
        provider: "example",
        feature: "room",
        client: "example.client",
        version: 1,
        capability: || Some("primary"),
        exclusive: Some(streaming_host_sdk::session::ExclusiveLaunch {
            namespace: "room-v1",
            selector: "pairedRoomV1",
        }),
    };
    let mut svc = Service::configure(&db, |p| {
        apollo::install(p)
            .with_client_feature(feature)
            .unwrap()
            .with_session_worker(
                feature.provider,
                "room-v1",
                "isolated",
                Box::new(
                    move |_, _, _, _| match counter.fetch_add(1, Ordering::SeqCst) {
                        0 => panic!("factory failed"),
                        1 => {
                            let cleanup = FailedCleanup;
                            Ok(Box::new(move |_, _, _| {
                                let _keep = &cleanup;
                                panic!("exchange failed")
                            }))
                        }
                        _ => simulated_desktop(feature),
                    },
                ),
            )
            .unwrap()
    });
    svc.enable_streaming();
    let device = Device::new();
    svc.pairing.host.trust(&device.cert, None).unwrap();
    let call = |path: &str| https(&svc.server, &svc.pairing.host.cert, Some(&device), path);
    let args = "?appid=1&mode=1280x720x60&rikey=88888888888888888888888888888888&rikeyid=5";
    let other = format!("/launch{args}");
    assert_eq!(field(&call(&other), "gamesession"), "1");
    let worker = format!("/room-v1/isolated/launch{args}");
    for attempt in 1..=3 {
        // The worker thread may still be releasing its channel after the reply.
        let deadline = Instant::now() + Duration::from_secs(2);
        let response = loop {
            let response = call(&worker);
            if !response.contains("status_code=\"409\"") {
                break response;
            }
            assert!(Instant::now() < deadline, "worker reservation leaked");
            thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(attempts.load(Ordering::SeqCst), attempt);
        if attempt < 3 {
            assert!(response.contains("<audit_id>") && !response.contains("sessionUrl0"));
        } else {
            assert_eq!(field(&response, "gamesession"), "1");
        }
        assert!(call(&other).contains("status_code=\"409\""));
    }
    call("/unpair");
}

#[test]
fn replacing_an_idle_worker_requires_its_providers_opt_in() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use streaming_host_sdk::session::{DesktopWorkerFactory, ExclusiveLaunch};

    for opt_in in [false, true] {
        let db = Database::new();
        let starts = Arc::new(AtomicUsize::new(0));
        let count = starts.clone();
        // The first transport reports a paused session. Its replacement is live.
        let factory: DesktopWorkerFactory = Box::new(move |_, mode, _| {
            assert_eq!(mode.fps, 60);
            assert!(!mode.hdr);
            let generation = count.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(move |bytes, _, reply| {
                let request: serde_json::Value = serde_json::from_slice(bytes)?;
                let response = if request.get("Start").is_some() {
                    serde_json::json!({"Reserved": 49153})
                } else if request.get("Delivered").is_some() {
                    serde_json::json!("Acknowledged")
                } else {
                    assert!(request.get("Poll").is_some());
                    serde_json::json!(if generation == 0 { "Retained" } else { "Live" })
                };
                reply.extend(serde_json::to_vec(&response)?);
                Ok(())
            }))
        });
        let mut svc = Service::configure(&db, |p| {
            let p = apollo::install(p)
                .with_client_feature(ClientFeature {
                    provider: "example",
                    feature: "workspace",
                    client: "example.workspace",
                    version: 1,
                    capability: || Some("local"),
                    exclusive: Some(ExclusiveLaunch {
                        namespace: "room-v1",
                        selector: "pairedRoomV1",
                    }),
                })
                .unwrap();
            if opt_in {
                p.with_desktop_worker_retention(
                    "example",
                    "room-v1",
                    "guest",
                    factory,
                    Some(Duration::from_secs(2)),
                )
            } else {
                p.with_desktop_worker("example", "room-v1", "guest", factory)
            }
            .unwrap()
        });
        svc.enable_streaming();
        let device = Device::new();
        svc.pairing.host.trust(&device.cert, None).unwrap();
        let broker = svc.pairing.extensions.broker.as_ref().unwrap();
        let url = "/room-v1/guest/launch?appid=1&mode=1280x720x60&rikey=88888888888888888888888888888888&rikeyid=5";
        let call = |client: &Device| https(&svc.server, &svc.pairing.host.cert, Some(client), url);
        let wait_ready = || {
            let end = Instant::now() + Duration::from_secs(2);
            while broker.current(&device.cert).is_none() {
                assert!(Instant::now() < end, "no worker state received");
                thread::sleep(Duration::from_millis(10));
            }
        };
        let first = call(&device);
        assert!(first.contains("sessionUrl0"), "{first}");
        wait_ready();
        assert!(!broker.connected(&device.cert));
        assert!(!call(&Device::new()).contains("sessionUrl0"));
        let next = call(&device);
        if opt_in {
            assert!(next.contains("sessionUrl0"), "{next}");
            wait_ready();
            assert!(broker.connected(&device.cert));
            assert!(call(&device).contains("status_code=\"409\""));
        } else {
            assert!(next.contains("status_code=\"409\""), "{next}");
            assert!(broker.current(&device.cert).is_some());
        }
        assert_eq!(starts.load(Ordering::SeqCst), if opt_in { 2 } else { 1 });
        assert!(broker.disconnect(&device.cert));
    }
}

#[test]
fn a_connection_report_reaches_only_its_owners_local_worker() {
    use crate::moonlight::delivery::Report;
    use streaming_host_sdk::session::{ExclusiveLaunch, WorkerFactory};

    let db = Database::new();
    let (tell, told) = std::sync::mpsc::channel();
    let factory: WorkerFactory = Box::new(move |id, _, _, _| {
        let (id, tell) = (id.to_owned(), tell.clone());
        Ok(Box::new(move |bytes, _, reply| {
            let request: serde_json::Value = serde_json::from_slice(bytes)?;
            let response = if request.get("Start").is_some() {
                serde_json::json!({"Reserved": 49153})
            } else if request.get("Delivered").is_some() {
                serde_json::json!("Acknowledged")
            } else {
                // A worker from before this field sees an unchanged request.
                if let Some(sent) = request["Poll"]["delivery"]["sent"].as_u64() {
                    let _ = tell.send((id.clone(), sent));
                }
                serde_json::json!("Live")
            };
            reply.extend(serde_json::to_vec(&response)?);
            Ok(())
        }))
    });
    let mut svc = Service::configure(&db, |p| {
        apollo::install(p)
            .with_client_feature(ClientFeature {
                provider: "example",
                feature: "workspace",
                client: "example.workspace",
                version: 1,
                capability: || Some("local"),
                exclusive: Some(ExclusiveLaunch {
                    namespace: "room-v1",
                    selector: "pairedRoomV1",
                }),
            })
            .unwrap()
            .with_session_worker("example", "room-v1", "guest", factory)
            .unwrap()
    });
    svc.enable_streaming();
    let broker = svc.pairing.extensions.broker.as_ref().unwrap();
    let url = "/room-v1/guest/launch?appid=1&mode=1280x720x60&rikey=88888888888888888888888888888888&rikeyid=5";
    let devices = [Device::new(), Device::new()];
    let ids = devices.each_ref().map(|device| {
        svc.pairing.host.trust(&device.cert, None).unwrap();
        let launch = https(&svc.server, &svc.pairing.host.cert, Some(device), url);
        assert!(launch.contains("sessionUrl0"), "{launch}");
        let end = Instant::now() + Duration::from_secs(2);
        while broker.current(&device.cert).is_none() {
            assert!(Instant::now() < end, "no worker state received");
            thread::sleep(Duration::from_millis(10));
        }
        svc.pairing
            .client(
                Some(&device.cert),
                streaming_host_sdk::client::Signal::Ordinary,
            )
            .unwrap()
            .uuid()
    });
    let report = |sent| Report {
        window_ms: 1000,
        sent,
        ..Report::default()
    };
    broker.relay_delivery(&[0; 32], report(1));
    for (index, sent) in [(1, 60), (0, 61)] {
        let owner = crate::moonlight::certificate_id(&devices[index].cert);
        broker.relay_delivery(&owner, report(sent));
        let actual = told.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(actual, (ids[index].clone(), u64::from(sent)));
    }
    assert!(told.try_recv().is_err(), "each report is sent once");
    for device in &devices {
        assert!(broker.disconnect(&device.cert));
    }
}

/// Exercise the actual paired HTTP -> worker -> RTSP path across fresh launches.
/// Keep the test profiles outside the operator's persistent seats.
#[cfg(moonlight_host)]
#[test]
#[ignore = "requires STREAMING_TEST_SEAT_HOST, native Steam offline login, FUSE, private Virtual Screen, KWin, Xwayland, xmessage and GPU"]
fn linux_private_worker_launches_application_and_qualifies_play() {
    let exe = PathBuf::from(std::env::var_os("STREAMING_TEST_SEAT_HOST").expect("built host"));
    let db = Database::new();
    let profiles = db.0.with_extension("test-profiles");
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&profiles)
        .unwrap();
    let _cleanup = Cleanup(profiles.clone());
    let mut service = Service::configure(&db, |p| {
        use streaming_host_linux_seat as seat;
        use streaming_host_sdk::settings::{PeerEdits, Schema};
        let p = apollo::install(p);
        let reader = p
            .register_plugin_settings_with_peer_edits(
                seat::ID,
                Schema::from_fields("Multiuser", seat::fields()).unwrap(),
                PeerEdits::Deny,
            )
            .unwrap();
        p.plugin_settings()
            .save(
                seat::ID,
                1,
                [("steam_connectivity".into(), serde_json::json!("offline"))].into(),
            )
            .unwrap();
        let r = seat::configure_with_settings(
            crate::serve_desktop_verification,
            reader,
            "1".as_ref(),
            exe,
            Some(profiles.clone()),
        )
        .unwrap();
        p.with_client_feature(r.feature)
            .unwrap()
            .with_device_status(r.status, r.device_status)
            .unwrap()
            .with_desktop_worker_retention(seat::ID, "seat-v1", r.target, r.factory, r.replace_idle)
            .unwrap()
    });
    service.enable_streaming();
    let device = Device::new();
    service.pairing.host.trust(&device.cert, None).unwrap();
    let call = |path: &str| {
        https(
            &service.server,
            &service.pairing.host.cert,
            Some(&device),
            path,
        )
    };
    let uuid = "7c9ae9f7-b60e-4327-85ea-caae2d9697a8";
    let app = crate::catalog_store::moonlight_app_id(uuid);
    let command = r#"set -eu
test -e /tmp/seat/ready
test -e /dev/input/event0 && test ! -e /dev/uinput
cd "$HOME"
file=.local/share/Steam/config/amaterasu-private-test
printf x >> "$file"
printf x >> game.save
cmp game.save "$file"
cp game.save proof
exec xmessage -center 'Private desktop'"#;
    crate::catalog_store::CatalogStore::new(service.pairing.host.database.clone())
        .update(None, |_| {
            Ok(vec![serde_json::json!({
                "name":"Seat test","uuid":uuid,"cmd":command
            })])
        })
        .unwrap();
    let broker = service.pairing.extensions.broker.as_ref().unwrap();
    let endpoint = |xml: &str| -> SocketAddr {
        field(xml, "sessionUrl0")
            .strip_prefix("rtspenc://")
            .unwrap()
            .parse()
            .unwrap()
    };
    let mut previous = None;
    let mut console = None;
    let wait = |reason, f: &dyn Fn() -> bool| {
        let end = Instant::now() + Duration::from_secs(35);
        while !f() {
            assert!(Instant::now() < end, "{reason}");
            thread::sleep(Duration::from_millis(100));
        }
    };
    for pass in 1..=3 {
        let key = 0x80 + pass as u8;
        let url = format!(
            "/seat-v1/isolated/launch?appid={app}&mode=640x480x60&rikey={}&rikeyid={pass}&gcpersist=1",
            HEXLOWER.encode(&[key; 16])
        );
        let launch = call(&url);
        assert!(
            launch.contains("sessionUrl0"),
            "fresh launch {pass}: {launch}"
        );
        let address = endpoint(&launch);
        if let Some(old) = previous {
            assert!(
                TcpStream::connect_timeout(&old, Duration::from_millis(100)).is_err(),
                "old worker still listening"
            );
        }
        let reply = encrypted_h264_play(&launch, &[key; 16]);
        assert!(reply.starts_with("RTSP/1.0 200"), "{reply}");
        let profile = std::fs::read_dir(&profiles)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        wait("offline Steam, game save or profile check failed", &|| {
            std::fs::read(profile.join("home/proof")).is_ok_and(|data| data == vec![b'x'; pass])
        });
        assert_eq!(std::fs::read_dir(&profiles).unwrap().count(), 1);
        if pass == 1 {
            let main = call(
                "/seat-v1/console/launch?appid=1&mode=640x480x60&rikey=82828282828282828282828282828282&rikeyid=8",
            );
            console = Some(endpoint(&main));
        }
        assert_ne!(Some(address), console);
        wait("worker did not report live", &|| {
            broker.connected(&device.cert)
        });
        assert!(
            call(&url).contains("status_code=\"409\""),
            "duplicate launch replaced a live worker"
        );
        match pass {
            1 => {
                let info = call("/seat-v1/isolated/serverinfo");
                let generation = field(&info, "WorkerGeneration");
                let quit = format!(
                    "/seat-v1/isolated/cancel?pairedSessionApp={app}&workerGeneration={generation}"
                );
                assert!(call(&quit).contains("<cancel>1"));
                assert!(!call(&quit).contains("<cancel>1"));
                assert!(
                    TcpStream::connect_timeout(&console.unwrap(), Duration::from_millis(250))
                        .is_ok()
                );
            }
            // No media keepalives. Let the normal stream timeout retain the
            // application, then use a fresh launch instead of a resume.
            2 => wait("stream did not go idle", &|| {
                !broker.connected(&device.cert)
            }),
            _ => {
                call("/unpair");
            }
        }
        previous = Some(address);
    }
    wait("worker retained after unpair", &|| {
        !broker.owns_seat(&device.cert)
    });
    assert!(TcpStream::connect_timeout(&previous.unwrap(), Duration::from_millis(100)).is_err());
}
