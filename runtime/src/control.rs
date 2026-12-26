pub(crate) mod routes;
pub(crate) mod usbip;
use crate::plugins::client_protocol::Protocol;
use openssl::{
    asn1::Asn1Time,
    hash::{MessageDigest, hash},
    memcmp,
    pkey::{PKey, Private},
    rand::rand_bytes,
    rsa::Rsa,
    sign::{Signer, Verifier},
    ssl::{SslConnector, SslMethod, SslVerifyMode},
    symm::{Cipher, Crypter, Mode},
    x509::{X509, X509NameBuilder},
};
use roxmltree::{Document, Node};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::{
    cell::Cell,
    fmt, fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    str,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use streaming_plugins::routes::MAX_HTTP;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_COVER: usize = 8 * 1024 * 1024;
const PIN_WAIT: Duration = Duration::from_secs(9 * 60);

#[derive(Debug)]
struct HostStatus {
    source: &'static str,
    code: u16,
}

impl fmt::Display for HostStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "host rejected request ({} status {})",
            self.source, self.code
        )
    }
}

impl std::error::Error for HostStatus {}

pub(crate) fn is_gamestream_not_found(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    error.downcast_ref::<HostStatus>().is_some_and(|s| s.source == "GameStream" && s.code == 404)
}

struct PinPrompt<'a> {
    display: Option<&'a dyn Fn(&str)>,
    pin: String,
    shown: Cell<bool>,
}

impl PinPrompt<'_> {
    fn show(&self) {
        if let Some(display) = self.display {
            display(&self.pin);
            return;
        }
        self.shown.set(true);
        eprintln!(
            "Enter PIN {} on the verified host now (this client waits up to 9 minutes).",
            self.pin
        );
    }
}

impl Drop for PinPrompt<'_> {
    fn drop(&mut self) {
        if self.shown.get() {
            eprintln!("The client has stopped waiting for that PIN. Do not enter it now.");
        }
    }
}

enum RequestWait<'a> {
    Standard(Duration),
    Pairing(&'a PinPrompt<'a>),
}

impl From<Duration> for RequestWait<'_> {
    fn from(timeout: Duration) -> Self {
        Self::Standard(timeout)
    }
}

struct PinResponse {
    socket: TcpStream,
    deadline: Instant,
}

impl Read for PinResponse {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.socket.set_read_timeout(Some(remaining))?;
        self.socket.read(data)
    }
}

#[derive(Default)]
pub struct Cancellation {
    stopped: AtomicBool,
    socket: Mutex<Option<TcpStream>>,
}

impl Cancellation {
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(tcp) = self.socket.lock().expect("socket lock").as_ref() {
            let _ = tcp.shutdown(Shutdown::Both);
        }
    }

    fn track(&self, tcp: &TcpStream) -> Result<TrackedSocket<'_>> {
        let mut socket = self.socket.lock().expect("socket lock");
        if self.stopped() {
            return Err("session stopped before HTTP request".into());
        }
        *socket = Some(tcp.try_clone()?);
        Ok(TrackedSocket(self))
    }
}

struct TrackedSocket<'a>(&'a Cancellation);

impl Drop for TrackedSocket<'_> {
    fn drop(&mut self) {
        self.0.socket.lock().expect("socket lock").take();
    }
}

#[derive(Clone, Copy)]
pub struct Endpoint(pub SocketAddr);

impl Endpoint {
    pub fn parse(value: &str) -> Result<Self> {
        let addr = match value.parse::<Ipv4Addr>() {
            Ok(ip) => SocketAddr::from((ip, 47989)),
            Err(_) => value.parse::<SocketAddr>()?,
        };
        if !addr.is_ipv4() || addr.port() == 0 {
            return Err("expected an explicit IPv4 endpoint and nonzero port".into());
        }
        Ok(Self(addr))
    }

    pub fn probe(self) -> Result<Server> {
        let xml = request(
            self.0,
            None,
            &random_hex::<8>()?,
            "serverinfo",
            "",
            TIMEOUT,
            None,
        )?;
        Server::parse(&xml)
    }

    fn https(self, port: u16) -> SocketAddr {
        SocketAddr::new(self.0.ip(), port)
    }
}

