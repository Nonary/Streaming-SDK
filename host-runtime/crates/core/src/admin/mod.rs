//! HTTPS management uses a separate listener and peer policy from Moonlight.
//! The browser and JSON API share one origin.
mod assets;
mod auth;
mod core_updates;
mod guard;
#[cfg(target_os = "linux")]
pub(crate) mod isolated;
pub use core_updates::CoreUpdates;
mod display_layout;
mod library;
mod operator;
mod phone;
mod plugins;
#[cfg(target_os = "linux")]
pub(crate) use library::lutris_install_directory;
mod logs;
mod services;
mod telemetry;
#[cfg(test)]
mod tests;
mod updates;
pub use updates::PackageUpdates;
mod transport;
mod wire;
use self::{
    auth::{Auth, cookie_id},
    wire::{Fault, Request, Response},
};
use crate::{
    Error, Pairing,
    web::{RequestReadError, Workers},
};
use serde_json::{Value, json};
use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::AtomicBool},
};
use streaming_host_module_state::SettingsUpdate;
use streaming_host_sdk::{
    logging::{FailureAction, Logger, Warning},
    network::{Purpose, TcpConnection, TcpServiceNetwork},
    outcome::Decision,
    state::ProtectedStateStore,
};

pub struct AdminService {
    addr: SocketAddr,
    _workers: Workers,
    console: Arc<Console>,
}

// These fixtures must all exercise real listener startup. On FreeBSD no
// console isolation implementation exists yet. Require the specific refusal
// there, and fail if an unisolated listener ever starts.
#[cfg(test)]
pub(crate) fn test_console(result: Result<AdminService, Error>) -> Option<AdminService> {
    #[cfg(target_os = "freebsd")]
    {
        let err = result.err().expect("unisolated console started");
        let cause = err.downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(cause.kind(), std::io::ErrorKind::Unsupported);
        assert_eq!(
            cause.to_string(),
            "Owner console isolation is unavailable on this platform"
        );
        None
    }
    #[cfg(not(target_os = "freebsd"))]
    Some(result.unwrap())
}

impl AdminService {
    pub fn start(
        pairing: Arc<Pairing>,
        protected: Arc<dyn ProtectedStateStore>,
        network: &dyn TcpServiceNetwork,
        bind: SocketAddr,
        assets: &Path,
        running_port: u16,
    ) -> Result<Self, Error> {
        Self::start_managed(
            pairing,
            protected,
            network,
            bind,
            assets,
            running_port,
            AdminRuntime::default(),
        )
    }

    /// Retained for embedders checking whether local setup is complete.
    pub fn configured(
        pairing: &Pairing,
        protected: Arc<dyn ProtectedStateStore>,
    ) -> Result<bool, Error> {
        Ok(Auth::open(protected, &pairing.host.id)?.configured()?)
    }
    /// A configured password alone must never enable external management.
    pub fn internet_ready(
        pairing: &Pairing,
        protected: Arc<dyn ProtectedStateStore>,
    ) -> Result<bool, Error> {
        Ok(Auth::open(protected, &pairing.host.id)?.internet_ready())
    }

