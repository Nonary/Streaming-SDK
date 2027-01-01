use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use aws_lc_rs::{
    cipher::{AES_128, DecryptingKey, DecryptionContext, EncryptingKey, UnboundCipherKey},
    rand,
};
use data_encoding::{HEXLOWER, HEXLOWER_PERMISSIVE};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use streaming_host_network_reporting::ReasonCode;
use streaming_host_sdk::logging::Logger;
use subtle::ConstantTimeEq;
use x509_cert::{Certificate, der::Decode};
use zeroize::Zeroizing;

use crate::{
    Error,
    identity::{Identity, hash, pin_key},
};

const MAX_ATTEMPTS: usize = 32;

#[derive(Clone, Copy, Debug)]
pub struct ApprovalRequest {
    pub ticket: u64,
    pub peer: IpAddr,
}

/// A read-only operator view across the registered streaming services. A
/// retained application has a name even when its last transport has gone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionStatus {
    pub active_sessions: usize,
    pub application: Option<String>,
}

impl SessionStatus {
    pub fn paused(&self) -> bool {
        self.active_sessions == 0 && self.application.is_some()
    }
}

/// Optional narrowing of the normal paired-device policy on the login screen.
#[cfg(moonlight_host)]
#[derive(Clone, Copy)]
pub(crate) enum GreeterClient {
    Paired,
    One([u8; 32]),
}

#[cfg(moonlight_host)]
impl GreeterClient {
    pub(crate) fn permits(self, certificate: &[u8]) -> bool {
        match self {
            Self::Paired => true,
            Self::One(pin) => crate::moonlight::certificate_id(certificate) == pin,
        }
    }
}

