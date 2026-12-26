#[cfg(target_os = "linux")]
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
#[cfg(target_os = "linux")]
use std::{
    io::{self, IoSlice, Read, Write},
    mem::MaybeUninit,
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};
#[cfg(target_os = "linux")]
use vibeshine_sdk::{
    interfaces::{
        InterfaceError, Requirement, Services,
        capture_observer::{self, Event, Observation, Source},
        worker,
    },
    privileges::{EFFECTIVE_GRANTS_ENV, EffectiveGrants, NATIVE_APPROVAL_ENV, NativeApproval},
    settings::{Component, Error, Field, FieldKind, Schema, Snapshot},
    state::{
        StateStore,
        worker::{
            INTERFACE_OUTCOMES_ENV, STDIO_SETTINGS_ENV, SettingsRegistration, WorkerState,
            serve_with_settings,
        },
    },
};

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    match std::env::args().nth(1).as_deref() {
        Some("native") => {
            let snapshot = NativeApproval::from_env()?.unwrap();
            assert_eq!(snapshot.revision(), 7);
            assert_eq!(EffectiveGrants::from_env()?, None);
        }
        Some("invalid-native") => {
            assert_eq!(
                NativeApproval::from_env(),
                Err(InterfaceError::InvalidPayload)
            );
        }
        Some("grants") => {
            assert_eq!(NativeApproval::from_env()?, None);
            let snapshot = EffectiveGrants::from_env()?.unwrap();
            assert_eq!(snapshot.revision(), 8);
            assert!(snapshot.allows("display", 1, "create"));
            assert!(!snapshot.allows("display", 1, "release"));
        }
        Some("invalid-grants") => {
            assert_eq!(
                EffectiveGrants::from_env(),
                Err(InterfaceError::InvalidPayload)
            );
        }
        Some("observer") => {
            capture_observer::publish_with_context(|context| {
                let log = context.logger().clone();
                Ok(move |_, decision: &mut vibeshine_sdk::outcome::Decision| {
                    *decision = vibeshine_sdk::outcome::Decision::explained(
                        &log,
                        vibeshine_sdk::logging::Warning::new(
                            "Skipped a notification",
                            "The observer is still handling another call",
                            "No observation was produced.",
                        )
                        .for_operation(
                            "observe",
                            vibeshine_sdk::logging::FailureAction::FailOperation,
                        ),
                    );
                    Err(InterfaceError::Busy)
                })
            })?;
        }
        Some(mode @ ("state" | "state-with-private-settings")) => {
            assert_eq!(EffectiveGrants::from_env()?, None);
            let state = WorkerState::stdio();
            assert!(!state.supports_reported_invocation());
            assert_eq!(
                state.invoke_reported(&Requirement::new("fixture.legacy", 1, 0), "call", "null"),
                Err(InterfaceError::Unavailable),
            );
            let schema = Schema {
                title: "Test settings".into(),
                fields: vec![Field {
                    key: "enabled".into(),
                    label: "Enabled".into(),
                    description: None,
                    kind: FieldKind::Boolean { default: true },
                }],
                components: vec![Component::Field {
                    key: "enabled".into(),
                }],
            };
            if mode == "state-with-private-settings" {
                state.register_settings(schema)?;
                assert_eq!(state.settings_reader().snapshot()?.revision, 42);
            } else {
                assert_eq!(state.register_settings(schema), Err(Error::Unavailable));
                assert_eq!(state.settings_reader().snapshot(), Err(Error::Unavailable));
            }
            assert_eq!(state.get("legacy")?, Some(vec![55]));
        }
        _ => {
            for (mode, value) in [
                (
                    "grants",
                    r#"{"level":"user","revision":8,"operations":[{"interface":"display","major":1,"operation":"create"}]}"#,
                ),
                ("invalid-grants", "{}"),
            ] {
                let mut child = Command::new(std::env::current_exe()?)
                    .arg(mode)
                    .env_remove(NATIVE_APPROVAL_ENV)
                    .env(EFFECTIVE_GRANTS_ENV, value)
                    .spawn()?;
                wait_for_exit(&mut child)?;
            }
            // Exercise startup parsing under the same unprivileged test
            // account. These environment values carry no OS authority.
            let native = NativeApproval::new(
                format!("publisher:{}:example.native", "ab".repeat(32)),
                "de".repeat(32),
                7,
                vec![],
            )?;
            let json = serde_json::to_string(&native)?;
            for (mode, value, both) in [
                ("native", json.as_str(), false),
                ("invalid-native", "{}", false),
                ("invalid-native", json.as_str(), true),
            ] {
                let mut command = Command::new(std::env::current_exe()?);
                command
                    .arg(mode)
                    .env_remove(EFFECTIVE_GRANTS_ENV)
                    .env(NATIVE_APPROVAL_ENV, value);
                if both {
                    command.env(
                        EFFECTIVE_GRANTS_ENV,
                        r#"{"level":"user","revision":1,"operations":[]}"#,
                    );
                }
                wait_for_exit(&mut command.spawn()?)?;
            }
            typed_reply_survives_stalled_diagnostics()?;
            old_host_receives_only_supported_state_requests(false)?;
            old_host_receives_only_supported_state_requests(true)?;
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn worker_stdio(command: &mut Command) -> io::Result<UnixStream> {
    let (host, worker) = UnixStream::pair()?;
    let timeout = Some(Duration::from_secs(1));
    host.set_read_timeout(timeout)?;
    host.set_write_timeout(timeout)?;
    command
        .stdin(OwnedFd::from(worker.try_clone()?))
        .stdout(OwnedFd::from(worker));
    Ok(host)
}

#[cfg(target_os = "linux")]
fn wait_for_exit(child: &mut Child) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        if let Some(exit) = child.try_wait()? {
            return if exit.success() {
                Ok(())
            } else {
                Err(io::Error::other(format!("worker exited with {exit}")))
            };
        }
        thread::sleep(Duration::from_millis(5));
    }
    let _ = child.kill();
    child.wait()?;
    Err(io::ErrorKind::TimedOut.into())
}

