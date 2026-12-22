use super::*;
use serde_json::json;
use std::sync::{Arc, Mutex};
use vibeshine_sdk::logging::Diagnostic;
use vibeshine_sdk::outcome::Disposition;

fn logger() -> Logger {
    Logger::new(|_| Ok(()))
}

fn settings(mode: &str, input: bool) -> Values {
    schema()
        .effective_values(&Values::from([
            ("mode".into(), json!(mode)),
            ("input_only".into(), json!(input)),
            ("legacy_ordering".into(), json!(true)),
        ]))
        .unwrap()
}

fn profile() -> Profile {
    INTERPRET
        .run(
            &Apollo,
            &Request {
                signal: Signal::Exclusive,
                settings: settings("auto", true),
                ..Request::default()
            },
            &logger(),
        )
        .result
}

#[test]
fn activation_is_request_scoped_until_the_host_recognizes_the_pairing() {
    let query = |path: &str, fields: &[(&str, &str)]| {
        detect(path, |key| {
            fields.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
        })
    };
    for (field, value) in [
        ("appuuid", DESKTOP_UUID),
        ("scaleFactor", "100"),
        ("virtualDisplay", "0"),
        ("mode", "1280x720x59.94"),
        ("mode", "1280x720x60000"),
    ] {
        assert_eq!(query("/launch", &[(field, value)]), Signal::Exclusive);
        assert_eq!(query("/resume", &[(field, value)]), Signal::Exclusive);
        assert_eq!(query("/serverinfo", &[(field, value)]), Signal::Ordinary);
    }
    let model = [
        ("uniqueid", "123"),
        ("uuid", DESKTOP_UUID),
        ("devicename", "Phone"),
    ];
    assert_eq!(query("/serverinfo", &model), Signal::Discovery);
    assert_eq!(query("/applist", &model), Signal::Discovery);
    assert_eq!(query("/serverinfo", &model[..2]), Signal::Ordinary);
    assert_eq!(query("/pair", &model), Signal::Ordinary);
    assert_eq!(
        query("/launch", &[("appid", "1"), ("mode", "1280x720x60")]),
        Signal::Ordinary
    );
    assert_eq!(query("/actions/clipboard", &[]), Signal::Exclusive);
    assert_eq!(query("/pair", &[("otpauth", "proof")]), Signal::Exclusive);
    for (mode, signal, remembered, expected) in [
        ("auto", Signal::Ordinary, false, false),
        ("auto", Signal::Discovery, false, true),
        ("auto", Signal::Exclusive, false, true),
        ("auto", Signal::Ordinary, true, true),
        ("enabled", Signal::Ordinary, false, true),
        ("disabled", Signal::Exclusive, true, false),
    ] {
        let reply = INTERPRET.run(
            &Apollo,
            &Request {
                signal,
                remembered,
                settings: settings(mode, true),
                ..Request::default()
            },
            &logger(),
        );
        reply.decision.check_result(true).unwrap();
        let p = reply.result;
        assert_eq!(p.active, expected);
        assert_eq!(p.catalog.tiles.len(), if expected { 3 } else { 0 });
        assert_eq!(p.remember, expected && signal == Signal::Exclusive);
    }
}

#[test]
fn pages_use_absolute_indices_and_leave_xml_escaping_to_the_host() {
    let p = profile();
    let mut entries = vec![
        p.catalog.desktop.unwrap(),
        Entry {
            id: 42,
            uuid: "73b4a108-b564-4035-bf04-9b5cb66f3b51".into(),
            name: "One < Two & Three".into(),
        },
    ];
    entries.extend(p.catalog.tiles.into_iter().map(|t| t.entry));
    let mut page = Page {
        total: entries.len(),
        entries,
        hdr: true,
        context: p.context,
        ..Page::default()
    };
    let rows = PAGE.run(&Apollo, &page, &logger()).result;
    assert_eq!(rows[1].title, "\u{200b}\u{200b}\u{200c}One < Two & Three");
    assert_eq!(rows[1].fields[1], ("IDX".into(), "1".into()));
    assert_eq!(
        rows.iter().map(|r| r.id).collect::<Vec<_>>(),
        [DESKTOP, 42, VIRTUAL, INPUT]
    );
    page.current = Some(42);
    page.offset = 1;
    page.entries.remove(0);
    let busy = PAGE.run(&Apollo, &page, &logger()).result;
    assert_eq!(
        busy.iter().map(|r| r.id).collect::<Vec<_>>(),
        [42, INPUT, TERMINATE]
    );
    assert_eq!(busy[0].title, rows[1].title);
    page.restricted = true;
    let notice = PAGE.run(&Apollo, &page, &logger()).result;
    assert_eq!(notice.len(), 1);
    assert_eq!(notice[0].title, "Permission Denied");
}