pub struct Server {
    pub fields: Option<Vec<u8>>,
    pub run: Option<String>,
    pub name: String,
    pub id: String,
    pub state: String,
    pub app: u32,
    pub version: String,
    pub gfe_version: Option<String>,
    pub codecs: u32,
    pub https_port: u16,
    pub sleep_supported: bool,
    pub paired_session_control: bool,
    pub legacy_pyrowave: bool,
    pub addresses: [String; 4],
    pub paired: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Activity {
    Idle,
    ReportedApp,
    Undetermined,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionAction {
    Launch,
    Resume,
    ResumePaired,
}

impl SessionAction {
    pub fn is_resume(self) -> bool {
        self != Self::Launch
    }

    fn request(self, app: u32, mut query: String) -> (&'static str, &'static str, String) {
        if self == Self::ResumePaired {
            query.push_str(&format!("&pairedSessionApp={app}"));
        }
        if self.is_resume() {
            ("resume", "resume", query)
        } else {
            ("launch", "gamesession", query)
        }
    }
}

impl Server {
    fn parse(xml: &str) -> Result<Self> {
        Self::from_root(document(xml)?.root_element())
    }

    fn from_root(root: Node<'_, '_>) -> Result<Self> {
        Ok(Self {
            fields: None,
            run: None,
            name: field(root, "hostname")?.into(),
            id: field(root, "uniqueid")?.into(),
            state: field(root, "state")?.into(),
            app: field(root, "currentgame")?.parse()?,
            version: field(root, "appversion")?.into(),
            gfe_version: optional(root, "GfeVersion").map(str::to_owned),
            codecs: optional(root, "ServerCodecModeSupport")
                .unwrap_or("0")
                .parse()?,
            sleep_supported: power_advertised(root),
            paired_session_control: optional(root, "VibeshinePairedSessionControl") == Some("1"),
            // Older Vibepollo builds can omit rtpmap. A codec bit alone
            // overlaps other forks and is never evidence of that dialect.
            legacy_pyrowave: optional(root, "PairStatus") == Some("1")
                && optional(root, "VibeshinePairedSessionControl") != Some("1")
                && (optional(root, "PyroWaveWireBudgetVersion") == Some("1")
                    || optional(root, "PyroWaveBandwidthProbeBytes")
                        .and_then(|n| n.parse::<u32>().ok()).is_some_and(|n| n > 0)),
            addresses: ["LocalIP", "ExternalIP", "IPv6", "mac"]
                .map(|field| optional(root, field).unwrap_or("").to_owned()),
            https_port: optional(root, "HttpsPort").unwrap_or("47984").parse()?,
            paired: field(root, "PairStatus")? == "1",
        })
    }

    pub fn activity(&self) -> Activity {
        if self.app == 0 && self.state.ends_with("_SERVER_FREE") {
            Activity::Idle
        } else if self.app != 0 && self.state.ends_with("_SERVER_BUSY") {
            Activity::ReportedApp
        } else {
            Activity::Undetermined
        }
    }

    pub fn session_action(&self, app: u32, resume_requested: Option<bool>) -> Result<SessionAction> {
        let action = match self.activity() {
            Activity::Idle => SessionAction::Launch,
            Activity::ReportedApp if self.app == app => {
                if self.paired_session_control {
                    SessionAction::ResumePaired
                } else {
                    SessionAction::Resume
                }
            }
            Activity::ReportedApp => return Err("the host reports a different running app".into()),
            Activity::Undetermined => return Err("the host's session state is unclear".into()),
        };
        match resume_requested {
            Some(true) if !action.is_resume() => {
                Err("the app is no longer reported running; refresh the library to launch it".into())
            }
            Some(false) if action.is_resume() => {
                Err("the app is already running; refresh the library to resume it".into())
            }
            _ => Ok(action),
        }
    }

    pub fn require_idle(&self) -> Result<()> {
        if self.activity() != Activity::Idle {
            return Err("host does not report an idle session".into());
        }
        Ok(())
    }
}

pub struct App {
    pub identity: Option<String>,
    pub id: u32,
    pub title: String,
    pub details: Option<Vec<u8>>,
}

pub struct Launch {
    pub fields: Option<Vec<u8>>,
    pub url: String,
    pub key: [u8; 16],
    pub iv: [u8; 16],
}

struct Identity {
    id: String,
    cert: X509,
    key: PKey<Private>,
}

pub struct Paired {
    endpoint: Endpoint,
    host_id: String,
    https_port: u16,
    identity: Identity,
    host_cert: X509,
}

impl Identity {
    fn new() -> Result<Self> {
        let key = PKey::from_rsa(Rsa::generate(2048)?)?;
        let mut name = X509NameBuilder::new()?;
        name.append_entry_by_text("CN", crate::application().id)?;
        let name = name.build();
        let mut cert = X509::builder()?;
        cert.set_version(2)?;
        let mut serial = openssl::bn::BigNum::new()?;
        serial.rand(128, openssl::bn::MsbOption::ONE, false)?;
        let serial = serial.to_asn1_integer()?;
        cert.set_serial_number(&serial)?;
        cert.set_subject_name(&name)?;
        cert.set_issuer_name(&name)?;
        cert.set_pubkey(&key)?;
        let start = Asn1Time::days_from_now(0)?;
        let expires = Asn1Time::days_from_now(3650)?;
        cert.set_not_before(&start)?;
        cert.set_not_after(&expires)?;
        cert.sign(&key, MessageDigest::sha256())?;
        Ok(Self {
            id: random_hex::<8>()?,
            cert: cert.build(),
            key,
        })
    }
}

fn decode_identity(id: &str, cert: &str, key: &str) -> Result<Identity> {
    if id.len() != 16 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("invalid pairing client ID".into());
    }
    let cert = X509::from_der(&hex::decode(cert)?)?;
    let key = PKey::private_key_from_der(&hex::decode(key)?)?;
    let public_key = cert.public_key()?;
    if !public_key.public_eq(&key) {
        return Err("pairing identity certificate and key do not match".into());
    }
    Ok(Identity {
        id: id.into(),
        cert,
        key,
    })
}

fn read_private(path: &Path) -> Result<String> {
    let kind = fs::symlink_metadata(path)?;
    #[cfg(unix)]
    if kind.mode() & 0o077 != 0 {
        return Err("pairing file must be private".into());
    }
    if !kind.is_file() || kind.len() > 32 * 1024 {
        return Err("pairing data must be a bounded private regular file".into());
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(32 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 32 * 1024 {
        return Err("oversize pairing data".into());
    }
    #[cfg(windows)]
    let bytes = crate::windows_profile::transform(&bytes, false)?;
    Ok(String::from_utf8(bytes)?)
}

fn not_found(error: &(dyn std::error::Error + 'static)) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|err| err.kind() == io::ErrorKind::NotFound)
}

fn write_private(
    path: &Path,
    replace: bool,
    write: impl FnOnce(&mut Vec<u8>) -> Result<()>,
) -> Result<()> {
    let directory = path.parent().ok_or("invalid pairing data path")?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    let mut bytes = Vec::new();
    write(&mut bytes)?;
    #[cfg(windows)]
    let bytes = crate::windows_profile::transform(&bytes, true)?;
    file.write_all(&bytes)?;
    file.as_file().sync_all()?;
    if replace {
        file.persist(path).map_err(|e| e.error)?;
    } else {
        file.persist_noclobber(path).map_err(|e| e.error)?;
    }
    #[cfg(unix)]
    fs::File::open(directory)?.sync_all()?;
    Ok(())
}

struct Pending {
    fingerprint: Vec<u8>,
    identity: Identity,
    host_cert: Option<X509>,
}

impl Pending {
    fn open(path: &Path, endpoint: Endpoint, host_id: &str, fingerprint: &[u8]) -> Result<Self> {
        let data = match read_private(path) {
            Ok(data) => data,
            Err(error) if not_found(error.as_ref()) => {
                let pending = Self {
                    fingerprint: fingerprint.to_vec(),
                    identity: Identity::new()?,
                    host_cert: None,
                };
                pending.save(path, endpoint, host_id, fingerprint, false)?;
                return Ok(pending);
            }
            Err(error) => return Err(error),
        };
        let values: Vec<&str> = data.split_terminator('\n').collect();
        let [
            version,
            address,
            saved_id,
            saved_fingerprint,
            id,
            cert,
            key,
            host_cert,
        ] = values.as_slice()
        else {
            return Err("invalid pending pairing identity".into());
        };
        if *version != "moonlight-7-pending-v1"
            || *address != endpoint.0.to_string()
            || *saved_id != host_id
            || (!fingerprint.is_empty() && *saved_fingerprint != hex::encode(fingerprint))
        {
            return Err("pending pairing identity is bound to a different endpoint, host ID or certificate fingerprint".into());
        }
        // A normal PIN retry inherits, never discards, a previous explicit pin.
        let fingerprint = hex::decode(saved_fingerprint)?;
        if !fingerprint.is_empty() && fingerprint.len() != 32 {
            return Err("invalid saved SHA-256 fingerprint".into());
        }
        let host_cert = if host_cert.is_empty() {
            None
        } else {
            let cert = X509::from_der(&hex::decode(host_cert)?)?;
            if !fingerprint.is_empty()
                && !memcmp::eq(&cert.digest(MessageDigest::sha256())?, &fingerprint)
            {
                return Err(
                    "stored pending server certificate does not match the approved fingerprint"
                        .into(),
                );
            }
            Some(cert)
        };
        Ok(Self {
            fingerprint,
            identity: decode_identity(id, cert, key)?,
            host_cert,
        })
    }

    fn save(
        &self,
        path: &Path,
        endpoint: Endpoint,
        host_id: &str,
        fingerprint: &[u8],
        replace: bool,
    ) -> Result<()> {
        write_private(path, replace, |file| {
            writeln!(
                file,
                "moonlight-7-pending-v1\n{}\n{host_id}\n{}\n{}\n{}\n{}\n{}",
                endpoint.0,
                hex::encode(fingerprint),
                self.identity.id,
                hex::encode(self.identity.cert.to_der()?),
                hex::encode(self.identity.key.private_key_to_der()?),
                self.host_cert
                    .as_ref()
                    .map(|cert| cert.to_der())
                    .transpose()?
                    .map(hex::encode)
                    .unwrap_or_default()
            )?;
            Ok(())
        })
    }

    fn promote(path: PathBuf, pending_path: &Path, paired: &Paired) -> Result<()> {
        paired.save(path)?;
        if let Err(error) = fs::remove_file(pending_path) {
            eprintln!(
                "Authenticated pairing saved; could not remove the private pending identity: {error}"
            );
        }
        Ok(())
    }
}

impl Paired {
    pub fn configured(endpoint: Endpoint) -> Result<bool> {
        Ok(profile(endpoint)?.try_exists()?)
    }
    pub fn open(endpoint: Endpoint) -> Result<Self> {
        let path = profile(endpoint)?;
        let data = read_private(&path).map_err(|error| {
            if not_found(error.as_ref()) {
                "no authenticated pairing profile for this endpoint; run pair and complete its PIN flow".into()
            } else {
                error
            }
        })?;
        let values: Vec<&str> = data.lines().collect();
        let [version, host_id, port, id, cert, key, host_cert] = values.as_slice() else {
            return Err("invalid pairing profile".into());
        };
        if *version != "moonlight-7-profile-v1" {
            return Err("invalid pairing profile version or client ID".into());
        }
        Ok(Self {
            endpoint,
            host_id: host_id.to_string(),
            https_port: port.parse()?,
            identity: decode_identity(id, cert, key)?,
            host_cert: X509::from_der(&hex::decode(host_cert)?)?,
        })
    }

    fn save(&self, path: PathBuf) -> Result<()> {
        write_private(&path, false, |file| {
            writeln!(
                file,
                "moonlight-7-profile-v1\n{}\n{}\n{}\n{}\n{}\n{}",
                self.host_id,
                self.https_port,
                self.identity.id,
                hex::encode(self.identity.cert.to_der()?),
                hex::encode(self.identity.key.private_key_to_der()?),
                hex::encode(self.host_cert.to_der()?)
            )?;
            Ok(())
        })
    }

    fn secure(
        &self,
        command: &str,
        query: &str,
        timeout: Duration,
        cancellation: Option<&Cancellation>,
    ) -> Result<String> {
        request(
            self.endpoint.https(self.https_port),
            Some((&self.identity, &self.host_cert)),
            &self.identity.id,
            command,
            query,
            timeout,
            cancellation,
        )
    }

    pub fn server(&self) -> Result<Server> {
        self.server_with(None, |server, _| Ok(server))
    }

    // Only evaluate declared fields on this paired request, after the host
    // and pairing checks. No discovery response is reused for a later action.
    fn server_with<T>(
        &self,
        cancellation: Option<&Cancellation>,
        read: impl FnOnce(Server, Node<'_, '_>) -> Result<T>,
    ) -> Result<T> {
        let xml = self.secure("serverinfo", "", TIMEOUT, cancellation)?;
        let doc = document(&xml)?;
        let root = doc.root_element();
        let server = Server::from_root(root)?;
        if server.id != self.host_id || !server.paired {
            return Err("authenticated host identity or pairing status changed".into());
        }
        read(server, root)
    }

    pub fn list_info(&self, protocol: &Protocol) -> Result<(Server, String)> {
        self.server_with(None, |mut server, root| {
            server.fields = protocol.server_fields(root);
            if server.app != 0 {
                server.run = protocol.run_selection(root, &server.id, server.app);
            }
            Ok((server, protocol.list_query(root)))
        })
    }

    pub fn preflight(&self, protocol: &mut Protocol, app: u32) -> Result<(Server, String)> {
        self.server_with(None, |mut server, root| {
            server.fields = protocol.server_fields(root);
            if server.app == app {
                protocol.select_run(root, &server.id, app)?;
            } else if protocol.invocation().run.is_some() {
                return Err("selected run is no longer present".into());
            }
            Ok((server, protocol.list_query(root)))
        })
    }

    pub fn library(&self, details: bool) -> Result<(Server, Vec<App>)> {
        let protocol = Protocol::select(&mut crate::plugins::preferences())?;
        let (server, query) = self.list_info(&protocol)?;
        let apps = self.apps(&query, details.then_some(&protocol))?;
        Ok((server, apps))
    }

    // Calibration has only these paired control operations; no launch authority.
    pub(crate) fn calibration_server(
        &self,
        stop: &Cancellation,
    ) -> Result<(Server, String, String)> {
        let xml = self.secure("serverinfo", "", TIMEOUT, Some(stop))?;
        let server = Server::parse(&xml)?;
        if server.id != self.host_id || !server.paired {
            return Err("authenticated host identity or pairing status changed".into());
        }
        let pin = hex::encode(self.host_cert.digest(MessageDigest::sha256())?);
        Ok((server, pin, xml))
    }

    pub(crate) fn calibration_udp(
        &self,
        query: &str,
        stop: &Cancellation,
        mut announced: impl FnMut(u16) -> Result<()>,
    ) -> Result<String> {
        let bytes = http_bytes(
            self.endpoint.https(self.https_port),
            Some((&self.identity, &self.host_cert)),
            &self.identity.id,
            "pyrowave-udp-probe",
            query,
            TIMEOUT,
            Some(stop),
            HttpOp::UdpProbe(&mut announced),
        )?;
        Ok(String::from_utf8(bytes)?)
    }

    pub fn artwork(&self, id: u32) -> Result<Vec<u8>> {
        self.server()?;
        let data = request_bytes(
            self.endpoint.https(self.https_port),
            Some((&self.identity, &self.host_cert)),
            &self.identity.id,
            "appasset",
            &format!("appid={id}&AssetType=2&AssetIdx=0"),
            TIMEOUT,
            None,
        )?;
        // Only bounded raster payloads are eligible for the UI image reader.
        if !data.starts_with(b"\x89PNG\r\n\x1a\n") && !data.starts_with(&[0xff, 0xd8, 0xff]) {
            return Err("unsupported cover image".into());
        }
        Ok(data)
    }
    pub fn request_sleep(&self, expected: &str) -> Result<()> {
        let server = self.server()?;
        if server.id != expected || !server.sleep_supported {
            return Err("sleep is not advertised by the confirmed paired host".into());
        }
        let discovery = self.secure("power-actions/v1", "", TIMEOUT, None)?;
        let token = sleep_token(&discovery)?;
        // Exactly one POST, only after explicit confirmation and a fresh single-use token.
        let ack = http_bytes(
            self.endpoint.https(self.https_port),
            Some((&self.identity, &self.host_cert)),
            &self.identity.id,
            "power-actions/v1/sleep",
            &format!("token={token}"),
            TIMEOUT,
            None,
            HttpOp::ConfirmedSleep,
        )?;
        let doc = document_status(str::from_utf8(&ack)?, "202")?;
        if power_field(doc.root_element(), "SleepAccepted") != Some("1") {
            return Err("sleep not acknowledged; confirm again before retrying".into());
        }
        Ok(())
    }
    pub fn apps(&self, query: &str, projection: Option<&Protocol>) -> Result<Vec<App>> {
        let xml = self.secure("applist", query, TIMEOUT, None)?;
        let doc = document(&xml)?;
        doc.root_element()
            .children()
            .filter(|n| n.has_tag_name("App"))
            .map(|node| {
                Ok(App {
                    identity: projection.and_then(|p| p.app_identity(node)),
                    id: field(node, "ID")?.parse()?,
                    title: field(node, "AppTitle")?.into(),
                    details: projection.and_then(|p| p.details(node)),
                })
            })
            .collect()
    }

    pub fn quit_session(
        &self,
        expected_host: Option<&str>,
        expected_app: Option<u32>,
    ) -> Result<()> {
        let protocol = Protocol::select(&mut crate::plugins::preferences())?;
        let query = self.server_with(None, |server, root| {
            if expected_host.is_some_and(|id| hex::encode(&server.id) != id) {
                return Err("authenticated host no longer matches the selected library".into());
            }
            if server.activity() != Activity::ReportedApp
                || expected_app.is_some_and(|id| id != server.app)
            {
                return Err("the selected app is no longer reported running".into());
            }
            let mut fields = Vec::new();
            if server.paired_session_control {
                fields.push(format!("pairedSessionApp={}", server.app));
            }
            fields.extend(protocol.cancel_query(root, server.app)?);
            Ok(fields.join("&"))
        })?;
        let xml = self.secure("cancel", &query, Duration::from_secs(15), None)?;
        if field(document(&xml)?.root_element(), "cancel")? != "1" {
            return Err("host did not confirm quit".into());
        }
        Ok(())
    }

    pub fn start_fields(
        &self,
        protocol: &Protocol,
        app: u32,
        action: SessionAction,
        cancellation: &Cancellation,
    ) -> Result<String> {
        self.server_with(Some(cancellation), |server, root| {
            if server.session_action(app, Some(action.is_resume()))? != action {
                return Err("host activity changed before the stream request; refresh and retry".into());
            }
            protocol.checked_start(root, action.is_resume())
        })
    }

    pub fn launch(
        &self,
        protocol: &Protocol,
        app: u32,
        action: SessionAction,
        native_query: &str,
        public_fields: &str,
        audio: crate::session::AudioRoute,
        pads: crate::input::LaunchPads,
        hdr: bool,
        mode: crate::video::Mode,
        cancellation: &Cancellation,
    ) -> Result<Launch> {
        let key = random()?;
        let id = random::<4>()?;
        let mut iv = [0; 16];
        iv[..4].copy_from_slice(&id);
        let query = format!(
            "appid={app}&mode={width}x{height}x{fps}&hdrMode={hdr_mode}&additionalStates=1&sops={optimize}&rikey={}&rikeyid={}&localAudioPlayMode={}&surroundAudioInfo={surround}&remoteControllersBitmap={pads}&gcmap={pads}&psmap={playstation}&gcpersist={persist}{native_query}",
            hex::encode(key),
            i32::from_be_bytes(id),
            u8::from(audio.host_speakers),
            pads = pads.connected,
            playstation = pads.playstation,
            persist = u8::from(audio.pad.force),
            optimize = u8::from(audio.optimize),
            surround = audio.surround_info(),
            width = mode.width,
            height = mode.height,
            fps = protocol.mode_rate(mode.fps)?,
            hdr_mode = u8::from(hdr)
        );
        let (command, result, mut query) = action.request(app, query);
        if !public_fields.is_empty() {
            query.push('&');
            query.push_str(public_fields);
        }
        let xml = self.secure(command, &query, Duration::from_secs(15), Some(cancellation))?;
        let doc = document(&xml)?;
        let root = doc.root_element();
        if field(root, result)? != "1" {
            return Err("host did not start the requested app/session".into());
        }
        let url = field(root, "sessionUrl0")?;
        validate_session_url(url, self.endpoint)?;
        Ok(Launch {
            fields: protocol.completed(root, action.is_resume())?,
            url: url.into(),
            key,
            iv,
        })
    }
}

// Leave the RTSP port to negotiation. Bind the advertised authority to the already
// authorized direct IPv4 route before giving the URL to native code.
fn validate_session_url(url: &str, endpoint: Endpoint) -> Result<()> {
    let authority = url
        .strip_prefix("rtsp://")
        .or_else(|| url.strip_prefix("rtspenc://"))
        .and_then(|rest| rest.split('/').next())
        .ok_or("unsupported session URL scheme")?;
    let address: SocketAddr = authority
        .parse()
        .map_err(|_| "invalid advertised RTSP authority")?;
    if address.ip() != endpoint.0.ip() || address.port() == 0 {
        return Err("advertised RTSP authority does not match the approved direct route".into());
    }
    Ok(())
}

pub fn pair(endpoint: Endpoint, expected_id: &str, expected_fingerprint: &str) -> Result<()> {
    pair_with_prompt(endpoint, expected_id, expected_fingerprint, None)
}

pub(super) fn pair_with_prompt(endpoint: Endpoint, expected_id: &str, expected_fingerprint: &str,
    display: Option<&dyn Fn(&str)>) -> Result<()> {
    let expected = hex::decode(expected_fingerprint.replace(':', ""))?;
    if expected.len() != 32 {
        return Err(
            "expected the independently verified SHA-256 server certificate fingerprint".into(),
        );
    }
    pair_inner(endpoint, Some((expected_id, &expected)), display)
}

/// Obtain the candidate ID from serverinfo. Only the PIN challenge plus the
/// signed server proof authenticate the candidate certificate, not the probe.
pub fn pair_with_host_pin(endpoint: Endpoint, display: Option<&dyn Fn(&str)>) -> Result<()> {
    pair_inner(endpoint, None, display)
}

fn pair_inner(endpoint: Endpoint, verified: Option<(&str, &[u8])>, display: Option<&dyn Fn(&str)>) -> Result<()> {
    let path = profile(endpoint)?;
    let directory = path.parent().ok_or("invalid profile path")?;
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.recursive(true).create(directory)?;
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir() {
        return Err("invalid profile directory".into());
    }
    #[cfg(unix)]
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err("pairing directory must be private (mode 0700)".into());
    }
    let mut opts = fs::OpenOptions::new();
    #[cfg(unix)]
    opts.mode(0o600);
    let lock = opts
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.try_lock()?;
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            return Err(
                "a pairing profile already exists and was left intact; use list to verify it"
                    .into(),
            );
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let pending_path = path.with_extension("pending");
    let server = endpoint.probe()?;
    // An empty expected digest in the private pending record denotes PIN mode;
    // an explicit fingerprint already saved for this host still takes precedence.
    let (expected_id, expected) = verified.unwrap_or((&server.id, &[]));
    if expected_id.is_empty()
        || expected_id.len() > 128
        || !expected_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err("invalid host ID".into());
    }
    if server.id != expected_id || server.https_port == 0 {
        return Err("advertised server ID or HTTPS port rejected".into());
    }
    server.require_idle()?;
    let major: u32 = server
        .version
        .split('.')
        .next()
        .ok_or("missing server version")?
        .parse()?;
    if major < 7 {
        return Err("this slice supports SHA-256 GameStream pairing (server generation 7+)".into());
    }

    let mut pending = Pending::open(&pending_path, endpoint, expected_id, expected)?;

    if let Some(cert) = pending.host_cert.as_ref() {
        let recovered = Paired {
            endpoint,
            host_id: expected_id.into(),
            https_port: server.https_port,
            identity: Identity {
                id: pending.identity.id.clone(),
                cert: pending.identity.cert.clone(),
                key: pending.identity.key.clone(),
            },
            host_cert: cert.clone(),
        };
        if recovered.server().is_ok() {
            return Pending::promote(path, &pending_path, &recovered);
        }
    }

    let device = crate::application().id;
    let prompt = PinPrompt {
        display,
        pin: format!("{:04}", u32::from_be_bytes(random()?) % 10_000),
        shown: Cell::new(false),
    };
    let salt = random::<16>()?;
    let key = sha256(&[&salt, prompt.pin.as_bytes()])?;
    let first = request(
        endpoint.0,
        None,
        &pending.identity.id,
        "pair",
        &format!(
            "devicename={device}&updateState=1&phrase=getservercert&salt={}&clientcert={}",
            hex::encode(salt),
            hex::encode(pending.identity.cert.to_pem()?)
        ),
        RequestWait::Pairing(&prompt),
        None,
    )
    .and_then(|xml| pair_field(&xml, "plaincert"))
    .map_err(pair_request_error)?;
    let cert = X509::from_pem(&first)?;
    let expected = &pending.fingerprint;
    if !expected.is_empty() && !memcmp::eq(&cert.digest(MessageDigest::sha256())?, expected) {
        return Err("server certificate does not match the approved fingerprint".into());
    }
    if let Some(previous) = &pending.host_cert {
        if previous.to_der()? != cert.to_der()? {
            return Err(
                "server certificate changed since the previous authenticated pairing attempt"
                    .into(),
            );
        }
    }
    let identity = &pending.identity;
    let plain = |query: &str, timeout: Duration| {
        let query = format!("devicename={device}&updateState=1&{query}");
        request(
            endpoint.0,
            None,
            &identity.id,
            "pair",
            &query,
            timeout,
            None,
        )
        .map_err(pair_request_error)
    };

    let challenge = random::<16>()?;
    let encrypted = crypt(Mode::Encrypt, &key[..16], &challenge)?;
    let second = plain(
        &format!("clientchallenge={}", hex::encode(encrypted)),
        TIMEOUT,
    )?;
    let decrypted = crypt(
        Mode::Decrypt,
        &key[..16],
        &pair_field(&second, "challengeresponse")?,
    )?;
    if decrypted.len() != 48 {
        return Err("invalid server challenge response length".into());
    }
    let secret = random::<16>()?;
    let response = sha256(&[
        &decrypted[32..],
        identity.cert.signature().as_slice(),
        &secret,
    ])?;
    let response = crypt(Mode::Encrypt, &key[..16], &response)?;
    let third = plain(
        &format!("serverchallengeresp={}", hex::encode(response)),
        TIMEOUT,
    )?;
    let proof = pair_field(&third, "pairingsecret")?;
    if proof.len() <= 16 {
        return Err("invalid server pairing proof".into());
    }
    let (server_secret, signature) = proof.split_at(16);
    let server_key = cert.public_key()?;
    let mut verifier = Verifier::new(MessageDigest::sha256(), &server_key)?;
    verifier.update(server_secret)?;
    let expected_reply = sha256(&[&challenge, cert.signature().as_slice(), server_secret])?;
    if !verifier.verify(signature)? || !memcmp::eq(&decrypted[..32], &expected_reply) {
        return Err("server pairing proof failed; verify the PIN and host".into());
    }

    // Save the peer certificate for recovery only after the host has proved
    // both possession of its private key and knowledge of this attempt's PIN.
    pending.host_cert = Some(cert.clone());
    pending.save(&pending_path, endpoint, expected_id, expected, true)?;
    let mut signer = Signer::new(MessageDigest::sha256(), &identity.key)?;
    signer.update(&secret)?;
    let mut proof = secret.to_vec();
    proof.extend(signer.sign_to_vec()?);
    let fourth = plain(
        &format!("clientpairingsecret={}", hex::encode(proof)),
        TIMEOUT,
    )?;
    require_pair(&document(&fourth)?)?;

    let paired = Paired {
        endpoint,
        host_id: expected_id.into(),
        https_port: server.https_port,
        identity: pending.identity,
        host_cert: cert,
    };
    let fifth = paired.secure(
        "pair",
        &format!("devicename={device}&updateState=1&phrase=pairchallenge"),
        TIMEOUT,
        None,
    )?;
    require_pair(&document(&fifth)?)?;
    paired.server()?;
    Pending::promote(path, &pending_path, &paired)?;
    prompt.shown.set(false);
    Ok(())
}

fn pair_request_error(
    error: Box<dyn std::error::Error + Send + Sync>,
) -> Box<dyn std::error::Error + Send + Sync> {
    if error
        .downcast_ref::<HostStatus>()
        .is_some_and(|status| status.code == 429)
    {
        return "host declined the pairing request (429). Let its outstanding request expire, then retry pairing with the same host and use the newly displayed PIN".into();
    }
    if error.downcast_ref::<io::Error>().is_some_and(|err| {
        matches!(
            err.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        )
    }) {
        return "pairing response timed out. The pending client identity was retained. Retry explicitly when the host can accept a request, then use the newly displayed PIN".into();
    }
    error
}

fn profile(endpoint: Endpoint) -> Result<PathBuf> {
    Ok(crate::storage::pairing_root()?
        .join(format!("{}_{}.pair", endpoint.0.ip(), endpoint.0.port())))
}

pub(crate) fn document(xml: &str) -> Result<Document<'_>> {
    document_status(xml, "200")
}
fn document_status<'a>(xml: &'a str, status: &str) -> Result<Document<'a>> {
    let doc = Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            nodes_limit: 8192,
            ..Default::default()
        },
    )?;
    let root = doc.root_element();
    if !root.has_tag_name("root") || root.attribute("status_code") != Some(status) {
        return Err(HostStatus {
            source: "GameStream",
            code: root
                .attribute("status_code")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
        }
        .into());
    }
    Ok(doc)
}