    pub fn start_managed(
        pairing: Arc<Pairing>,
        protected: Arc<dyn ProtectedStateStore>,
        network: &dyn TcpServiceNetwork,
        bind: SocketAddr,
        assets: &Path,
        running_port: u16,
        runtime: AdminRuntime,
    ) -> Result<Self, Error> {
        let network_options = pairing.network_options()?;
        let auth = Auth::open(protected, &pairing.host.id)?;
        let (tls, dns) = auth::management_tls(&pairing)?;
        let remote_admin = !bind.ip().is_loopback();
        if remote_admin
            && (runtime.web_ui_access != Some(network_options.web_ui)
                || network_options.web_ui == crate::WebUiAccess::Local
                || !bind.is_ipv4()
                || (network_options.web_ui == crate::WebUiAccess::Internet
                    && !auth.domain_allowed(dns.as_deref())?))
        {
            return Err(
                "Remote management requires a matching listener grant and local setup before Internet access"
                    .into(),
            );
        }
        transport::probe()?;
        let selected = crate::pairing_policy::console();
        let assets = if selected.is_some() {
            PathBuf::new()
        } else {
            assets.canonicalize()?
        };
        if selected.is_none() && !assets.join("index.html").is_file() {
            return Err("web assets missing; run npm ci and npm run build in web/".into());
        }
        let listener = network.listen_tcp(bind, &Purpose::new("HTTPS host management")?)?;
        let mut addr = listener.local_addr();
        // The local tray and restart URLs must never point at 0.0.0.0.
        if addr.ip().is_unspecified() {
            addr.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
        }
        let console = Arc::new(Console {
            plugins: plugins::Plugins::new(pairing.plugin_manager()),
            library: library::Library::new(
                pairing.host.records.clone(),
                pairing.host.database.clone(),
            )
            .with_controls(pairing.protocol.buttons.clone()),
            steam_sync: Mutex::new(()),
            telemetry: telemetry::Telemetry::default(),
            runtime,
            auth,
            network_options,
            remote_admin,
            pairing,
            assets,
            updated_ui: if selected.is_some() {
                None
            } else {
                assets::Assets::selected().unwrap_or_else(|_| {
                    let _ =
                        streaming_host_module_state::diagnostic_logger("host.management.console")
                            .log_warning(
                                "Web console update unavailable",
                                "The pinned source or selected web package failed verification",
                                "The bundled web console remains available.",
                            );
                    None
                })
            },
            addr,
            running_port,
            dns,
            operation: Mutex::new(()),
            phone_grants: Mutex::default(),
            tls: Arc::new(tls),
        });
        let handler = console.clone();
        let mut workers = Workers::new(
            Arc::new(AtomicBool::new(false)),
            streaming_host_module_state::diagnostic_logger(crate::log_owner::core()),
        );
        workers.start(
            "admin",
            addr.port(),
            listener.into_polling()?,
            move |peer, wire, logger| handler.serve(wire, logger, None, peer),
        )?;
        Ok(Self {
            addr,
            _workers: workers,
            console,
        })
    }

    /// A running mapping may narrow immediately. Widening requires a new
    /// listener with fresh grants and successful enrollment checks.
    pub fn mapping_policy(&self) -> impl Fn() -> (bool, bool) + Send + 'static {
        let weak = Arc::downgrade(&self.console);
        move || {
            let Some(c) = weak.upgrade() else {
                return (false, false);
            };
            let Ok(options) = c.pairing.network_options() else {
                return (false, false);
            };
            (
                options.upnp,
                options.web_ui == crate::WebUiAccess::Internet
                    && c.network_options.web_ui == options.web_ui
                    && c.remote_admin
                    && c.tls.publicly_trusted()
                    && c.auth.domain_allowed(c.dns.as_deref()).unwrap_or(false),
            )
        }
    }

    /// Reconcile enabled integrations on startup and as local libraries change.
    pub fn sync_game_libraries(&self) -> Result<(), Error> {
        let settings = self.console.pairing.config.snapshot()?.value;
        let logger = streaming_host_module_state::diagnostic_logger(crate::log_owner::core());
        #[cfg(target_os = "linux")]
        let providers = ["steam", "lutris"];
        #[cfg(not(target_os = "linux"))]
        let providers = ["steam"];
        for provider in providers {
            let enabled = |key: &str| {
                settings
                    .option(&format!("{provider}_{key}"))
                    .and_then(Value::as_bool)
                    == Some(true)
            };
            if enabled("enabled") && enabled("auto_sync") {
                let path = format!("/api/{provider}/force_sync");
                if let Err(error) = self.console.game_integration_mode(&path, true) {
                    let _ = logger.record_warning(
                        Warning::new(
                            &format!("Could not sync the {provider} game library"),
                            error.status_message().1,
                            "This automatic sync did not complete. Other integrations can continue.",
                        )
                        .for_operation("web.library.autosync", FailureAction::FailOperation),
                    );
                }
            }
        }
        Ok(())
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }
}

