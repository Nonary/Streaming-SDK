//! The distribution grants a launch family and drives these callbacks. No
//! pairing, listener, credential store or broker handle crosses this boundary.
use super::*;
use std::ffi::OsStr;

const TARGET: &str = "isolated";

pub(crate) const PORT_GROUP: &str = "AMATERASU_SEAT_PORT_GROUP";

fn group(value: &OsStr) -> io::Result<std::net::SocketAddr> {
    value
        .to_str()
        .and_then(|v| v.parse::<std::net::SocketAddr>().ok())
        .filter(|a| {
            (1024..=65514).contains(&a.port()) && !a.ip().is_unspecified() && !a.ip().is_multicast()
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected a seat peer IP and unprivileged stream port base",
            )
        })
}

pub fn port_policy() -> io::Result<impl Fn(std::net::IpAddr) -> Option<u16>> {
    policy_for(env::var_os(PORT_GROUP).as_deref())
}

fn policy_for(
    value: Option<&OsStr>,
) -> io::Result<impl Fn(std::net::IpAddr) -> Option<u16> + use<>> {
    let configured = value.map(group).transpose()?;
    Ok(move |peer| configured.filter(|a| a.ip() == peer).map(|a| a.port()))
}

fn feature(worker: bool) -> ClientFeature {
    ClientFeature {
        provider: ID,
        feature: "multiseat",
        client: "core.multiseat",
        version: 1,
        capability: if worker {
            || Some(TARGET)
        } else {
            || Some("console")
        },
        exclusive: Some(ExclusiveLaunch {
            namespace: "seat-v1",
            selector: "pairedSeatV1",
        }),
    }
}

fn managed_status() -> ClientFeature {
    ClientFeature {
        feature: "multiseat-managed",
        exclusive: None,
        capability: || None,
        ..feature(false)
    }
}

pub struct Registration {
    pub feature: ClientFeature,
    pub status: ClientFeature,
    pub device_status: fn(&str) -> &'static str,
    pub target: &'static str,
    pub factory: DesktopWorkerFactory,
}

/// A qualification run may supply its own disposable state directory.
pub fn configure(value: &OsStr, exe: PathBuf, state: Option<PathBuf>) -> io::Result<Registration> {
    registration(value, exe, state, None, None)
}

pub fn configure_with_settings(
    verifier: VerifyServer,
    reader: streaming_host_sdk::settings::Reader,
    value: &OsStr,
    exe: PathBuf,
    state: Option<PathBuf>,
) -> io::Result<Registration> {
    registration(value, exe, state, Some(reader), Some(verifier))
}

fn registration(
    value: &OsStr,
    exe: PathBuf,
    state: Option<PathBuf>,
    reader: Option<streaming_host_sdk::settings::Reader>,
    verifier: Option<VerifyServer>,
) -> io::Result<Registration> {
    if value != "1" || !AVAILABLE {
        let reason =
            "Linux multiseat requires VIBESHINE_MULTIUSER=1 and the private display backend";
        warn(reason);
        return Err(io::Error::new(io::ErrorKind::Unsupported, reason));
    }
    let _policy = port_policy()?;
    Ok(Registration {
        feature: feature(false),
        status: managed_status(),
        device_status: |_| "session-worker",
        target: TARGET,
        factory: factory_at(exe, state, reader, verifier),
    })
}

pub enum Invocation {
    Unhandled,
    Complete,
    Serve {
        pipe: UnixStream,
        verification: UnixStream,
        feature: ClientFeature,
        lifetime: Lifetime,
    },
}

/// Held by the distribution until its worker loop exits, including errors.
pub struct Lifetime {
    _compositor: Child,
}
impl Drop for Lifetime {
    fn drop(&mut self) {
        session::shutdown();
    }
}

pub fn command(args: &[String]) -> io::Result<Invocation> {
    dispatch(args).inspect_err(|err| {
        warn(match err.kind() {
            io::ErrorKind::InvalidInput => "Invalid private desktop command or game ID",
            io::ErrorKind::PermissionDenied => {
                "The private desktop environment did not pass validation"
            }
            _ => "The private desktop command could not complete",
        });
    })
}

fn dispatch(args: &[String]) -> io::Result<Invocation> {
    if env::args_os()
        .next()
        .as_deref()
        .and_then(|v| Path::new(v).file_name())
        == Some("steam".as_ref())
    {
        steam(args)?;
        return Ok(Invocation::Complete);
    }
    match args {
        #[cfg(seat_fuse)]
        [cmd] if cmd == "linux-seat-gamepads" => {
            pads::serve_connection(UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?))?;
        }
        [cmd] if cmd == CHECK => {
            check(false, None)?;
            println!(
                "Private Xwayland input, Virtual Screen DRM capture, audio monitor and offline Steam fixture passed."
            );
        }
        [cmd, action, rest @ ..] if cmd == CHECK && action == "--steam" && rest.len() <= 1 => {
            let game = rest
                .first()
                .map(|s| s.parse())
                .transpose()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            check(true, game)?;
            if game.is_some() {
                println!(
                    "The private desktop confirmed a visible window owned by the selected Steam application."
                );
            }
            println!("The private Steam client confirmed an offline login.");
        }
        [cmd, mode]
            if cmd == WORKER && matches!(mode.as_str(), "serve" | "check" | "steam-check") =>
        {
            if let Some((pipe, compositor, verification)) = session::initialize(channel()?, mode)? {
                return Ok(Invocation::Serve {
                    pipe,
                    verification,
                    feature: feature(true),
                    lifetime: Lifetime {
                        _compositor: compositor,
                    },
                });
            }
        }
        [cmd, ..] if cmd == WORKER || cmd == CHECK => {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        _ => return Ok(Invocation::Unhandled),
    }
    Ok(Invocation::Complete)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_ports_require_an_explicit_peer_and_room_for_rtsp() {
        for value in ["bad", "0.0.0.0:49020", "192.0.2.1:0", "192.0.2.1:65515"] {
            assert!(group(OsStr::new(value)).is_err());
        }
        let peer = "192.0.2.1".parse().unwrap();
        let policy = policy_for(Some(OsStr::new("192.0.2.1:49020"))).unwrap();
        assert_eq!(policy(peer), Some(49020));
        assert_eq!(policy("192.0.2.2".parse().unwrap()), None);
        assert_eq!(policy_for(None).unwrap()(peer), None);
    }

    #[test]
    fn only_our_commands_are_claimed_and_invalid_arguments_never_start_a_worker() {
        assert!(matches!(
            command(&["serve".into()]),
            Ok(Invocation::Unhandled)
        ));
        for args in [
            vec![WORKER, "unknown"],
            vec![CHECK, "--steam", "0"],
            vec![CHECK, "--unknown"],
        ] {
            assert_eq!(
                command(&args.into_iter().map(String::from).collect::<Vec<_>>())
                    .err()
                    .unwrap()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn registration_matches_worker_and_managed_status() {
        let register = |mode: &str| configure(OsStr::new(mode), PathBuf::new(), None);
        assert!(register("unsupported").is_err());
        let registration = register("1");
        assert_eq!(registration.is_ok(), AVAILABLE);
        if let Ok(r) = registration {
            assert_eq!((r.feature.capability)(), Some("console"));
            assert_eq!((feature(true).capability)(), Some(r.target));
            assert_eq!(r.feature.provider, ID);
            assert_eq!(r.status.provider, ID);
            assert_eq!((r.device_status)("paired"), "session-worker");
        }
    }
}