fn power_field<'a>(root: Node<'a, '_>, name: &str) -> Option<&'a str> {
    let mut nodes = root.children().filter(|n| n.has_tag_name(name));
    let node = nodes.next()?;
    if nodes.next().is_some() || node.children().any(|n| n.is_element()) {
        return None;
    }
    node.text()
}
fn power_advertised(root: Node<'_, '_>) -> bool {
    ["PowerActionVersion", "SleepSupported", "SleepAllowed"]
        .iter()
        .all(|k| power_field(root, k) == Some("1"))
}
fn sleep_token(xml: &str) -> Result<String> {
    let doc = document(xml)?;
    let root = doc.root_element();
    let token = power_field(root, "SleepToken").unwrap_or("");
    if !power_advertised(root)
        || power_field(root, "SleepAvailable") != Some("1")
        || power_field(root, "SleepActiveSessionPolicy") != Some("idle-only")
        || token.len() != 64
        || !token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("host cannot sleep now; check permissions and end active sessions".into());
    }
    Ok(token.to_owned())
}
fn optional<'a>(root: Node<'a, '_>, name: &str) -> Option<&'a str> {
    root.children()
        .find(|n| n.has_tag_name(name))
        .and_then(|n| n.text())
        .map(str::trim)
}

pub(crate) fn field<'a>(root: Node<'a, '_>, name: &str) -> Result<&'a str> {
    optional(root, name)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing field {name}").into())
}