#[derive(Default)]
pub struct AdminRuntime {
    /// Embedders remain loopback-only unless they supply a matching network policy.
    pub web_ui_access: Option<crate::WebUiAccess>,
    /// The selected listener may differ from the configured restart preference.
    pub moonlight_http_port: Option<u16>,
    pub audit: Option<Arc<streaming_host_services::MemoryAuditRecorder>>,
    pub updates: Option<PackageUpdates>,
    pub core_updates: Option<CoreUpdates>,
    pub restart: Option<std::sync::mpsc::SyncSender<()>>,
    /// One response per listener generation, delivered after the next bind.
    pub next_console: Option<Arc<Mutex<Option<std::sync::mpsc::Receiver<u16>>>>>,
    pub logs: Option<Arc<crate::logging::LogStore>>,
}

struct Console {
    plugins: plugins::Plugins,
    library: library::Library,
    steam_sync: Mutex<()>,
    telemetry: telemetry::Telemetry,
    runtime: AdminRuntime,
    pairing: Arc<Pairing>,
    auth: Auth,
    assets: PathBuf,
    updated_ui: Option<assets::Assets>,
    addr: SocketAddr,
    running_port: u16,
    network_options: crate::NetworkOptions,
    remote_admin: bool,
    dns: Option<String>,
    operation: Mutex<()>,
    phone_grants: Mutex<std::collections::BTreeMap<u64, std::time::Instant>>,
    tls: Arc<auth::Certificates>,
}

impl Console {
    fn serve(
        &self,
        stream: Box<dyn TcpConnection>,
        logger: &Logger,
        phone_port: Option<u16>,
        peer: std::net::IpAddr,
    ) -> Result<Decision, Error> {
        let mut wire = transport::Connection::start(stream, &self.tls)?;
        let mut response = match wire.request(&self.tls) {
            Ok(None) => return Ok(Decision::fulfilled()),
            Ok(Some(request)) => {
                let dns = self.dns.as_deref();
                let secure = auth::security_origin(request.header("host"), self.addr.port(), dns);
                if secure.is_some() && secure.as_deref() != wire.server_name() {
                    Fault::Forbidden.response()
                } else {
                    self.management(&request, phone_port, peer)
                        .unwrap_or_else(Fault::response)
                }
            }
            Err(RequestReadError::InvalidFraming) => Fault::Invalid.response(),
            Err(RequestReadError::Transport(error)) => return Err(error.into()),
        };
        if let Some(next) = response.next_console.take() {
            // Retain only this accepted stream. The worker must exit to free
            // the old listening socket before the new generation binds.
            let logger = logger.clone();
            std::thread::Builder::new()
                .name("console-restart-reply".into())
                .spawn(move || {
                    let reply = match next.recv_timeout(std::time::Duration::from_secs(20)) {
                        Ok(port) => Response::json(json!({"status":true,"consolePort":port})),
                        Err(_) => Fault::Unavailable.response(),
                    };
                    if reply.send(&mut wire).is_err() {
                        let _ = logger.warn("Could not deliver the restarted console address");
                    }
                    let _ = wire.close();
                })?;
            return Ok(Decision::fulfilled());
        }
        let decision = match response.failure.as_deref() {
            Some(reason) => Decision::explained(
                logger,
                Warning::new(
                    "Management request failed",
                    reason,
                    "The management operation fails. Other requests can continue.",
                )
                .for_operation("web.admin", FailureAction::FailOperation),
            ),
            None => Decision::fulfilled(),
        };
        response.send(&mut wire)?;
        wire.close()?;
        Ok(decision)
    }

