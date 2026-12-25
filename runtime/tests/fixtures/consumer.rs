//! Public API exercise for the loopback peer in test-stream-providers.py.
use std::{
    process::ExitCode,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};
use streaming_client::{
    Application, ApplicationPaths, ControllerOptions, DecoderPolicy, DesktopOptions, HostStatus,
    Mode, PostProcess, Result, Stream,
};

fn main() -> Result<ExitCode> {
    // The fixture installs its executable in bin/ and its trusted providers
    // separately. Recreate the same registration in any worker process.
    let exe = std::env::current_exe()?;
    let package = exe
        .parent()
        .and_then(|bin| bin.parent())
        .ok_or("missing test package")?;
    let mut client = Application::new("Embedded viewer", "org.example.viewer")
        .initialize_with_paths(ApplicationPaths {
            private_data: Some(package.join("private")),
            bundled_plugins: Some(package.join("core-plugins")),
        })?;
    if let Some(code) = client.worker() {
        return Ok(code);
    }
    let hosts = client.browse(Duration::from_secs(1))?;
    assert_eq!(hosts.len(), 1);
    let address = &hosts[0].address;
    assert_eq!(hosts[0].name, "Studio");
    assert_eq!(client.host_status(address)?, HostStatus::Candidate);
    client.pair_host(address, |_| panic!("this provider needs no PIN"))?;
    let catalog = client.catalog(address)?;
    assert_eq!(
        client.host_status(address)?,
        HostStatus::Paired(catalog.identity().into())
    );
    assert_eq!(catalog.address(), address);
    assert_ne!(catalog.identity(), hosts[0].name);
    assert_eq!(catalog.name(), "Room");
    assert!(catalog.idle());
    assert_eq!(catalog.apps().len(), 1);
    let app = &catalog.apps()[0];
    assert_eq!(app.title, "Paint");
    assert!(client.quit_app(&catalog, &app.id).is_err());
    assert_eq!(client.cover(&catalog, &app.id)?, b"art\0work");
    assert!(client.cover(&catalog, "missing").is_err());
    let stop = Arc::new(AtomicBool::new(false));
    let other = Stream {
        library_host: Some("different-library".into()),
        ..Default::default()
    };
    assert!(client.stream_app(&catalog, &app.id, other, &stop).is_err());
    let mode = Mode::parse("1280x720x60")?;
    let request = |resume| Stream {
        mode: Some(mode),
        channel_mask: Some("0x33".into()),
        host_speakers: true,
        profile: Some("h264".into()),
        decoder: Some(DecoderPolicy::Software),
        post_process: Some(PostProcess::Grayscale),
        controller: ControllerOptions {
            swap_face_buttons: true,
            ..Default::default()
        },
        desktop: DesktopOptions {
            absolute: true,
            ..Default::default()
        },
        resume: Some(resume),
        ..Default::default()
    };
    // Open, disconnect, and resume in the same process with a fresh snapshot.
    for resume in [false, true] {
        let current = client.catalog(address)?;
        assert_eq!(current.identity(), catalog.identity());
        assert_eq!(current.apps()[0].running, resume);
        client.stream_app(&current, &app.id, request(resume), &stop)?;
    }

    // The peer now reports a different verified identity at the same address.
    // Even the running app ID is unchanged. Retain the original selection.
    let selected = client.catalog(address)?;
    assert_eq!(selected.identity(), catalog.identity());
    assert!(selected.apps()[0].running);
    let HostStatus::Paired(replacement) = client.host_status(address)? else {
        panic!("expected a paired replacement host");
    };
    assert_ne!(replacement, selected.identity());
    assert!(client.cover(&selected, &app.id).is_err());
    assert!(client.quit_app(&selected, &app.id).is_err());
    assert!(
        client
            .stream_app(&selected, &app.id, request(true), &stop)
            .is_err()
    );

    let current = client.catalog(address)?;
    assert_eq!(current.identity(), replacement);
    assert_eq!(current.apps()[0].id, app.id);
    assert!(current.apps()[0].running);
    assert_eq!(client.cover(&current, &app.id)?, b"art\0work");
    client.quit_app(&current, &app.id)?;
    assert!(client.catalog(address)?.idle());
    println!("Embedded viewer completed.");
    Ok(ExitCode::SUCCESS)
}
