//! An application-owned Steam policy, scoped to the same UID and Steam app ID.
use super::{Backend, Policy, warn};
use serde::Deserialize;
use serde_json::json;
use std::{
    io::{self, Read, Write},
    os::linux::net::SocketAddrExt,
    os::unix::net::{SocketAddr, UnixListener, UnixStream},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use streaming_host_sdk::{frame_limiter::AutomaticPolicy, logging::Logger};

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const REQUEST_BUDGET: Duration = Duration::from_millis(125);

pub(crate) struct Limiter {
    pub(crate) policy: Policy,
    pub(crate) context: AutomaticPolicy,
    pub(crate) backend: Arc<OnceLock<Backend>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LaunchColor {
    Sdr,
    Sdr10,
    Hdr,
    WaylandHdr,
}

impl LaunchColor {
    pub(crate) fn resolve(
        settings: &crate::config::Settings,
        wayland: bool,
        hdr: bool,
        ten_bit: bool,
    ) -> Self {
        if !hdr {
            return if ten_bit { Self::Sdr10 } else { Self::Sdr };
        }
        if wayland
            && settings
                .option("wayland_hdr_compatibility")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
        {
            Self::WaylandHdr
        } else {
            Self::Hdr
        }
    }
}

fn warn_launch(logger: &Logger, reason: &str) {
    let _ = logger.log_warning(
        "Proton launch policy unavailable",
        reason,
        "The game can continue with its own color and frame limit settings",
    );
}

pub(crate) struct Lease {
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Lease {
    pub(crate) fn start(
        limiter: Option<&Limiter>,
        color: Option<LaunchColor>,
        app_id: &str,
        logger: &Logger,
    ) -> Option<Self> {
        let (reply, applied) = launch_policy(limiter, color, logger)?;
        if app_id.parse::<u32>().ok().filter(|id| *id > 0).is_none() {
            warn_launch(
                logger,
                "The catalog entry has no valid Steam application ID",
            );
            return None;
        }
        let lease =
            address().and_then(|address| Self::listen(&address, app_id, reply, applied, logger));
        match lease {
            Ok(lease) => Some(lease),
            Err(_) => {
                warn_launch(
                    logger,
                    "The same-user Proton policy listener could not start",
                );
                None
            }
        }
    }

    fn listen(
        address: &SocketAddr,
        app_id: &str,
        reply: Vec<u8>,
        applied: Option<Delivery>,
        logger: &Logger,
    ) -> io::Result<Self> {
        let listener = UnixListener::bind_addr(address)?;
        let _guard = address
            .as_pathname()
            .map(|path| SocketFile(path.to_owned(), logger.clone()));
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        let app_id = app_id.to_owned();
        let logger = logger.clone();
        let worker = thread::Builder::new()
            .name("proton-frame-limiter".into())
            .spawn(move || {
                let _guard = _guard;
                let empty = payload(serde_json::Value::Null);
                let mut warn_at = Some(Instant::now() + Duration::from_secs(20));
                while !cancelled.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut socket, _)) => {
                            if !rustix::net::sockopt::socket_peercred(&socket)
                                .is_ok_and(|peer| peer.uid == rustix::process::geteuid())
                            {
                                continue;
                            }
                            let selected = read_request(&mut socket).is_ok_and(|request| {
                                request.version == 1 && request.app_id.as_deref() == Some(&app_id)
                            });
                            if cancelled.load(Ordering::Acquire) {
                                break;
                            }
                            if socket.set_write_timeout(Some(REQUEST_BUDGET)).is_ok()
                                && socket
                                    .write_all(if selected { &reply } else { &empty })
                                    .is_ok()
                                && selected
                            {
                                if let Some((backend, status)) = &applied {
                                    let _ = status.set(*backend);
                                }
                                warn_at = None;
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(POLL_INTERVAL);
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            warn_launch(
                                &logger,
                                "The Proton policy listener stopped accepting requests",
                            );
                            break;
                        }
                    }
                    if warn_at.is_some_and(|deadline| Instant::now() >= deadline) {
                        warn_launch(
                            &logger,
                            "The selected Steam game has not requested its Proton launch policy",
                        );
                        warn_at = None;
                    }
                }
                drop(listener);
                if warn_at.is_some() {
                    warn_launch(
                        &logger,
                        "The application retired before its Proton hook requested the policy",
                    );
                }
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Closing intake is immediate. The worker owns its listener until the
        // current bounded exchange returns, then releases the socket name.
        if let Some(worker) = self.worker.take().filter(|worker| worker.is_finished()) {
            let _ = worker.join();
        }
    }
}

// The private .steam mount is recreated for each worker. Only unlink a
// socket after a successful bind, including on thread startup failure.
struct SocketFile(std::path::PathBuf, Logger);
impl Drop for SocketFile {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.0)
            && err.kind() != io::ErrorKind::NotFound
        {
            let _ = self.1.log_warning(
                "Proton policy socket cleanup failed",
                "The private launch socket could not be removed",
                "The policy is retired. New launches may lack limits until the worker exits",
            );
        }
    }
}

