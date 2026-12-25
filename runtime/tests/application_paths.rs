//! A separate integration test owns the process-wide application registration.
use std::{
    fs,
    path::{Path, PathBuf},
};
use streaming_client::{Application, ApplicationPaths, Discovery, Result};

fn create_directory(path: impl AsRef<Path>) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    fs::create_dir(path)
}

#[test]
fn explicit_paths_supply_pairing_and_trusted_bindings() -> Result<()> {
    let sandbox = tempfile::tempdir()?;
    let base = sandbox.path().join("private");
    let bundle = sandbox.path().join("trusted");
    let id = "org.example.viewer";
    let app = Application::new("Viewer", id);
    create_directory(&base)?;
    create_directory(&bundle)?;
    let paths = ApplicationPaths {
        private_data: Some(base.clone()),
        bundled_plugins: Some(bundle.clone()),
    };
    for bad in [
        PathBuf::from("relative"),
        base.join("../trusted"),
        base.join("missing"),
    ] {
        let invalid = ApplicationPaths {
            private_data: Some(bad.clone()),
            ..paths.clone()
        };
        assert!(app.initialize_with_paths(invalid).is_err());
        let invalid = ApplicationPaths {
            bundled_plugins: Some(bad),
            ..paths.clone()
        };
        assert!(app.initialize_with_paths(invalid).is_err());
    }

    // Failed setup attempts must leave the process available for a valid one.
    let mut player = app.initialize_with_paths(paths)?;
    assert!(app.initialize().is_err());
    assert!(matches!(player.discover()?, Discovery::Service(_)));
    let profile = base.join(id);
    assert!(!profile.exists());

    // A sibling application uses the same endpoint and private base. Its
    // invalid local record must be invisible to this client. Neither lookup
    // can reach a live host because there is no valid identity.
    let sibling = base.join("org.example.other");
    let record = "127.0.0.1_47989.pair";
    create_directory(&sibling)?;
    create_directory(sibling.join(record))?;
    let error = player
        .library("127.0.0.1:47989")
        .err()
        .expect("no pairing for this application");
    assert!(
        error
            .to_string()
            .contains("no authenticated pairing profile"),
        "{error}"
    );
    assert!(!profile.exists());

    // Move the very same record under the selected ID. It must now be read
    // and rejected as an invalid file.
    create_directory(&profile)?;
    fs::rename(sibling.join(record), profile.join(record))?;
    let error = player
        .library("127.0.0.1:47989")
        .err()
        .expect("invalid pairing record");
    assert!(
        error.to_string().contains("private regular file"),
        "{error}"
    );

    // Managed user data can never register native code. The same malformed
    // binding in the explicit package must be rejected.
    let managed = profile.join("plugins");
    create_directory(&managed)?;
    fs::write(managed.join("host-provider.json"), b"{")?;
    assert!(matches!(player.discover()?, Discovery::Service(_)));
    fs::write(bundle.join("host-provider.json"), b"{")?;
    let error = player.discover().unwrap_err();
    assert!(
        error.to_string().contains("invalid host-provider binding"),
        "{error}"
    );
    Ok(())
}