#[cfg(target_os = "linux")]
fn typed_reply_survives_stalled_diagnostics() -> io::Result<()> {
    let (_unread_diagnostics, mut stderr) = UnixStream::pair()?;
    stderr.set_nonblocking(true)?;
    loop {
        match stderr.write(&[0; 4096]) {
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => return Err(error),
        }
    }
    stderr.set_nonblocking(false)?;
    let mut command = Command::new(std::env::current_exe()?);
    let mut rpc = worker_stdio(&mut command)?;
    let mut child = command
        .arg("observer")
        .env(capture_observer::ERROR_REPLIES_ENV, "1")
        .env("VIBESHINE_STRUCTURED_WARNINGS", "1")
        .stderr(OwnedFd::from(stderr))
        .spawn()?;
    let reply = worker::read_descriptor(&mut rpc).and_then(|_| {
        capture_observer::exchange(
            &mut rpc,
            &Observation {
                attempt: 1,
                source: Source {
                    card: None,
                    connector: 1,
                },
                event: Event::Before,
            },
        )
    });
    drop(rpc);
    let exit = wait_for_exit(&mut child);
    assert_eq!(reply?, Err(InterfaceError::Busy));
    exit
}

#[cfg(target_os = "linux")]
fn old_host_receives_only_supported_state_requests(private_settings: bool) -> io::Result<()> {
    let mut command = Command::new(std::env::current_exe()?);
    let mut rpc = worker_stdio(&mut command)?;
    command
        .env_remove(EFFECTIVE_GRANTS_ENV)
        .env_remove(STDIO_SETTINGS_ENV)
        .env_remove(INTERFACE_OUTCOMES_ENV)
        .env_remove("VIBESHINE_SETTINGS_CHANNEL");
    let private_channel = if private_settings {
        command.arg("state-with-private-settings");
        Some(serve_private_settings(&mut command)?)
    } else {
        command.arg("state");
        None
    };
    let mut child = command.spawn()?;
    drop(command);
    let response = (|| {
        const REQUEST: &[u8] = br#"{"Get":{"key":"legacy"}}"#;
        let mut size = [0; 4];
        rpc.read_exact(&mut size)?;
        assert_eq!(u32::from_be_bytes(size) as usize, REQUEST.len());
        let mut received = [0; REQUEST.len()];
        rpc.read_exact(&mut received)?;
        assert_eq!(&received, REQUEST);
        let reply = br#"{"Ok":{"Value":[55]}}"#;
        rpc.write_all(&(reply.len() as u32).to_be_bytes())?;
        rpc.write_all(reply)
    })();
    drop(rpc);
    let exit = wait_for_exit(&mut child);
    response?;
    exit?;
    if let Some((_diagnostics, server)) = private_channel {
        server
            .join()
            .map_err(|_| io::Error::other("settings test broker panicked"))??;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn serve_private_settings(
    command: &mut Command,
) -> io::Result<(UnixStream, thread::JoinHandle<io::Result<()>>)> {
    struct TestRegistration;

    impl SettingsRegistration for TestRegistration {
        fn publish(&self, schema: Schema) -> Result<(), Error> {
            assert_eq!(schema.title, "Test settings");
            Ok(())
        }

        fn snapshot(&self) -> Result<Snapshot, Error> {
            Ok(Snapshot {
                revision: 42,
                values: Default::default(),
            })
        }
    }

    let (diagnostics, stderr) = UnixStream::pair()?;
    let (broker, settings) = UnixStream::pair()?;
    broker.set_read_timeout(Some(Duration::from_secs(1)))?;
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let fds = [settings.as_fd()];
    assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
    assert_eq!(
        sendmsg(
            &diagnostics,
            &[IoSlice::new(b"S")],
            &mut control,
            SendFlags::NOSIGNAL
        )?,
        1
    );
    command
        .env("VIBESHINE_SETTINGS_CHANNEL", "1")
        .stderr(OwnedFd::from(stderr));
    let requests = broker.try_clone()?;
    let server = thread::spawn(move || {
        serve_with_settings(None, None, None, Some(&TestRegistration), requests, broker)
    });
    Ok((diagnostics, server))
}
