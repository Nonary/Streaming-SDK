use std::path::Path;
use std::sync::{Arc, atomic::AtomicBool};
use streaming_client::{Application, Mode, Stream};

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
}
