//! Delegate one exclusive, already-paired request to an independently owned
//! desktop. Only the console serves HTTPS. The worker never opens a pairing,
//! admin or discovery listener and never receives the console identity.
use super::*;
use crate::catalog_store::CatalogStore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{io::Write, sync::atomic::AtomicU32};
use streaming_host_sdk::{
    session::{DesktopMode, DesktopWorkerFactory, WorkerChannel, WorkerDiagnostic, WorkerFactory},
    settings::Values,
};
use streaming_security::callbacks::{Callback, Callbacks};

pub type DesktopChannel = Box<dyn FnMut(&[u8], Duration) -> io::Result<Zeroizing<Vec<u8>>> + Send>;
type Owner = [u8; 32];
const BUSY: &str = "This pairing already owns a desktop or its previous desktop is still closing";
const MISSING: &str = "The independent desktop has no matching retained application";
const START: Duration = Duration::from_secs(80);
const RESUME: Duration = Duration::from_secs(120);

pub(crate) struct LaunchMode {
    pub resume: bool,
    pub hosted: bool,
}

pub(crate) struct Broker {
    pub selector: &'static str,
    pub capability: &'static str,
    callbacks: Callbacks,
    provider: &'static str,
    feature_grant: Callbacks,
    factory: DesktopWorkerFactory,
    replace_idle: Option<Duration>,
    seats: Mutex<BTreeMap<Owner, Arc<Seat>>>,
}

struct Seat {
    generation: String,
    preferences: Values,
    // A None message asks the worker loop to stop only if still retained.
    requests: mpsc::SyncSender<Option<Call>>,
    retiring: AtomicBool,
    entry: protocol::Entry,
    peer: IpAddr,
    ready: AtomicBool,
    live: AtomicBool,
    disconnect: AtomicBool,
    initial: u32,
    access: AtomicU32,
    delivery: Mutex<Option<delivery::Report>>,
    _activity: crate::activity::Lease,
}
struct Call {
    cancel: bool,
    message: Zeroizing<Vec<u8>>,
    result: mpsc::Sender<Result<u16, String>>,
    delivered: mpsc::Receiver<bool>,
}

#[derive(Serialize, Deserialize)]
struct Setup {
    cert: Vec<u8>,
    profile: Value,
    provider: Option<Vec<u8>>,
    access: u32,
    settings: Value,
    apps: Vec<Value>,
    peer: IpAddr,
    width: u32,
    height: u32,
}
#[derive(Serialize, Deserialize)]
pub(super) struct HostedVideo {
    pub(super) grant: Option<String>,
}
#[derive(Serialize, Deserialize)]
enum Request {
    // Keep ordinary requests compatible with independently updated v1 workers.
    Start(Box<Setup>, BTreeMap<String, String>),
    Resume(BTreeMap<String, String>),
    StartLocal(Box<Setup>, BTreeMap<String, String>, HostedVideo),
    ResumeLocal(BTreeMap<String, String>, HostedVideo),
    Poll {
        access: u32,
        disconnect: bool,
        delivery: Option<delivery::Report>,
    },
    Delivered(bool),
    Cancel(u32),
}
#[derive(Serialize, Deserialize)]
enum Reply {
    Reserved(u16),
    Failed(WorkerStage),
    Busy,
    Live,
    Retained,
    Pending,
    Empty,
    Acknowledged,
    Cancelled,
}

// The child can identify the failed operation but cannot supply arbitrary
// strings to the console log or to a paired client.
#[derive(Clone, Copy, Serialize, Deserialize)]
enum WorkerStage {
    Configure,
    Pairing,
    Policy,
    Settings,
    Catalog,
    Output,
    Route,
    Listener,
    Selector,
    Authorization,
    Launch,
    Target,
    Prerequisite,
    Reservation,
}
impl WorkerStage {
    fn reason(self) -> &'static str {
        match self {
            Self::Configure => "Desktop worker configuration failed",
            Self::Pairing => "Desktop worker could not import the pairing",
            Self::Policy => "Desktop worker could not verify the parent permission limits",
            Self::Settings => "Desktop worker could not apply stream settings",
            Self::Catalog => "Desktop worker could not import the application catalog",
            Self::Output => "Desktop worker could not prepare the remote display",
            Self::Route => "Desktop worker could not select a local streaming address",
            Self::Listener => "Desktop worker could not start the RTSP session service",
            Self::Selector => "Desktop worker could not verify the exclusive launch selector",
            Self::Authorization => "Desktop worker denied launch authorization",
            Self::Launch => "Desktop worker rejected invalid launch parameters",
            Self::Target => {
                "Desktop worker could not find the requested application or retained session"
            }
            Self::Prerequisite => "Desktop worker could not satisfy a required stream prerequisite",
            Self::Reservation => "Desktop worker encountered an internal reservation error",
        }
    }
}

impl Pairing {
    pub fn with_desktop_broker(
        self,
        feature: crate::ClientFeature,
        capability: &'static str,
        start: impl Fn(&str, u32, u32) -> io::Result<DesktopChannel> + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        self.with_configured_desktop_broker(feature, capability, move |id, w, h, _| start(id, w, h))
    }

