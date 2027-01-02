//! Standalone host and signed worker in a single executable. Set
//! STREAMING_SDK_REQUIRE_BWRAP=1 to require the Linux integration run.

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("SKIP signed_observer requires Linux worker support");
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), streaming_host_plugins::Error> {
    use std::{env, fs, path::Path};
    if env::args_os().next().as_deref() == Some("/worker".as_ref()) {
        return Ok(linux::worker()?);
    }
    if !Path::new("/usr/bin/bwrap").try_exists()? {
        if env::var_os("STREAMING_SDK_REQUIRE_BWRAP").is_some_and(|v| v == "1") {
            return Err("signed_observer requires /usr/bin/bwrap".into());
        }
        eprintln!("SKIP signed_observer requires /usr/bin/bwrap");
        return Ok(());
    }
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce)?;
    let root = env::temp_dir().join(format!(
        "signed-observer-{}",
        data_encoding::HEXLOWER.encode(&nonce)
    ));
    fs::create_dir(&root)?;
    let result = linux::host(&root);
    fs::remove_dir_all(&root)?;
    result
}

#[cfg(target_os = "linux")]
#[path = "signed_observer/repository.rs"]
mod repository;

#[cfg(target_os = "linux")]
mod linux {
    use crate::repository::{self, ID};
    use std::{
        fs, io,
        os::unix::fs::FileExt,
        path::Path,
        sync::{Mutex, mpsc},
        time::{Duration, Instant},
    };
    use streaming_host_plugins::{
        Error, Manager,
        interfaces::recent_capture_observer_diagnostics,
        observers::{CaptureObservers, Color, Event, Frame, Observation, Outcome, Source},
        queue::{Action, Inventory, PackageStatus, PackageUpdates},
        sdk::{
            interfaces::capture_observer::publish_with_context,
            logging::{Diagnostic, Logger},
            outcome::Decision,
            settings::{Component, Field, FieldKind, Schema, worker},
        },
    };

    pub fn worker() -> io::Result<()> {
        // The SDK strips the manifest before launching the signed ELF.
        // Read the release marker from this worker's own mounted executable.
        let file = fs::File::open("/worker")?;
        let mut marker = [0];
        file.read_exact_at(&mut marker, file.metadata()?.len() - 1)?;
        let [version] = marker;
        publish_with_context(move |context| {
            worker::register(Schema {
                title: "Frame observer".into(),
                fields: [
                    ("details", "Show frame size"),
                    ("slow", "Delay the descriptor"),
                ]
                .map(|(key, label)| Field {
                    key: key.into(),
                    label: label.into(),
                    description: None,
                    kind: FieldKind::Boolean { default: false },
                })
                .into(),
                components: ["details", "slow"]
                    .map(|key| Component::Field { key: key.into() })
                    .into(),
            })
            .map_err(io::Error::other)?;
            let values = worker::reader().snapshot().map_err(io::Error::other)?;
            let details = values.get::<bool>("details").map_err(io::Error::other)?;
            if values.get::<bool>("slow").map_err(io::Error::other)? {
                std::thread::sleep(Duration::from_millis(400));
            }
            let logger = context.logger().clone();
            let mut before = None;
            Ok(move |observation: Observation, decision: &mut Decision| {
                let key = (observation.attempt, observation.source);
                match observation.event {
                    Event::Before => before = Some(key),
                    Event::After(Outcome::Frame(frame)) => {
                        assert_eq!(before.take(), Some(key));
                        let mut output = format!(
                            "v{version} connector {} frame {}",
                            observation.source.connector, frame.sequence
                        );
                        if details {
                            output.push_str(&format!(" {}x{}", frame.width, frame.height));
                        }
                        logger.info(output).unwrap();
                    }
                    _ => unreachable!(),
                }
                *decision = Decision::fulfilled();
                Ok(())
            })
        })
    }

    // Acquire a competing write transaction as the signed worker is spawned,
    // after the package review. Only this temporary database is involved.
    fn busy_registration(
        db: &Path,
        open: impl FnOnce() -> CaptureObservers + Send,
    ) -> Result<CaptureObservers, Error> {
        use streaming_host_plugins::sdk::trace::{self, Event};
        let (events, _) = trace::install(128).ok_or("missing test observer trace")?;
        let mut writer = rusqlite::Connection::open(db)?;
        std::thread::scope(|scope| {
            let load = scope.spawn(open);
            let until = Instant::now() + Duration::from_secs(10);
            let mut startup = None;
            loop {
                match events.recv_timeout(until.saturating_duration_since(Instant::now()))? {
                    Event::Queued { operation, .. } if operation.as_ref() == "worker.spawn" => {
                        let tx = writer
                            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                        std::thread::sleep(Duration::from_millis(325));
                        tx.rollback()?;
                    }
                    Event::Queued {
                        operation,
                        id,
                        at,
                        budget,
                        ..
                    } if operation.as_ref() == "worker.initialize" => {
                        assert!(budget <= Duration::from_millis(250));
                        startup = Some((id, at));
                    }
                    Event::Finished { id, at, .. } => {
                        if let Some((_, start)) = startup.filter(|(active, _)| *active == id) {
                            let elapsed = at.duration_since(start);
                            assert!(
                                elapsed > Duration::from_millis(250),
                                "missing settings stall"
                            );
                            let observers = load.join().unwrap();
                            assert_eq!(observers.len(), 1);
                            println!(
                                "Signed observer registered across a 325 ms host SQLite lock. Startup took {} ms.",
                                elapsed.as_millis()
                            );
                            return Ok(observers);
                        }
                    }
                    _ => (),
                }
            }
        })
    }