fn address() -> io::Result<SocketAddr> {
    if std::env::var_os("VIBESHINE_PRIVATE_PROTON").as_deref() == Some("1".as_ref()) {
        let home = std::env::var_os("HOME").ok_or(io::ErrorKind::NotFound)?;
        return private_address(std::path::Path::new(&home));
    }
    SocketAddr::from_abstract_name(format!(
        "vibeshine.frame-limiter.v1.{}",
        rustix::process::geteuid().as_raw()
    ))
}

fn private_address(home: &std::path::Path) -> io::Result<SocketAddr> {
    SocketAddr::from_pathname(home.join(".steam/vibeshine.frame-limiter.v1"))
}

type Delivery = (Backend, Arc<OnceLock<Backend>>);

fn launch_policy(
    limiter: Option<&Limiter>,
    color: Option<LaunchColor>,
    logger: &Logger,
) -> Option<(Vec<u8>, Option<Delivery>)> {
    let limit = limiter.and_then(|limit| {
        let (rate, backend) = limit.policy.resolve(limit.context, logger)?;
        let fields = policy_payload(&limit.policy, backend, rate.millihertz(), logger)?;
        if limit.policy.disable_vsync {
            let _ = logger.log_warning(
                "Frame limiter VSync control unavailable",
                "The Proton hook cannot override the game's VSync setting",
                "The existing VSync setting stays in effect",
            );
        }
        Some((fields, (backend, limit.backend.clone())))
    });
    let (mut fields, delivery) = match limit {
        Some((fields, delivery)) => (fields, Some(delivery)),
        None if color.is_some() => (json!({"provider": "none"}), None),
        None => return None,
    };
    if let Some(color) = color {
        fields["color_mode"] = json!(match color {
            LaunchColor::Sdr => "sdr",
            LaunchColor::Sdr10 => "sdr10",
            LaunchColor::Hdr | LaunchColor::WaylandHdr => "hdr",
        });
        fields["wayland_hdr_compatibility"] = json!(color == LaunchColor::WaylandHdr);
    }
    Some((payload(fields), delivery))
}

fn policy_payload(
    policy: &Policy,
    backend: Backend,
    limit_millihertz: u32,
    logger: &Logger,
) -> Option<serde_json::Value> {
    // The version 1 hook validates overlay fields on every reply, even when
    // Proton is the only limiter. Provide inert defaults in that case rather
    // than letting an unused MangoHUD setting veto the Proton launch policy.
    let (preset, method, graph) = match backend {
        Backend::Proton => ("custom", "late", false),
        _ if policy.overlay_config_is_valid() => {
            (policy.preset.as_str(), policy.method.as_str(), policy.graph)
        }
        _ => {
            warn(
                logger,
                "The Proton hook received an invalid MangoHUD preset or method",
            );
            return None;
        }
    };
    let mut fields = json!({
        "provider": backend.name(),
        "limit_millihz": limit_millihertz,
        "preset": preset,
        "method": method,
        "graph": graph,
    });
    if policy.provider == "auto" && backend == Backend::MangoHud {
        fields["automatic"] = json!(true);
    }
    Some(fields)
}

fn payload(policy: serde_json::Value) -> Vec<u8> {
    let mut response = json!({"version": 1, "policy": policy})
        .to_string()
        .into_bytes();
    response.push(b'\n');
    response
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u32,
    app_id: Option<String>,
}

