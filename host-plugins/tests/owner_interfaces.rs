//! Linux integration test with a linked provider, a signed replacement and
//! signed operation layers. The test process doubles as its own worker.
#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("SKIP owner_interfaces requires Linux worker support");
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), streaming_host_plugins::Error> {
    use std::{env, fs, os::unix::fs::DirBuilderExt};
    if env::args_os().next().as_deref() == Some("/worker".as_ref()) {
        return linux::worker();
    }
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce)?;
    let root = env::temp_dir().join(format!(
        "owner-interfaces-{}",
        data_encoding::HEXLOWER.encode(&nonce)
    ));
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let result = linux::host(&root);
    fs::remove_dir_all(&root)?;
    result
}

#[cfg(target_os = "linux")]
mod linux {
    use ed25519_dalek::{Signer, SigningKey, pkcs8::EncodePublicKey};
    use serde_json::{Value, json};
    use std::{
        collections::BTreeSet,
        fs,
        num::NonZeroUsize,
        os::unix::fs::FileExt,
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        time::Duration,
    };
    use streaming_host_plugins::{
        Error, Manager, VerifiedModule,
        interfaces::{Grant, SessionInterfaces},
        package_worker,
        sdk::{
            interfaces::{
                InterfaceError, Method,
                worker::{Router, layer},
            },
            logging::{FailureAction, Logger, Warning},
            outcome::{
                Decision,
                contract::{self, Effect, Scenario},
            },
            trace,
        },
        services::{MemoryAuditRecorder, NetworkHost, StderrEmergencyLog},
        session_config::{self, Builtins},
        signing_message,
    };

    const RATE: Method<u32, u32> = Method::new("example.video", 1, 0, "bitrate");
    const LIMIT: Method<(), u32> = Method::new("example.video", 1, 0, "limit");
    const NAME: &str = "owner.video";

    #[derive(Debug, PartialEq)]
    enum Event {
        Start,
        Called(u32),
        Stop,
    }

