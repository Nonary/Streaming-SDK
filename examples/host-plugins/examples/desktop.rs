//! Optional desktop workers for an application that owns its encoder and transport.
//! This example uses generated pixels. No desktop, microphone or network access.
use std::{
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use streaming_host_plugins::{
    Error, Manager,
    operation::{self, Next},
    sdk::{encoder::EncoderFrame, logging::Logger, outcome::Decision, stream::BlackFrames},
    services::{desktop_session::DesktopSession, stream_layers::CaptureLayer},
};

fn stream(database: &Path) -> Result<(), Error> {
    let manager = Manager::open(database)?;
    let mut builder = manager.operation::<(), Option<EncoderFrame>>("app.camera", "Camera");
    builder.replace("app.alternate", "Alternate camera", [], |_, context| {
        Ok(operation::capture(context, BlackFrames::new(16, 8, || 1)))
    })?;
    builder.decorate("app.mark", "Mark first pixel", [], |_, _| {
        Ok(
            |input: &mut (), next: Next<'_, (), Option<EncoderFrame>>, _: &mut Decision| {
                let mut frame = next.call(input)?;
                if let Some(EncoderFrame::Cpu(cpu)) = &mut frame {
                    cpu.bytes[0] = 42;
                }
                Ok(frame)
            },
        )
    })?;
    let operation = Arc::new(builder.register()?);
    manager.set_enabled("app.mark", manager.snapshot("app.mark")?.revision, true)?;

    // Keep one session while switching sources. Every source deliberately
    // restarts its sequence and clock. Only the selected factory should run.
    let session = DesktopSession::start(Logger::stderr("standalone-host"))?;
    let opens = Arc::new(AtomicUsize::new(0));
    let mut last = (0, 0);
    for (id, width) in [("app.camera", 8), ("app.alternate", 16), ("app.camera", 8)] {
        operation.select(manager.snapshot("app.camera")?.revision, id)?;
        let selected = operation.clone();
        let count = opens.clone();
        let capture = CaptureLayer::start(
            move || {
                Ok(selected.open_capture(move |_| {
                    count.fetch_add(1, Ordering::Relaxed);
                    Ok(BlackFrames::new(8, 8, || 1))
                })?)
            },
            session.input(),
        )?;
        let image = DesktopSession::first_frame(
            &capture,
            Instant::now() + Duration::from_secs(3),
            || false,
            |frame| frame.validate().is_ok(),
        )?;
        // An application can pass the owned image to its original encoder.
        assert!(image.sequence() > last.0 && image.timestamp_ns() > last.1);
        last = (image.sequence(), image.timestamp_ns());
        assert_eq!(image.dimensions(), (width, 8));
        let EncoderFrame::Cpu(cpu) = image else {
            return Err("expected CPU frame".into());
        };
        assert_eq!(cpu.bytes[0], 42);
    }
    assert_eq!(opens.load(Ordering::Relaxed), 2);
    println!("Original, replacement and restored capture shared one monotonic session");
    Ok(())
}

#[cfg(all(target_os = "macos", feature = "macos-keychain"))]
fn check_store(key: &str) -> Result<(), Error> {
    use streaming_host_plugins::keychain;
    // This marker is intentionally public. A real host creates its own
    // credential and keeps its stable locator in private application state.
    let open = || keychain::open("org.example.standalone-host");
    let marker = b"disposable SDK verification";
    open()?.compare_exchange_secret(key, None, Some(marker))?;
    let store = open()?;
    let observed = store.get_secret(key)?;
    store.compare_exchange_secret(key, Some(marker), None)?;
    if observed.as_deref() != Some(marker) || store.get_secret(key)?.is_some() {
        return Err("Keychain round trip failed".into());
    }
    println!("Standalone Keychain record reopened and retired");
    Ok(())
}

fn main() -> Result<(), Error> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let name = format!("desktop-{}-{now}", std::process::id());
    let root = std::env::temp_dir().join(&name);
    fs::create_dir(&root)?;
    let result = stream(&root.join("plugins.db"));
    fs::remove_dir_all(&root)?;
    result?;
    #[cfg(all(target_os = "macos", feature = "macos-keychain"))]
    check_store(&name)?;
    Ok(())
}