fn require_pair(doc: &Document<'_>) -> Result<()> {
    if field(doc.root_element(), "paired")? != "1" {
        return Err("host declined the pairing stage".into());
    }
    Ok(())
}

fn pair_field(xml: &str, name: &str) -> Result<Vec<u8>> {
    let doc = document(xml)?;
    require_pair(&doc)?;
    Ok(hex::decode(field(doc.root_element(), name)?)?)
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    rand_bytes(&mut bytes)?;
    Ok(bytes)
}

fn random_hex<const N: usize>() -> Result<String> {
    Ok(hex::encode(random::<N>()?))
}

fn sha256(parts: &[&[u8]]) -> Result<Vec<u8>> {
    Ok(hash(MessageDigest::sha256(), &parts.concat())?.to_vec())
}

fn crypt(mode: Mode, key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    if data.len() > 64 || !data.len().is_multiple_of(16) {
        return Err("invalid pairing cipher block length".into());
    }
    let mut crypter = Crypter::new(Cipher::aes_128_ecb(), mode, key, None)?;
    crypter.pad(false);
    let mut out = vec![0; data.len() + 16];
    let written = crypter.update(data, &mut out)?;
    let end = crypter.finalize(&mut out[written..])?;
    out.truncate(written + end);
    Ok(out)
}