    fn route(
        &self,
        req: &Request,
        phone_port: Option<u16>,
        peer: std::net::IpAddr,
        audience: &auth::Audience,
    ) -> Result<Response, Fault> {
        let host = req.header("host");
        let remote = phone_port.is_none() && !peer.is_loopback();
        if let Some(port) = phone_port {
            self.check_phone_request(req, port)?;
        } else {
            // Keep the Host allowlist literal. A routed client can use the
            // public NAT address or a VPN IP without accepting arbitrary DNS.
            let literal = host.parse::<SocketAddr>().is_ok_and(|address| {
                address.is_ipv4()
                    && address.port() == self.addr.port()
                    && !address.ip().is_unspecified()
                    && !address.ip().is_multicast()
                    && !address.ip().is_loopback()
                    && address.to_string() == host
            });
            let local = !remote
                && (host == self.addr.to_string()
                    || host == format!("localhost:{}", self.addr.port()));
            let domain = self
                .dns
                .as_ref()
                .is_some_and(|name| host == format!("{name}:{}", self.addr.port()));
            if !local && !domain && !(remote && self.remote_admin && literal) {
                return Err(Fault::Forbidden);
            }
            if remote {
                if !self.remote_admin
                    || (audience.role == auth::Role::Internet
                        && (!domain
                            || !self.tls.publicly_trusted()
                            || !self.auth.domain_allowed(self.dns.as_deref())?))
                {
                    return Err(Fault::Forbidden);
                }
                let current = self
                    .pairing
                    .config
                    .snapshot()?
                    .value
                    .network_options()
                    .web_ui;
                if current == crate::WebUiAccess::Local || current != self.network_options.web_ui {
                    return Err(Fault::Forbidden);
                }
            }
        }
        let path = req.path.as_str();
        let method = req.method.as_str();
        if !path.starts_with("/api/") {
            return if method == "GET" {
                self.asset(path)
            } else {
                Err(Fault::NotFound)
            };
        }
        let id = cookie_id(req.header("cookie"));
        let (configured, session, csrf) = self.auth.context(id, audience)?;
        if remote && !configured {
            return Err(Fault::Forbidden);
        }
        let bearer = req.header("authorization").strip_prefix("Bearer ");
        if let Some(raw) = bearer {
            if audience.role == auth::Role::Internet {
                return Err(Fault::Forbidden);
            }
            self.auth.authorize_token(raw, path, method)?;
        }
        let authenticated = session || bearer.is_some();
        if method != "GET" {
            if let Some(origin) = req.headers.get("origin")
                && origin != &format!("https://{host}")
            {
                return Err(Fault::Forbidden);
            }
            if bearer.is_none() {
                Auth::verify_csrf(&csrf, req.header("x-csrf-token"))?;
            }
        }
        let grant = match self.guarded(
            req,
            audience,
            peer,
            guard::Authentication {
                session,
                bearer: bearer.is_some(),
                configured,
            },
            id,
        )? {
            guard::Gate::Challenge(response) => return Ok(response),
            guard::Gate::Allowed(grant) => grant,
        };
        let mut cookie = None;
        let body = match (method, path) {
            ("GET", "/api/csrf-token") => json!({"csrf_token": csrf}),
            ("GET", "/api/auth/status") => {
                json!({"authenticated": authenticated, "credentials_configured": configured, "login_required": !authenticated})
            }
            ("POST", "/api/security/recover") if audience.role == auth::Role::Local => {
                grant.require(auth::Action::Identity)?;
                self.phone_grants
                    .lock()
                    .map_err(|_| Fault::Unavailable)?
                    .clear();
                self.auth.recover(&req.json()?)?
            }
            ("POST", "/api/password") => {
                let b = req.json()?;
                if configured {
                    self.auth.throttle(peer)?;
                }
                let result = self.auth.password(session, &b)?;
                self.phone_grants
                    .lock()
                    .map_err(|_| Fault::Unavailable)?
                    .clear();
                if configured {
                    self.auth.success(peer);
                }
                result
            }
            ("POST", "/api/auth/login") => {
                let b = req.json()?;
                if phone_port.is_some() {
                    // Do not expose a general password checker to LAN peers.
                    self.phone_request(string(&b, "request")?)?;
                }
                let remember = b["remember_me"].as_bool().unwrap_or(false);
                let settings = self.pairing.config.snapshot()?.value;
                let ttl = settings
                    .option(if remember {
                        "remember_me_refresh_token_ttl_seconds"
                    } else {
                        "session_token_ttl_seconds"
                    })
                    .and_then(Value::as_u64)
                    .ok_or(Fault::Unavailable)?;
                cookie = Some(self.auth.login(
                    string(&b, "username")?,
                    string(&b, "password")?,
                    id,
                    req.header("user-agent"),
                    auth::SessionPolicy {
                        audience: audience.clone(),
                        remember,
                        ttl,
                        pairing_only: phone_port.is_some(),
                    },
                )?);
                if audience.role != auth::Role::Internet {
                    self.auth.success(peer);
                }
                json!({"status": true})
            }
            ("GET", "/api/configLocale") => {
                json!({"locale": self.pairing.config.snapshot()?.value.option("locale")})
            }
            _ if !authenticated => return Err(Fault::Unauthorized),
            ("GET", "/api/security") => {
                let rp = auth::security_origin(host, self.addr.port(), self.dns.as_deref());
                json!({"role":audience.role,"rp":rp,"domain":self.dns,"enrolled":self.auth.enrolled(rp.as_deref())?,"internetReady":self.auth.enrolled(self.dns.as_deref())?})
            }
            ("GET", "/api/security/events") if audience.role == auth::Role::Local => {
                self.auth.events()?
            }
            ("POST", "/api/security/enroll") => json!({"status":true}),
            ("POST", "/api/security/codes") => self.auth.rotate_codes()?,
            ("POST", "/api/security/reset" | "/api/security/revoke-all") => {
                self.phone_grants
                    .lock()
                    .map_err(|_| Fault::Unavailable)?
                    .clear();
                self.auth.revoke_all(path == "/api/security/reset")?
            }
            ("POST", "/api/security/phone") => {
                grant.require(auth::Action::Devices)?;
                let ticket = req.json()?["ticket"].as_u64().ok_or(Fault::Invalid)?;
                if !self.pairing.pending().iter().any(|r| r.ticket == ticket) {
                    return Err(Fault::Conflict);
                }
                let mut grants = self.phone_grants.lock().map_err(|_| Fault::Unavailable)?;
                grants.retain(|_, t| t.elapsed().as_secs() < 90);
                grants.insert(ticket, std::time::Instant::now());
                json!({"status":true})
            }
            ("POST", "/api/auth/logout") => {
                cookie = Some(self.auth.logout(id)?);
                json!({"status":true})
            }
            ("GET", "/api/auth/sessions") => self.auth.sessions(id)?,
            ("DELETE", p) if p.starts_with("/api/auth/sessions/") => {
                self.auth
                    .revoke_session(&p["/api/auth/sessions/".len()..])?;
                json!({"status":true})
            }
            ("GET", "/api/token/routes") => Auth::routes(),
            ("GET", "/api/tokens") => self.auth.tokens()?,
            ("POST", "/api/token") => {
                grant.require(auth::Action::Authority)?;
                self.auth.mint(&req.json()?)?
            }
            ("DELETE", p) if p.starts_with("/api/token/") => {
                self.auth.revoke_token(&p["/api/token/".len()..])?;
                json!({"status":true})
            }
            ("GET", "/api/metadata") => {
                let (core_available, core_failed) = self
                    .runtime
                    .core_updates
                    .as_ref()
                    .map(CoreUpdates::notices)
                    .unwrap_or_default();
                let notices = self
                    .runtime
                    .updates
                    .as_ref()
                    .map(PackageUpdates::notices)
                    .unwrap_or_default();
                json!({
                    "moonlight_http_port": self.runtime.moonlight_http_port,
                    "virtual_display_driver": crate::drivers::display_metadata(&self.pairing.config.snapshot()?.value),
                    "client":self.pairing.protocol.console(),
                    "version":crate::product().version, "platform":std::env::consts::OS,
                    "architecture":std::env::consts::ARCH, "hostname":self.pairing.config.snapshot()?.value.sunshine_name,
                    "pairedDevices": self.pairing.host.records.list("devices/")?.len(),
                    "pluginUpdates":notices.available, "pluginUpdateIssue":notices.failed,
                    "pluginRestartRequired":notices.restart,
                    "coreUpdates":core_available, "coreUpdateIssue":core_failed,
                    "status":true, "release_updates":true, "gpus":telemetry::gpus()
                })
            }
            ("POST", "/api/otp") => {
                grant.require(auth::Action::Devices)?;
                let body = req.json()?;
                let passphrase = string(&body, "passphrase")?;
                let name = body["deviceName"].as_str().filter(|s| !s.is_empty());
                if !(4..=256).contains(&passphrase.len())
                    || name.is_some_and(|s| s.len() > 128 || s.chars().any(char::is_control))
                {
                    return Err(Fault::Invalid);
                }
                let pin = self
                    .pairing
                    .protocol
                    .invite(passphrase, name.map(str::to_owned))
                    .map_err(|_| Fault::Unavailable)?;
                json!({"status":true, "otp":pin.as_str(), "ip":self.pairing.invitation_address(), "port":self.runtime.moonlight_http_port.unwrap_or(self.running_port), "name":self.pairing.config.snapshot()?.value.sunshine_name,
                    "message":"Use this one-time PIN within three minutes."})
            }
            ("GET", "/api/clients/list") => {
                let mut clients = self.clients()?;
                if bearer.is_some() {
                    // Device-list grants never expose local command lines.
                    for client in &mut clients {
                        if let Some(profile) = client.as_object_mut() {
                            profile.remove("do");
                            profile.remove("undo");
                        }
                    }
                }
                json!({"status":true, "named_certs": clients, "client": self.pairing.protocol.console()})
            }
            ("POST", "/api/clients/unpair" | "/api/clients/disconnect") => {
                let b = req.json()?;
                let fingerprint = string(&b, "uuid")?;
                if fingerprint.len() != 64 || !fingerprint.bytes().all(|c| c.is_ascii_hexdigit()) {
                    return Err(Fault::Invalid);
                }
                let cert = self
                    .pairing
                    .host
                    .records
                    .get(&format!("devices/{fingerprint}"))?
                    .ok_or(Fault::NotFound)?;
                if path == "/api/clients/disconnect" {
                    json!({"status":self.pairing.disconnect(&cert)})
                } else {
                    self.pairing.forget(&cert)?;
                    json!({"status":true})
                }
            }
            ("POST", "/api/pairing/qr") if session && bearer.is_none() && phone_port.is_some() => {
                self.phone_decision(req)?
            }
            ("GET", "/api/pairing/pending") => {
                json!({
                    "certificate_sha256": data_encoding::HEXLOWER.encode(&crate::identity::hash(&[&self.pairing.host.cert])),
                    "requests": self.pairing.pending().iter().map(|r| json!({"ticket":r.ticket,"peer":r.peer})).collect::<Vec<_>>()
                })
            }
            ("POST", "/api/pin") => {
                grant.require(auth::Action::Devices)?;
                let b = req.json()?;
                if !self.pairing.submit_named_pin(
                    b["ticket"].as_u64().ok_or(Fault::Invalid)?,
                    string(&b, "pin")?,
                    b["name"].as_str(),
                ) {
                    return Err(Fault::Conflict);
                }
                json!({"status":true})
            }
            ("GET", "/api/config") => {
                let snapshot = self.pairing.config.snapshot()?;
                let restart = snapshot.value.port != self.running_port
                    || snapshot.value.network_options() != self.network_options;
                let mut result = snapshot.value.wire();
                if let Some(field) = crate::pairing_policy::current().control() {
                    result["moduleFields"] = json!([field]);
                }
                result["revision"] = json!(snapshot.revision);
                result["restartRequired"] = json!(restart);
                result
            }
            ("POST" | "PATCH", "/api/config") => {
                let revision = req
                    .headers
                    .get("if-match")
                    .map(|v| {
                        v.strip_prefix('"')
                            .and_then(|v| v.strip_suffix('"'))
                            .and_then(|v| v.parse().ok())
                            .ok_or(Fault::Invalid)
                    })
                    .transpose()?;
                let change = req.json()?;
                let scope_change = method == "POST" || change.get("web_ui_access").is_some();
                if scope_change {
                    grant.require(auth::Action::Exposure)?;
                }
                let (saved, live_changed, deferred) =
                    self.pairing
                        .config
                        .save(&change, method == "POST", revision)?;
                if scope_change {
                    let dns = if change["web_ui_access"] == "internet" {
                        self.dns.as_deref()
                    } else {
                        None
                    };
                    self.auth.authorize_domain(dns)?;
                }
                if let Some(logs) = &self.runtime.logs {
                    logs.set_minimum_level(saved.revision, saved.value.minimum_log_level())
                        .map_err(|_| Fault::Unavailable)?;
                }
                json!({"status":true, "revision":saved.revision, "appliedNow":live_changed, "deferred":deferred, "restartRequired":saved.value.port != self.running_port || saved.value.network_options() != self.network_options})
            }
            // Native module selection belongs to the local operator session.
            (_, "/api/core-updates") if !session || bearer.is_some() || phone_port.is_some() => {
                return Err(Fault::Forbidden);
            }
            ("GET", "/api/core-updates") => match &self.runtime.core_updates {
                Some(updates) => updates.status()?,
                None => json!({"busy":false, "report":null, "error":null}),
            },
            ("POST", "/api/core-updates") => self
                .runtime
                .core_updates
                .as_ref()
                .ok_or(Fault::Unavailable)?
                .request(req)?,
            ("GET", "/api/plugins/updates") => match &self.runtime.updates {
                Some(updates) => updates.status()?,
                None => json!({"packages": [], "mode":"off", "revision":0}),
            },
            ("PUT", "/api/plugins/updates") => self
                .runtime
                .updates
                .as_ref()
                .ok_or(Fault::Unavailable)?
                .save(req.json()?)?,
            ("POST", "/api/plugins/updates") => self
                .runtime
                .updates
                .as_ref()
                .ok_or(Fault::Unavailable)?
                .request(req.json()?)?,
            // Keep permission decisions on the operator session even if
            // future integrations add wider token scopes.
            (_, "/api/plugins/permissions") if !session || bearer.is_some() => {
                return Err(Fault::Forbidden);
            }
            ("GET", "/api/plugins/permissions") => {
                json!({"reviews": self.plugins.reviews()?})
            }
            ("PUT", "/api/plugins/permissions") => self.plugins.decide(grant, req.json_as()?)?,
            ("GET", "/api/plugins/settings") => {
                let entries = self.plugins.catalog()?;
                json!({"plugins": entries, "client":self.pairing.protocol.console()})
            }
            ("PUT", p) if p.starts_with("/api/plugins/settings/") => {
                let id = &p["/api/plugins/settings/".len()..];
                let update: SettingsUpdate =
                    serde_json::from_value(req.json()?).map_err(|_| Fault::Invalid)?;
                if !self.pairing.protocol.validate_edits(id, &update.values) {
                    return Err(Fault::Invalid);
                }
                let disable_pairing = self.pairing.protocol.stops_pairing(id, &update.values);
                let routine = self
                    .pairing
                    .console_preferences
                    .get(id)
                    .is_some_and(|keys| update.values.keys().all(|k| keys.contains(&k.as_str())));
                grant.require(if routine {
                    auth::Action::Preference
                } else {
                    auth::Action::Provider
                })?;
                let saved = self.plugins.save(id, update)?;
                if disable_pairing {
                    self.pairing.stop_pairing();
                }
                saved
            }
            _ => return self.service(req),
        };
        let mut response = Response::json(body);
        response.cookie = cookie;
        Ok(response)
    }