    fn network() -> NetworkHost {
        NetworkHost::new(
            Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(32).unwrap())),
            Arc::new(StderrEmergencyLog),
        )
    }

    fn builtins() -> Result<(Builtins, mpsc::Receiver<Event>), Error> {
        let (events, observed) = mpsc::channel();
        let mut factories = Builtins::new();
        factories.register(NAME, RATE.interface, RATE.major, &[], move |ctx, _| {
            events.send(Event::Start)?;
            let cleanup = events.clone();
            ctx.defer_cleanup(move || {
                let _ = cleanup.send(Event::Stop);
                Ok(())
            });
            let mut router = Router::new(RATE.interface, RATE.major, 0);
            router.add(LIMIT, |_, (), decision| Ok(decision.fulfill(40_000)))?;
            router.add(RATE, move |caller, kbps, decision| {
                assert_eq!(caller, "builtin:stream");
                events.send(Event::Called(kbps)).unwrap();
                Ok(decision.fulfill(kbps.min(40_000)))
            })?;
            Ok(router)
        })?;
        Ok((factories, observed))
    }

    // Identical typed consumer for owner, decorated owner and signed replacement.
    fn bitrate(graph: &SessionInterfaces, kbps: u32) -> Result<u32, Error> {
        let grants = [Grant::method(RATE)];
        let encoder = graph.builtin("stream", &grants)?;
        Ok(RATE.call(&encoder, &kbps)?)
    }

    fn select(config: &Path, source: &Value, layers: &[Value]) -> Result<(), Error> {
        let mut route = source.clone();
        route["interface"] = RATE.interface.into();
        route["major"] = RATE.major.into();
        route["layers"] = layers.into();
        let mut session = json!({"providers":[route]});
        if rustix::process::geteuid().is_root() {
            session["worker_account"] = json!({"uid":65534, "gid":65534});
        }
        fs::write(config, session.to_string())?;
        Ok(())
    }

    // Drive the actual linked provider through the signed layer's unchanged
    // forward. The caller must still see failures and recover on the same graph.
    fn verify_forwarded_decisions(config: &Path, db: &Manager) -> Result<(), Error> {
        let (send, scenarios) = mpsc::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let owner_calls = calls.clone();
        let mut available = Builtins::new();
        available.register(NAME, RATE.interface, RATE.major, &[], move |_, _| {
            let mut router = Router::new(RATE.interface, RATE.major, 0);
            let logger = Logger::new(|_| Err(std::io::ErrorKind::BrokenPipe.into()));
            router.add(RATE, move |_, kbps, decision| {
                owner_calls.fetch_add(1, Ordering::Relaxed);
                assert_eq!(kbps, 1);
                let explain = |action, reason| {
                    Decision::explained(
                        &logger,
                        Warning::new(
                            "Could not measure bitrate",
                            reason,
                            "The caller receives the host decision",
                        )
                        .for_operation("bitrate", action)
                        .with_audit_id(97),
                    )
                };
                match scenarios.try_recv().unwrap() {
                    Scenario::Fulfilled | Scenario::Recovery => Ok(decision.fulfill(32_000)),
                    Scenario::Idle => Ok(decision.fulfill(0)),
                    Scenario::Unanswered => Ok(32_000),
                    Scenario::UnexplainedFallback => {
                        *decision = explain(FailureAction::UseFallback, "");
                        Ok(8_000)
                    }
                    Scenario::ExplainedFallback => {
                        *decision = explain(FailureAction::UseFallback, "No measurement");
                        Ok(8_000)
                    }
                    Scenario::Failed => {
                        *decision = explain(FailureAction::FailOperation, "No measurement");
                        Err(InterfaceError::Busy)
                    }
                    Scenario::ContradictoryDisposition => {
                        decision.fulfill(Err(InterfaceError::Busy))
                    }
                }
            })?;
            Ok(router)
        })?;
        let graph = session_config::load_with_builtins(config, db.clone(), network(), available)?;
        let grants = [Grant::method(RATE)];
        let caller = graph.builtin("stream", &grants)?;
        let mut attempts = 0;
        contract::verify(|scenario| {
            send.send(scenario).unwrap();
            let result = RATE.call_reported(&caller, &1);
            attempts += 1;
            assert_eq!(
                calls.load(Ordering::Relaxed),
                attempts,
                "owner calls through {scenario:?}"
            );
            let reply = match result {
                Err(InterfaceError::ProviderFailed) => return (Effect::Failed, true),
                other => other.unwrap(),
            };
            let effect = match reply.result {
                Ok(32_000) => Effect::Delivered,
                Ok(0) => Effect::Idle,
                Ok(8_000) => Effect::Fallback,
                Err(InterfaceError::ProviderFailed) => Effect::Failed,
                other => panic!("unexpected result {other:?}"),
            };
            if matches!(effect, Effect::Fallback | Effect::Failed) {
                assert_eq!(reply.decision.explanation().unwrap().audit_id, Some(97));
            } else {
                assert_eq!(reply.decision, Decision::fulfilled());
            }
            (effect, false)
        });
        drop(caller);
        drop(graph);
        assert_eq!(calls.load(Ordering::Relaxed), 8);
        Ok(())
    }

    // Trace events come from the host's worker supervisor. Match completion
    // to each queued action, including the observed process exit on cleanup.
    fn completed_worker_actions(
        events: &mpsc::Receiver<trace::Event>,
        owner: &str,
        expected: &[&str],
    ) -> u64 {
        let mut instance = None;
        let mut pending = BTreeSet::new();
        let mut operations = Vec::new();
        for event in events.try_iter() {
            match event {
                trace::Event::Queued {
                    id,
                    instance: current,
                    plugin,
                    operation,
                    ..
                } if plugin.as_ref() == owner => {
                    assert_eq!(*instance.get_or_insert(current), current);
                    assert!(pending.insert(id));
                    operations.push(operation.to_string());
                }
                trace::Event::Finished { id, outcome, .. } if pending.remove(&id) => {
                    assert!(matches!(outcome, trace::Outcome::Completed));
                }
                _ => {}
            }
        }
        assert!(pending.is_empty(), "unfinished worker actions {pending:?}");
        assert_eq!(operations, expected);
        instance.expect("the selected worker should run")
    }

    fn reject_invalid_selections(config: &Path, db: &Manager) -> Result<(), Error> {
        let route = json!({"builtin":NAME,"interface":RATE.interface,"major":RATE.major});
        let package = json!({
            "id":"example.alternate","pinned_key":"publisher.pem",
            "signature":"alternate.sig","executable":"alternate"
        });
        for field in ["access", "media", "package", "grants"] {
            let mut invalid = route.clone();
            invalid[field] = if field == "package" {
                package.clone()
            } else {
                json!({})
            };
            fs::write(config, json!({"providers":[invalid]}).to_string())?;
            assert!(
                session_config::packages(config).is_err(),
                "accepted {field}"
            );
        }
        for (field, value) in [
            ("builtin", json!("unknown")),
            ("interface", json!("other.api")),
            ("major", json!(2)),
        ] {
            let mut invalid = route.clone();
            invalid[field] = value;
            fs::write(config, json!({"providers":[invalid]}).to_string())?;
            let (available, events) = builtins()?;
            assert!(
                session_config::load_with_builtins(config, db.clone(), network(), available)
                    .is_err()
            );
            assert_eq!(events.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        }

        let signed = json!({"interface":RATE.interface,"major":RATE.major,"package":package});
        for routes in [json!([route, route]), json!([route, signed])] {
            fs::write(config, json!({"providers":routes}).to_string())?;
            let (available, events) = builtins()?;
            assert!(
                session_config::load_with_builtins(config, db.clone(), network(), available)
                    .is_err()
            );
            assert_eq!(events.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        }
        Ok(())
    }

    pub fn host(root: &Path) -> Result<(), Error> {
        let db = Manager::open(&root.join("state.db"))?;
        let config = root.join("interfaces.json");
        reject_invalid_selections(&config, &db)?;
        let owner = json!({"builtin": NAME});
        select(&config, &owner, &[])?;
        assert!(session_config::load(&config, db.clone(), network()).is_err());
        assert!(session_config::run(&root.join("cli.db"), &config).is_err());
        assert!(!root.join("cli.db").exists());
        let (mut available, events) = builtins()?;
        assert!(
            available
                .register(NAME, RATE.interface, RATE.major, &[], |_, _| {
                    panic!("duplicate registration replaced the host implementation")
                })
                .is_err()
        );
        let graph = session_config::load_with_builtins(&config, db.clone(), network(), available)?;
        assert_eq!(
            graph.provider_owner(RATE.interface, 1),
            Some("builtin:owner.video")
        );
        assert_eq!(
            RATE.call(&graph.builtin("stream", &[])?, &50_000),
            Err(InterfaceError::Denied)
        );
        assert_eq!(bitrate(&graph, 50_000)?, 40_000);
        drop(graph);
        for expected in [Event::Start, Event::Called(50_000), Event::Stop] {
            assert_eq!(events.recv_timeout(Duration::from_secs(2))?, expected);
        }
        println!("Host-owned route returned 40000 kbps and released once");

        if !Path::new("/usr/bin/bwrap").try_exists()? {
            if std::env::var_os("STREAMING_SDK_REQUIRE_BWRAP").is_some_and(|v| v == "1") {
                return Err("owner_interfaces requires /usr/bin/bwrap".into());
            }
            eprintln!("SKIP signed layers require /usr/bin/bwrap");
            return Ok(());
        }
        let layer =
            json!({"package":package(root, "example.limit", 1)?, "operations":[RATE.operation]});
        let alternate = json!({"package":package(root, "example.alternate", 2)?});
        let layers = std::slice::from_ref(&layer);
        select(&config, &owner, layers)?;
        let packages = session_config::packages(&config)?;
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].id, "example.limit");

        let (available, owner_events) = builtins()?;
        let decorated =
            session_config::load_with_builtins(&config, db.clone(), network(), available)?;
        assert_eq!(
            RATE.call(&decorated.builtin("stream", &[])?, &0),
            Err(InterfaceError::Denied)
        );
        assert_eq!(bitrate(&decorated, 50_000)?, 39_500);
        assert_eq!(bitrate(&decorated, 0)?, 12_000);
        verify_forwarded_decisions(&config, &db)?;
        println!(
            "Signed layer transformed the request and reply, short-circuited and forwarded all eight outcome cases"
        );

        select(&config, &alternate, layers)?;
        let packages = session_config::packages(&config)?;
        assert_eq!(packages.len(), 2);
        let (worker_events, lost) =
            trace::install(512).ok_or("worker tracing already installed")?;
        let (available, events) = builtins()?;
        let graph = session_config::load_with_builtins(&config, db.clone(), network(), available)?;
        let selected = graph
            .provider_owner(RATE.interface, RATE.major)
            .unwrap()
            .to_owned();
        assert!(selected.ends_with(":example.alternate"));
        assert_eq!(bitrate(&graph, 50_000)?, 25_500);
        assert_eq!(bitrate(&decorated, 50_000)?, 39_500);
        assert_eq!(
            LIMIT.call(&graph.builtin("stream", &[Grant::method(LIMIT)])?, &()),
            Ok(26_000)
        );
        assert_eq!(bitrate(&graph, 50_000)?, 25_500);
        let instance = completed_worker_actions(
            &worker_events,
            &selected,
            &[
                "worker.spawn",
                "worker.initialize",
                RATE.operation,
                LIMIT.operation,
                RATE.operation,
            ],
        );
        drop(graph);
        assert_eq!(
            completed_worker_actions(&worker_events, &selected, &["worker.cleanup"]),
            instance
        );
        assert_eq!(lost.load(Ordering::Relaxed), 0);
        assert_eq!(events.try_recv(), Err(mpsc::TryRecvError::Disconnected));

        // Retiring the newer graph must not release the old graph's resources.
        assert_eq!(bitrate(&decorated, 30_000)?, 28_500);
        drop(decorated);
        for expected in [
            Event::Start,
            Event::Called(49_000),
            Event::Called(49_000),
            Event::Called(29_000),
            Event::Stop,
        ] {
            assert_eq!(owner_events.recv_timeout(Duration::from_secs(2))?, expected);
        }
        println!(
            "Signed replacement returned 25500 kbps and retired once. The existing graph retained its decorated owner."
        );

        let unavailable = json!([{"id":"test.missing-driver","requirement":"required"}]);
        let mut replacement = alternate;
        replacement["package"]["drivers"] = unavailable.clone();
        select(&config, &replacement, &[])?;
        let (available, events) = builtins()?;
        let graph = session_config::load_with_builtins(&config, db.clone(), network(), available)?;
        assert_eq!(graph.provider_owner(RATE.interface, RATE.major), None);
        assert_eq!(
            RATE.call(&graph.builtin("stream", &[Grant::method(RATE)])?, &50_000),
            Err(InterfaceError::MissingProvider)
        );
        assert_eq!(events.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        drop(graph);
        println!("Unavailable signed replacement did not activate owner code");

        let mut missing = layer;
        missing["package"]["drivers"] = unavailable;
        select(&config, &owner, &[missing])?;
        let (available, events) = builtins()?;
        let graph = session_config::load_with_builtins(&config, db, network(), available)?;
        assert_eq!(
            RATE.call(&graph.builtin("stream", &[Grant::method(RATE)])?, &50_000),
            Err(InterfaceError::Unavailable)
        );
        assert_eq!(
            LIMIT.call(&graph.builtin("stream", &[Grant::method(LIMIT)])?, &()),
            Ok(40_000)
        );
        drop(graph);
        assert_eq!(events.recv_timeout(Duration::from_secs(2))?, Event::Start);
        assert_eq!(events.recv_timeout(Duration::from_secs(2))?, Event::Stop);
        println!("Unavailable required layer kept its operation reserved");
        Ok(())
    }

    fn package(root: &Path, id: &str, role: u8) -> Result<Value, Error> {
        let key = SigningKey::from_bytes(&[42; 32]);
        let mut executable = VerifiedModule::read_artifact(&std::env::current_exe()?)?;
        executable.push(role);
        let worker = package_worker(executable, br#"{"version":1,"drivers":[]}"#)?;
        fs::write(root.join(id), &worker)?;
        let signature = format!("{id}.sig");
        fs::write(
            root.join(&signature),
            key.sign(&signing_message(id, &worker)?).to_bytes(),
        )?;
        fs::write(
            root.join("publisher.pem"),
            key.verifying_key().to_public_key_pem(Default::default())?,
        )?;
        Ok(json!({"id":id,"pinned_key":"publisher.pem","signature":signature,"executable":id}))
    }

    pub fn worker() -> Result<(), Error> {
        let file = fs::File::open("/worker")?;
        let mut role = [0];
        file.read_exact_at(&mut role, file.metadata()?.len() - 1)?;
        match role {
            [1] => layer::wrap_method(RATE, 0, |caller, kbps, next, _, decision| {
                assert_eq!(caller, "builtin:stream");
                match kbps {
                    0 => Ok(decision.fulfill(layer::Response::new(12_000))),
                    1 => next.original(),
                    n => {
                        let reply = next.call(n.saturating_sub(1_000))?;
                        Ok(decision
                            .fulfill(layer::Response::new(reply.into_value().saturating_sub(500))))
                    }
                }
            })?,
            [2] => {
                let mut router = Router::new(RATE.interface, RATE.major, 0);
                router.add(LIMIT, |_, (), decision| Ok(decision.fulfill(26_000)))?;
                router.add(RATE, |caller, kbps, decision| {
                    assert_eq!(caller, "builtin:stream");
                    Ok(decision.fulfill(kbps.min(26_000)))
                })?;
                router.publish()?;
            }
            _ => return Err("invalid fixture role".into()),
        }
        Ok(())
    }
}