fn request<'a>(
    addr: SocketAddr,
    tls: Option<(&Identity, &X509)>,
    uid: &str,
    command: &str,
    query: &str,
    wait: impl Into<RequestWait<'a>>,
    cancellation: Option<&Cancellation>,
) -> Result<String> {
    Ok(String::from_utf8(request_bytes(
        addr,
        tls,
        uid,
        command,
        query,
        wait,
        cancellation,
    )?)?)
}

fn request_bytes<'a>(
    addr: SocketAddr,
    tls: Option<(&Identity, &X509)>,
    uid: &str,
    command: &str,
    query: &str,
    wait: impl Into<RequestWait<'a>>,
    cancellation: Option<&Cancellation>,
) -> Result<Vec<u8>> {
    http_bytes(
        addr,
        tls,
        uid,
        command,
        query,
        wait,
        cancellation,
        HttpOp::Read,
    )
}
enum HttpOp<'a> {
    Extension(routes::Exchange<'a>),
    Read,
    ConfirmedSleep,
    UdpProbe(&'a mut dyn FnMut(u16) -> Result<()>),
}

fn pinned_tls(
    tcp: TcpStream,
    addr: SocketAddr,
    identity: &Identity,
    pinned: &X509,
) -> Result<openssl::ssl::SslStream<TcpStream>> {
    let mut builder = SslConnector::builder(SslMethod::tls_client())?;
    builder.set_certificate(&identity.cert)?;
    builder.set_private_key(&identity.key)?;
    builder.set_min_proto_version(Some(openssl::ssl::SslVersion::TLS1_2))?;
    let expected = pinned.to_der()?;
    // GameStream uses a self-issued server certificate. Its complete DER
    // identity, approved during pairing, is our trust anchor.
    builder.set_verify_callback(SslVerifyMode::PEER, move |_, ctx| {
        ctx.error_depth() == 0
            && ctx
                .current_cert()
                .and_then(|cert| cert.to_der().ok())
                .is_some_and(|der| der == expected)
    });
    let mut configuration = builder.build().configure()?;
    configuration.set_verify_hostname(false);
    configuration
        .connect(&addr.ip().to_string(), tcp)
        .map_err(|_| "pinned TLS handshake failed (certificate mismatch or connectivity)".into())
}

fn http_bytes<'a>(
    addr: SocketAddr,
    tls: Option<(&Identity, &X509)>,
    uid: &str,
    command: &str,
    query: &str,
    wait: impl Into<RequestWait<'a>>,
    cancellation: Option<&Cancellation>,
    operation: HttpOp<'_>,
) -> Result<Vec<u8>> {
    if cancellation.is_some_and(Cancellation::stopped) {
        return Err("session stopped before HTTP request".into());
    }
    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    let _tracked = cancellation.map(|stop| stop.track(&tcp)).transpose()?;
    let wait = wait.into();
    let timeout = match wait {
        RequestWait::Standard(timeout) => timeout,
        RequestWait::Pairing(_) => PIN_WAIT,
    };
    tcp.set_read_timeout(Some(timeout))?;
    tcp.set_write_timeout(Some(TIMEOUT))?;
    let query = if query.is_empty() {
        String::new()
    } else {
        format!("&{query}")
    };
    if query.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return Err("invalid GameStream query parameters".into());
    }
    let method = match &operation {
        HttpOp::Extension(x) if tls.is_some() => x.method,
        HttpOp::Read => "GET",
        HttpOp::UdpProbe(_) if tls.is_some() && command == "pyrowave-udp-probe" => "GET",
        HttpOp::ConfirmedSleep if tls.is_some() && command == "power-actions/v1/sleep" => "POST",
        _ => return Err("sleep requires pinned HTTPS".into()),
    };
    let content_length = if let HttpOp::Extension(x) = &operation {
        x.headers.as_str()
    } else if matches!(operation, HttpOp::ConfirmedSleep) {
        "Content-Length: 0\r\n"
    } else {
        ""
    };
    let raw = format!(
        "{method} /{command}?uniqueid={uid}&uuid={}{query} HTTP/1.1\r\nHost: {addr}\r\n{content_length}Connection: close\r\n\r\n",
        random_hex::<16>()?
    );
    if let Some((identity, pinned)) = tls {
        let mut connection = pinned_tls(tcp, addr, identity, pinned)?;
        connection.write_all(raw.as_bytes())?;
        match operation {
            HttpOp::Extension(mut x) => {
                if let Some(t) = x.transfer.as_mut() {
                    let n = io::copy(&mut t.input.by_ref().take(x.length), &mut connection)?;
                    if n != x.length {
                        return Err("short transfer input".into());
                    }
                } else {
                    connection.write_all(&x.body)?;
                }
                read_response(connection, 0, None, x.limit, Some(x))
            }
            HttpOp::UdpProbe(announced) => read_http_response(connection, 200, Some(announced), MAX_HTTP),
            HttpOp::ConfirmedSleep => read_http_status(connection, 202),
            HttpOp::Read if command == "appasset" => read_http_response(connection, 200, None, MAX_COVER),
            HttpOp::Read => read_http_status(connection, 200),
        }
    } else {
        tcp.write_all(raw.as_bytes())?;
        match wait {
            RequestWait::Standard(_) => read_http(tcp),
            RequestWait::Pairing(prompt) => {
                prompt.show();
                read_http(PinResponse {
                    socket: tcp,
                    deadline: Instant::now() + PIN_WAIT,
                })
            }
        }
    }
}