    fn clients(&self) -> Result<Vec<Value>, Fault> {
        let mut clients = Vec::new();
        for key in self.pairing.host.records.list("devices/")? {
            if let Some(cert) = self.pairing.host.records.get(&key)? {
                use x509_cert::{Certificate, der::Decode};
                let parsed = Certificate::from_der(&cert).map_err(|_| Fault::Unavailable)?;
                let uuid = &key["devices/".len()..];
                let bytes = self
                    .pairing
                    .host
                    .records
                    .get(&format!("client-settings/{uuid}"))?;
                let mut profile = bytes
                    .as_deref()
                    .map(serde_json::from_slice::<Value>)
                    .transpose()
                    .map_err(|_| Fault::Unavailable)?
                    .unwrap_or(json!({}));
                if profile.get("name").is_none() {
                    profile["name"] = json!(parsed.tbs_certificate.subject.to_string())
                }
                profile["uuid"] = json!(uuid);
                profile["connected"] = json!(self.pairing.connected(&cert));
                clients.push(profile);
            }
        }
        Ok(clients)
    }

    fn asset(&self, path: &str) -> Result<Response, Fault> {
        let relative = path.strip_prefix('/').ok_or(Fault::NotFound)?;
        let name = if relative.is_empty()
            || (!relative.contains('.')
                && !relative.starts_with("assets/")
                && !relative.starts_with("images/"))
        {
            "index.html"
        } else {
            relative
        };
        if !name.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
        }) {
            return Err(Fault::NotFound);
        }
        // Resolve one complete release per request, including phone approval.
        // Never fill a missing updated resource from a different build.
        let selected = crate::pairing_policy::console();
        let file = if selected.is_some() || self.updated_ui.is_some() {
            PathBuf::from(name)
        } else {
            let path = self
                .assets
                .join(name)
                .canonicalize()
                .map_err(|_| Fault::NotFound)?;
            if !path.starts_with(&self.assets) {
                return Err(Fault::NotFound);
            }
            path
        };
        let mime = match file.extension().and_then(|s| s.to_str()) {
            Some("html") => "text/html; charset=utf-8",
            Some("js") => "text/javascript",
            Some("css") => "text/css",
            Some("png") => "image/png",
            Some("webp") => "image/webp",
            Some("woff2") => "font/woff2",
            Some("ico") => "image/x-icon",
            Some("svg") => "image/svg+xml",
            Some("webmanifest") => "application/manifest+json",
            Some("json") => "application/json",
            _ => return Err(Fault::NotFound),
        };
        let bytes = match (selected, &self.updated_ui) {
            #[cfg(target_os = "linux")]
            (Some(ui), _) => ui.get(name).ok_or(Fault::NotFound)?,
            #[cfg(not(target_os = "linux"))]
            (Some(ui), _) => ui.get(name).ok_or(Fault::NotFound)?.to_vec(),
            (_, Some(ui)) => ui.get(name)?,
            _ => fs::read(file).map_err(|_| Fault::NotFound)?,
        };
        Ok(Response::bytes(mime, bytes))
    }
}

fn string<'a>(body: &'a Value, key: &str) -> Result<&'a str, Fault> {
    body[key].as_str().ok_or(Fault::Invalid)
}
