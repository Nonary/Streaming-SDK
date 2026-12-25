use std::path::Path;
use std::sync::{Arc, atomic::AtomicBool};
use streaming_client::{
    Activity, Application, ControllerOptions, DecoderPolicy, DesktopOptions, FixtureOptions, Mode,
    PostProcess, Server, SessionAction, SignedFaceMap, Stream, VaapiDevice,
};

#[test]
fn one_client_owns_the_runtime_and_can_cancel_before_opening_devices() {
    let app = Application::new("Player", "example-player");
    let mut player = app.initialize().unwrap();
    assert!(app.initialize().is_err());
    let stop = Arc::new(AtomicBool::new(true));
    player.stream("", "", Stream::default(), &stop).unwrap();
    let error = player
        .play_fixture(Path::new("missing"), Mode::default(), &stop)
        .unwrap_err();
    assert_eq!(error.to_string(), "playback cancelled");

    assert_eq!(
        player
            .play_fixture_bytes(&[], FixtureOptions::default(), &stop)
            .unwrap_err()
            .to_string(),
        "playback cancelled"
    );
    let stop = Arc::new(AtomicBool::new(false));
    let fixture = FixtureOptions {
        decoder: Some(DecoderPolicy::Software),
        vaapi: Some(VaapiDevice::Auto),
        ..Default::default()
    };
    let error = player
        .play_fixture_with_options(Path::new("missing"), fixture, &stop)
        .unwrap_err();
    assert!(error.to_string().contains("VA-API cannot be combined"));
    let mut invalid = |request| {
        player
            .stream("", "", request, &stop)
            .unwrap_err()
            .to_string()
    };
    let request = Stream {
        decoder: Some(DecoderPolicy::Hardware),
        controller: ControllerOptions {
            background: true,
            ..Default::default()
        },
        desktop: DesktopOptions {
            grab: 3,
            ..Default::default()
        },
        ..Default::default()
    };
    assert_eq!(invalid(request), "invalid mouse and keyboard request");
    let request = Stream {
        channels: Some(2),
        channel_mask: Some("0x33".into()),
        ..Default::default()
    };
    assert!(invalid(request).contains("choose one audio mode"));
    let request = Stream {
        face_map: Some(SignedFaceMap {
            directory: "plugins/swap".into(),
            publisher_key: "input.pem".into(),
        }),
        post_process: Some(PostProcess::Signed {
            directory: "plugins/filter".into(),
            publisher_key: "video.pem".into(),
        }),
        ..Default::default()
    };
    assert!(invalid(request).contains("same publisher key"));
}

#[test]
fn consumers_can_match_host_activity_and_launch_actions() {
    let server = Server {
        name: "Example".into(),
        id: "host".into(),
        state: "TEST_SERVER_BUSY".into(),
        app: 7,
        paired: true,
        paired_session_control: true,
        fields: None,
        run: None,
        version: String::new(),
        gfe_version: None,
        codecs: 0,
        https_port: 0,
        sleep_supported: false,
        legacy_pyrowave: false,
        addresses: Default::default(),
    };
    assert_eq!(server.activity(), Activity::ReportedApp);
    assert_eq!(
        server.session_action(7, Some(true)).unwrap(),
        SessionAction::ResumePaired
    );
    assert!(server.session_action(7, Some(false)).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn embedded_fixture_applies_the_requested_filter() -> streaming_client::Result<()> {
    // SDL and the SDK client are process-wide. Keep the headless renderer
    // private to this test, including when the test suite runs in parallel.
    const WORKER: &str = "SDK_EMBEDDED_FIXTURE_WORKER";
    if std::env::var_os(WORKER).is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "embedded_fixture_applies_the_requested_filter",
                "--nocapture",
            ])
            .env(WORKER, "1")
            .env("SDL_VIDEODRIVER", "dummy")
            .output()?;
        let stdout = String::from_utf8(output.stdout)?;
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let digest = |prefix: &str| {
            stdout
                .lines()
                .find_map(|line| line.strip_prefix(prefix))
                .unwrap()
        };
        assert_ne!(
            digest("canonical planar SHA-256: "),
            digest("renderer input YUV420P SHA-256: ")
        );
        return Ok(());
    }

    let mut player = Application::new("Player", "example-player").initialize()?;
    let options = FixtureOptions {
        decoder: Some(DecoderPolicy::Software),
        profile: Some("h264".into()),
        post_process: Some(PostProcess::Grayscale),
        ..Default::default()
    };
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/sweep-720p.h264au");
    player.play_fixture_with_options(&path, options, &Arc::new(AtomicBool::new(false)))
}