    /// Existing embedders return a zeroizing reply. Adapt them to the same
    /// worker path and owner checks as SDK providers.
    pub fn with_configured_desktop_broker(
        self,
        feature: crate::ClientFeature,
        capability: &'static str,
        start: impl Fn(&str, u32, u32, &Values) -> io::Result<DesktopChannel> + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        let binding = feature.exclusive.ok_or("Missing desktop selector")?;
        if self
            .extensions
            .binding(binding.namespace)
            .is_none_or(|b| b.selector != binding.selector)
        {
            return Err("Invalid independent desktop registration".into());
        }
        self.with_session_worker(
            feature.provider,
            binding.namespace,
            capability,
            Box::new(move |id, w, h, values| {
                let mut channel = start(id, w, h, values)?;
                Ok(Box::new(move |request, timeout, reply| {
                    std::mem::swap(reply, &mut *channel(request, timeout)?);
                    Ok(())
                }))
            }),
        )
    }

    /// Resolve the original declaration by its trusted owner and launch
    /// family. A worker cannot substitute a new selector or capability probe.
    pub fn with_session_worker(
        self,
        owner: &str,
        namespace: &str,
        capability: &'static str,
        factory: WorkerFactory,
    ) -> Result<Self, Error> {
        self.with_desktop_worker(
            owner,
            namespace,
            capability,
            Box::new(move |id, mode, settings| factory(id, mode.width, mode.height, settings)),
        )
    }

    /// Select a mode-aware worker under the same exclusive feature grant.
    pub fn with_desktop_worker(
        self,
        owner: &str,
        namespace: &str,
        capability: &'static str,
        factory: DesktopWorkerFactory,
    ) -> Result<Self, Error> {
        self.with_desktop_worker_retention(owner, namespace, capability, factory, None)
    }

    /// Allow this provider's explicit fresh launches to replace only their own
    /// retained desktop. Other providers keep exclusive ownership until quit.
    pub fn with_desktop_worker_retention(
        mut self,
        owner: &str,
        namespace: &str,
        capability: &'static str,
        factory: DesktopWorkerFactory,
        replace_idle: Option<Duration>,
    ) -> Result<Self, Error> {
        let (feature, feature_grant) = self
            .extensions
            .worker_target(owner, namespace)
            .ok_or("Worker requires its owner's registered launch family")?;
        let binding = feature.exclusive.ok_or("Missing worker selector")?;
        if self.extensions.broker.is_some()
            || self.extensions.parallel.is_some()
            || (feature.capability)() == Some(capability)
        {
            return Err("Invalid independent worker registration".into());
        }
        self.extensions.broker = Some(Arc::new(Broker {
            selector: binding.selector,
            capability,
            callbacks: Callbacks::new(owner, &[Callback::Desktop])?,
            feature_grant,
            provider: feature.provider,
            factory,
            replace_idle: replace_idle.map(|d| d.min(Duration::from_secs(10))),
            seats: Mutex::default(),
        }));
        Ok(self)
    }
}

impl Pairing {
    /// Only the owner of this registered desktop may supply its console viewer.
    pub fn with_local_viewer(
        mut self,
        owner: &str,
        namespace: &str,
        target: &str,
        provider: streaming_host_sdk::session::LocalViewer,
    ) -> Result<Self, Error> {
        let binding = self
            .extensions
            .binding(namespace)
            .ok_or("Unknown viewer target")?;
        if provider.uuid.is_empty()
            || provider.name.trim().is_empty()
            || !provider.switch.starts_with("--")
            || provider.switch.len() <= 2
            || !provider
                .switch
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("Invalid local viewer descriptor".into());
        }
        if self.extensions.viewer.is_some()
            || !self.extensions.broker.as_ref().is_some_and(|b| {
                b.provider == owner && b.selector == binding.selector && b.capability == target
            })
        {
            return Err("Unknown or duplicate local viewer assignment".into());
        }
        self.extensions.viewer = Some(library::Viewer {
            route: format!("/{namespace}/{target}"),
            provider,
        });
        Ok(self)
    }
}

impl Broker {
    pub(crate) fn relay_delivery(&self, owner: &Owner, report: delivery::Report) {
        if let Ok(seats) = self.seats.try_lock()
            && let Some(seat) = seats.get(owner).filter(|seat| seat.peer.is_loopback())
            && let Ok(mut slot) = seat.delivery.try_lock()
        {
            *slot = Some(report);
        }
    }
    #[cfg(test)]
    pub(crate) fn owns_seat(&self, cert: &[u8]) -> bool {
        self.seats
            .lock()
            .unwrap()
            .contains_key(&certificate_id(cert))
    }