fn read_http(reader: impl Read) -> Result<Vec<u8>> {
    read_http_status(reader, 200)
}
fn read_http_status(reader: impl Read, status: u16) -> Result<Vec<u8>> {
    read_http_response(reader, status, None, MAX_HTTP)
}
fn read_http_response(
    reader: impl Read,
    status: u16,
    announced: Option<&mut dyn FnMut(u16) -> Result<()>>,
    limit: usize,
) -> Result<Vec<u8>> {
    read_response(reader, status, announced, limit as u64, None)
}
fn read_response(
    reader: impl Read,
    status: u16,
    announced: Option<&mut dyn FnMut(u16) -> Result<()>>,
    limit: u64,
    extension: Option<routes::Exchange<'_>>,
) -> Result<Vec<u8>> {
    let mut reader = BufReader::new(reader);
    let mut header = Vec::new();
    let mut body = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        if reader
            .by_ref()
            .take((16385 - header.len()) as u64)
            .read_until(b'\n', &mut header)?
            == 0
            || header.len() > 16 * 1024
        {
            return Err("invalid HTTP response header".into());
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut response = httparse::Response::new(&mut headers);
    if !response.parse(&header)?.is_complete() {
        return Err("incomplete HTTP response".into());
    }
    for name in ["Content-Length", "Transfer-Encoding"] {
        if response
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(name))
            .count()
            > 1
        {
            return Err("ambiguous HTTP body length".into());
        }
    }
    let mut transfer = None;
    if let Some(x) = extension {
        let reply = x.reply;
        transfer = x.transfer;
        reply.status = response
            .code
            .filter(|s| matches!(s,200..=299|400..=599) || x.conditional && *s == 304)
            .ok_or("unexpected peer status or redirect")?;
        for key in x.response_headers {
            let mut vals = response
                .headers
                .iter()
                .filter(|h| h.name.eq_ignore_ascii_case(key));
            if let Some(h) = vals.next()
                && vals.next().is_none()
                && h.value.len() <= 512
                && h.value.iter().all(|b| b.is_ascii_graphic() || *b == b' ')
            {
                reply
                    .headers
                    .insert(key.clone(), str::from_utf8(h.value)?.to_owned());
            }
        }
        for (key, dest) in [
            ("ETag", &mut reply.etag),
            ("Content-Range", &mut reply.range),
            ("Content-Type", &mut reply.content_type),
        ] {
            let mut values = response
                .headers
                .iter()
                .filter(|h| h.name.eq_ignore_ascii_case(key));
            if let Some(h) = values.next()
                && values.next().is_none()
                && h.value.len() <= 256
                && h.value.iter().all(|v| !v.is_ascii_control())
            {
                *dest = str::from_utf8(h.value).ok().map(str::to_owned)
            }
        }
        if let Some(t) = &mut transfer {
            serde_json::to_writer(&mut t.output, reply)?;
            t.output.write_all(b"\n")?;
        }
        if matches!(reply.status, 204 | 304) {
            return Ok(body);
        }
    } else if response.code != Some(status) {
        return Err(HostStatus {
            source: "HTTP",
            code: response.code.unwrap_or(0),
        }
        .into());
    }
    let header_value = |name: &str| {
        response
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| str::from_utf8(h.value))
            .transpose()
    };
    if let Some(announced) = announced {
        let port = header_value("X-PyroWave-Udp-Port")?
            .ok_or("host did not announce a UDP probe port")?
            .parse::<u16>()?;
        if port < 1024 {
            return Err("invalid UDP probe port".into());
        }
        announced(port)?;
    }
    // Bound the decoded entity independently of chunk framing. A transfer
    // writes length-prefixed records so truncated streams never look complete.
    let mut remaining = limit;
    let mut copy = |r: &mut dyn Read, length: Option<u64>| -> Result<()> {
        let mut pending = length.unwrap_or(u64::MAX);
        if length.is_some_and(|n| n > remaining) {
            return Err("oversized HTTP body".into());
        }
        let mut buf = [0; 16384];
        while pending > 0 {
            // One extra byte detects an overrun on a close-delimited reply.
            let size = pending.min(buf.len() as u64).min(remaining.saturating_add(1)) as usize;
            let n = r.read(&mut buf[..size])?;
            if n == 0 {
                if length.is_some() {
                    return Err("truncated HTTP body".into());
                }
                break;
            }
            remaining = remaining.checked_sub(n as u64).ok_or("oversized HTTP body")?;
            pending -= n as u64;
            if let Some(t) = &mut transfer {
                t.output.write_all(&(n as u32).to_be_bytes())?;
                t.output.write_all(&buf[..n])?;
            } else {
                body.extend_from_slice(&buf[..n]);
            }
        }
        Ok(())
    };
    if let Some(encoding) = header_value("Transfer-Encoding")? {
        if !encoding.eq_ignore_ascii_case("chunked") || header_value("Content-Length")?.is_some() {
            return Err("unsupported transfer encoding".into());
        }
        loop {
            let mut line = String::new();
            reader.by_ref().take(1025).read_line(&mut line)?;
            if line.len() > 1024 || !line.ends_with("\r\n") {
                return Err("invalid chunk header".into());
            }
            let len = u64::from_str_radix(line.trim_end().split(';').next().unwrap_or(""), 16)?;
            if len == 0 {
                // Require the final blank line even on a close-delimited socket.
                let mut trailers = Vec::new();
                loop {
                    let n = reader
                        .by_ref()
                        .take((16385 - trailers.len()) as u64)
                        .read_until(b'\n', &mut trailers)?;
                    if n == 0 || trailers.len() > 16384 || !trailers.ends_with(b"\r\n") {
                        return Err("invalid HTTP trailers".into());
                    }
                    if n == 2 {
                        break;
                    }
                }
                break;
            }
            copy(&mut reader, Some(len))?;
            let mut delimiter = [0; 2];
            reader.read_exact(&mut delimiter)?;
            if &delimiter != b"\r\n" {
                return Err("invalid HTTP chunk terminator".into());
            }
        }
    } else {
        copy(
            &mut reader,
            header_value("Content-Length")?
                .map(str::parse)
                .transpose()?,
        )?;
    }
    Ok(body)
}

