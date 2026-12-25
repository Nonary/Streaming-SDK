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
        time::{Duration, Instant},
    };
    use streaming_host_plugins::{
        Error, Manager,
        interfaces::recent_capture_observer_diagnostics,
        observers::{CaptureObservers, Color, Event, Frame, Observation, Outcome, Source},
        queue::{Action, Inventory, PackageStatus},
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
                fields: vec![Field {
                    key: "details".into(),
                    label: "Show frame size".into(),
                    description: None,
                    kind: FieldKind::Boolean { default: false },
                }],
                components: vec![Component::Field {
                    key: "details".into(),
                }],
            })
            .map_err(io::Error::other)?;
            let details = worker::reader()
                .snapshot()
                .and_then(|snapshot| snapshot.get::<bool>("details"))
                .map_err(io::Error::other)?;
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

    pub fn host(root: &Path) -> Result<(), Error> {
        let config = repository::prepare(root)?;
        let db = root.join("settings.sqlite");
        let settings = Manager::open(&db)?;
        let open = |manager: &Manager| {
            CaptureObservers::load_with_settings(&config, Logger::stderr("host"), manager)
        };
        let mut observers = open(&settings);
        capture(&mut observers, 17, "v1 connector 3 frame 17")?;
        install(&config, &settings)?;
        capture(&mut observers, 18, "v1 connector 3 frame 18")?;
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
        capture(&mut open(&reopened), 19, "v2 connector 3 frame 19 1280x720")?;
        println!(
            "Running observer kept v1. The next observer loaded v2 and restored its settings."
        );
        Ok(())
    }

    fn install(config: &Path, settings: &Manager) -> Result<(), Error> {
        let mut inventory = Inventory::new();
        inventory.add_observers(config);
        let queue = settings.updates(inventory)?;
        let run = |action| -> Result<PackageStatus, Error> {
            let mut status = queue.request(action, Some(ID))?;
            let deadline = Instant::now() + Duration::from_secs(30);
            while status.busy.is_some() {
                if Instant::now() >= deadline {
                    return Err(format!("update timed out {status:?}").into());
                }
                std::thread::sleep(Duration::from_millis(10));
                status = queue.status()?;
            }
            let package = status.packages.remove(0);
            assert_eq!(package.id, ID);
            assert_eq!(package.error, None);
            Ok(package)
        };
        let checked = run(Action::Check)?;
        assert_eq!(checked.installed.as_deref(), Some("1.0.0"));
        assert_eq!(checked.available.as_deref(), Some("2.0.0"));
        assert!(run(Action::Download)?.downloaded);
        let installed = run(Action::Install)?;
        assert_eq!(installed.installed.as_deref(), Some("2.0.0"));
        assert!(installed.restart_required);
        Ok(())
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