    pub(crate) fn connected(&self, cert: &[u8]) -> bool {
        self.seats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&certificate_id(cert))
            .is_some_and(|s| s.live.load(Ordering::Acquire))
    }

    pub(crate) fn disconnect(&self, cert: &[u8]) -> bool {
        let seats = self.seats.lock().unwrap_or_else(|e| e.into_inner());
        let Some(s) = seats.get(&certificate_id(cert)) else {
            return false;
        };
        s.disconnect.store(true, Ordering::Release);
        true
    }

    pub(crate) fn update(&self, cert: &[u8], enabled: bool, grants: access::Grants) {
        if let Some(s) = self
            .seats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&certificate_id(cert))
        {
            // Do not restore a retired generation or expand the worker's
            // initial authority. A new launch receives the new profile.
            let _ = s
                .access
                .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                    access::Grants(old).view().then_some(if enabled {
                        grants.0 & s.initial
                    } else {
                        0
                    })
                });
        }
    }

    pub(crate) fn current(&self, cert: &[u8]) -> Option<(protocol::Entry, String)> {
        self.seats
            .lock()
            .ok()?
            .get(&certificate_id(cert))
            .filter(|s| s.ready.load(Ordering::Acquire))
            .map(|s| (s.entry.clone(), s.generation.clone()))
    }

    pub(crate) fn cancel(
        &self,
        pairing: &Pairing,
        peer: IpAddr,
        cert: &[u8],
        fields: &compatibility::Fields<'_>,
    ) -> Result<(), Failure> {
        let client = pairing.request_client(Some(cert), "/cancel", |key| {
            fields.get(key).map(|v| v.as_ref())
        })?;
        let grants = client.profile.policy.grants();
        if !grants.view()
            || !grants.catalog()
            || !grants.allows(access::LAUNCH)
            || client.profile.participation != client::Participation::Ordinary
        {
            return Err(Failure::Forbidden(
                "The device lacks independent launch access",
            ));
        }
        let app = fields
            .get("pairedSessionApp")
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|id| *id != 0)
            .ok_or(Failure::Invalid)?;
        let generation = fields.get("workerGeneration").ok_or(Failure::Invalid)?;
        let (result, rx) = mpsc::channel();
        let call = Call {
            cancel: true,
            message: Zeroizing::new(
                serde_json::to_vec(&Request::Cancel(app)).map_err(|_| Failure::Invalid)?,
            ),
            result,
            delivered: mpsc::channel().1,
        };
        pairing.authorize_launch(cert, || {
            if !client.current(pairing)? {
                return Err(Failure::Forbidden("The pairing policy changed"));
            }
            let seats = self.seats.lock().unwrap_or_else(|e| e.into_inner());
            let seat = seats
                .get(&certificate_id(cert))
                .filter(|seat| {
                    seat.peer == peer
                        && seat.entry.id == app
                        && seat.generation == generation.as_ref()
                        && seat.initial == grants.0
                        && seat.access.load(Ordering::Acquire) == grants.0
                        && seat.ready.load(Ordering::Acquire)
                })
                .ok_or(Failure::StreamTargetUnavailable(MISSING))?;
            seat.requests
                .try_send(Some(call))
                .map_err(|_| Failure::StreamCapacity(BUSY))
        })?;
        rx.recv_timeout(Duration::from_secs(12))
            .map_err(|_| Failure::DesktopWorker("Desktop quit was not confirmed".into()))?
            .map_err(Failure::DesktopWorker)?;
        Ok(())
    }

    // Wait outside the pairing and registry locks. A launch cannot bypass
    // the second policy check or take a profile while its worker is closing.
    fn finish_previous(
        &self,
        pairing: &Pairing,
        cert: &[u8],
        client: &client::Client,
        peer: IpAddr,
        owner: Owner,
        wait: Duration,
    ) -> Result<(), Failure> {
        let previous = pairing.authorize_launch(cert, || {
            if !client.current(pairing)? {
                return Err(Failure::Forbidden("The pairing policy changed"));
            }
            let seats = self.seats.lock().unwrap_or_else(|e| e.into_inner());
            let Some(s) = seats.get(&owner) else {
                return Ok(None);
            };
            if s.peer != peer
                || s.access.load(Ordering::Acquire) != client.profile.policy.grants().0
            {
                return Err(Failure::StreamCapacity(BUSY));
            }
            if !s.retiring.load(Ordering::Acquire) && !s.disconnect.load(Ordering::Acquire) {
                if !s.ready.load(Ordering::Acquire) || s.live.load(Ordering::Acquire) {
                    return Err(Failure::StreamCapacity(BUSY));
                }
                s.requests
                    .try_send(None)
                    .map_err(|_| Failure::StreamCapacity(BUSY))?;
            }
            Ok(Some(s.clone()))
        })?;
        let Some(previous) = previous else {
            return Ok(());
        };
        let end = Instant::now() + wait;
        while self
            .seats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&owner)
            .is_some_and(|s| Arc::ptr_eq(s, &previous))
        {
            if Instant::now() >= end {
                return Err(Failure::StreamCapacity(BUSY));
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    pub(crate) fn launch(
        self: &Arc<Self>,
        pairing: &Arc<Pairing>,
        sessions: &Arc<Sessions>,
        peer: IpAddr,
        cert: &[u8],
        fields: &compatibility::Fields<'_>,
        LaunchMode { resume, hosted }: LaunchMode,
    ) -> Result<LaunchReply, Failure> {
        let activity = pairing
            .activity
            .enter()
            .ok_or(Failure::StreamCapacity(BUSY))?;
        let client = pairing.request_client(
            Some(cert),
            if resume { "/resume" } else { "/launch" },
            |k| fields.get(k).map(|v| v.as_ref()),
        )?;
        let grants = client.profile.policy.grants();
        if !grants.view()
            || !grants.catalog()
            || !grants.allows(access::LAUNCH)
            || client.profile.participation != client::Participation::Ordinary
        {
            return Err(Failure::Forbidden(
                "The device lacks independent launch access",
            ));
        }
        let owner = certificate_id(cert);
        let target = sessions
            .resolve_target(pairing, &client.profile, fields, owner, None, None)?
            .filter(|t| t.id != 0 && t.special.is_none() && t.control.is_none())
            .ok_or(Failure::InvalidLaunch(
                "Expected a desktop or ordinary application",
            ))?;
        let app = target.id;
        let entry = if app == 1 {
            client.profile.desktop()
        } else {
            library::find_app(pairing, app)?
                .filter(|a| {
                    a.monitor_overrides.is_none()
                        && !a.hosted_viewer
                        && (!a.preset || client.profile.catalog.include_presets)
                })
                .ok_or(Failure::StreamTargetUnavailable(MISSING))?
                .entry()
        };
        let mode = fields
            .get("mode")
            .and_then(|s| Mode::parse(s))
            .filter(|m| (640..=7680).contains(&m.width) && (480..=4320).contains(&m.height))
            .ok_or(Failure::InvalidLaunch(
                "Invalid independent desktop dimensions",
            ))?;
        if fields
            .get("rikey")
            .is_none_or(|v| v.len() != 32 || !v.bytes().all(|c| c.is_ascii_hexdigit()))
            || fields
                .get("rikeyid")
                .is_none_or(|s| s.parse::<i32>().is_err())
        {
            return Err(Failure::InvalidLaunch(
                "Missing stream key or key identifier",
            ));
        }
        let local = sessions.calibration_local_ip(peer).map_err(|_| {
            Failure::DesktopWorker("Could not determine the local desktop streaming address".into())
        })?;
        let profile = pairing.device_record(cert)?;
        let preferences = pairing.protocol.desktop_values(self.provider, &profile);
        let provider = pairing
            .host
            .records
            .get(&format!("client-provider/{}", client.id))?;
        let psmap = fields
            .get("psmap")
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or_default();
        let mut hdr = false;
        let data = fields
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        #[cfg(any(windows, target_os = "linux"))]
        let grant = fields
            .get("localvideo")
            .filter(|_| hosted)
            .filter(|v| v.as_ref() == "1")
            .and_then(|_| sessions.local_grant(peer, owner, fields.get("rikey")?, mode));
        #[cfg(not(any(windows, target_os = "linux")))]
        let grant = None;
        let grant = hosted.then_some(HostedVideo { grant });
        let request = if resume {
            match grant {
                Some(grant) => Request::ResumeLocal(data, grant),
                None => Request::Resume(data),
            }
        } else {
            // Only transfer the selected app and media/input settings. The
            // console database, other pairings and protected stores stay local.
            let options = pairing.config.snapshot()?.value;
            hdr = super::effective_hdr_request(
                fields.get("hdrMode").is_some_and(|s| s.as_ref() == "1"),
                options
                    .option("dd_hdr_request_override")
                    .and_then(Value::as_str),
            );
            let mut settings = serde_json::json!({});
            for key in [
                "keyboard",
                "mouse",
                "keyboard_mouse_backend",
                "native_pen_touch",
                "controller",
                "gamepad",
                "audio_channels",
                "encoder",
                "capture",
                "dd_hdr_option",
                "dd_use_sunshine_virtual_display_driver",
                "pyrowave",
                "pyrowave_critical_fec_percentage",
                "adapter_name",
                "hevc_mode",
                "av1_mode",
                "max_bitrate",
            ] {
                if let Some(v) = options.options.get(key) {
                    settings[key] = v.clone();
                }
            }
            #[cfg(target_os = "linux")]
            copy_limiter_settings(&options, &mut settings);
            let apps = if app == 1 {
                Vec::new()
            } else {
                CatalogStore::new(pairing.host.database.clone()).for_moonlight_id(app)?
            };
            let setup = Box::new(Setup {
                cert: cert.to_vec(),
                profile,
                provider,
                access: grants.0,
                settings,
                apps,
                peer,
                width: mode.width,
                height: mode.height,
            });
            match grant {
                Some(grant) => Request::StartLocal(setup, data, grant),
                None => Request::Start(setup, data),
            }
        };
        let message = Zeroizing::new(serde_json::to_vec(&request).map_err(|_| Failure::Invalid)?);
        drop(request);
        if !resume && let Some(wait) = self.replace_idle {
            self.finish_previous(pairing, cert, &client, peer, owner, wait)?;
        }
        let (result, rx) = mpsc::channel();
        let (ack, delivered) = mpsc::channel();
        let call = Call {
            cancel: false,
            message,
            result,
            delivered,
        };
        pairing.authorize_launch(cert, || {
            if !client.current(pairing)? {
                return Err(Failure::Forbidden("The pairing policy changed"));
            }
            let mut seats = self.seats.lock().unwrap_or_else(|e| e.into_inner());
            if resume {
                let seat = seats
                    .get(&owner)
                    .filter(|seat| {
                        seat.preferences == preferences
                            && seat.peer == peer
                            && seat.entry.id == app
                            && seat.entry.uuid == entry.uuid
                            && seat.initial == grants.0
                            && seat.access.load(Ordering::Acquire) == grants.0
                            && seat.ready.load(Ordering::Acquire)
                    })
                    .ok_or(Failure::StreamTargetUnavailable(MISSING))?;
                return seat
                    .requests
                    .try_send(Some(call))
                    .map_err(|_| Failure::StreamCapacity(BUSY));
            }
            if seats.contains_key(&owner) {
                return Err(Failure::StreamCapacity(BUSY));
            }
            let (requests, queue) = mpsc::sync_channel(1);
            let mut generation = [0; 16];
            aws_lc_rs::rand::fill(&mut generation)
                .map_err(|_| Failure::DesktopWorker("Cannot allocate desktop generation".into()))?;
            let seat = Arc::new(Seat {
                _activity: activity,
                generation: data_encoding::HEXLOWER.encode(&generation),
                preferences,
                requests,
                retiring: AtomicBool::new(false),
                entry,
                peer,
                ready: AtomicBool::new(false),
                live: AtomicBool::new(false),
                disconnect: AtomicBool::new(false),
                initial: grants.0,
                access: AtomicU32::new(grants.0),
                delivery: Mutex::default(),
            });
            seats.insert(owner, seat.clone());
            let broker = Arc::clone(self);
            let parent = Arc::downgrade(pairing);
            let stop = sessions.stopping.clone();
            let id = client.uuid();
            let cert = cert.to_owned();
            let logger = sessions.logger.clone();
            let spawn = thread::Builder::new()
                .name("desktop-broker".into())
                .spawn(move || {
                    let authorized = || {
                        !stop.load(Ordering::Acquire)
                            && broker.feature_grant.permits(Callback::Capability)
                            && broker.callbacks.permits(Callback::Desktop)
                            && parent
                                .upgrade()
                                .is_some_and(|p| p.host.trusted(&cert) == Ok(true))
                    };
                    use std::panic::{AssertUnwindSafe, catch_unwind};
                    // Keep the transport outside the callback unwind boundary: a
                    // provider's Drop can also fail. Withdraw resume before logoff.
                    let mut channel = None;
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        let requested = DesktopMode {
                            width: mode.width,
                            height: mode.height,
                            fps: mode.fps,
                            hdr,
                            playstation_mask: psmap,
                        };
                        let opened = if authorized() {
                            (broker.factory)(&id, requested, &seat.preferences)
                                .map_err(|e| diagnostic("Desktop worker startup", &e))
                        } else {
                            Err("Desktop worker authorization was withdrawn before startup".into())
                        };
                        let worker = opened.inspect_err(|reason| {
                            let _ = call.result.send(Err(reason.clone()));
                        })?;
                        manage(channel.insert(worker), &seat, call, queue, authorized)
                    }));
                    seat.retiring.store(true, Ordering::Release);
                    seat.ready.store(false, Ordering::Release);
                    seat.live.store(false, Ordering::Release);
                    let cleanup = catch_unwind(AssertUnwindSafe(|| drop(channel)));
                    broker
                        .seats
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&owner);
                    if let Err(reason) =
                        result.unwrap_or_else(|_| Err("Desktop worker callback panicked".into()))
                    {
                        let _ = logger.log_warning(
                            "Desktop worker unavailable",
                            &reason,
                            "The independent desktop stopped. The console stream is unchanged",
                        );
                    }
                    if cleanup.is_err() {
                        let _ = logger.log_warning(
                            "Desktop worker cleanup incomplete",
                            "The private channel panicked during release",
                            "The host released the reservation. Other streams are unchanged",
                        );
                    }
                });
            if let Err(error) = spawn {
                seats.remove(&owner);
                return Err(Failure::DesktopWorker(diagnostic(
                    "Starting desktop broker thread",
                    &error,
                )));
            }
            Ok(())
        })?;
        let port = rx
            .recv_timeout(if resume {
                Duration::from_secs(12)
            } else {
                START
            })
            .map_err(|e| {
                Failure::DesktopWorker(
                    match e {
                        mpsc::RecvTimeoutError::Timeout if resume => {
                            "Desktop resume timed out after 12 seconds"
                        }
                        mpsc::RecvTimeoutError::Timeout => {
                            "Desktop startup timed out after 80 seconds"
                        }
                        mpsc::RecvTimeoutError::Disconnected => {
                            "Desktop broker closed before returning a reservation"
                        }
                    }
                    .into(),
                )
            })?
            .map_err(Failure::DesktopWorker)?;
        if port == 0 {
            return Err(Failure::StreamCapacity(BUSY));
        }
        pairing.authorize_launch(cert, || {
            if !client.current(pairing)? {
                return Err(Failure::Forbidden("The pairing policy changed"));
            }
            let url = SocketAddr::new(local, port);
            let field = if resume { "resume" } else { "gamesession" };
            Ok(LaunchReply {
                xml: format!("<{field}>1</{field}><sessionUrl0>rtspenc://{url}</sessionUrl0>"),
                rollback: None,
                worker: Some(ack),
            })
        })
    }
}