#[test]
fn discovery_limits_permissions_and_never_reveals_command_lines() {
    let p = profile();
    let mut facts = DiscoveryFacts {
        current: p.catalog.desktop,
        available: [operations::CATALOG.to_string(), "shortcut.run".into()].into(),
        attributes: Values::from([("perm".into(), SUPPORTED.into())]),
        shortcuts: vec!["TV & <sound>".into()],
        context: p.context,
        ..DiscoveryFacts::default()
    };
    let discover = |f: &DiscoveryFacts| DISCOVERY.run(&Apollo, f, &logger()).result;
    let public = discover(&facts);
    assert_eq!(public.game, 0);
    assert_eq!(
        public.fields,
        [
            ("Permission".into(), "0".into()),
            ("currentgameuuid".into(), String::new())
        ]
    );
    facts.paired = true;
    let paired = discover(&facts);
    assert_eq!(paired.game, 0);
    assert!(
        paired
            .fields
            .contains(&("ServerCommand".into(), "TV & <sound>".into()))
    );
    assert!(
        paired
            .fields
            .contains(&("VirtualDisplayDriverReady".into(), "false".into()))
    );
    facts.available.remove("shortcut.run");
    facts.context.clear();
    let ordinary = discover(&facts);
    assert_eq!(ordinary.game, 1);
    assert_eq!(ordinary.state, "SUNSHINE_SERVER_BUSY");
    assert!(!ordinary.fields.iter().any(|(k, _)| k == "ServerCommand"));
}

#[test]
fn render_policy_keeps_millihertz_scales_even_and_recovers_after_invalid_scale() {
    let p = profile();
    let mode = parse_mode("1920x1080x59940").unwrap();
    assert_eq!(mode, parse_mode("1920x1080x59.94").unwrap());
    assert_eq!(mode.fps(), 60);
    assert_eq!(parse_mode("1280x720x60"), parse_mode("1280x720x60000"));
    for value in [
        "0x2160x60",
        "1x1x.123",
        "1x1x60.0000",
        "1x1x60x3",
        "1x1x4294967295.01",
        "1x1x0",
    ] {
        assert_eq!(parse_mode(value), None);
    }
    let warnings = Arc::new(Mutex::new(Vec::new()));
    let sink = warnings.clone();
    let log = Logger::with_diagnostics(move |event| {
        if let Diagnostic::Warning(w) = event {
            sink.lock().unwrap().push(w.clone());
        }
        Err(std::io::Error::other("unavailable"))
    });
    let mut request = Launch {
        app: p.catalog.desktop.unwrap(),
        tile: None,
        preferences: Default::default(),
        attributes: Default::default(),
        device: Default::default(),
        requested: mode,
        virtual_display: Some(false),
        hdr: true,
        local_audio: false,
        active: true,
        fields: Fields::from([("scaleFactor".into(), "9999999".into())]),
        context: p.context,
    };
    let reply = PLAN.run(&Apollo, &request, &log);
    assert_eq!(reply.result.display, Some(mode));
    assert_eq!(reply.result.virtual_display, None);
    assert_eq!(
        reply.decision.disposition(),
        Disposition::Changed(FailureAction::UseFallback)
    );
    assert_eq!(warnings.lock().unwrap().len(), 1);
    request.preferences.scale_factor = Some(67);
    request.fields.insert("scaleFactor".into(), "150".into());
    request.tile = Some(TileAction::VirtualDesktop);
    let result = PLAN.run(&Apollo, &request, &log);
    result.decision.check_result(true).unwrap();
    let plan = result.result;
    let display = plan.display.unwrap();
    assert_eq!((display.width, display.height), (1286, 722));
    assert_eq!(plan.virtual_display, Some(true));
    assert_eq!(warnings.lock().unwrap().len(), 1);
    assert!(
        plan.variables
            .iter()
            .any(|v| v.name == "APOLLO_APP_STATUS" && matches!(v.value, Property::AppStatus))
    );
    request.device.display_mode = "1280x720x120".into();
    request.device.prefer_virtual = true;
    request.tile = None;
    request.fields.insert("scaleFactor".into(), "125".into());
    request.preferences.scale_factor = None;
    let plan = PLAN.run(&Apollo, &request, &log).result;
    assert_eq!(plan.display, parse_mode("1600x900x120"));
    assert_eq!(plan.virtual_display, Some(true));
}

#[test]
fn configuration_failure_is_reported_and_recovery_is_independent() {
    let mut request = Request {
        signal: Signal::Exclusive,
        ..Request::default()
    };
    let result = INTERPRET.run(&Apollo, &request, &logger());
    assert!(!result.result.active);
    assert_eq!(
        result.decision.disposition(),
        Disposition::Changed(FailureAction::UseFallback)
    );
    result.decision.check_result(true).unwrap();
    request.settings = settings("auto", false);
    let result = INTERPRET.run(&Apollo, &request, &logger());
    assert!(result.result.active);
    assert_eq!(result.decision.disposition(), Disposition::Fulfilled);
}