#[cfg(test)]
pub(crate) mod protocol_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::ssl::SslAcceptor;
    use std::{net::TcpListener, sync::mpsc, thread};

    #[test]
    fn legacy_pyrowave_needs_a_paired_extension_and_excludes_v3() {
        let server = |paired, fields: &str| Server::parse(&format!(
            "<root status_code=\"200\"><hostname>test</hostname><uniqueid>test</uniqueid>\
             <state>SUNSHINE_SERVER_FREE</state><currentgame>0</currentgame>\
             <appversion>7.1.431.-1</appversion><PairStatus>{paired}</PairStatus>\
             <ServerCodecModeSupport>8388609</ServerCodecModeSupport>{fields}</root>"
        )).unwrap().legacy_pyrowave;
        let legacy = "<PyroWaveWireBudgetVersion>1</PyroWaveWireBudgetVersion>";
        assert!(!server(1, ""));
        assert!(!server(0, legacy));
        assert!(server(1, legacy));
        assert!(!server(1, &format!("{legacy}<VibeshinePairedSessionControl>1</VibeshinePairedSessionControl>")));
    }

    #[test]
    fn serverinfo_activity_rejects_inconsistent_state_and_app_pairs() {
        let mut server = Server::parse(concat!(
            "<root status_code=\"200\"><hostname>fixture</hostname><uniqueid>fixture</uniqueid>",
            "<state>SUNSHINE_SERVER_FREE</state><currentgame>0</currentgame>",
            "<appversion>7.1.431.0</appversion><PairStatus>1</PairStatus></root>"
        ))
        .unwrap();
        assert_eq!(server.activity(), Activity::Idle);
        assert_eq!(server.session_action(25, None).unwrap(), SessionAction::Launch);
        assert!(server.session_action(25, Some(true)).is_err());
        server.app = 25;
        assert_eq!(server.activity(), Activity::Undetermined);
        assert!(server.session_action(25, Some(true)).is_err());
        server.state = "SUNSHINE_SERVER_BUSY".into();
        assert_eq!(server.activity(), Activity::ReportedApp);
        for (extension, expected) in [(false, SessionAction::Resume), (true, SessionAction::ResumePaired)] {
            server.paired_session_control = extension;
            assert_eq!(server.session_action(25, Some(true)).unwrap(), expected);
            assert!(server.session_action(25, Some(false)).is_err());
            assert!(server.session_action(26, Some(true)).is_err());
        }
        server.app = 0;
        assert_eq!(server.activity(), Activity::Undetermined);
        assert!(server.session_action(25, None).is_err());
    }

    #[test]
    fn only_extended_resume_sends_the_paired_app_precondition() {
        let query = "appid=25&rikeyid=50";
        for (action, route, result, expected) in [
            (SessionAction::Launch, "launch", "gamesession", query),
            (SessionAction::Resume, "resume", "resume", query),
            (SessionAction::ResumePaired, "resume", "resume", "appid=25&rikeyid=50&pairedSessionApp=25"),
        ] {
            assert_eq!(action.request(25, query.to_owned()), (route, result, expected.to_owned()));
        }
    }

    #[test]
    fn pending_pin_approval_is_separate_from_explicit_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.pending");
        let endpoint = Endpoint::parse("192.0.2.1").unwrap();
        let peer = Identity::new().unwrap().cert;
        let fingerprint = peer.digest(MessageDigest::sha256()).unwrap();
        let mut pending = Pending::open(&path, endpoint, "test-host", &[]).unwrap();
        assert!(Pending::open(&path, endpoint, "test-host", &fingerprint).is_err());
        assert!(Pending::open(&path, endpoint, "other-host", &[]).is_err());
        pending.host_cert = Some(peer.clone());
        pending
            .save(&path, endpoint, "test-host", &[], true)
            .unwrap();
        let retry = Pending::open(&path, endpoint, "test-host", &[]).unwrap();
        assert_eq!(
            retry.host_cert.unwrap().to_der().unwrap(),
            peer.to_der().unwrap()
        );
        assert_eq!(retry.identity.id, pending.identity.id);
    }

    #[test]
    fn pending_identity_is_stable_private_and_bound_to_approval() {
        let directory = tempfile::tempdir().unwrap();
        let pending_path = directory.path().join("host.pending");
        let profile_path = directory.path().join("host.pair");
        let endpoint = Endpoint::parse("192.0.2.1").unwrap();
        let host = Identity::new().unwrap();
        let fingerprint = host.cert.digest(MessageDigest::sha256()).unwrap();
        let original = Pending::open(&pending_path, endpoint, "test-host", &fingerprint).unwrap();
        let retry = Pending::open(&pending_path, endpoint, "test-host", &fingerprint).unwrap();
        assert_eq!(original.identity.id, retry.identity.id);
        assert_eq!(
            original.identity.cert.to_der().unwrap(),
            retry.identity.cert.to_der().unwrap()
        );
        let original_key = original.identity.key.private_key_to_der().unwrap();
        assert!(retry.identity.key.private_key_to_der().unwrap() == original_key);
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&pending_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!profile_path.exists());
        assert!(Pending::open(&pending_path, endpoint, "another-host", &fingerprint).is_err());
        assert!(Pending::open(&pending_path, endpoint, "test-host", &[0; 32]).is_err());
        assert_eq!(
            Pending::open(&pending_path, endpoint, "test-host", &[])
                .unwrap()
                .fingerprint,
            fingerprint.as_ref()
        );
        assert!(
            Pending::open(
                &pending_path,
                Endpoint::parse("192.0.2.2").unwrap(),
                "test-host",
                &fingerprint
            )
            .is_err()
        );

        let mut retry = retry;
        retry.host_cert = Some(host.cert.clone());
        retry
            .save(&pending_path, endpoint, "test-host", &fingerprint, true)
            .unwrap();
        let retry = Pending::open(&pending_path, endpoint, "test-host", &fingerprint).unwrap();
        assert_eq!(
            retry.host_cert.as_ref().unwrap().to_der().unwrap(),
            host.cert.to_der().unwrap()
        );
        assert_eq!(retry.identity.id, original.identity.id);
        assert!(!profile_path.exists());

        // The final profile cannot be overwritten, even if created between checking and saving.
        fs::write(&profile_path, b"existing profile").unwrap();
        let paired = Paired {
            endpoint,
            host_id: "test-host".into(),
            https_port: 47984,
            identity: retry.identity,
            host_cert: retry.host_cert.unwrap(),
        };
        assert!(Pending::promote(profile_path.clone(), &pending_path, &paired).is_err());
        assert_eq!(fs::read(&profile_path).unwrap(), b"existing profile");
        assert!(pending_path.exists());
    }

    #[test]
    fn transfers_require_complete_unambiguous_framing() {
        let chunked = |body: &str| {
            let text = format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{body}");
            read_http_response(text.as_bytes(), 200, None, 3)
        };
        assert_eq!(
            chunked("1\r\nA\r\n2\r\nBC\r\n0\r\nX-Final: yes\r\n\r\n").unwrap(),
            b"ABC"
        );
        for bad in [
            "0\r\n",
            "3\r\nAB",
            "4\r\nABCD\r\n0\r\n\r\n",
            "1\r\nA\n\n0\r\n\r\n",
        ] {
            assert!(chunked(bad).is_err());
        }
        for headers in [
            "Content-Length: 4",
            "Content-Length: 1\r\nContent-Length: 2",
        ] {
            assert!(
                read_http(format!("HTTP/1.1 200 OK\r\n{headers}\r\n\r\nAB").as_bytes()).is_err()
            );
        }
    }

    #[test]
    fn streamed_replies_count_full_width_lengths_without_reserving_the_body() {
        let complete = b"HTTP/1.1 200 OK\r\n\r\nabc";
        assert_eq!(
            read_response(&complete[..], 200, None, u64::MAX, None).unwrap(),
            b"abc"
        );
        for framing in [
            "Content-Length: 4294967297\r\n\r\n",
            "Transfer-Encoding: chunked\r\n\r\n100000001\r\n",
        ] {
            let reply = format!("HTTP/1.1 200 OK\r\n{framing}a");
            let read = |limit| read_response(reply.as_bytes(), 200, None, limit, None);
            assert_eq!(read(1 << 32).unwrap_err().to_string(), "oversized HTTP body");
            assert_eq!(read(u64::MAX).unwrap_err().to_string(), "truncated HTTP body");
        }
    }

    #[test]
    fn covers_have_a_separate_bounded_body_budget() {
        let len = MAX_HTTP + 1;
        let mut cover = format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n\r\n").into_bytes();
        cover.resize(cover.len() + len, 42);
        assert!(read_http(&cover[..]).is_err());
        assert_eq!(read_http_response(&cover[..], 200, None, MAX_COVER).unwrap().len(), len);
        let too_large = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", MAX_COVER + 1);
        assert!(read_http_response(too_large.as_bytes(), 200, None, MAX_COVER).is_err());
    }

    #[test]
    fn pin_wait_diagnostics_distinguish_host_admission_and_timeout() {
        let http = read_http(&b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n"[..])
            .unwrap_err();
        let xml = document("<root status_code=\"429\"/>").unwrap_err();
        for error in [http, xml] {
            assert!(
                pair_request_error(error)
                    .to_string()
                    .contains("outstanding request expire")
            );
        }
        assert!(
            pair_request_error(Box::new(io::Error::from(io::ErrorKind::WouldBlock)))
                .to_string()
                .contains("pending client identity was retained")
        );
    }

    #[test]
    fn pinned_mtls_rejects_same_name_imposter_before_http() {
        let identity = Identity::new().unwrap();
        let approved = Identity::new().unwrap();
        let imposter = Identity::new().unwrap();
        for (presented, expected_success) in [(&approved, true), (&imposter, false)] {
            let listen = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listen.local_addr().unwrap();
            let mut tls = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server()).unwrap();
            tls.set_certificate(&presented.cert).unwrap();
            tls.set_private_key(&presented.key).unwrap();
            let expected_client = identity.cert.to_der().unwrap();
            tls.set_verify_callback(
                SslVerifyMode::PEER | SslVerifyMode::FAIL_IF_NO_PEER_CERT,
                move |_, ctx| {
                    ctx.error_depth() == 0
                        && ctx
                            .current_cert()
                            .and_then(|cert| cert.to_der().ok())
                            .is_some_and(|der| der == expected_client)
                },
            );
            let server = thread::spawn(move || {
                let (tcp, _) = listen.accept().unwrap();
                tcp.set_read_timeout(Some(TIMEOUT)).unwrap();
                let Ok(mut connection) = tls.build().accept(tcp) else {
                    return false;
                };
                let mut raw = [0; 1024];
                let Ok(len) = connection.read(&mut raw) else {
                    return false;
                };
                if len == 0 {
                    return false;
                }
                assert!(raw[..len].starts_with(b"GET /applist?"));
                connection
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n<ok>")
                    .unwrap();
                true
            });
            let received = request(
                addr,
                Some((&identity, &approved.cert)),
                &identity.id,
                "applist",
                "",
                TIMEOUT,
                None,
            );
            assert_eq!(received.is_ok(), expected_success);
            assert_eq!(server.join().unwrap(), expected_success);
        }
    }

    #[test]
    fn paired_probe_announces_authenticated_port_before_body() {
        let identity = Identity::new().unwrap();
        let approved = Identity::new().unwrap();
        let imposter = Identity::new().unwrap();
        for (presented, expected_success) in [(&approved, true), (&imposter, false)] {
            let listen = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listen.local_addr().unwrap();
            let mut tls = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server()).unwrap();
            tls.set_certificate(&presented.cert).unwrap();
            tls.set_private_key(&presented.key).unwrap();
            let expected_client = identity.cert.to_der().unwrap();
            tls.set_verify_callback(
                SslVerifyMode::PEER | SslVerifyMode::FAIL_IF_NO_PEER_CERT,
                move |_, ctx| {
                    ctx.error_depth() == 0
                        && ctx
                            .current_cert()
                            .and_then(|cert| cert.to_der().ok())
                            .is_some_and(|der| der == expected_client)
                },
            );
            let (send, announced) = mpsc::sync_channel(1);
            let server = thread::spawn(move || {
                let (tcp, _) = listen.accept().unwrap();
                tcp.set_read_timeout(Some(TIMEOUT)).unwrap();
                let Ok(mut connection) = tls.build().accept(tcp) else {
                    return false;
                };
                let mut raw = String::new();
                if BufReader::new(&mut connection)
                    .read_line(&mut raw)
                    .ok()
                    .unwrap_or(0)
                    == 0
                {
                    return false;
                }
                assert!(raw.starts_with("GET /pyrowave-udp-probe?"));
                connection.write_all(b"HTTP/1.1 200 OK\r\nX-PyroWave-Udp-Port: 1234\r\nContent-Length: 4\r\n\r\n").unwrap();
                assert_eq!(announced.recv_timeout(TIMEOUT).unwrap(), 1234);
                connection.write_all(b"<ok>").unwrap();
                true
            });
            let mut called = false;
            let stop = Cancellation::default();
            let received = http_bytes(
                addr,
                Some((&identity, &approved.cert)),
                &identity.id,
                "pyrowave-udp-probe",
                "handshake=1",
                TIMEOUT,
                Some(&stop),
                HttpOp::UdpProbe(&mut |port| {
                    called = true;
                    send.send(port)?;
                    Ok(())
                }),
            );
            assert_eq!(received.is_ok(), expected_success);
            assert_eq!(called, expected_success);
            assert_eq!(server.join().unwrap(), expected_success);
        }
    }

    #[test]
    fn cancellation_closes_http_socket_and_can_repeat() {
        let listen = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listen.local_addr().unwrap();
        let cancellation = Cancellation::default();
        let (sent, waiting) = mpsc::sync_channel(1);
        thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (mut stream, _) = listen.accept().unwrap();
                stream.set_read_timeout(Some(TIMEOUT)).unwrap();
                let mut req = [0; 1024];
                assert!(stream.read(&mut req).unwrap() > 0);
                sent.send(()).unwrap();
                assert_eq!(stream.read(&mut req).unwrap(), 0);
            });
            let client = scope.spawn(|| {
                request(
                    addr,
                    None,
                    "test",
                    "serverinfo",
                    "",
                    TIMEOUT,
                    Some(&cancellation),
                )
            });
            waiting.recv_timeout(TIMEOUT).unwrap();
            let stopping = Instant::now();
            cancellation.stop();
            cancellation.stop();
            assert!(client.join().unwrap().is_err());
            assert!(stopping.elapsed() < Duration::from_secs(2));
            server.join().unwrap();
        });
    }

    #[test]
    fn session_route_and_busy_host_fail_closed() {
        let endpoint = Endpoint::parse("192.0.2.1").unwrap();
        assert!(validate_session_url("rtspenc://192.0.2.1:48010/live", endpoint).is_ok());
        for url in [
            "rtsp://192.0.2.2:48010",
            "rtsp://192.0.2.1:0",
            "rtsp://192.0.2.1:48010@192.0.2.2",
            "https://192.0.2.1:48010",
        ] {
            assert!(validate_session_url(url, endpoint).is_err());
        }
        let mut server = Server::parse(concat!(
            "<root status_code=\"200\"><hostname>Test</hostname>",
            "<uniqueid>test</uniqueid><state>SUNSHINE_SERVER_BUSY</state>",
            "<currentgame>0</currentgame><appversion>7.1.431.-1</appversion>",
            "<PairStatus>1</PairStatus></root>"
        ))
        .unwrap();
        assert!(server.require_idle().is_err());
        server.state = "SUNSHINE_SERVER_FREE".into();
        server.app = 1;
        assert!(server.require_idle().is_err());
    }
}