// Provider text and JSON errors may contain private request data. Only
// intentionally public diagnostics, error kinds and numeric codes cross HTTPS.
fn diagnostic(stage: &str, error: &io::Error) -> String {
    if let Some(detail) = error
        .get_ref()
        .and_then(|e| e.downcast_ref::<WorkerDiagnostic>())
    {
        format!("{stage}: {detail}")
    } else if let Some(code) = error.raw_os_error() {
        format!("{stage}: {} (OS code {code})", error.kind())
    } else {
        format!("{stage}: {}", error.kind())
    }
}

fn exchange(
    channel: &mut WorkerChannel,
    data: &[u8],
    timeout: Duration,
    stage: &str,
) -> Result<Reply, String> {
    let mut reply = Zeroizing::new(Vec::new());
    channel(data, timeout, &mut reply).map_err(|e| diagnostic(stage, &e))?;
    serde_json::from_slice(&reply).map_err(|_| format!("{stage}: invalid desktop worker response"))
}

fn manage(
    channel: &mut WorkerChannel,
    seat: &Seat,
    first: Call,
    queue: mpsc::Receiver<Option<Call>>,
    authorized: impl Fn() -> bool,
) -> Result<(), String> {
    let mut next = Some(first);
    let mut idle = None;
    let mut cold = true;
    let short = Duration::from_secs(8);
    loop {
        let access = if authorized() {
            seat.access.load(Ordering::Acquire)
        } else {
            0
        };
        let disconnect = seat.disconnect.swap(false, Ordering::AcqRel);
        if !access::Grants(access).view() || disconnect {
            if let Some(call) = next.take() {
                let reason = if disconnect {
                    "Desktop disconnected before reservation"
                } else {
                    "Desktop access was withdrawn before reservation"
                };
                let _ = call.result.send(Err(reason.into()));
            }
            if !cold {
                exchange(
                    channel,
                    &serde_json::to_vec(&Request::Poll {
                        access,
                        disconnect,
                        delivery: None,
                    })
                    .map_err(|_| "Could not encode desktop disconnect")?,
                    short,
                    "Desktop disconnect",
                )?;
            }
            break;
        }
        if let Some(call) = next.take() {
            if call.cancel {
                if cold || access != seat.initial || !seat.ready.load(Ordering::Acquire) {
                    let _ = call.result.send(Err(MISSING.into()));
                    continue;
                }
                let response = exchange(channel, &call.message, short, "Desktop quit");
                let result = match response {
                    Ok(Reply::Cancelled) => {
                        seat.retiring.store(true, Ordering::Release);
                        seat.ready.store(false, Ordering::Release);
                        Ok(0)
                    }
                    Ok(_) => Err("Desktop worker declined the selected quit request".into()),
                    Err(reason) => {
                        let _ = call.result.send(Err(reason.clone()));
                        return Err(reason);
                    }
                };
                let _ = call.result.send(result);
            } else {
                let reply = exchange(
                    channel,
                    &call.message,
                    if cold { Duration::from_secs(35) } else { short },
                    if cold {
                        "Desktop launch"
                    } else {
                        "Desktop resume"
                    },
                )
                .inspect_err(|reason| {
                    let _ = call.result.send(Err(reason.clone()));
                })?;
                match reply {
                    Reply::Reserved(port) if port != 0 => {
                        let sent = call.result.send(Ok(port)).is_ok()
                            && call.delivered.recv_timeout(short) == Ok(true);
                        let response = exchange(
                            channel,
                            &serde_json::to_vec(&Request::Delivered(sent))
                                .map_err(|_| "Could not encode desktop delivery")?,
                            short,
                            "Desktop delivery acknowledgement",
                        )?;
                        if !matches!(response, Reply::Acknowledged) {
                            return Err("Desktop worker did not acknowledge delivery".into());
                        }
                        if !sent && cold {
                            return Ok(());
                        }
                    }
                    Reply::Busy => {
                        let _ = call.result.send(Ok(0));
                        if cold {
                            return Ok(());
                        }
                    }
                    // A declined resume is not a transport failure. Keep polling
                    // the retained desktop just as for a capacity refusal.
                    Reply::Failed(stage) if !cold => {
                        let _ = call.result.send(Err(stage.reason().into()));
                    }
                    other => {
                        let reason = match other {
                            Reply::Reserved(_) => "Desktop worker returned an invalid RTSP port",
                            Reply::Failed(stage) => stage.reason(),
                            _ => "Unexpected desktop reservation response",
                        }
                        .to_owned();
                        let _ = call.result.send(Err(reason.clone()));
                        return Err(reason);
                    }
                }
            }
            cold = false;
        }
        let state = exchange(
            channel,
            &serde_json::to_vec(&Request::Poll {
                access,
                disconnect: false,
                delivery: seat
                    .delivery
                    .try_lock()
                    .ok()
                    .and_then(|mut slot| slot.take()),
            })
            .map_err(|_| "Could not encode desktop poll")?,
            short,
            "Desktop status poll",
        )?;
        seat.live
            .store(matches!(state, Reply::Live), Ordering::Release);
        seat.ready.store(
            matches!(state, Reply::Live | Reply::Retained),
            Ordering::Release,
        );
        match state {
            Reply::Live | Reply::Pending => idle = None,
            Reply::Retained => {
                if idle.get_or_insert_with(Instant::now).elapsed() >= RESUME {
                    break;
                }
            }
            Reply::Empty => break,
            _ => return Err("Unexpected desktop status response".into()),
        }
        match queue.recv_timeout(Duration::from_millis(400)) {
            // Poll is serialized with reservations. A racing resume may have
            // moved the worker to Pending or Live since our admission check.
            Ok(None) if idle.is_some() => break,
            Ok(Some(call)) => next = Some(call),
            _ => (),
        }
    }
    Ok(())
}