/// Shared by both listeners and the host's local operator interface.
pub struct Pairing {
    pub(crate) activity: crate::activity::Activity,
    pub(crate) discovery_only: bool,
    #[cfg(moonlight_host)]
    pub(crate) handoff: Option<Arc<crate::handoff::ConsoleHandoff>>,
    #[cfg(moonlight_host)]
    pub(crate) greeter_client: Option<GreeterClient>,
    #[cfg(any(target_os = "linux", windows))]
    root_trust: streaming_host_module_state::permissions::RootTrust,
    pub(crate) host: Identity,
    pub(crate) protocol: crate::client::Adapter,
    pub(crate) library_source: Box<dyn streaming_host_sdk::library::LibraryProvider>,
    pub(crate) steam_artwork_broker: Option<crate::steam_artwork_broker::SteamArtworkBroker>,
    pub(crate) config: crate::config::CoreConfig,
    pub(crate) plugin_settings: streaming_host_module_state::Manager,
    encoder: crate::encoder::EncoderModule,
    #[cfg(target_os = "linux")]
    virtual_screen: crate::capture::VirtualScreenModule,
    #[cfg(any(target_os = "macos", all(windows, target_arch = "x86_64")))]
    desktop_capture: crate::capture::DesktopCapture,
    #[cfg(target_os = "linux")]
    pub(crate) display: crate::display::DisplayModule,
    #[cfg(moonlight_host)]
    pub(crate) extensions: crate::moonlight::extensions::Extensions,
    #[cfg(any(all(windows, target_arch = "x86_64"), all(test, target_os = "linux")))]
    pub(crate) windows_owners:
        std::collections::BTreeMap<crate::windows_providers::Resource, &'static str>,
    #[cfg(moonlight_host)]
    streams: Mutex<Vec<std::sync::Weak<crate::moonlight::Sessions>>>,
    attempts: Mutex<HashMap<Client, Attempt>>,
    pub(crate) console_preferences:
        std::collections::BTreeMap<&'static str, &'static [&'static str]>,
    pub(crate) security_notice: AtomicBool,
    next_ticket: AtomicU64,
    notify: Box<dyn Fn(ApprovalRequest) + Send + Sync>,
    logger: Logger,
}

#[derive(Clone, Hash, Eq, PartialEq)]
pub(crate) struct Client {
    pub ip: IpAddr,
    pub id: String,
}

struct Attempt {
    server_stopping: Arc<AtomicBool>,
    ticket: u64,
    salt: [u8; 16],
    qr_expires: Instant,
    expires: Instant,
    name: Option<String>,
    invitation: bool,
    cert: CertificateDer<'static>,
    signature: Vec<u8>,
    stage: Stage,
}

impl Attempt {
    // Claim the sole sender before changing the name. A late approval must
    // never rename or invalidate the winner while its HTTP worker wakes up.
    fn approve(&mut self, secret: &[u8], name: Option<&str>, qr: bool) -> bool {
        let Stage::Waiting(sender) = &mut self.stage else {
            return false;
        };
        let Some(sender) = sender.take() else {
            return false;
        };
        self.name = name.map(str::to_owned);
        sender
            .send(Approval {
                key: pin_key(&self.salt, secret),
                qr,
            })
            .is_ok()
    }
}

type Key = Zeroizing<[u8; 16]>;
struct Approval {
    key: Key,
    qr: bool,
}

enum Stage {
    Waiting(Option<mpsc::Sender<Approval>>),
    Approved(Key),
    Challenged {
        key: Key,
        challenge: [u8; 16],
        secret: [u8; 16],
    },
    Verify {
        expected: [u8; 32],
        challenge: [u8; 16],
    },
    Proven,
}

pub(crate) enum Failure {
    Invalid,
    Conflict,
    PairingDisabled,
    Deny(ReasonCode, &'static str),
    #[cfg(moonlight_host)]
    StreamCapacity(&'static str),
    #[cfg(moonlight_host)]
    StreamTargetUnavailable(&'static str),
    #[cfg(moonlight_host)]
    DesktopWorker(String),
    #[cfg(moonlight_host)]
    InvalidLaunch(&'static str),
    #[cfg(moonlight_host)]
    Forbidden(&'static str),
    #[cfg(moonlight_host)]
    Terminated(&'static str),
    #[cfg(moonlight_host)]
    StreamPrerequisite {
        route: &'static str,
        cause: &'static str,
        source: Error,
    },
    Internal(Error),
}

impl From<streaming_host_sdk::state::StateError> for Failure {
    fn from(e: streaming_host_sdk::state::StateError) -> Self {
        Self::Internal(e.into())
    }
}
impl From<aws_lc_rs::error::Unspecified> for Failure {
    fn from(e: aws_lc_rs::error::Unspecified) -> Self {
        Self::Internal(e.into())
    }
}

fn invalid_proof() -> Failure {
    Failure::Deny(
        ReasonCode::AuthInvalid,
        "Moonlight pairing proof did not verify",
    )
}

pub(crate) fn bytes(hex: &str) -> Result<Vec<u8>, Failure> {
    HEXLOWER_PERMISSIVE
        .decode(hex.as_bytes())
        .map_err(|_| Failure::Invalid)
}

fn fixed<const N: usize>(hex: &str) -> Result<[u8; N], Failure> {
    bytes(hex)?.try_into().map_err(|_| Failure::Invalid)
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    all(windows, target_arch = "x86_64")
))]
impl Pairing {
    /// Opt in to exact locally approved native deployments before installing
    /// worker graphs. Only pass pins from the trusted host's startup options.
    #[cfg(any(target_os = "linux", windows))]
    pub fn with_root_trust(
        mut self,
        trust: streaming_host_module_state::permissions::RootTrust,
    ) -> Self {
        self.root_trust = trust;
        self
    }

    #[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
    pub(crate) fn load_worker_graph(
        &self,
        path: &Path,
        host: streaming_host_services::NetworkHost,
    ) -> Result<streaming_host_module_state::interfaces::SessionInterfaces, Error> {
        streaming_host_module_state::session_config::load_with_trust(
            path,
            self.plugin_settings.clone(),
            host,
            &self.root_trust,
        )
    }

    pub(crate) fn register_capture_plugins(
        manager: &crate::PluginManager,
        configure: impl FnOnce(
            &mut crate::capture::CapturePluginsBuilder,
        ) -> Result<(), streaming_host_sdk::settings::Error>,
    ) -> Result<crate::capture::Acquisition, Error> {
        let mut builder = manager.operation_for("capture.acquire", "Capture provider");
        configure(&mut builder)?;
        Ok(builder.register()?)
    }

    /// Register trusted capture replacements and decorators before sharing Pairing.
    /// Each worker selects a provider on open, keeping the host's pinned output,
    /// negotiated frame contract and downstream hooks. A replacement can supply
    /// compatible frames without opening the built-in provider.
    pub fn with_capture_plugins(
        mut self,
        configure: impl FnOnce(
            &mut crate::capture::CapturePluginsBuilder,
        ) -> Result<(), streaming_host_sdk::settings::Error>,
    ) -> Result<Self, Error> {
        #[cfg(target_os = "linux")]
        {
            let operation = Self::register_capture_plugins(self.plugin_manager(), configure)?;
            self.virtual_screen.set_acquisition(operation);
        }
        #[cfg(any(target_os = "macos", all(windows, target_arch = "x86_64")))]
        {
            self.desktop_capture =
                crate::capture::DesktopCapture::register(self.plugin_manager(), configure)?;
        }
        Ok(self)
    }

    #[cfg(any(target_os = "macos", all(windows, target_arch = "x86_64")))]
    /// Open capture workers with the same plugin selection as this host.
    pub fn desktop_capture(&self) -> &crate::capture::DesktopCapture {
        &self.desktop_capture
    }
}

impl Pairing {
    /// Stable public ID used to distinguish this host in a client library.
    pub fn host_id(&self) -> &str {
        &self.host.id
    }

    /// SHA-256 of the DER leaf certificate served by this host. A local
    /// operator can provide this pin to a client before its first connection.
    pub fn certificate_sha256(&self) -> [u8; 32] {
        hash(&[self.host.cert.as_ref()])
    }

    /// Open paired devices and the platform-protected host identity.
    /// The callback should deliver the ticket promptly to a trusted operator interface.
    pub fn open(
        database: &Path,
        notify: impl Fn(ApprovalRequest) + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        let protected = streaming_host_module_state::protected::core_store()?;
        Self::open_with_protected(database, protected.as_ref(), notify)
    }

    /// Entry point for trusted embedders that provision their own protected backend.
    pub fn open_with_protected(
        database: &Path,
        protected: &dyn streaming_host_sdk::state::ProtectedStateStore,
        notify: impl Fn(ApprovalRequest) + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        let db = streaming_host_module_state::Database::open(database)?;
        let host = Identity::open(&db, protected)?;
        Self::from_identity(db, host, notify)
    }

    fn from_identity(
        db: streaming_host_module_state::Database,
        host: Identity,
        notify: impl Fn(ApprovalRequest) + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        let plugin_settings = streaming_host_module_state::Manager::new(db);
        Ok(Self {
            discovery_only: false,
            #[cfg(moonlight_host)]
            handoff: None,
            #[cfg(moonlight_host)]
            greeter_client: None,
            #[cfg(any(target_os = "linux", windows))]
            root_trust: Default::default(),
            #[cfg(target_os = "linux")]
            virtual_screen: crate::capture::VirtualScreenModule::register(&plugin_settings)?,
            #[cfg(any(target_os = "macos", all(windows, target_arch = "x86_64")))]
            desktop_capture: Default::default(),
            #[cfg(target_os = "linux")]
            display: crate::display::DisplayModule::register(&plugin_settings)?,
            encoder: crate::encoder::EncoderModule::from_records(host.records.clone())?,
            protocol: crate::client::Adapter::from_records(host.records.as_ref())?,
            plugin_settings,
            config: crate::config::CoreConfig::new(host.records.clone())?,
            library_source: Box::new(streaming_host_steam_library::SteamProvider::default()),
            steam_artwork_broker: None,
            host,
            activity: Default::default(),
            attempts: Mutex::default(),
            #[cfg(moonlight_host)]
            extensions: Default::default(),
            #[cfg(any(all(windows, target_arch = "x86_64"), all(test, target_os = "linux")))]
            windows_owners: Default::default(),
            #[cfg(moonlight_host)]
            streams: Mutex::default(),
            console_preferences: Default::default(),
            security_notice: AtomicBool::new(false),
            next_ticket: AtomicU64::new(1),
            notify: Box::new(notify),
            logger: streaming_host_module_state::diagnostic_logger(crate::log_owner::core()),
        })
    }

    #[cfg(any(windows, target_os = "linux", test))]
    pub(crate) fn temporary() -> Result<Self, Error> {
        let db = streaming_host_module_state::Database::in_memory()?;
        let host = Identity::temporary(&db)?;
        Self::from_identity(db, host, |_| {})
    }

    /// Select the trusted native source for this host's Steam catalog. It
    /// supplies Steam app IDs for the existing launch and artwork routes.
    pub fn with_steam_library_source(
        mut self,
        source: Box<dyn streaming_host_sdk::library::LibraryProvider>,
    ) -> Self {
        self.library_source = source;
        self
    }

    /// Grant the built-in Steam artwork fallback access to the fixed Steam CDN
    /// through this host's network authority. Local artwork works without it.
    pub fn with_steam_artwork_network(
        mut self,
        host: streaming_host_services::NetworkHost,
    ) -> Self {
        self.steam_artwork_broker =
            Some(crate::steam_artwork_broker::SteamArtworkBroker::new(host));
        self
    }

    /// Apply the committed diagnostic threshold to the shared host log.
    pub fn apply_log_settings(&self, logs: &crate::logging::LogStore) -> Result<(), Error> {
        let snapshot = self.config.snapshot()?;
        logs.set_minimum_level(snapshot.revision, snapshot.value.minimum_log_level())?;
        Ok(())
    }

    /// The embedding host selects reviewed, routine keys with the linked
    /// provider. A downloaded manifest cannot declare its own exceptions.
    pub fn with_console_preferences(
        mut self,
        id: &'static str,
        keys: &'static [&'static str],
    ) -> Self {
        self.console_preferences.insert(id, keys);
        self
    }

    /// The SDK manager shared by the console, linked providers and worker loader.
    pub fn plugin_manager(&self) -> &streaming_host_module_state::Manager {
        &self.plugin_settings
    }

    /// Compatibility accessor for existing embedders.
    pub fn plugin_settings(&self) -> &streaming_host_module_state::PluginSettings {
        self.plugin_manager()
    }

    /// Import settings moved out of the host catalog only for a newly
    /// registered schema. Never overwrite edits made in the plugin editor.
    pub fn register_plugin_settings(
        &self,
        id: &str,
        schema: streaming_host_sdk::settings::Schema,
    ) -> Result<streaming_host_sdk::settings::Reader, crate::Error> {
        self.register_plugin_settings_with_peer_edits(
            id,
            schema,
            streaming_host_sdk::settings::PeerEdits::default(),
        )
    }

    /// Select the plugin's sharing policy while retaining the same one-time
    /// migration and the independent operator editor.
    pub fn register_plugin_settings_with_peer_edits(
        &self,
        id: &str,
        schema: streaming_host_sdk::settings::Schema,
        peer_edits: streaming_host_sdk::settings::PeerEdits,
    ) -> Result<streaming_host_sdk::settings::Reader, crate::Error> {
        let current = self.config.snapshot()?;
        let edits: streaming_host_sdk::settings::Values = schema
            .fields
            .iter()
            .filter_map(|field| {
                let value = current.value.options.get(&field.key)?;
                (crate::config::default_setting(&field.key).is_none()
                    && field.kind.accepts_value(value))
                .then(|| (field.key.clone(), value.clone()))
            })
            .collect();
        let reader = self
            .plugin_settings
            .register_builtin_with_peer_edits(id, schema, peer_edits)?;
        if !edits.is_empty() && reader.snapshot()?.revision == 1 {
            match self.plugin_settings.save(id, 1, edits) {
                Ok(_) | Err(streaming_host_sdk::settings::Error::Conflict) => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(reader)
    }

    /// Verify and pin a signed User encoder from a trusted deployment file.
    /// This queues a playback-specific review without launching a worker.
    /// Approval takes effect on the next PLAY. Invalid registrations and
    /// unavailable workers leave the built-in fallback routes in place.
    #[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
    pub fn with_signed_encoder(
        mut self,
        path: &Path,
        host: &streaming_host_services::NetworkHost,
    ) -> Self {
        self.encoder
            .configure_playback(self.plugin_settings.clone(), host, path);
        self
    }

    /// Keep discovery alive while the supervisor waits for a desktop.
    pub fn for_discovery(mut self) -> Self {
        self.discovery_only = true;
        self
    }

    /// Narrow a display-manager-owned host to one already paired certificate.
    /// The normal device grants and revocation checks remain mandatory.
    #[cfg(moonlight_host)]
    pub fn for_greeter(mut self, client: [u8; 32]) -> Self {
        self.greeter_client = Some(GreeterClient::One(client));
        self
    }

    /// Apply sign-in restrictions to every normally authorized paired device.
    #[cfg(moonlight_host)]
    pub fn for_paired_greeter(mut self) -> Self {
        self.greeter_client = Some(GreeterClient::Paired);
        self
    }

    #[cfg(moonlight_host)]
    pub fn with_console_handoff(mut self, handoff: Arc<crate::handoff::ConsoleHandoff>) -> Self {
        self.handoff = Some(handoff);
        self
    }

    // Only supervised Plasma Login has a verified user desktop generation
    // and an application provider that can launch into that generation.
    #[cfg(moonlight_host)]
    pub(crate) fn deferred_library(&self) -> bool {
        cfg!(target_os = "linux") && self.greeter_client.is_some() && self.handoff.is_some()
    }

    /// Open encoders with a fresh snapshot of the settings edited in the console.
    pub fn encoder(&self) -> &crate::encoder::EncoderModule {
        &self.encoder
    }

    /// Explicit operator selection for streaming an existing desktop. No
    /// managed connector is claimed and private monitors are unavailable.
    #[cfg(target_os = "linux")]
    pub fn with_desktop_source(mut self, value: &str) -> Result<Self, Error> {
        self.virtual_screen.desktop =
            Some(streaming_host_display_engine::capture::desktop::Source::parse(value)?);
        self.display.desktop = true;
        Ok(self)
    }

    /// Create session-scoped capture layers using the settings edited in the console.
    #[cfg(target_os = "linux")]
    pub fn virtual_screen(&self) -> &crate::capture::VirtualScreenModule {
        &self.virtual_screen
    }

    fn live(&self) -> MutexGuard<'_, HashMap<Client, Attempt>> {
        let mut attempts = self.attempts.lock().unwrap();
        let now = Instant::now();
        attempts.retain(|_, attempt| {
            if attempt.expires > now {
                return true;
            }
            let _ = self.logger.log_warning(
                &format!("Pairing request {} expired", attempt.ticket),
                "The pairing exchange did not finish before its deadline",
                "The approval ticket is closed. Start a new pairing request in Moonlight.",
            );
            false
        });
        attempts
    }

    /// Outstanding approvals only. A notice never holds the approval itself.
    pub fn pending(&self) -> Vec<ApprovalRequest> {
        let mut pending: Vec<_> = self
            .live()
            .iter()
            .filter_map(|(client, a)| {
                matches!(a.stage, Stage::Waiting(Some(_))).then_some(ApprovalRequest {
                    ticket: a.ticket,
                    peer: client.ip,
                })
            })
            .collect();
        pending.sort_by_key(|r| r.ticket);
        pending
    }

    // The salt commits to both DER identities and the out-of-band secret. The
    // discovery and pairing HTTP requests never contain the secret itself.
    fn qr_matches(&self, attempt: &Attempt, secret: &[u8; 32]) -> bool {
        if !matches!(attempt.stage, Stage::Waiting(Some(_))) || Instant::now() >= attempt.qr_expires
        {
            return false;
        }
        let expected = hash(&[
            b"Streaming-QR-v1",
            &hash(&[&self.host.cert]),
            &hash(&[&attempt.cert]),
            secret,
        ]);
        bool::from(attempt.salt[..].ct_eq(&expected[..16]))
    }

    pub(crate) fn qr_request(&self, secret: &[u8; 32]) -> Option<ApprovalRequest> {
        let attempts = self.live();
        self.check_pairing().ok()?;
        let mut matches = attempts.iter().filter(|(_, a)| self.qr_matches(a, secret));
        let (client, attempt) = matches.next()?;
        matches.next().is_none().then_some(ApprovalRequest {
            ticket: attempt.ticket,
            peer: client.ip,
        })
    }

    pub(crate) fn decide_qr(&self, ticket: u64, secret: &[u8; 32], name: Option<&str>) -> bool {
        let mut attempts = self.live();
        if self.check_pairing().is_err() {
            return false;
        }
        let Some((client, attempt)) = attempts
            .iter_mut()
            .find(|(_, a)| a.ticket == ticket && self.qr_matches(a, secret))
        else {
            return false;
        };
        let Some(name) = name else {
            let client = client.clone();
            attempts.remove(&client);
            return true;
        };
        if name.trim().is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
            return false;
        }
        attempt.approve(secret, Some(name.trim()), true)
    }

    pub(crate) fn qr_allowed(&self) -> bool {
        self.network_options()
            .is_ok_and(|options| options.phone_pairing)
            && self.protocol.settings().is_ok_and(|s| s.enable_pairing)
    }

    /// Supplies the Moonlight-displayed PIN to one outstanding request, once.
    pub fn submit_pin(&self, ticket: u64, pin: &str) -> bool {
        self.submit_named_pin(ticket, pin, None)
    }
    pub(crate) fn submit_named_pin(&self, ticket: u64, pin: &str, name: Option<&str>) -> bool {
        if name.is_some_and(|s| s.is_empty() || s.len() > 128 || s.chars().any(char::is_control)) {
            return false;
        }
        if pin.len() != 4 || !pin.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        let mut attempts = self.live();
        let Some(attempt) = attempts.values_mut().find(|a| a.ticket == ticket) else {
            return false;
        };
        attempt.approve(pin.as_bytes(), name, false)
    }

    // Discovery and pairing precede dialect detection and must have one
    // policy for the host, independent of untrusted request hints.
    fn check_pairing(&self) -> Result<crate::client::Settings, Failure> {
        match self.protocol.settings() {
            Ok(settings) if settings.enable_pairing => Ok(settings),
            Ok(_) => Err(Failure::PairingDisabled),
            Err(error) => {
                let _ = self.logger.log_warning(
                    "Pairing policy unavailable",
                    "The host could not read its pairing permission",
                    "New pairings must retry while existing devices retain their access",
                );
                Err(Failure::Internal(error.into()))
            }
        }
    }

    pub(crate) fn stop_pairing(&self) {
        let mut attempts = self.live();
        self.protocol.clear_invitation();
        attempts.clear();
        let _ = self.logger.log_warning(
            "Pairing disabled",
            "The operator turned off new pairings for this host",
            "Pending exchanges and invitations are closed. Previously paired devices keep their access.",
        );
    }

    pub(crate) fn begin(
        &self,
        client: Client,
        salt: &str,
        pem_hex: &str,
        invitation_proof: Option<&str>,
        server_stopping: &Arc<AtomicBool>,
    ) -> Result<String, Failure> {
        let salt_text = salt;
        let salt = fixed::<16>(salt)?;
        let cert =
            CertificateDer::from_pem_slice(&bytes(pem_hex)?).map_err(|_| Failure::Invalid)?;
        let parsed = Certificate::from_der(&cert).map_err(|_| Failure::Invalid)?;
        webpki::EndEntityCert::try_from(&cert).map_err(|_| Failure::Invalid)?;
        let signature = parsed
            .signature
            .as_bytes()
            .ok_or(Failure::Invalid)?
            .to_vec();
        let ticket = self.next_ticket.fetch_add(1, Ordering::Relaxed);
        let settings = self.config.snapshot()?.value;
        let lifetime = Duration::from_secs(settings.pairing_timeout_seconds);
        let deadline = Instant::now() + lifetime;
        let (tx, rx) = mpsc::channel();
        {
            let mut attempts = self.live();
            self.check_pairing()?;
            if server_stopping.load(Ordering::Acquire) || self.activity.enter().is_none() {
                let _ = self.logger.log_warning(
                    "Could not start pairing",
                    "The web service is shutting down",
                    "Start a fresh pairing request when the service is running.",
                );
                return Err(Failure::Conflict);
            }
            let waiting = attempts
                .iter()
                .filter(|(k, a)| **k != client && matches!(a.stage, Stage::Waiting(_)))
                .count();
            if waiting >= settings.pairing_limit()
                || (attempts.len() >= MAX_ATTEMPTS && !attempts.contains_key(&client))
            {
                let _ = self.logger.log_warning(
                    "Pairing request deferred",
                    "The host reached its pending PIN or exchange capacity",
                    "Existing requests remain active. Retry after a pending exchange closes.",
                );
                return Err(Failure::Conflict);
            }
            // Moonlight starts from scratch after a mistyped PIN. Replacing the
            // transcript also invalidates its approval ticket and wakes its waiter.
            let (name, stage) = if let Some(proof) = invitation_proof {
                let Some((pin, name)) = self.protocol.redeem(salt_text, proof) else {
                    return Err(invalid_proof());
                };
                (name, Stage::Approved(pin_key(&salt, pin.as_bytes())))
            } else {
                (None, Stage::Waiting(Some(tx)))
            };
            let previous = attempts.insert(
                client.clone(),
                Attempt {
                    server_stopping: server_stopping.clone(),
                    ticket,
                    salt,
                    qr_expires: deadline.min(Instant::now() + Duration::from_secs(120)),
                    expires: deadline,
                    name,
                    invitation: invitation_proof.is_some(),
                    cert,
                    signature,
                    stage,
                },
            );
            if let Some(previous) = previous {
                let _ = self.logger.log_warning(
                    &format!("Pairing request {} was replaced", previous.ticket),
                    "The same client started a new pairing exchange",
                    &format!(
                        "The previous ticket is closed. Use ticket {ticket} for the new exchange."
                    ),
                );
            }
        }
        if invitation_proof.is_some() {
            return Ok(format!(
                "<plaincert>{}</plaincert>",
                HEXLOWER.encode(self.host.pem.as_bytes())
            ));
        }
        (self.notify)(ApprovalRequest {
            ticket,
            peer: client.ip,
        });
        let approval = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        let mut attempts = self.live();
        let attempt = attempts
            .get_mut(&client)
            .filter(|a| a.ticket == ticket)
            .ok_or(Failure::Conflict)?;
        let approval = approval.map_err(|_| Failure::Conflict)?;
        attempt.stage = Stage::Approved(approval.key);
        attempt.expires = Instant::now() + lifetime;
        let marker = if approval.qr {
            "<PairingQRApproved>1</PairingQRApproved>"
        } else {
            ""
        };
        Ok(format!(
            "{marker}<plaincert>{}</plaincert>",
            HEXLOWER.encode(self.host.pem.as_bytes())
        ))
    }

    pub(crate) fn close_server(&self, stopping: &Arc<AtomicBool>) {
        let mut attempts = self.attempts.lock().unwrap();
        stopping.store(true, Ordering::Release);
        let before = attempts.len();
        attempts.retain(|_, a| !Arc::ptr_eq(&a.server_stopping, stopping));
        if attempts.len() != before {
            let _ = self.logger.log_warning(
                "Pending pairing exchanges were closed",
                "Their web service is shutting down",
                "Start a fresh pairing request when the service is running.",
            );
        }
    }

    pub(crate) fn advance(
        &self,
        client: &Client,
        field: &str,
        value: &str,
    ) -> Result<String, Failure> {
        let mut attempts = self.live();
        self.check_pairing()?;
        let a = attempts.get_mut(client).ok_or(Failure::Conflict)?;
        let (next, response) = match (&a.stage, field) {
            (Stage::Approved(key), "clientchallenge") => {
                let mut input = fixed::<16>(value)?;
                decrypt(key, &mut input)?;
                let mut challenge = [0; 16];
                let mut secret = [0; 16];
                rand::fill(&mut challenge)?;
                rand::fill(&mut secret)?;
                let digest = hash(&[&input, &self.host.signature, &secret]);
                let mut reply = [0u8; 48];
                reply[..32].copy_from_slice(&digest);
                reply[32..].copy_from_slice(&challenge);
                EncryptingKey::ecb(UnboundCipherKey::new(&AES_128, &key[..])?)?
                    .encrypt(&mut reply)?;
                (
                    Stage::Challenged {
                        key: key.clone(),
                        challenge,
                        secret,
                    },
                    format!(
                        "<challengeresponse>{}</challengeresponse>",
                        HEXLOWER.encode(&reply)
                    ),
                )
            }
            (
                Stage::Challenged {
                    key,
                    challenge,
                    secret,
                },
                "serverchallengeresp",
            ) => {
                let mut expected = fixed::<32>(value)?;
                decrypt(key, &mut expected)?;
                let proof = self.host.signed_secret(secret).map_err(Failure::Internal)?;
                (
                    Stage::Verify {
                        expected,
                        challenge: *challenge,
                    },
                    format!("<pairingsecret>{}</pairingsecret>", HEXLOWER.encode(&proof)),
                )
            }
            (
                Stage::Verify {
                    expected,
                    challenge,
                },
                "clientpairingsecret",
            ) => {
                let proof = bytes(value)?;
                let valid = proof
                    .split_at_checked(16)
                    .is_some_and(|(secret, signature)| {
                        let digest = hash(&[challenge, &a.signature, secret]);
                        bool::from(digest.ct_eq(expected))
                            && valid_signature(&a.cert, secret, signature)
                    });
                if !valid {
                    attempts.remove(client);
                    return Err(invalid_proof());
                }
                (Stage::Proven, String::new())
            }
            _ => return Err(Failure::Conflict),
        };
        a.stage = next;
        Ok(response)
    }

    pub(crate) fn forget(&self, cert: &[u8]) -> streaming_host_sdk::state::StateResult<()> {
        #[cfg(moonlight_host)]
        let mut streams = self
            .streams
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut attempts = self.live();
        self.host.forget(cert)?;
        #[cfg(all(moonlight_host, any(windows, target_os = "linux", test)))]
        if let Some(broker) = &self.extensions.broker {
            broker.update(cert, false, crate::client::access::Grants(0));
        }
        attempts.retain(|_, attempt| attempt.cert.as_ref() != cert);
        #[cfg(moonlight_host)]
        streams.retain(|service| {
            if let Some(service) = service.upgrade() {
                service.revoke(cert);
                true
            } else {
                false
            }
        });
        Ok(())
    }

    #[cfg(moonlight_host)]
    pub(crate) fn register_streams(&self, service: &Arc<crate::moonlight::Sessions>) {
        let mut streams = self
            .streams
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        streams.retain(|service| service.strong_count() > 0);
        streams.push(Arc::downgrade(service));
    }

    #[cfg(moonlight_host)]
    pub(crate) fn frame_limiter_backend(&self) -> Option<crate::frame_limiter::Backend> {
        self.streams
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .find_map(|service| service.frame_limiter_backend())
    }

    /// A pin may be removed by the client or by an operator. Hold the same
    /// lock through the pin check and reservation for every entry point.
    #[cfg(moonlight_host)]
    pub(crate) fn authorize_launch<T>(
        &self,
        cert: &[u8],
        reserve: impl FnOnce() -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let _streams = self
            .streams
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let trusted = crate::moonlight::launch_requirement(
            &self.logger,
            "Paired client trust store",
            "The host could not verify the saved client pin and access policy",
            || self.host.trusted(cert),
        )?;
        if !trusted {
            return Err(Failure::Deny(
                ReasonCode::AuthInvalid,
                "Unpaired TLS certificate",
            ));
        }
        reserve()
    }

    pub(crate) fn connected(&self, cert: &[u8]) -> bool {
        #[cfg(all(moonlight_host, any(windows, target_os = "linux", test)))]
        if self
            .extensions
            .broker
            .as_ref()
            .is_some_and(|b| b.connected(cert))
        {
            return true;
        }
        #[cfg(moonlight_host)]
        return self
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .any(|s| s.connected(cert).is_some());
        #[cfg(not(moonlight_host))]
        false
    }

    pub(crate) fn disconnect(&self, cert: &[u8]) -> bool {
        #[cfg(moonlight_host)]
        {
            // Stop every attached service, without holding the registry during teardown.
            let streams = self
                .streams
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter_map(std::sync::Weak::upgrade)
                .collect::<Vec<_>>();
            let mut disconnected = false;
            #[cfg(any(windows, target_os = "linux", test))]
            if let Some(broker) = &self.extensions.broker {
                disconnected |= broker.disconnect(cert);
            }
            for service in streams {
                disconnected |= service.disconnect(cert);
            }
            disconnected
        }
        #[cfg(not(moonlight_host))]
        false
    }

    #[cfg(moonlight_host)]
    pub(crate) fn desktop_service(&self) -> Option<Arc<crate::moonlight::Sessions>> {
        self.streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find_map(std::sync::Weak::upgrade)
    }

    pub(crate) fn close_application(&self, expected: Option<&str>) -> bool {
        let mut matched = expected.is_none();
        #[cfg(moonlight_host)]
        for service in self
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(std::sync::Weak::upgrade)
        {
            if expected.is_none() || service.current_uuid().as_deref() == expected {
                service.close_application();
                matched = true;
            }
        }
        matched
    }

    pub(crate) fn invitation_address(&self) -> String {
        // Kernel route selection only. No datagram is sent to the documentation address.
        #[cfg(moonlight_host)]
        if let Some(ip) = self
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .find_map(|s| s.calibration_local_ip(IpAddr::from([192, 0, 2, 1])).ok())
        {
            return ip.to_string();
        }
        String::new()
    }

    pub(crate) fn update_client(
        &self,
        cert: &[u8],
        enabled: bool,
        grants: crate::client::access::Grants,
        save: impl FnOnce() -> streaming_host_sdk::state::StateResult<()>,
    ) -> streaming_host_sdk::state::StateResult<()> {
        #[cfg(moonlight_host)]
        let streams = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        save()?;
        #[cfg(all(moonlight_host, any(windows, target_os = "linux", test)))]
        if let Some(broker) = &self.extensions.broker {
            broker.update(cert, enabled, grants);
        }
        #[cfg(moonlight_host)]
        for service in streams.iter().filter_map(std::sync::Weak::upgrade) {
            service.update_access(cert, enabled, grants);
        }
        Ok(())
    }

    pub(crate) fn confirm(&self, client: &Client, cert: &[u8]) -> Result<(), Failure> {
        let mut attempts = self.live();
        let settings = self.check_pairing()?;
        if attempts
            .get(client)
            .is_some_and(|a| matches!(a.stage, Stage::Proven) && a.cert.as_ref() == cert)
        {
            let defaults = self
                .protocol
                .enrollment(self.host.records.list("devices/")?.is_empty(), &settings);
            self.host
                .trust_with_defaults(cert, attempts[client].name.as_deref(), defaults)?;
            if attempts[client].invitation {
                self.remember(cert);
            }
            attempts.remove(client);
        } else if !self.host.trusted(cert)? {
            return Err(invalid_proof());
        }
        Ok(())
    }
}

fn decrypt(key: &Key, data: &mut [u8]) -> Result<(), Failure> {
    DecryptingKey::ecb(UnboundCipherKey::new(&AES_128, &key[..])?)?
        .decrypt(data, DecryptionContext::None)?;
    Ok(())
}

fn valid_signature(cert: &CertificateDer<'_>, secret: &[u8], signature: &[u8]) -> bool {
    use webpki::aws_lc_rs::*;
    webpki::EndEntityCert::try_from(cert).is_ok_and(|cert| {
        [
            RSA_PKCS1_2048_8192_SHA256,
            ECDSA_P256_SHA256,
            ECDSA_P384_SHA256,
            ECDSA_P521_SHA256,
        ]
        .iter()
        .any(|alg| cert.verify_signature(*alg, secret, signature).is_ok())
    })
}

impl Pairing {
    /// The desktop provider is selected at listener startup, not by a peer.
    pub fn system_tray_enabled(&self) -> bool {
        self.config.snapshot().is_ok_and(|s| {
            s.value
                .option("system_tray")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
        })
    }

    /// A signed trial must answer discovery without accepting a stream
    /// until the supervising launcher has accepted the candidate.
    pub fn start_trial(&self) -> Result<(), Error> {
        self.activity
            .begin_trial()
            .then_some(())
            .ok_or_else(|| "host already busy".into())
    }

    pub fn confirm_trial(&self) {
        self.activity.end_trial();
    }

    /// Close admission atomically with the last session, retained game,
    /// worker, calibration and outstanding pairing exchange leaving.
    pub fn retire_for_update(&self) -> bool {
        let Ok(attempts) = self.attempts.try_lock() else {
            return false;
        };
        let now = Instant::now();
        !attempts.values().any(|a| a.expires > now) && self.activity.retire_if_idle()
    }

    pub fn take_security_notice(&self) -> bool {
        self.security_notice.swap(false, Ordering::AcqRel)
    }

    pub fn session_status(&self) -> SessionStatus {
        #[cfg(moonlight_host)]
        {
            // Do not hold the launch authorization lock during observation.
            let services = self
                .streams
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter_map(std::sync::Weak::upgrade)
                .collect::<Vec<_>>();
            let mut status = SessionStatus::default();
            for service in services {
                service.observe_status(&mut status);
            }
            status
        }
        #[cfg(not(moonlight_host))]
        SessionStatus::default()
    }

    /// Select a non-default starting port on a new configuration. Later starts
    /// use the settings saved by the operator in the console.
    pub fn initialize_port(&self, port: u16) -> Result<(), Error> {
        if self.config.snapshot()?.revision == 0 {
            match self
                .config
                .save(&serde_json::json!({"port":port}), false, Some(0))
            {
                Ok(_) | Err(streaming_host_sdk::state::StateError::Conflict) => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Snapshot of operator choices for the next listener generation.
    pub fn network_options(&self) -> Result<crate::NetworkOptions, Error> {
        Ok(self.config.snapshot()?.value.network_options())
    }

    /// Base port saved through the State SDK. Listener changes take effect at start.
    pub fn configured_port(&self) -> Result<u16, Error> {
        Ok(self.config.snapshot()?.value.port)
    }
}