    pub fn host(root: &Path) -> Result<(), Error> {
        let repository::Publisher { config, files } = repository::prepare(root)?;
        let db = root.join("settings.sqlite");
        let settings = Manager::open(&db)?;
        let open = |manager: &Manager| {
            CaptureObservers::load_with_settings(&config, Logger::stderr("host"), manager)
        };
        let mut observers = busy_registration(&db, || open(&settings))?;
        capture(&mut observers, 17, "v1 connector 3 frame 17")?;
        let mut inventory = Inventory::new();
        inventory.add_observers(&config);
        // The host supplies the transport. Pause the in-memory response so
        // this frame is observed during the install even on a fast machine.
        let (started, waiting) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let paused = Mutex::new(paused);
        let queue = settings.updates_with_https(inventory, move |request| {
            assert_eq!(request.origin, "publisher.example");
            let bytes = &files[request.path];
            if let Some(progress) = request.progress {
                progress(0, bytes.len());
                started.send(())?;
                paused
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(30))?;
            }
            Ok(bytes.clone())
        })?;
        queue.request(Action::Check, Some(ID))?;
        let checked = settled(&queue)?;
        assert_eq!(checked.installed.as_deref(), Some("1.0.0"));
        assert_eq!(checked.available.as_deref(), Some("2.0.0"));
        queue.request(Action::Install, Some(ID))?;
        waiting.recv_timeout(Duration::from_secs(30))?;
        assert_eq!(queue.status()?.busy, Some(Action::Install));
        capture(&mut observers, 18, "v1 connector 3 frame 18")?;
        resume.send(())?;
        let installed = settled(&queue)?;
        assert_eq!(installed.installed.as_deref(), Some("2.0.0"));
        // A capture-only observer is scoped to its capture. Opening a new
        // capture must see v2 without restarting the host or the manager.
        assert!(!installed.restart_required);
        capture(&mut open(&settings), 19, "v2 connector 3 frame 19")?;
        capture(&mut observers, 19, "v1 connector 3 frame 19")?;
        drop(queue);
        drop(observers);

        let catalog = settings.catalog()?;
        assert_eq!(catalog.len(), 1);
        let entry = &catalog[0];
        assert!(entry.id.ends_with(ID));
        let saved = settings.save(
            &entry.id,
            entry.snapshot.revision,
            [("details".into(), true.into())].into(),
        )?;
        drop(settings);

        let reopened = Manager::open(&db)?;
        assert_eq!(reopened.entry(&entry.id)?, saved);
        capture(&mut open(&reopened), 20, "v2 connector 3 frame 20 1280x720")?;
        println!(
            "Running observer kept v1. The next observer loaded v2 and restored its settings."
        );
        reopened.save(
            &entry.id,
            saved.snapshot.revision,
            [("slow".into(), true.into())].into(),
        )?;
        assert!(open(&reopened).is_empty());
        assert!(recent_capture_observer_diagnostics().iter().any(|entry| {
            matches!(&entry.diagnostic, Diagnostic::Warning(warning)
                if warning.operation == "virtual_screen.observe"
                    && warning.reason.contains("timed out"))
        }));
        println!("A 400 ms worker-side descriptor delay still timed out.");
        Ok(())
    }

    fn settled(queue: &PackageUpdates) -> Result<PackageStatus, Error> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let mut status = queue.status()?;
            if status.busy.is_none() {
                let package = status.packages.remove(0);
                assert_eq!(package.id, ID);
                assert_eq!(package.error, None);
                return Ok(package);
            }
            if Instant::now() >= deadline {
                return Err(format!("update timed out {status:?}").into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn capture(
        observers: &mut CaptureObservers,
        sequence: u64,
        expected: &str,
    ) -> Result<(), Error> {
        if observers.len() != 1 {
            return Err(format!(
                "observer failed to start. Diagnostics {:?}",
                recent_capture_observer_diagnostics()
            )
            .into());
        }
        let mut event = Observation {
            attempt: sequence,
            source: Source {
                card: None,
                connector: 3,
            },
            event: Event::Before,
        };
        observers.observe(&event);
        // The host keeps the frame and its encoder. Only metadata goes over the observer channel.
        event.event = Event::After(Outcome::Frame(Frame {
            width: 1280,
            height: 720,
            fourcc: u32::from_le_bytes(*b"XR24"),
            modifier: 0,
            sequence,
            timestamp_ns: 88_000,
            color: Color::Srgb,
        }));
        observers.observe(&event);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let diagnostics = recent_capture_observer_diagnostics();
            if observers.is_empty() || Instant::now() >= deadline {
                return Err(format!(
                    "missing worker output {expected:?}. Diagnostics {diagnostics:?}"
                )
                .into());
            }
            if diagnostics.iter().any(|record| {
                record.owner.ends_with(ID)
                    && matches!(&record.diagnostic, Diagnostic::Log(log) if log.message == expected)
            }) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