fn read(input: &mut impl Read) -> Result<Request, Error> {
    let mut len = [0; 4];
    input.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if !(1..=1024 * 1024).contains(&len) {
        return Err("Invalid desktop request length".into());
    }
    let mut buf = Zeroizing::new(vec![0; len]);
    input.read_exact(&mut buf)?;
    Ok(serde_json::from_slice(&buf)?)
}

fn write(output: &mut impl Write, reply: Reply) -> Result<(), Error> {
    let buf = serde_json::to_vec(&reply)?;
    output.write_all(&(buf.len() as u32).to_le_bytes())?;
    output.write_all(&buf)?;
    output.flush()?;
    Ok(())
}

// Count display preparation against the same budget. Bound even a stalled
// COM query; the probe holds no audio stream and cannot change routing.
#[cfg(any(test, all(windows, target_arch = "x86_64")))]
fn await_worker_audio(start: Instant, budget: Duration, ready: fn() -> bool) -> bool {
    let deadline = start + budget.min(Duration::from_secs(23));
    if Instant::now() >= deadline {
        return false;
    }
    let (send, receive) = mpsc::channel();
    if thread::Builder::new()
        .name("worker-audio-ready".into())
        .spawn(move || {
            while Instant::now() < deadline {
                if ready() {
                    let _ = send.send(());
                    return;
                }
                thread::sleep(Duration::from_millis(200));
            }
        })
        .is_err()
    {
        return false;
    }
    receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .is_ok()
}