fn read_request(socket: &mut UnixStream) -> io::Result<Request> {
    let deadline = Instant::now() + REQUEST_BUDGET;
    let mut bytes = [0; 256];
    let mut received = 0;
    while received < bytes.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        socket.set_read_timeout(Some(remaining))?;
        let len = socket.read(&mut bytes[received..])?;
        if len == 0 {
            break;
        }
        received += len;
        if bytes[received - 1] == b'\n' {
            return serde_json::from_slice(&bytes[..received]).map_err(io::Error::other);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid Proton policy request",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_policy_delegates_only_one_cap() {
        let logger = Logger::with_diagnostics(|_| Ok(()));
        let mut policy = Policy::read(&crate::config::Settings::default(), None).unwrap();
        policy.provider = "auto".into();
        for (available, name) in [(true, "mangohud"), (false, "proton")] {
            let backend = policy.select_backend(available, &logger).unwrap();
            let reply = policy_payload(&policy, backend, 116_000, &logger).unwrap();
            assert_eq!(reply["provider"], name);
            assert_eq!(reply["limit_millihz"], 116_000);
            assert_eq!(reply.get("automatic").is_some(), available);
        }
        policy.provider = "mangohud".into();
        let manual = policy_payload(&policy, Backend::MangoHud, 116_000, &logger).unwrap();
        assert!(manual.get("automatic").is_none());
    }

    #[test]
    fn only_verified_wayland_hdr_enables_the_native_driver() {
        let mut settings = crate::config::Settings::default();
        assert_eq!(
            LaunchColor::resolve(&settings, true, true, true),
            LaunchColor::Hdr
        );
        settings
            .options
            .insert("wayland_hdr_compatibility".into(), json!(true));
        for (wayland, hdr, ten, color) in [
            (true, true, true, LaunchColor::WaylandHdr),
            (false, true, true, LaunchColor::Hdr),
            (true, false, true, LaunchColor::Sdr10),
            (true, false, false, LaunchColor::Sdr),
        ] {
            assert_eq!(LaunchColor::resolve(&settings, wayland, hdr, ten), color);
        }
    }

    #[test]
    fn color_survives_a_disabled_or_unavailable_limiter() {
        let logger = Logger::with_diagnostics(|_| Ok(()));
        assert!(launch_policy(None, None, &logger).is_none());
        let mut settings = crate::config::Settings::default();
        settings
            .options
            .insert("frame_limiter_provider".into(), json!("unavailable"));
        let mut limiter = Limiter {
            policy: Policy::read(&settings, None).unwrap(),
            context: AutomaticPolicy {
                stream_rate: super::super::rate(116.0),
                ..Default::default()
            },
            backend: Arc::default(),
        };
        for limit in [None, Some(&limiter)] {
            let (reply, delivery) =
                launch_policy(limit, Some(LaunchColor::WaylandHdr), &logger).unwrap();
            assert!(delivery.is_none());
            let value: serde_json::Value = serde_json::from_slice(&reply).unwrap();
            assert_eq!(
                value["policy"],
                json!({"provider":"none", "color_mode":"hdr", "wayland_hdr_compatibility":true})
            );
        }
        limiter.policy.provider = "proton".into();
        let (reply, delivery) =
            launch_policy(Some(&limiter), Some(LaunchColor::Sdr10), &logger).unwrap();
        assert_eq!(delivery.unwrap().0, Backend::Proton);
        let value: serde_json::Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(value["policy"]["limit_millihz"], 116_000);
        assert_eq!(value["policy"]["color_mode"], "sdr10");
        assert_eq!(value["policy"]["wayland_hdr_compatibility"], false);
    }

    #[test]
    fn wayland_hdr_reaches_the_packaged_hook_over_the_application_socket() {
        let address = format!("vibeshine.test.color.{}", std::process::id());
        let logger = Logger::with_diagnostics(|_| Ok(()));
        let (reply, delivery) =
            launch_policy(None, Some(LaunchColor::WaylandHdr), &logger).unwrap();
        let _lease = Lease::listen(
            &SocketAddr::from_abstract_name(&address).unwrap(),
            "427",
            reply,
            delivery,
            &logger,
        )
        .unwrap();
        let result = std::process::Command::new("python3")
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../proton"))
            .args(["-B", "-c", r#"
import sys, types
import vibeshine_limiter as hook
# Route only this fixture to its isolated listener, never a live host.
class FixtureSocket(hook.socket.socket):
    def connect(self, address):
        super().connect(chr(0) + sys.argv[1])
hook.socket.socket = FixtureSocket
env = {"SteamAppId": "428", "MANGOHUD_CONFIG": "keep"}
settings = {}
namespace = {"user_settings": settings, "g_session": types.SimpleNamespace(env=env)}
assert not hook.apply(namespace) and not settings
env["SteamAppId"] = "427"
assert hook.apply(namespace)
expected = dict.fromkeys(("PROTON_ENABLE_HDR", "DXVK_HDR", "PROTON_ENABLE_WAYLAND", "ENABLE_HDR_WSI"), "1")
assert settings == expected
assert env == dict(expected, SteamAppId="427", MANGOHUD_CONFIG="keep")
"#, &address]).output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[test]
    fn private_steam_hook_receives_its_own_mangohud_limit_and_sdr() {
        let logger = Logger::with_diagnostics(|_| Ok(()));
        struct Home(std::path::PathBuf);
        impl Home {
            fn new() -> Self {
                use std::os::unix::fs::DirBuilderExt;
                let mut nonce = [0; 12];
                aws_lc_rs::rand::fill(&mut nonce).unwrap();
                let path = std::env::temp_dir().join(data_encoding::HEXLOWER.encode(&nonce));
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&path)
                    .unwrap();
                Self(path)
            }
        }
        impl Drop for Home {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let homes = [Home::new(), Home::new()];
        let mut leases = Vec::new();
        for (home, fps) in homes.iter().zip([60, 116]) {
            std::fs::create_dir(home.0.join(".steam")).unwrap();
            let endpoint = private_address(&home.0).unwrap();
            let mut policy = Policy::read(&crate::config::Settings::default(), None).unwrap();
            policy.provider = "auto".into();
            let mut fields =
                policy_payload(&policy, Backend::MangoHud, fps * 1000, &logger).unwrap();
            fields["color_mode"] = json!("sdr10");
            fields["wayland_hdr_compatibility"] = json!(false);
            leases.push(Lease::listen(&endpoint, "427", payload(fields), None, &logger).unwrap());
        }
        for (home, fps) in homes.iter().zip(["60", "116"]) {
            let output = std::process::Command::new("python3")
                .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../proton"))
                .env("HOME", &home.0)
                .env("VIBESHINE_PRIVATE_PROTON", "1")
                .args([
                    "-B",
                    "-c",
                    r#"
import sys, types
import vibeshine_limiter as hook
env = {"SteamAppId": "428"}
ns = {"g_session": types.SimpleNamespace(env=env)}
assert not hook.apply(ns)
env["SteamAppId"] = "427"
assert hook.apply(ns)
assert env["MANGOHUD"] == "1" and env["MANGOHUD_FPS_LIMIT"] == sys.argv[1]
assert "no_display=0" in env["MANGOHUD_CONFIG"]
assert env["DXVK_HDR"] == env["PROTON_ENABLE_HDR"] == "0"
"#,
                    fps,
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        drop(leases);
        let deadline = Instant::now() + Duration::from_secs(2);
        for home in homes {
            while private_address(&home.0)
                .unwrap()
                .as_pathname()
                .unwrap()
                .exists()
            {
                assert!(Instant::now() < deadline);
                thread::sleep(POLL_INTERVAL);
            }
        }
    }

    #[test]
    fn only_the_owned_steam_app_receives_policy_until_retirement() {
        let address = format!("vibeshine.test.proton.{}", std::process::id());
        let socket_address = SocketAddr::from_abstract_name(&address).unwrap();
        let logger = Logger::with_diagnostics(|_| Ok(()));
        let applied = Arc::new(OnceLock::new());
        let mut settings = crate::config::Settings::default();
        settings
            .options
            .insert("mangohud_preset".into(), json!("invalid"));
        let policy = Policy::read(&settings, None).unwrap();
        assert!(policy_payload(&policy, Backend::ProtonWithMangoHud, 59_940, &logger).is_none());
        let reply = policy_payload(&policy, Backend::Proton, 59_940, &logger).unwrap();
        let lease = Lease::listen(
            &socket_address,
            "427",
            payload(reply),
            Some((Backend::Proton, applied.clone())),
            &logger,
        )
        .unwrap();
        let request = |id: &str| -> serde_json::Value {
            let mut socket = UnixStream::connect_addr(&socket_address).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            writeln!(socket, "{}", json!({"version": 1, "app_id": id})).unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).unwrap();
            serde_json::from_str(&response).unwrap()
        };
        assert!(request("428")["policy"].is_null());
        assert_eq!(applied.get(), None);
        assert_eq!(
            request("427")["policy"],
            json!({
                "limit_millihz": 59_940, "provider": "proton", "preset": "custom",
                "method": "late", "graph": false,
            }),
        );
        assert_eq!(applied.get(), Some(&Backend::Proton));
        drop(lease);
        let deadline = Instant::now() + Duration::from_secs(1);
        while UnixStream::connect_addr(&socket_address).is_ok() {
            assert!(Instant::now() < deadline);
            thread::sleep(POLL_INTERVAL);
        }
    }
}