#[test]
fn worker_audio_retries_late_devices_but_never_extends_spent_budget() {
    static CALLS: AtomicU32 = AtomicU32::new(0);
    assert!(await_worker_audio(
        Instant::now(),
        Duration::from_secs(2),
        || { CALLS.fetch_add(1, Ordering::Relaxed) > 0 }
    ));
    assert!(!await_worker_audio(Instant::now(), Duration::ZERO, || true));
    assert!(!await_worker_audio(
        Instant::now(),
        Duration::from_millis(20),
        || false
    ));
}

/// Only called after the distribution verifies the worker token, interactive
/// session, private pipe server and the exclusive selector's local capability.
pub fn run_desktop_worker(
    pipe: impl Read + Write,
    host: NetworkHost,
    configure: impl FnOnce(Pairing) -> Result<Pairing, Error>,
) -> Result<(), Error> {
    run_desktop_worker_with_ports(pipe, host, |_| None, configure)
}

/// The installed provider may reserve a standard port group for an
/// authenticated peer. Neither the client nor an app supplies port numbers.
pub fn run_desktop_worker_with_ports(
    mut pipe: impl Read + Write,
    host: NetworkHost,
    port_base: impl FnOnce(IpAddr) -> Option<u16>,
    configure: impl FnOnce(Pairing) -> Result<Pairing, Error>,
) -> Result<(), Error> {
    let (setup, initial) = match read(&mut pipe)? {
        Request::Start(setup, fields) => (setup, Request::Resume(fields)),
        Request::StartLocal(setup, fields, grant) => (setup, Request::ResumeLocal(fields, grant)),
        _ => return Err("Expected desktop initialization".into()),
    };
    #[cfg(all(windows, target_arch = "x86_64"))]
    let started = Instant::now();
    let cert = &setup.cert;
    let mut stage = WorkerStage::Configure;
    let initialized = (|| -> Result<_, Error> {
        let mut pairing = configure(Pairing::temporary()?)?;
        pairing.extensions.managed_desktop = true;

        stage = WorkerStage::Pairing;
        pairing.host.trust_with_defaults(
            cert,
            None,
            serde_json::from_value(setup.profile.clone())?,
        )?;
        if let Some(provider) = setup.provider.as_ref() {
            let key = data_encoding::HEXLOWER.encode(&crate::identity::hash(&[cert]));
            pairing
                .host
                .records
                .put(&format!("client-provider/{key}"), provider)?;
        }
        stage = WorkerStage::Policy;
        if pairing.protocol.grants(&pairing.device_record(cert)?).0 & !setup.access != 0 {
            return Err("Worker policy exceeds parent grants".into());
        }
        stage = WorkerStage::Settings;
        pairing.config.save(&setup.settings, false, None)?;
        stage = WorkerStage::Catalog;
        CatalogStore::new(pairing.host.database.clone())
            .update(None, |_| Ok(setup.apps.clone()))?;
        #[cfg(windows)]
        let pairing = {
            // The audio transport owns endpoint discovery and retries. Windows
            // can publish Remote Audio well after the first video frame. Every
            // open and reopen must still require the worker session's endpoint.
            let mut pairing = pairing.with_windows_session_audio();
            stage = WorkerStage::Output;
            let (_, output) = crate::capture::prepare_remote_output(setup.width, setup.height)?;
            pairing.extensions.remote_output = Some(output);
            pairing
        };
        let pairing = Arc::new(pairing);
        stage = WorkerStage::Route;
        let ip = local_ip("0.0.0.0".parse()?, setup.peer)?;
        let (base, control) = match port_base(setup.peer) {
            None => (0, 0),
            Some(base @ 1024..=65514) => (base, base + 21),
            Some(_) => return Err("Invalid desktop stream port base".into()),
        };
        let bind = SocketAddr::new(ip, base);
        let rtsp = SocketAddr::new(ip, control);
        let mut grants = streaming_host_services::PluginNetworkGrants::default();
        grants.allow_rtsp(rtsp, [setup.peer]);
        let network = host.plugin_network(crate::log_owner::core(), grants);
        stage = WorkerStage::Listener;
        let sessions = Sessions::start(
            (bind, 0),
            rtsp,
            host,
            &network,
            &pairing,
            Arc::new(AtomicBool::new(false)),
            None,
        )?;
        // A new desktop has no earlier discovery interval: reserve() snapshots
        // the verified offer immediately after this startup handoff.
        #[cfg(not(target_os = "macos"))]
        sessions.capabilities.warm_desktop(&sessions.logger);
        #[cfg(windows)]
        sessions
            .standard_capabilities
            .warm_desktop(&pairing, &sessions);
        Ok((pairing, sessions))
    })();
    let (pairing, sessions) = initialized.inspect_err(|_| {
        // Preserve the local source even if the parent has already gone away.
        let _ = write(&mut pipe, Reply::Failed(stage));
    })?;
    // Run once, outside the request loop. Capture still validates ownership
    // on every open, including after a timeout, disconnect or resume.
    #[cfg(all(windows, target_arch = "x86_64"))]
    if let Some(budget) = pairing.extensions.worker_audio_budget
        && !await_worker_audio(started, budget, crate::drivers::remote_audio_ready)
    {
        let _ = streaming_host_sdk::logging::Logger::stderr("desktop-worker").log_warning(
            "Remote Audio not ready before application launch",
            "Windows has not confirmed a render endpoint assigned to this desktop",
            "Launch continues; capture will retry. Applications that choose audio once may need restarting",
        );
    }
    let mut next = Some(initial);
    let mut resume = false;
    let mut pending: Option<LaunchReply> = None;
    let mut effective = setup.access;
    loop {
        let request = match next.take() {
            Some(r) => r,
            None => match read(&mut pipe) {
                Ok(r) => r,
                Err(_) => break,
            },
        };
        let (request, _grant) = match request {
            Request::ResumeLocal(fields, grant) => (Request::Resume(fields), Some(grant)),
            other => (other, None),
        };
        let reply = match request {
            Request::Resume(fields) if pending.is_none() && effective == setup.access => {
                let fields = fields
                    .iter()
                    .map(|(k, v)| (k.as_str().into(), v.as_str().into()))
                    .collect();
                if !pairing.extensions.exclusive(&fields).is_ok_and(|v| v) {
                    write(&mut pipe, Reply::Failed(WorkerStage::Selector))?;
                    break;
                }
                let result = sessions.reserve(
                    &pairing,
                    setup.peer,
                    cert,
                    &fields,
                    resume,
                    &client::hooks::RequestContext::new(),
                );
                resume = true;
                match result {
                    Ok(reply) => {
                        #[cfg(any(windows, target_os = "linux"))]
                        {
                            *pairing
                                .extensions
                                .local_video
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = _grant;
                        }
                        pending = Some(reply);

                        Reply::Reserved(sessions.rtsp_port)
                    }
                    Err(Failure::StreamCapacity(_)) => Reply::Busy,
                    Err(error) => Reply::Failed(match error {
                        Failure::Forbidden(_) | Failure::Deny(..) | Failure::PairingDisabled => {
                            WorkerStage::Authorization
                        }
                        Failure::InvalidLaunch(_) | Failure::Invalid => WorkerStage::Launch,
                        Failure::StreamTargetUnavailable(_) | Failure::Terminated(_) => {
                            WorkerStage::Target
                        }
                        Failure::StreamPrerequisite { .. } => WorkerStage::Prerequisite,
                        _ => WorkerStage::Reservation,
                    }),
                }
            }
            Request::Cancel(app) => {
                let fields = [("pairedSessionApp".into(), app.to_string().into())].into();
                if pending.is_none()
                    && effective == setup.access
                    && pairing
                        .request_client(Some(cert), "/cancel", |_| None)
                        .map_err(Failure::from)
                        .and_then(|client| {
                            sessions.request_cancel(
                                &pairing,
                                cert,
                                &client,
                                &fields,
                                &client::hooks::RequestContext::new(),
                            )
                        })
                        .is_ok()
                {
                    Reply::Cancelled
                } else {
                    Reply::Failed(WorkerStage::Target)
                }
            }
            Request::Delivered(sent) if pending.is_some() => {
                let reply = pending.take().unwrap();
                if sent {
                    reply.sent();
                }
                Reply::Acknowledged
            }
            Request::Poll {
                access,
                disconnect,
                delivery,
            } if pending.is_none() => {
                let grants = access::Grants(access & setup.access);
                if effective != grants.0 {
                    sessions.update_access(cert, grants.view(), grants);
                    effective = grants.0;
                }
                if disconnect {
                    sessions.disconnect(cert);
                }
                sessions.reap_paused_application();
                let slot = sessions.lock();
                if let Some(report) = delivery
                    && let Some(session) = slot.as_ref().and_then(|s| s.extension.as_ref())
                {
                    session.push_delivery(report);
                }
                if slot.as_ref().is_some_and(|s| s.active) {
                    Reply::Live
                }
                // PLAY owns the sockets during preparation. A missing socket
                // is not evidence that the launch has ended.
                else if slot.as_ref().is_some_and(|s| Instant::now() < s.expires) {
                    Reply::Pending
                } else if sessions.paused().is_some() {
                    Reply::Retained
                } else {
                    Reply::Empty
                }
            }
            _ => break,
        };
        write(&mut pipe, reply)?;
    }
    sessions.shutdown();
    Ok(())
}

#[cfg(target_os = "linux")]
fn copy_limiter_settings(options: &crate::config::Settings, settings: &mut Value) {
    for (key, value) in &options.options {
        if frame_limiter::is_application_option(key)
            || matches!(
                key.as_str(),
                "mangohud_preset" | "mangohud_limiter_method" | "mangohud_always_show_graph"
            )
        {
            settings[key] = value.clone();
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn private_limiter_keeps_explicit_settings_and_excludes_unrelated_fields() {
    let mut options = crate::config::Settings::default();
    let expected = serde_json::json!({
        "frame_limiter_enable": false, "frame_limiter_auto_virtual_framegen": "disabled",
        "frame_limiter_provider": "mangohud", "frame_limiter_fps_limit": 116,
        "frame_limiter_disable_vsync": true, "mangohud_preset": "2",
        "mangohud_limiter_method": "early", "mangohud_always_show_graph": true
    });
    options
        .options
        .extend(expected.as_object().unwrap().clone());
    options
        .options
        .insert("global_prep_cmd".into(), serde_json::json!([]));
    let mut settings = serde_json::json!({});
    copy_limiter_settings(&options, &mut settings);
    assert_eq!(settings, expected);
}
