use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

use aws_lc_rs::{
    cipher::*,
    rand::{self, SystemRandom},
    signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair},
};
use data_encoding::HEXLOWER;
use rcgen::{CertificateParams, KeyPair};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{aws_lc_rs::default_provider, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime, pem::PemObject},
};
use streaming_host_network_reporting::ReasonCode;
use streaming_host_services::{
    Decision, MemoryAuditRecorder, NetworkHost, PluginNetworkGrants, StderrEmergencyLog, TargetKind,
};
use x509_cert::{
    Certificate,
    der::{Decode, EncodePem, pem::LineEnding},
};

use super::*;

use streaming_host_sdk::state::{ProtectedStateStore, StateError, StateResult};

#[derive(Default)]
pub(super) struct TestVault(std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>);
impl ProtectedStateStore for TestVault {
    fn get_secret(&self, key: &str) -> StateResult<Option<Vec<u8>>> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }
    fn compare_exchange_secret(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        value: Option<&[u8]>,
    ) -> StateResult<()> {
        let mut records = self.0.lock().unwrap();
        if records.get(key).map(Vec::as_slice) != expected {
            return Err(StateError::Conflict);
        }
        match value {
            Some(bytes) => {
                records.insert(key.into(), bytes.into());
            }
            None => {
                records.remove(key);
            }
        }
        Ok(())
    }
}
pub(super) struct Database(pub(super) PathBuf, TestVault);
impl Database {
    #[cfg(any(target_os = "macos", all(windows, target_arch = "x86_64")))]
    pub(super) fn capture_pairing(&self) -> Pairing {
        Pairing::open_with_protected(&self.0, &self.1, |_| {
            panic!("capture fixture unexpectedly requested pair approval")
        })
        .unwrap()
    }

    pub(super) fn new() -> Self {
        let mut random = [0; 16];
        rand::fill(&mut random).unwrap();
        Self(
            std::env::temp_dir().join(format!(
                "vibeshine-pair-{}.sqlite",
                HEXLOWER.encode(&random)
            )),
            TestVault::default(),
        )
    }
}
impl Drop for Database {
    fn drop(&mut self) {
        // A retiring worker can still own the last SQLite connection. If
        // this fixture unlinks its database first, SQLite may leave the WAL
        // and shared-memory index behind. Clean only this random test name.
        if std::fs::remove_file(&self.0).is_ok() {
            for suffix in ["sqlite-wal", "sqlite-shm", "sqlite-journal"] {
                let _ = std::fs::remove_file(self.0.with_extension(suffix));
            }
        }
    }
}

#[test]
fn disposable_pairing_removes_its_own_sidecars() {
    let db = Database::new();
    let files = ["sqlite", "sqlite-wal", "sqlite-shm", "sqlite-journal"]
        .map(|extension| db.0.with_extension(extension));
    for path in &files {
        std::fs::File::create_new(path).unwrap();
    }
    drop(db);
    for path in files {
        assert!(!path.try_exists().unwrap());
    }
}

#[cfg(moonlight_host)]
pub(super) fn moonlight_pairing_fixture() -> (Database, Arc<Pairing>) {
    let database = Database::new();
    let pairing = Arc::new(apollo::install(
        Pairing::open_with_protected(&database.0, &database.1, |_| {
            panic!("fixture unexpectedly requested pair approval")
        })
        .unwrap()
        .with_session_menu(
            streaming_host_remote_sessions::MODULE_ID,
            streaming_host_remote_sessions::RemoteSessions,
        )
        .unwrap(),
    ));
    (database, pairing)
}

struct Service {
    server: PairingService,
    pairing: Arc<Pairing>,
    approval: mpsc::Receiver<ApprovalRequest>,
    audit: Arc<MemoryAuditRecorder>,
}

impl Service {
    fn open(db: &Database) -> Self {
        Self::configure(db, |pairing| pairing)
    }

    fn configure(db: &Database, configure: impl FnOnce(Pairing) -> Pairing) -> Self {
        Self::minimal(db, |pairing| {
            configure(
                pairing
                    .with_session_menu(
                        streaming_host_remote_sessions::MODULE_ID,
                        streaming_host_remote_sessions::RemoteSessions,
                    )
                    .unwrap(),
            )
        })
    }

    fn minimal(db: &Database, configure: impl FnOnce(Pairing) -> Pairing) -> Self {
        let (tx, approval) = mpsc::channel();
        let pairing = Arc::new(configure(
            Pairing::open_with_protected(&db.0, &db.1, move |request| tx.send(request).unwrap())
                .unwrap(),
        ));
        let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(128).unwrap()));
        let host = NetworkHost::new(audit.clone(), Arc::new(StderrEmergencyLog));
        let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let mut grants = PluginNetworkGrants::default();
        grants.allow_tcp_listen(bind, [Ipv4Addr::LOCALHOST.into()]);
        let network = host.plugin_network(crate::log_owner::core(), grants);
        let server = PairingService::bind(pairing.clone(), host, &network, bind, bind).unwrap();
        Self {
            server,
            pairing,
            approval,
            audit,
        }
    }

    #[cfg(moonlight_host)]
    fn enable_streaming(&mut self) {
        self.pairing
            .config
            .save(
                &serde_json::json!({"pyrowave":false,"hevc_mode":1,"av1_mode":1}),
                false,
                None,
            )
            .unwrap();
        let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let host = NetworkHost::new(self.audit.clone(), Arc::new(StderrEmergencyLog));
        let mut grants = PluginNetworkGrants::default();
        grants.allow_rtsp(bind, [bind.ip()]);
        let network = host.plugin_network("paired-test", grants);
        self.server
            .enable_desktop_streaming(&network, bind)
            .unwrap();
    }

    fn approved(&self, device: &Device, pin: &str) -> String {
        let path = device.hello("test");
        let server = &self.server;
        thread::scope(|scope| {
            let request = scope.spawn(|| http(server, &path));
            let ticket = self
                .approval
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .ticket;
            assert!(!self.pairing.submit_pin(ticket, "123"));
            assert!(self.pairing.submit_pin(ticket, pin));
            assert!(!self.pairing.submit_pin(ticket, pin));
            request.join().unwrap()
        })
    }

    fn assert_denial(&self, reply: &str, reason: ReasonCode) {
        assert!(reply.contains("status_code=\"401\""));
        assert!(reply.contains(reason.as_str()));
        let id = field(reply, "audit_id").parse::<u64>().unwrap();
        let events = self.audit.snapshot().unwrap();
        let entry = events.iter().find(|e| e.id.get() == id).unwrap();
        assert_eq!(entry.target.kind(), TargetKind::Request);
        assert_eq!(entry.condition.reason, reason);
        assert_eq!(entry.decision, Decision::Reject);
    }
}

const SALT: [u8; 16] = [0x26; 16];
const PIN: &str = "0123";
const CONFIRM: &str = "/pair?uniqueid=test&phrase=pairchallenge";

struct Device {
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
}

impl Device {
    fn new() -> Self {
        let key = KeyPair::generate().unwrap();
        let cert = CertificateParams::default()
            .self_signed(&key)
            .unwrap()
            .der()
            .clone();
        Self {
            cert,
            key: key.serialize_der().into(),
        }
    }

    fn hello(&self, id: &str) -> String {
        let pem = Certificate::from_der(&self.cert)
            .unwrap()
            .to_pem(LineEnding::LF)
            .unwrap();
        format!(
            "/pair?uniqueid={id}&phrase=getservercert&salt={}&clientcert={}",
            HEXLOWER.encode(&SALT),
            HEXLOWER.encode(pem.as_bytes())
        )
    }

    fn sign(&self, secret: &[u8]) -> Vec<u8> {
        let key =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, self.key.secret_pkcs8_der())
                .unwrap();
        key.sign(&SystemRandom::new(), secret)
            .unwrap()
            .as_ref()
            .to_vec()
    }
}

#[cfg(moonlight_host)]
fn assert_audited(s: &Service, reply: &str, status: u16, reason: ReasonCode) {
    let audit = if let Some((_, header)) = reply.split_once("X-Vibeshine-Audit: ") {
        assert!(reply.starts_with(&format!("HTTP/1.1 {status} ")), "{reply}");
        header.lines().next().unwrap()
    } else {
        assert!(
            reply.contains(&format!("status_code=\"{status}\"")),
            "{reply}"
        );
        assert!(reply.contains(reason.as_str()), "{reply}");
        field(reply, "audit_id")
    };
    let id: u64 = audit.parse().unwrap();
    let events = s.audit.snapshot().unwrap();
    let event = events.iter().find(|e| e.id.get() == id).unwrap();
    assert_eq!(event.decision, Decision::Reject);
    assert_eq!(event.condition.reason, reason);
    assert_eq!(event.target.kind(), TargetKind::Request);
}

fn field<'a>(xml: &'a str, name: &str) -> &'a str {
    xml.split_once(&format!("<{name}>"))
        .unwrap()
        .1
        .split_once(&format!("</{name}>"))
        .unwrap()
        .0
}

fn exchange(mut wire: impl Read + Write, target: &str) -> String {
    write!(wire, "GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    wire.flush().unwrap();
    let mut reply = String::new();
    wire.read_to_string(&mut reply).unwrap();
    reply
}

fn socket(addr: SocketAddr) -> TcpStream {
    let wire = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).unwrap();
    wire.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    wire
}

fn http(s: &PairingService, target: &str) -> String {
    thread::scope(|scope| {
        let server = scope.spawn(|| s.serve_http().unwrap());
        let response = exchange(socket(s.http_addr()), target);
        server.join().unwrap();
        response
    })
}

// Moonlight pins the certificate received in the first HTTP reply.
#[derive(Debug)]
struct Pin(CertificateDer<'static>);
impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        assert_eq!(leaf, &self.0);
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            msg,
            cert,
            sig,
            &default_provider().signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            msg,
            cert,
            sig,
            &default_provider().signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn https(
    s: &PairingService,
    pin: &CertificateDer<'static>,
    device: Option<&Device>,
    target: &str,
) -> String {
    thread::scope(|scope| {
        let server = scope.spawn(|| s.serve_https().unwrap());
        let response = exchange_tls(s.https_addr(), pin, device, target);
        server.join().unwrap();
        response
    })
}

fn exchange_tls(
    addr: SocketAddr,
    pin: &CertificateDer<'static>,
    device: Option<&Device>,
    target: &str,
) -> String {
    String::from_utf8(exchange_tls_bytes(addr, pin, device, target)).unwrap()
}

fn exchange_tls_bytes(
    addr: SocketAddr,
    pin: &CertificateDer<'static>,
    device: Option<&Device>,
    target: &str,
) -> Vec<u8> {
    request_tls(
        addr,
        pin,
        device,
        format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes(),
    )
}

fn request_tls(
    addr: SocketAddr,
    pin: &CertificateDer<'static>,
    device: Option<&Device>,
    request: &[u8],
) -> Vec<u8> {
    let builder = ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pin(pin.clone())));
    let config = match device {
        Some(d) => builder
            .with_client_auth_cert(vec![d.cert.clone()], d.key.clone_key().into())
            .unwrap(),
        None => builder.with_no_client_auth(),
    };
    let tls = ClientConnection::new(Arc::new(config), "localhost".try_into().unwrap()).unwrap();
    let mut wire = StreamOwned::new(tls, socket(addr));
    if request.starts_with(b"GET /seat-v1/isolated/launch?") {
        wire.sock
            .set_read_timeout(Some(Duration::from_secs(85)))
            .unwrap();
    }
    wire.write_all(request).unwrap();
    wire.flush().unwrap();
    let mut reply = Vec::new();
    wire.read_to_end(&mut reply).unwrap();
    reply
}

#[test]
fn pairing_http_distinguishes_framing_from_read_failure() {
    use std::io;
    use streaming_host_sdk::logging::{Diagnostic, Logger};

    struct FailedRead;
    impl Read for FailedRead {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "private I/O detail",
            ))
        }
    }
    impl Write for FailedRead {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            panic!("transport failure is not a pairing response")
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let db = Database::new();
    let s = Service::open(&db);
    let (send, warnings) = mpsc::channel();
    let logger = Logger::with_diagnostics(move |record| {
        if let Diagnostic::Warning(w) = record {
            send.send(w.clone()).unwrap();
        }
        Ok(())
    });
    let result =
        s.server
            .handler
            .serve_http(Ipv4Addr::LOCALHOST.into(), Box::new(FailedRead), &logger);
    let error = web::complete_connection(&logger, result).unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::InvalidData
    );
    let warning = warnings.try_recv().unwrap();
    assert_eq!(warning.operation, "web.connection");
    assert_eq!(warning.reason, "Connection I/O failed (invalid data)");

    struct FailedWrite(io::Cursor<&'static [u8]>);
    impl Read for FailedWrite {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.0.read(bytes)
        }
    }
    impl Write for FailedWrite {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "private write detail",
            ))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let wire = FailedWrite(io::Cursor::new(b"POST /pair HTTP/1.1\r\n\r\n"));
    let result = s
        .server
        .handler
        .serve_http(Ipv4Addr::LOCALHOST.into(), Box::new(wire), &logger);
    let error = web::complete_connection(&logger, result).unwrap_err();
    let denial = warnings.try_recv().unwrap();
    let connection = warnings.try_recv().unwrap();
    assert!(denial.audit_id.is_some());
    assert_eq!(connection.audit_id, denial.audit_id);
    assert!(connection.reason.contains("HTTP_INVALID_REQUEST"));
    assert!(!format!("{connection:?} {error:?}").contains("private write detail"));
    assert_eq!(
        error
            .source()
            .unwrap()
            .downcast_ref::<io::Error>()
            .unwrap()
            .kind(),
        io::ErrorKind::BrokenPipe
    );

    let web = s.server.start_with_logger(logger).unwrap();
    let mut invalid = socket(web.http_addr());
    invalid
        .write_all(b"POST /pair HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    invalid.read_to_string(&mut response).unwrap();
    assert!(response.contains("status_code=\"400\""));
    let warning = warnings.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(warning.operation, "web.moonlight");
    assert_eq!(warning.reason, "The request framing was invalid");
    let id = field(&response, "audit_id").parse::<u64>().unwrap();
    assert_eq!(warning.audit_id, Some(id));
    let events = s.audit.snapshot().unwrap();
    let refusal = events.iter().find(|event| event.id.get() == id).unwrap();
    assert_eq!(refusal.target.kind(), TargetKind::Request);
    assert_eq!(refusal.condition.reason, ReasonCode::HttpInvalidRequest);
    assert_eq!(refusal.decision, Decision::Reject);
    assert!(
        exchange(socket(web.http_addr()), "/serverinfo").contains("<PairStatus>0</PairStatus>")
    );
    assert!(warnings.try_recv().is_err());
}

#[test]
fn managed_web_workers_serve_discovery_and_tls_during_pin_wait_and_join_on_drop() {
    let db = Database::new();
    let Service {
        server,
        pairing,
        approval,
        audit,
    } = Service::open(&db);
    let web = server.start().unwrap();
    let http = web.http_addr();
    let https = web.https_addr();
    let device = Device::new();
    thread::scope(|scope| {
        let pending = scope.spawn(|| exchange(socket(http), &device.hello("pending")));
        let ticket = approval
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .ticket;
        assert_eq!(
            field(&exchange(socket(http), "/serverinfo"), "HttpsPort"),
            https.port().to_string()
        );
        let reply = exchange_tls(https, &pairing.host.cert, None, "/serverinfo");
        let id = field(&reply, "audit_id").parse::<u64>().unwrap();
        assert!(reply.contains(ReasonCode::AuthInvalid.as_str()));
        assert!(audit.snapshot().unwrap().iter().any(|e| e.id.get() == id
            && e.decision == Decision::Reject
            && e.condition.reason == ReasonCode::AuthInvalid));
        drop(web);
        assert!(pending.join().unwrap().contains("status_code=\"409\""));
        assert!(!pairing.submit_pin(ticket, PIN));
    });
    assert!(TcpStream::connect(http).is_err());
    assert!(TcpStream::connect(https).is_err());
}

fn pair_command(s: &PairingService, name: &str, payload: &[u8]) -> String {
    http(
        s,
        &format!("/pair?uniqueid=test&{name}={}", HEXLOWER.encode(payload)),
    )
}

fn transcript(
    service: &Service,
    device: &Device,
    operator_pin: &str,
) -> (CertificateDer<'static>, Vec<u8>, bool) {
    let first = service.approved(device, operator_pin);
    continue_transcript(service, device, first, PIN)
}

fn continue_transcript(
    service: &Service,
    device: &Device,
    first: String,
    client_pin: &str,
) -> (CertificateDer<'static>, Vec<u8>, bool) {
    continue_with_secret(service, device, first, &SALT, client_pin.as_bytes())
}

fn continue_with_secret(
    service: &Service,
    device: &Device,
    first: String,
    salt: &[u8],
    secret: &[u8],
) -> (CertificateDer<'static>, Vec<u8>, bool) {
    let pin = CertificateDer::from_pem_slice(
        &HEXLOWER
            .decode(field(&first, "plaincert").as_bytes())
            .unwrap(),
    )
    .unwrap();
    let client_key = crate::identity::hash(&[salt, secret]);
    let aes = || UnboundCipherKey::new(&AES_128, &client_key[..16]).unwrap();
    let mut challenge = [0x56; 16];
    let original = challenge;
    EncryptingKey::ecb(aes())
        .unwrap()
        .encrypt(&mut challenge)
        .unwrap();
    let second = pair_command(&service.server, "clientchallenge", &challenge);
    let mut challenge_reply = HEXLOWER
        .decode(field(&second, "challengeresponse").as_bytes())
        .unwrap();
    DecryptingKey::ecb(aes())
        .unwrap()
        .decrypt(&mut challenge_reply, DecryptionContext::None)
        .unwrap();
    let secret = [0x39; 16];
    let device_x509 = Certificate::from_der(&device.cert).unwrap();
    let mut commitment = crate::identity::hash(&[
        &challenge_reply[32..],
        device_x509.signature.as_bytes().unwrap(),
        &secret,
    ]);
    EncryptingKey::ecb(aes())
        .unwrap()
        .encrypt(&mut commitment)
        .unwrap();
    let third = pair_command(&service.server, "serverchallengeresp", &commitment);
    let signed = HEXLOWER
        .decode(field(&third, "pairingsecret").as_bytes())
        .unwrap();
    let (server_secret, signature) = signed.split_at(16);
    webpki::EndEntityCert::try_from(&pin)
        .unwrap()
        .verify_signature(
            webpki::aws_lc_rs::RSA_PKCS1_2048_8192_SHA256,
            server_secret,
            signature,
        )
        .unwrap();
    let host_x509 = Certificate::from_der(&pin).unwrap();
    let expected = crate::identity::hash(&[
        &original,
        host_x509.signature.as_bytes().unwrap(),
        server_secret,
    ]);
    let mut proof = secret.to_vec();
    proof.extend(device.sign(&secret));
    (pin, proof, expected == challenge_reply[..32])
}

#[test]
fn gen7_retry_mutual_tls_and_persistent_certificate_pins() {
    let db = Database::new();
    let s = Service::open(&db);
    let device = Device::new();
    let impostor = Device::new();
    let serverinfo = http(&s.server, "/serverinfo");
    assert_eq!(field(&serverinfo, "hostname"), "Streaming Host");
    assert_eq!(field(&serverinfo, "PairStatus"), "0");
    assert_eq!(
        field(&serverinfo, "ExternalPort"),
        s.server.http_addr().port().to_string()
    );
    assert_eq!(
        field(&serverinfo, "HttpsPort"),
        s.server.https_addr().port().to_string()
    );
    assert!(pair_command(&s.server, "clientchallenge", &[0; 16]).contains("status_code=\"409\""));

    let (_, proof, matched) = transcript(&s, &device, "3210");
    assert!(!matched);
    s.assert_denial(
        &pair_command(&s.server, "clientpairingsecret", &proof),
        ReasonCode::AuthInvalid,
    );

    let (_, mut proof, matched) = transcript(&s, &device, PIN);
    assert!(matched);
    *proof.last_mut().unwrap() ^= 1;
    s.assert_denial(
        &pair_command(&s.server, "clientpairingsecret", &proof),
        ReasonCode::AuthInvalid,
    );

    let (pin, proof, matched) = transcript(&s, &device, PIN);
    assert!(matched);
    assert_eq!(
        field(
            &pair_command(&s.server, "clientpairingsecret", &proof),
            "paired"
        ),
        "1"
    );
    assert!(pair_command(&s.server, "clientpairingsecret", &proof).contains("status_code=\"409\""));
    s.assert_denial(&http(&s.server, CONFIRM), ReasonCode::EncryptionRequired);
    s.assert_denial(
        &https(&s.server, &pin, Some(&device), "/serverinfo"),
        ReasonCode::AuthInvalid,
    );
    s.assert_denial(
        &https(&s.server, &pin, Some(&impostor), CONFIRM),
        ReasonCode::AuthInvalid,
    );
    s.assert_denial(
        &https(&s.server, &pin, None, CONFIRM),
        ReasonCode::AuthInvalid,
    );
    assert_eq!(
        field(&https(&s.server, &pin, Some(&device), CONFIRM), "paired"),
        "1"
    );
    drop(s);

    let s = Service::open(&db);
    http(&s.server, "/unpair");
    let info = https(
        &s.server,
        &pin,
        Some(&device),
        "/serverinfo?uniqueid=another",
    );
    assert_eq!(field(&info, "PairStatus"), "1");
    assert_eq!(field(&info, "uniqueid"), field(&serverinfo, "uniqueid"));
    s.assert_denial(
        &https(
            &s.server,
            &pin,
            Some(&impostor),
            "/serverinfo?uniqueid=test",
        ),
        ReasonCode::AuthInvalid,
    );
    https(&s.server, &pin, Some(&device), "/unpair");
    s.assert_denial(
        &https(&s.server, &pin, Some(&device), CONFIRM),
        ReasonCode::AuthInvalid,
    );
}

#[test]
fn replacement_requires_a_fresh_pin_and_other_clients_keep_their_tickets() {
    let db = Database::new();
    let s = Service::open(&db);
    let device = Device::new();
    let first = device.hello("first");
    let second = device.hello("second");
    let server = &s.server;
    let next_ticket = || {
        s.approval
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .ticket
    };
    thread::scope(|scope| {
        let stale = scope.spawn(|| http(server, &first));
        let old_ticket = next_ticket();
        let other = scope.spawn(|| http(server, &second));
        let other_ticket = next_ticket();
        assert!(http(server, &device.hello("third")).contains("status_code=\"409\""));
        assert_eq!(field(&http(server, "/serverinfo"), "PairStatus"), "0");
        let retry = scope.spawn(|| http(server, &first));
        let fresh_ticket = next_ticket();
        assert!(stale.join().unwrap().contains("status_code=\"409\""));
        assert!(!s.pairing.submit_pin(old_ticket, PIN));
        assert!(s.pairing.submit_pin(fresh_ticket, PIN));
        assert!(s.pairing.submit_pin(other_ticket, "0099"));
        assert_eq!(field(&retry.join().unwrap(), "paired"), "1");
        assert_eq!(field(&other.join().unwrap(), "paired"), "1");
    });
    assert!(
        http(server, "/pair?uniqueid=first&clientchallenge=aa").contains("status_code=\"400\"")
    );
    assert!(
        http(
            server,
            "/pair?uniqueid=first&clientchallenge=AA&clientchallenge=ff"
        )
        .contains("status_code=\"400\"")
    );
    assert_eq!(
        field(
            &http(
                server,
                &format!("/pair?uniqueid=first&clientchallenge={}", "00".repeat(16))
            ),
            "paired"
        ),
        "1"
    );
}

#[test]
fn local_pairing_pin_matches_the_served_certificate_across_restarts() {
    let database = Database::new();
    let service = Service::open(&database);
    let id = service.pairing.host_id().to_owned();
    let pin = service.pairing.certificate_sha256();
    assert_eq!(pin, identity::hash(&[&service.pairing.host.cert]));
    let info = http(&service.server, "/serverinfo");
    assert_eq!(field(&info, "uniqueid"), id);
    drop(service);
    let reopened = Service::open(&database);
    assert_eq!(reopened.pairing.host_id(), id);
    assert_eq!(reopened.pairing.certificate_sha256(), pin);
    let separate = Database::new();
    let other = Service::open(&separate);
    assert_ne!(other.pairing.host_id(), id);
    assert_ne!(other.pairing.certificate_sha256(), pin);
}

#[test]
fn migration_preserves_host_identity_and_legacy_device_trust_once() {
    use rusqlite::{Connection, params};
    let file = Database::new();
    let original = Service::open(&file);
    let pin = original.pairing.host.cert.clone();
    let id = original.pairing.host.id.clone();
    let key = original.pairing.host.key.secret_pkcs8_der().to_vec();
    let paired = Device::new();
    drop(original);
    file.1.0.lock().unwrap().clear();
    {
        let db = Connection::open(&file.0).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL; DROP TABLE module_records; CREATE TABLE host(singleton INTEGER PRIMARY KEY, id TEXT, cert BLOB, key BLOB); CREATE TABLE devices(cert BLOB PRIMARY KEY NOT NULL);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO host VALUES(1, ?1, ?2, ?3)",
            params![id, pin.as_ref(), key],
        )
        .unwrap();
        db.execute(
            "INSERT INTO devices VALUES (?1)",
            params![paired.cert.as_ref()],
        )
        .unwrap();
    }
    let upgraded = Service::open(&file);
    assert_eq!(upgraded.pairing.host.id, id);
    assert!(
        !std::fs::read(&file.0)
            .unwrap()
            .windows(key.len())
            .any(|w| w == key)
    );
    assert!(!std::path::PathBuf::from(format!("{}-wal", file.0.display())).exists());
    let info = https(&upgraded.server, &pin, Some(&paired), "/serverinfo");
    assert_eq!(field(&info, "PairStatus"), "1");
    let db = Connection::open(&file.0).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name IN ('devices','host')",
            [],
            |r| r.get::<_, u64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(db.query_row("SELECT count(*) FROM module_records WHERE owner='builtin:vibeshine-core' AND key LIKE 'devices/%'", [], |r| r.get::<_,u64>(0)).unwrap(), 1);
    https(&upgraded.server, &pin, Some(&paired), "/unpair");
    drop(upgraded);
    let reopened = Service::open(&file);
    reopened.assert_denial(
        &https(&reopened.server, &pin, Some(&paired), "/serverinfo"),
        ReasonCode::AuthInvalid,
    );
}

#[test]
fn failed_device_import_rolls_back_and_can_be_retried() {
    use rusqlite::Connection;
    let file = Database::new();
    drop(Service::open(&file));
    let db = Connection::open(&file.0).unwrap();
    db.execute_batch(
        "CREATE TABLE devices(cert BLOB PRIMARY KEY NOT NULL);
        INSERT INTO devices VALUES (x'01'), (zeroblob(1048577));",
    )
    .unwrap();
    assert!(Pairing::open_with_protected(&file.0, &file.1, |_| {}).is_err());
    assert_eq!(
        db.query_row("SELECT count(*) FROM devices", [], |r| r.get::<_, u64>(0))
            .unwrap(),
        2
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM module_records WHERE key LIKE 'devices/%'",
            [],
            |r| r.get::<_, u64>(0)
        )
        .unwrap(),
        0
    );
    db.execute("DELETE FROM devices WHERE length(cert)>1", [])
        .unwrap();
    drop(Service::open(&file));
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM module_records WHERE key LIKE 'devices/%'",
            [],
            |r| r.get::<_, u64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn missing_protected_identity_fails_without_replacing_the_pin() {
    let file = Database::new();
    let pin = Service::open(&file).pairing.host.cert.clone();
    let saved = std::mem::take(&mut *file.1.0.lock().unwrap());
    assert!(Pairing::open_with_protected(&file.0, &file.1, |_| {}).is_err());
    assert!(file.1.0.lock().unwrap().is_empty());
    *file.1.0.lock().unwrap() = saved;
    assert_eq!(Service::open(&file).pairing.host.cert, pin);
}

#[test]
fn interrupted_protected_migration_reuses_written_secret_and_retains_legacy_key() {
    use rusqlite::{Connection, params};
    let file = Database::new();
    let original = Service::open(&file);
    let id = original.pairing.host.id.clone();
    let pin = original.pairing.host.cert.clone();
    let key = original.pairing.host.key.secret_pkcs8_der().to_vec();
    drop(original);
    file.1.0.lock().unwrap().clear();
    let db = Connection::open(&file.0).unwrap();
    db.execute_batch("DELETE FROM module_records;
        CREATE TABLE host(singleton INTEGER PRIMARY KEY, id TEXT, cert BLOB, key BLOB);
        CREATE TRIGGER interrupted BEFORE INSERT ON module_records WHEN new.key='identity/fingerprint'
        BEGIN SELECT RAISE(ABORT, 'interrupted'); END;").unwrap();
    db.execute(
        "INSERT INTO host VALUES(1, ?1, ?2, ?3)",
        params![id, pin.as_ref(), key],
    )
    .unwrap();
    assert!(Pairing::open_with_protected(&file.0, &file.1, |_| {}).is_err());
    assert_eq!(
        db.query_row("SELECT key FROM host", [], |r| r.get::<_, Vec<u8>>(0))
            .unwrap(),
        key
    );
    let saved = file.1.0.lock().unwrap().clone();
    assert_eq!(saved.len(), 1);
    db.execute("DROP TRIGGER interrupted", []).unwrap();
    // A different valid key in the legacy row must not replace a committed secret.
    let other = Service::open(&Database::new());
    db.execute(
        "UPDATE host SET key=?1",
        [other.pairing.host.key.secret_pkcs8_der()],
    )
    .unwrap();
    assert!(Pairing::open_with_protected(&file.0, &file.1, |_| {}).is_err());
    db.execute("UPDATE host SET key=?1", [&key]).unwrap();
    let recovered = Service::open(&file);
    assert_eq!(recovered.pairing.host.cert, pin);
    assert_eq!(recovered.pairing.host.id, id);
    assert_eq!(*file.1.0.lock().unwrap(), saved);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name='host'",
            [],
            |r| r.get::<_, u32>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn config_cross_record_check_rejects_a_write_after_settings_change() {
    use std::sync::Barrier;
    use streaming_host_sdk::state::config::ConfigRecord;
    let db = Database::new();
    let host = streaming_host_module_state::Database::open(&db.0).unwrap();
    let (_, store) = host
        .initialize_builtin("vibeshine-core", |_, _| Ok(()))
        .unwrap();
    let settings = ConfigRecord::<String>::new(store.clone(), "config/test").unwrap();
    let catalog = ConfigRecord::<String>::new(store, "library/test").unwrap();
    let (_, check) = settings.snapshot_with_check().unwrap();
    let prepared = Barrier::new(2);
    let resume = Barrier::new(2);
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            catalog.update_with_checks(None, &[check], |_| {
                prepared.wait();
                resume.wait();
                Ok("stale inventory".to_owned())
            })
        });
        prepared.wait();
        settings
            .update(None, |_| Ok("new settings".to_owned()))
            .unwrap();
        resume.wait();
        assert!(matches!(worker.join().unwrap(), Err(StateError::Conflict)));
    });
    assert_eq!(catalog.snapshot().unwrap().value, "");
    let (_, fresh) = settings.snapshot_with_check().unwrap();
    catalog
        .update_with_checks(None, &[fresh], |_| Ok("fresh inventory".to_owned()))
        .unwrap();
    assert_eq!(catalog.snapshot().unwrap().value, "fresh inventory");
}

#[test]
fn state_sdk_publishes_committed_settings_and_rejects_concurrent_edits() {
    use std::sync::Barrier;
    use streaming_host_sdk::state::config::ConfigRecord;
    let db = Database::new();
    let host = streaming_host_module_state::Database::open(&db.0).unwrap();
    let (_, store) = host
        .initialize_builtin("vibeshine-core", |_, _| Ok(()))
        .unwrap();
    let record = ConfigRecord::<String>::new(store.clone(), "config/test").unwrap();
    let watch = record.subscribe();
    assert_eq!(record.snapshot().unwrap().revision, 0);
    let barrier = Barrier::new(2);
    thread::scope(|scope| {
        let save = |name: &str| {
            record.update(Some(0), |_| {
                barrier.wait();
                Ok(name.to_owned())
            })
        };
        let a = scope.spawn(move || save("a"));
        let b = scope.spawn(move || save("b"));
        let results = [a.join().unwrap(), b.join().unwrap()];
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(
            results
                .iter()
                .any(|r| matches!(r, Err(StateError::Conflict)))
        );
    });
    watch.try_recv().unwrap();
    record.update(Some(1), |value| Ok(value.clone())).unwrap();
    assert!(matches!(
        record.update(Some(1), |_| Err(StateError::InvalidValue)),
        Err(StateError::InvalidValue)
    ));
    assert!(watch.try_recv().is_err());
    let reopened = ConfigRecord::<String>::new(store, "config/test").unwrap();
    assert_eq!(reopened.snapshot().unwrap().revision, 1);
    assert_eq!(
        reopened.snapshot().unwrap().value,
        record.snapshot().unwrap().value
    );
}

#[test]
fn web_service_lifecycle() {
    use std::{io, sync::Mutex, time::Instant};
    use streaming_host_sdk::lifecycle::contract::{Scenario, verify_attempts};
    use streaming_host_sdk::{
        logging::{Diagnostic, Logger},
        network::*,
    };

    struct Listener {
        inner: Box<dyn TcpServer>,
        fault: Scenario,
        release: Mutex<mpsc::Receiver<()>>,
    }
    struct Poll {
        inner: Box<dyn PollingTcpServer>,
        fault: Scenario,
        fail_next: bool,
        release: mpsc::Receiver<()>,
    }
    impl TcpServer for Listener {
        fn local_addr(&self) -> SocketAddr {
            self.inner.local_addr()
        }
        fn accept(&self) -> NetworkResult<AcceptedTcp> {
            self.inner.accept()
        }
        fn into_polling(self: Box<Self>) -> io::Result<Box<dyn PollingTcpServer>> {
            if self.fault == Scenario::Start {
                return Err(io::Error::other("fixture listener start failed"));
            }
            Ok(Box::new(Poll {
                inner: self.inner.into_polling()?,
                fault: self.fault,
                fail_next: self.fault.operation_fails(),
                release: self.release.into_inner().unwrap(),
            }))
        }
    }
    impl PollingTcpServer for Poll {
        fn try_accept(&mut self) -> NetworkResult<Option<AcceptedTcp>> {
            if std::mem::take(&mut self.fail_next) {
                return Err(NetworkError::Io {
                    source: io::ErrorKind::ConnectionReset.into(),
                    audit_id: 17,
                });
            }
            self.inner.try_accept()
        }
    }
    impl Drop for Poll {
        fn drop(&mut self) {
            if self.fault.cleanup_fails() || self.fault.cleanup_panics() {
                panic!("listener release failed")
            }
            if self.fault.cleanup_stalls() {
                let _ = self.release.recv_timeout(Duration::from_secs(4));
            }
        }
    }

    let db = Database::new();
    let base = Service::open(&db);
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let host = NetworkHost::new(base.audit.clone(), Arc::new(StderrEmergencyLog));
    let mut grants = PluginNetworkGrants::default();
    grants.allow_tcp_listen(addr, [Ipv4Addr::LOCALHOST.into()]);
    grants.allow_tcp_listen(base.server.http_addr(), [Ipv4Addr::LOCALHOST.into()]);
    let network = host.plugin_network("web fixture", grants);
    verify_attempts(|fault| {
        // The second bind fails after the first authorized socket was acquired.
        let https = if fault == Scenario::Prepare {
            base.server.http_addr()
        } else {
            addr
        };
        let bound = PairingService::bind(base.pairing.clone(), host.clone(), &network, addr, https);
        if fault == Scenario::Prepare {
            let Err(error) = bound else {
                panic!("duplicate listener bound")
            };
            assert!(
                matches!(error.downcast_ref::<NetworkError>(), Some(NetworkError::Io {source, ..}) if source.kind() == io::ErrorKind::AddrInUse)
            );
            return false;
        }
        let mut service = bound.unwrap();
        let (resume, release) = mpsc::channel();
        service.http = Box::new(Listener {
            inner: service.http,
            fault,
            release: Mutex::new(release),
        });
        let https = service.https_addr();
        if matches!(fault, Scenario::StartAndStall | Scenario::PrepareAndStall) {
            service.https = Box::new(Listener {
                inner: service.https,
                fault: Scenario::Start,
                release: Mutex::new(mpsc::channel().1),
            });
        }
        let (send, warnings) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |record| {
            if let Diagnostic::Warning(w) = record {
                send.send(w.clone()).ok();
            }
            Ok(())
        });
        let start = Instant::now();
        let web = service.start_with_logger(logger);
        if fault.start_fails() || fault == Scenario::PrepareAndStall {
            assert!(matches!(web, Err(e) if e.to_string() == "fixture listener start failed"));
            assert!(
                warnings
                    .try_recv()
                    .unwrap()
                    .reason
                    .contains("could not start")
            );
            if fault.cleanup_stalls() {
                assert!(start.elapsed() < Duration::from_millis(500));
                assert_eq!(
                    warnings
                        .recv_timeout(Duration::from_secs(1))
                        .unwrap()
                        .operation,
                    "provider.cleanup"
                );
                assert!(TcpStream::connect(https).is_err());
            }
            return false;
        }
        let web = web.unwrap();
        if fault.operation_fails() {
            let warning = warnings.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(
                (warning.operation.as_str(), warning.audit_id),
                ("web.connection", Some(17))
            );
        }
        // The very next request uses the same listener, including after an error.
        assert!(exchange(socket(web.http_addr()), "/serverinfo").contains("<HttpsPort>"));
        let https = web.https_addr();
        let start = Instant::now();
        drop(web);
        assert!(start.elapsed() < Duration::from_millis(500));
        assert!(
            TcpStream::connect(https).is_err(),
            "independent listener stayed open"
        );
        if fault.cleanup_stalls() || fault.cleanup_fails() || fault.cleanup_panics() {
            let warning = warnings.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(warning.operation, "provider.cleanup");
        }
        drop(resume);
        !fault.operation_fails()
    });

    // Failure converting the first listener must also retire the untouched
    // second listener on the bounded path, even if its destructor stalls.
    struct StalledListener {
        inner: Box<dyn TcpServer>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl TcpServer for StalledListener {
        fn local_addr(&self) -> SocketAddr {
            self.inner.local_addr()
        }
        fn accept(&self) -> NetworkResult<AcceptedTcp> {
            self.inner.accept()
        }
        fn into_polling(self: Box<Self>) -> io::Result<Box<dyn PollingTcpServer>> {
            panic!("the second listener must not start after the first failed")
        }
    }
    impl Drop for StalledListener {
        fn drop(&mut self) {
            let _ = self
                .release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(4));
        }
    }
    let mut service =
        PairingService::bind(base.pairing.clone(), host.clone(), &network, addr, addr).unwrap();
    service.http = Box::new(Listener {
        inner: service.http,
        fault: Scenario::Start,
        release: Mutex::new(mpsc::channel().1),
    });
    let (resume, release) = mpsc::channel();
    service.https = Box::new(StalledListener {
        inner: service.https,
        release: Mutex::new(release),
    });
    let (send, warnings) = mpsc::channel();
    let logger = Logger::with_diagnostics(move |event| {
        if let Diagnostic::Warning(warning) = event {
            send.send(warning.clone()).unwrap();
        }
        Ok(())
    });
    let start = Instant::now();
    let result = service.start_with_logger(logger);
    assert!(matches!(result, Err(error) if error.to_string() == "fixture listener start failed"));
    assert!(start.elapsed() < Duration::from_millis(500));
    assert!(
        warnings
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .reason
            .contains("could not start")
    );
    assert_eq!(
        warnings
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .operation,
        "provider.cleanup"
    );
    resume.send(()).unwrap();

    struct BindFixture<'a> {
        network: &'a dyn TcpServiceNetwork,
        release: Mutex<Option<mpsc::Receiver<()>>>,
    }
    impl Network for BindFixture<'_> {
        fn connect_tcp(
            &self,
            peer: SocketAddr,
            purpose: &Purpose,
        ) -> NetworkResult<Box<dyn TcpConnection>> {
            self.network.connect_tcp(peer, purpose)
        }
        fn connect_udp(
            &self,
            peer: SocketAddr,
            purpose: &Purpose,
        ) -> NetworkResult<Box<dyn UdpConnection>> {
            self.network.connect_udp(peer, purpose)
        }
        fn serve_rtsp(
            &self,
            bind: SocketAddr,
            purpose: &Purpose,
        ) -> NetworkResult<Box<dyn streaming_host_sdk::rtsp::RtspServer>> {
            self.network.serve_rtsp(bind, purpose)
        }
    }
    impl TcpServiceNetwork for BindFixture<'_> {
        fn listen_tcp(
            &self,
            addr: SocketAddr,
            purpose: &Purpose,
        ) -> NetworkResult<Box<dyn TcpServer>> {
            let inner = self.network.listen_tcp(addr, purpose)?;
            if let Some(release) = self.release.lock().unwrap().take() {
                return Ok(Box::new(StalledListener {
                    inner,
                    release: Mutex::new(release),
                }));
            }
            Ok(inner)
        }
    }
    let (resume, release) = mpsc::channel();
    let fixture = BindFixture {
        network: &network,
        release: Mutex::new(Some(release)),
    };
    let (send, warnings) = mpsc::channel();
    let logger = Logger::with_diagnostics(move |event| {
        if let Diagnostic::Warning(warning) = event {
            send.send(warning.clone()).unwrap();
        }
        Ok(())
    });
    let start = Instant::now();
    let Err(error) = PairingService::bind_with_logger(
        base.pairing.clone(),
        host.clone(),
        &fixture,
        addr,
        base.server.http_addr(),
        logger,
    ) else {
        panic!("duplicate listener bound");
    };
    let Some(NetworkError::Io { source, audit_id }) = error.downcast_ref::<NetworkError>() else {
        panic!("{error}");
    };
    assert_eq!(source.kind(), io::ErrorKind::AddrInUse);
    assert!(start.elapsed() < Duration::from_secs(2));
    let bind_warning = warnings.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(bind_warning.operation, "web.bind");
    assert_eq!(bind_warning.audit_id, Some(*audit_id));
    assert_eq!(
        warnings
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .operation,
        "provider.cleanup"
    );
    resume.send(()).unwrap();
    assert!(PairingService::bind(base.pairing.clone(), host, &network, addr, addr).is_ok());
}

#[test]
fn managed_web_reports_a_missing_outcome_and_preserves_wire_output() {
    use streaming_host_sdk::{
        logging::{Diagnostic, Logger},
        network::{Purpose, TcpServiceNetwork},
    };
    let db = Database::new();
    let service = Service::open(&db);
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let host = NetworkHost::new(service.audit.clone(), Arc::new(StderrEmergencyLog));
    let mut grants = PluginNetworkGrants::default();
    grants.allow_tcp_listen(addr, [Ipv4Addr::LOCALHOST.into()]);
    let fixture = host.plugin_network("web outcome fixture", grants);
    let listener = fixture
        .listen_tcp(addr, &Purpose::new("Web outcome test").unwrap())
        .unwrap();
    let addr = listener.local_addr();
    let (send, warnings) = mpsc::channel();
    let logger = Logger::with_diagnostics(move |event| {
        if let Diagnostic::Warning(warning) = event {
            send.send(warning.clone()).unwrap();
        }
        Err(std::io::Error::other("fixture diagnostic sink failed"))
    });
    let mut workers = web::Workers::new(Default::default(), logger);
    workers
        .start(
            "outcome-fixture",
            addr.port(),
            listener.into_polling().unwrap(),
            |_, mut wire, _| {
                let mut command = [0];
                wire.read_exact(&mut command)?;
                wire.write_all(b"independently observed reply")?;
                Ok(if command == [1] {
                    streaming_host_sdk::outcome::Decision::default()
                } else {
                    streaming_host_sdk::outcome::Decision::fulfilled()
                })
            },
        )
        .unwrap();
    for command in [1, 2] {
        let mut wire = socket(addr);
        wire.write_all(&[command]).unwrap();
        let mut reply = String::new();
        wire.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, "independently observed reply");
    }
    let warning = warnings.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(warning.operation, "web.connection");
    assert!(warning.reason.contains("without a disposition"));
    drop(workers);
    assert!(warnings.try_recv().is_err());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires IPv4 mDNS multicast"]
fn moonlight_discovery_publishes_and_retires_the_bound_http_port() {
    use mdns_sd::{ServiceDaemon, ServiceEvent};

    let db = Database::new();
    let s = Service::configure(&db, apollo::install);
    let name = format!("Streaming Host test {}", &s.pairing.host.id[..12]);
    s.pairing
        .config
        .save(&serde_json::json!({"sunshine_name": name}), false, None)
        .unwrap();
    let other_db = Database::new();
    let other = Service::configure(&other_db, apollo::install);
    other
        .pairing
        .config
        .save(&serde_json::json!({"sunshine_name": name}), false, None)
        .unwrap();
    let server = s.server.start().unwrap();
    let http = server.http_addr();
    let other_server = other.server.start().unwrap();
    let other_port = other_server.http_addr().port();
    let browser = ServiceDaemon::new().unwrap();
    let events = browser.browse("_nvstream._tcp.local.").unwrap();
    let mut advertisement = discovery::Advertisement::start(&s.pairing, http.port()).unwrap();
    let _other = discovery::Advertisement::start(&other.pairing, other_port).unwrap();
    let mut expected = std::collections::HashMap::from([
        (
            format!("streaming-host-{}.local.", s.pairing.host.id),
            http.port(),
        ),
        (
            format!("streaming-host-{}.local.", other.pairing.host.id),
            other_port,
        ),
    ]);
    let mut instances = std::collections::HashMap::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !expected.is_empty() {
        if let ServiceEvent::ServiceResolved(info) = events
            .recv_deadline(deadline)
            .expect("resolve both same-name hosts")
            && let Some(port) = expected.remove(info.get_hostname())
        {
            assert!(info.get_fullname().starts_with(&name));
            assert_eq!(info.get_port(), port);
            assert!(!info.get_addresses_v4().is_empty());
            instances.insert(port, info.get_fullname().to_owned());
        }
    }
    let fullname = instances.remove(&http.port()).unwrap();
    assert_ne!(fullname, instances[&other_port]);
    assert_eq!(
        field(&exchange(socket(http), "/serverinfo"), "hostname"),
        name
    );

    apollo::configure_plugin(&s.pairing, serde_json::json!({"enable_discovery":false}));
    advertisement.refresh(&s.pairing, http.port()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = events
            .recv_deadline(deadline)
            .expect("observe advertisement retirement");
        if let ServiceEvent::ServiceRemoved(_, removed) = event
            && removed == fullname
        {
            break;
        }
    }
    assert_eq!(
        field(&exchange(socket(http), "/serverinfo"), "hostname"),
        name
    );
    apollo::configure_plugin(&s.pairing, serde_json::json!({"enable_discovery":true}));
    advertisement.refresh(&s.pairing, http.port()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let ServiceEvent::ServiceResolved(info) = events
            .recv_deadline(deadline)
            .expect("resolve after enabling discovery")
            && info.get_fullname() == fullname
        {
            assert_eq!(info.get_port(), http.port());
            break;
        }
    }
    drop(advertisement);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let ServiceEvent::ServiceRemoved(_, removed) = events
            .recv_deadline(deadline)
            .expect("observe retirement on drop")
            && removed == fullname
        {
            break;
        }
    }
    browser.shutdown().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a dedicated presenting Virtual Screen and external Moonlight client oracle"]
fn live_moonlight_virtual_screen_plays_and_relaunches() {
    let db = Database::new();
    let s = Service::open(&db);
    let device = Device::new();
    let (pin, proof, matched) = transcript(&s, &device, PIN);
    assert!(matched);
    assert_eq!(
        field(
            &pair_command(&s.server, "clientpairingsecret", &proof),
            "paired"
        ),
        "1"
    );
    assert_eq!(
        field(&https(&s.server, &pin, Some(&device), CONFIRM), "paired"),
        "1"
    );
    let connector = std::env::var("STREAMING_TEST_CONNECTOR")
        .unwrap()
        .parse::<u32>()
        .unwrap();
    let mode = std::env::var("VIBESHINE_TEST_MOONLIGHT_MODE").unwrap();
    let oracle = std::env::var_os("VIBESHINE_TEST_MOONLIGHT_ORACLE").unwrap();
    if let Ok(encoder) = std::env::var("VIBESHINE_TEST_MOONLIGHT_ENCODER") {
        s.pairing
            .config
            .save(&serde_json::json!({"encoder": encoder}), false, None)
            .unwrap();
    }
    let settings = s.pairing.plugin_settings();
    let catalog = serde_json::to_value(settings.catalog().unwrap()).unwrap();
    let set_manage = |manage| {
        let module = streaming_host_display_engine::MODULE_ID;
        let catalog = serde_json::to_value(settings.catalog().unwrap()).unwrap();
        let revision = catalog
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == module)
            .unwrap()["revision"]
            .as_u64()
            .unwrap();
        let mut values =
            std::collections::BTreeMap::from([("manage".into(), serde_json::json!(manage))]);
        if std::env::var("VIBESHINE_TEST_EXTENDED_SCREEN").as_deref() == Ok("1") {
            values.insert("exclusive".into(), serde_json::json!(false));
        }
        settings.save(module, revision, values).unwrap();
    };
    let play_retry = std::env::var("VIBESHINE_TEST_PLAY_RETRY").as_deref() == Ok("1");
    if !play_retry && std::env::var("VIBESHINE_TEST_MANAGE_SCREEN").as_deref() == Ok("1") {
        set_manage(true);
    }
    let revision = catalog
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "streaming.virtual-screen")
        .unwrap()["revision"]
        .as_u64()
        .unwrap();
    settings
        .save(
            "streaming.virtual-screen",
            revision,
            [("connector".into(), serde_json::json!(connector))].into(),
        )
        .unwrap();

    let host = NetworkHost::new(s.audit.clone(), Arc::new(StderrEmergencyLog));
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let mut grants = PluginNetworkGrants::default();
    grants.allow_tcp_listen(bind, [bind.ip()]);
    grants.allow_rtsp(bind, [bind.ip()]);
    let network = host.plugin_network("qualification-stream", grants);
    let mut service = PairingService::bind(s.pairing.clone(), host, &network, bind, bind).unwrap();
    service
        .enable_virtual_screen_streaming(&network, bind)
        .unwrap();
    let service = service.start().unwrap();
    let request = |path: &str| exchange_tls(service.https_addr(), &pin, Some(&device), path);
    assert_eq!(field(&request("/applist"), "AppTitle"), "Desktop");
    let library_test = std::env::var("VIBESHINE_TEST_LIBRARY_GAME").as_deref() == Ok("1");
    let fixture = db.0.with_extension("library-probe");
    let mut game_id = String::from("1");
    if library_test {
        std::fs::create_dir_all(&fixture).unwrap();
        let script =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/library_probe.py");
        let record =
            streaming_host_sdk::state::config::ConfigRecord::<Vec<serde_json::Value>>::new(
                s.pairing.host.records.clone(),
                "library/apps-v1",
            )
            .unwrap();
        record.update(None, |_| Ok(vec![serde_json::json!({
            "uuid":"live-library-probe", "name":"Library Probe", "working-dir":fixture,
            "cmd":format!("/usr/bin/python3 '{}' '{}'", script.display(), fixture.display()),
            "auto-detach":false, "wait-all":true, "exit-timeout":0,
            "prep-cmd":[{"do":"printf prep > prepared", "undo":"printf undo > undone"}]
        })])).unwrap();
        let apps = request("/applist");
        assert!(apps.contains("<AppTitle>Library Probe</AppTitle>"));
        game_id = apps
            .split("<ID>")
            .nth(2)
            .unwrap()
            .split("</ID>")
            .next()
            .unwrap()
            .to_owned();
    }

    let resume_test = std::env::var("VIBESHINE_TEST_RESUME").as_deref() == Ok("1");
    let mut original_pid = None;
    for key in [0x51_u8, 0x52] {
        let resuming = resume_test && key == 0x52;
        let last_audit = s.audit.snapshot().unwrap().last().map(|event| event.id);
        if play_retry && !resuming {
            set_manage(false);
        }
        let action = if resuming { "resume" } else { "launch" };
        let launch = request(&format!(
            "/{action}?appid={game_id}&mode={mode}&rikey={}&rikeyid=7",
            HEXLOWER.encode(&[key; 16])
        ));
        assert_eq!(
            field(&launch, if resuming { "resume" } else { "gamesession" }),
            "1"
        );
        let url = field(&launch, "sessionUrl0");
        if library_test && !resuming {
            let _ = std::fs::remove_file(fixture.join("pid"));
            let _ = std::fs::remove_file(fixture.join("undone"));
        }
        let mut client = std::process::Command::new(&oracle)
            .args(["--live", url, &mode, &format!("{key:02x}")])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        if play_retry && !resuming {
            // Start with no active lease. Change settings after the first PLAY
            // attempt reports that the capture route could not be verified.
            let deadline = Instant::now() + Duration::from_secs(6);
            loop {
                let retry = s.audit.snapshot().unwrap().into_iter().any(|event| {
                    last_audit.is_none_or(|id| event.id.get() > id.get())
                        && event.condition.reason == ReasonCode::CaptureNoViableBackend
                        && event.decision == Decision::NeedsEvidence
                });
                if retry {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "the lease failure did not reach PLAY"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            set_manage(true);
        }
        if library_test {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !fixture.join("pid").exists() && Instant::now() < deadline {
                assert!(
                    client.try_wait().unwrap().is_none(),
                    "Moonlight client ended before the application appeared"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            let pid: u32 = std::fs::read_to_string(fixture.join("pid"))
                .unwrap()
                .parse()
                .unwrap();
            while field(&request("/serverinfo"), "currentgame") != game_id
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            assert_eq!(field(&request("/serverinfo"), "currentgame"), game_id);
            assert!(fixture.join("prepared").exists());
            if resuming {
                assert_eq!(
                    Some(pid),
                    original_pid,
                    "Resume must preserve the game process"
                );
            } else {
                original_pid = Some(pid);
            }
            verify_probe_output(pid, connector, &fixture);
        }
        let media = client.wait_with_output().unwrap();
        eprint!("{}", String::from_utf8_lossy(&media.stderr));
        assert!(media.status.success());
        if let Some(path) = std::env::var_os("VIBESHINE_TEST_MOONLIGHT_H264_OUTPUT") {
            std::fs::write(path, &media.stdout).unwrap();
        }
        let path = db.0.with_extension("h264");
        std::fs::write(&path, &media.stdout).unwrap();
        let decode = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&path)
            .args(["-f", "framemd5", "-"])
            .output()
            .unwrap();
        if library_test {
            let image = fixture.join("decoded.png");
            let frame = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-i"])
                .arg(&path)
                .args(["-vf", "fps=1", "-update", "1"])
                .arg(&image)
                .output()
                .unwrap();
            assert!(
                frame.status.success(),
                "{}",
                String::from_utf8_lossy(&frame.stderr)
            );
            let ocr = std::process::Command::new("tesseract")
                .arg(&image)
                .arg("stdout")
                .args(["--psm", "6"])
                .output()
                .unwrap();
            assert!(ocr.status.success());
            assert!(
                String::from_utf8_lossy(&ocr.stdout).contains("VIBESHINE PROBE"),
                "decoded video did not contain probe marker: {}",
                String::from_utf8_lossy(&ocr.stdout)
            );
        }
        std::fs::remove_file(path).unwrap();
        assert!(
            decode.status.success(),
            "{}",
            String::from_utf8_lossy(&decode.stderr)
        );
        let decoded = String::from_utf8(decode.stdout).unwrap();
        let pictures = decoded
            .lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.rsplit_once(',').map(|(_, hash)| hash.trim()))
            .collect::<Vec<_>>();
        let distinct = pictures
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        eprintln!(
            "FFmpeg decoded {} pictures with {distinct} distinct checksums",
            pictures.len()
        );
        assert!(pictures.len() >= 45 && distinct > 1);
        if resume_test && !resuming {
            assert_eq!(field(&request("/serverinfo"), "currentgame"), game_id);
            assert!(!fixture.join("undone").exists());
            continue;
        }
        assert_eq!(field(&request("/cancel"), "cancel"), "1");
        assert_eq!(field(&request("/serverinfo"), "currentgame"), "0");
        if library_test {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !fixture.join("undone").exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            assert_eq!(std::fs::read(fixture.join("undone")).unwrap(), b"undo");
        }
    }
    if library_test {
        std::fs::remove_dir_all(fixture).unwrap();
    }
}

#[cfg(target_os = "linux")]
fn verify_probe_output(pid: u32, connector: u32, fixture: &std::path::Path) {
    let script = fixture.join("read-output.js");
    let label = format!("VIBESHINE_PROBE_{pid}");
    std::fs::write(&script, format!("const w=workspace.windowList().filter(x=>x.pid==={pid} && x.normalWindow); console.info('{label} '+w.length+' '+(w.length===1?w[0].output.name:'ambiguous'));\n")).unwrap();
    let kwin = |path: &str, method: &str| {
        let mut command = std::process::Command::new("qdbus6");
        command.args(["org.kde.KWin", path, method]);
        command
    };
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut attempt = 0;
    // KWin runs a loaded script once. Use a fresh probe on each observation
    // so the fixture sees the move after the launch window first maps.
    while Instant::now() < deadline {
        attempt += 1;
        let name = format!("vibeshine-probe-{pid}-{attempt}");
        let loaded = kwin("/Scripting", "org.kde.kwin.Scripting.loadScript")
            .arg(&script)
            .arg(&name)
            .output()
            .unwrap();
        assert!(loaded.status.success());
        let id = String::from_utf8(loaded.stdout).unwrap();
        let ran = kwin(
            &format!("/Scripting/Script{}", id.trim()),
            "org.kde.kwin.Script.run",
        )
        .status()
        .unwrap()
        .success();
        std::thread::sleep(Duration::from_millis(150));
        let _ = kwin("/Scripting", "org.kde.kwin.Scripting.unloadScript")
            .arg(&name)
            .output();
        assert!(ran);
        let journal = std::process::Command::new("journalctl")
            .args(["--user", "-n", "300", "--no-pager", "-o", "cat"])
            .output()
            .unwrap();
        if String::from_utf8_lossy(&journal.stdout)
            .contains(&format!("{label} 1 Virtual-{connector}"))
        {
            return;
        }
    }
    panic!("KWin did not report the probe window on Virtual-{connector}");
}

#[cfg(target_os = "linux")]
#[test]
fn moonlight_encrypted_launch_audits_unavailable_capture_and_releases_reservation() {
    use crate::moonlight::{TestDirection, TestOpener, TestSealer};
    use streaming_host_sdk::{
        lifecycle::ProviderContext,
        outcome::Decision as HookDecision,
        session::{Phase, SessionEvent, SessionHooks, StreamInfo, StreamPlan},
        stream::ProviderResult,
    };

    struct Listener(mpsc::Sender<(StreamInfo, Option<Phase>)>);
    impl SessionHooks for Listener {
        fn prepare(
            &mut self,
            info: &StreamInfo,
            _: &ProviderContext,
            _: &mut HookDecision,
        ) -> ProviderResult<StreamPlan> {
            self.0.send((*info, None))?;
            // An unconfirmed preference must not settle PLAY or its audit.
            Ok(StreamPlan::default())
        }

        fn event(
            &mut self,
            event: &SessionEvent,
            _: &ProviderContext,
            decision: &mut HookDecision,
        ) -> ProviderResult<()> {
            self.0.send((event.stream, Some(event.phase)))?;
            decision.fulfill(Ok(()))
        }
    }

    let db = Database::new();
    let (send, notifications) = mpsc::channel();
    let s = Service::configure(&db, |pairing| pairing.with_session_hooks(Listener(send)));
    // The rejection checks below must not depend on the machine’s encoders.
    s.pairing
        .config
        .save(
            &serde_json::json!({"pyrowave": false, "hevc_mode": 1, "av1_mode": 1}),
            false,
            None,
        )
        .unwrap();
    let device = Device::new();
    let impostor = Device::new();
    let (pin, proof, matched) = transcript(&s, &device, PIN);
    assert!(matched);
    assert_eq!(
        field(
            &pair_command(&s.server, "clientpairingsecret", &proof),
            "paired"
        ),
        "1"
    );
    assert_eq!(
        field(&https(&s.server, &pin, Some(&device), CONFIRM), "paired"),
        "1"
    );
    // An impossible card pins this test to a failed source, even on a host
    // that has a working Virtual Screen and active capture broker.
    let settings = s.pairing.plugin_settings();
    let catalog = serde_json::to_value(settings.catalog().unwrap()).unwrap();
    let revision = catalog
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "streaming.virtual-screen")
        .unwrap()["revision"]
        .as_u64()
        .unwrap();
    settings
        .save(
            "streaming.virtual-screen",
            revision,
            [("card".into(), serde_json::json!((1 << 20) - 1))].into(),
        )
        .unwrap();

    let recorder = s.audit.clone();
    let host = NetworkHost::new(recorder.clone(), Arc::new(StderrEmergencyLog));
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let mut grants = PluginNetworkGrants::default();
    grants.allow_tcp_listen(bind, [bind.ip()]);
    grants.allow_rtsp(bind, [bind.ip()]);
    let network = host.plugin_network("test-stream", grants);
    let mut server = PairingService::bind(s.pairing.clone(), host, &network, bind, bind).unwrap();
    server
        .enable_virtual_screen_streaming(&network, bind)
        .unwrap();
    let service = server.start().unwrap();
    let tls = |device: &Device, query: &str| {
        exchange_tls(service.https_addr(), &pin, Some(device), query)
    };
    let assert_launch_refusal = |xml: &str, status: u16, reason: ReasonCode| {
        assert!(
            xml.contains(&format!(
                "status_code=\"{status}\" status_message=\"{}\"",
                reason.as_str()
            )),
            "{xml}"
        );
        assert_eq!(field(xml, "gamesession"), "0");
        let id: u64 = field(xml, "audit_id").parse().unwrap();
        let records = recorder.snapshot().unwrap();
        let event = records.iter().find(|event| event.id.get() == id).unwrap();
        assert_eq!(event.target.kind(), TargetKind::Request);
        assert_eq!(event.condition.reason, reason);
        assert_eq!(event.decision, Decision::Reject);
        assert!(!format!("{event:?}").contains("private-input"));
        assert!(!xml.contains("private-input"));
    };
    assert_eq!(
        field(&tls(&device, "/serverinfo"), "ServerCodecModeSupport"),
        "1"
    );
    s.assert_denial(&tls(&impostor, "/applist"), ReasonCode::AuthInvalid);
    assert_eq!(field(&tls(&device, "/applist"), "AppTitle"), "Desktop");
    s.assert_denial(&tls(&impostor, "/resume"), ReasonCode::AuthInvalid);
    assert_eq!(
        field(
            &tls(&device, "/serverinfo"),
            "VibeshinePairedSessionControl"
        ),
        "1"
    );
    for query in ["/resume?pairedSessionApp=1", "/cancel?pairedSessionApp=1"] {
        s.assert_denial(&tls(&impostor, query), ReasonCode::AuthInvalid);
    }
    for query in ["/resume", "/launch?appid=2147483647&mode=1280x720x60"] {
        let missing = tls(&device, query);
        assert!(
            missing.contains("status_code=\"404\" status_message=\"STREAM_TARGET_UNAVAILABLE\""),
            "{missing}"
        );
        assert_eq!(field(&missing, "gamesession"), "0");
    }
    let record = streaming_host_sdk::state::config::ConfigRecord::<Vec<serde_json::Value>>::new(
        s.pairing.host.records.clone(),
        "library/apps-v1",
    )
    .unwrap();
    let cover_key = format!("library/covers/{}", "a".repeat(64));
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(5, 7)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    s.pairing
        .host
        .records
        .put(&cover_key, &png.into_inner())
        .unwrap();
    record
        .update(None, |_| {
            Ok(vec![
                serde_json::json!({"uuid":"test-game", "name":"Game & <test>", "cmd":"true", "image-path":cover_key}),
                serde_json::json!({"uuid":"prep-only-route", "name":"Prep Only", "prep-cmd":[{"do":"true", "undo":"true"}]}),
                serde_json::json!({"uuid":"detached-only-route", "name":"Detached Only", "cmd":[], "detached":["true"]}),
            ])
        })
        .unwrap();
    let apps = tls(&device, "/applist");
    assert!(apps.contains("Game &amp; &lt;test&gt;"));
    for name in ["Prep Only", "Detached Only"] {
        let app = apps
            .split(&format!("<AppTitle>{name}</AppTitle>"))
            .nth(1)
            .unwrap();
        let app_id = app
            .split("<ID>")
            .nth(1)
            .unwrap()
            .split("</ID>")
            .next()
            .unwrap();
        let uri = format!(
            "/launch?appid={app_id}&mode=1280x720x60&rikey={}&rikeyid=-7",
            HEXLOWER.encode(&[0x81; 16])
        );
        s.assert_denial(&tls(&impostor, &uri), ReasonCode::AuthInvalid);
        assert_eq!(field(&tls(&device, &uri), "gamesession"), "1");
        assert_eq!(field(&tls(&device, "/cancel"), "cancel"), "1");
    }
    let id = apps
        .split("<ID>")
        .nth(2)
        .unwrap()
        .split("</ID>")
        .next()
        .unwrap();
    let asset = format!("/appasset?appid={id}");
    s.assert_denial(&tls(&impostor, &asset), ReasonCode::AuthInvalid);
    let response = exchange_tls_bytes(service.https_addr(), &pin, Some(&device), &asset);
    let split = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    assert!(
        std::str::from_utf8(&response[..split])
            .unwrap()
            .contains("Content-Type: image/png")
    );
    assert_eq!(
        image::load_from_memory(&response[split + 4..])
            .unwrap()
            .width(),
        5
    );
    assert!(tls(&device, "/appasset?appid=2147483647").starts_with("HTTP/1.1 404"));
    assert_eq!(field(&tls(&device, "/applist"), "AppTitle"), "Desktop");
    let game_uri = format!(
        "/launch?appid={id}&mode=1280x720x60&rikey={}&rikeyid=-7",
        HEXLOWER.encode(&[0x81; 16])
    );
    let store = &s.pairing.host.records;
    let saved = store.get("library/apps-v1").unwrap().unwrap();
    store.put("library/apps-v1", b"invalid JSON").unwrap();
    let fallback = tls(&device, "/applist");
    assert_eq!(field(&fallback, "AppTitle"), "Desktop");
    assert!(!fallback.contains("Game &amp;"));
    assert_launch_refusal(
        &tls(&device, &game_uri),
        500,
        ReasonCode::StreamPrerequisiteUnavailable,
    );
    store.put("library/apps-v1", &saved).unwrap();
    assert!(tls(&device, "/applist").contains("Game &amp; &lt;test&gt;"));
    assert_eq!(field(&tls(&device, &game_uri), "gamesession"), "1");
    assert_eq!(field(&tls(&device, "/cancel"), "cancel"), "1");
    let key = [0x81; 16];
    let launch_uri = format!(
        "/launch?appid=1&mode=1280x720x60&rikey={}&rikeyid=-7",
        HEXLOWER.encode(&key)
    );
    for malformed in [
        "/launch?appid=1&mode=1280x720x60&rikey=private-input&rikeyid=-7".to_owned(),
        format!("{launch_uri}&rikey=private-input"),
        launch_uri.replace("1280x720x60", "private-input"),
        launch_uri.replace("rikeyid=-7", "rikeyid=private-input"),
    ] {
        assert_launch_refusal(
            &tls(&device, &malformed),
            400,
            ReasonCode::HttpInvalidRequest,
        );
    }
    // Neither the Windows desktop selector nor a resume-only precondition
    // participates in a new Linux launch.
    let with_hints = format!(
        "{launch_uri}&extension=1&extension=2&hdrMode=private-input&gcpersist=private-input&virtualDisplay=1&virtualDisplay=0&pairedSessionApp=1&pairedSessionApp=2"
    );
    assert_eq!(field(&tls(&device, &with_hints), "gamesession"), "1");
    assert_eq!(field(&tls(&device, "/cancel"), "cancel"), "1");
    let xml = tls(&device, &launch_uri);
    let url = field(&xml, "sessionUrl0");
    let address: SocketAddr = url.strip_prefix("rtspenc://").unwrap().parse().unwrap();
    let busy = tls(&device, &launch_uri);
    assert!(
        busy.contains("status_code=\"409\" status_message=\"STREAM_CAPACITY_EXHAUSTED\""),
        "{busy}"
    );
    let busy_id: u64 = field(&busy, "audit_id").parse().unwrap();
    let events = recorder.snapshot().unwrap();
    let refusal = events
        .iter()
        .find(|event| event.id.get() == busy_id)
        .unwrap();
    assert_eq!(
        refusal.condition.reason,
        ReasonCode::StreamCapacityExhausted
    );
    assert_eq!(refusal.target.kind(), TargetKind::Request);
    assert_eq!(refusal.decision, Decision::Reject);

    if let Some(oracle) = std::env::var_os("VIBESHINE_TEST_MOONLIGHT_ORACLE") {
        let result = std::process::Command::new(oracle)
            .arg(url)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        eprint!("{}", String::from_utf8_lossy(&result.stderr));
        assert_eq!(field(&tls(&device, &launch_uri), "gamesession"), "1");
    }

    let negotiate = || {
        let mut sealer = TestSealer::new(&key, TestDirection::ClientToHost).unwrap();
        let mut opener = TestOpener::new(&key, TestDirection::HostToClient).unwrap();
        let mut seq = 0;
        let mut rtsp = move |method: &str, target: &str, session: &str, body: &str| {
            seq += 1;
            let session = if session.is_empty() {
                String::new()
            } else {
                format!("Session: {session}\r\n")
            };
            let plain = format!(
                "{method} {target} RTSP/1.0\r\nCSeq: {seq}\r\n{session}Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let packet = sealer.seal(plain.as_bytes()).unwrap();
            let mut socket = TcpStream::connect(address).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(14)))
                .unwrap();
            socket.write_all(&packet).unwrap();
            let mut reply = Vec::new();
            socket.read_to_end(&mut reply).unwrap();
            let opened = opener.open(&reply).unwrap();
            let wire = String::from_utf8(opened.plaintext).unwrap();
            assert!(wire.contains(&format!("CSeq: {seq}\r\n")));
            wire
        };

        assert!(rtsp("OPTIONS", "*", "", "").starts_with("RTSP/1.0 200"));
        let description = rtsp("DESCRIBE", "/", "", "");
        assert!(description.contains("encryptionSupported:5"));
        assert!(!description.contains("PYROWAVE/90000"));
        let audio = rtsp("SETUP", "streamid=audio/0/0", "", "");
        let session = audio
            .split("Session: ")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        // A lost reply can be retried over a fresh authenticated envelope.
        // Keep the assigned session and port and do not skip the video step.
        let retried = rtsp("SETUP", "streamid=audio/0/0", "", "");
        assert!(retried.starts_with("RTSP/1.0 200"), "{retried}");
        for field in ["Session: ", "Transport: ", "X-SS-Ping-Payload: "] {
            assert_eq!(
                audio.lines().find(|line| line.starts_with(field)),
                retried.lines().find(|line| line.starts_with(field)),
            );
        }
        let wrong = rtsp("SETUP", "streamid=video/0/0", "wrong-token", "");
        assert!(wrong.starts_with("RTSP/1.0 403"));
        assert!(wrong.contains("X-Vibeshine-Reason: AUTHORIZATION_DENIED"));
        let ambiguous = rtsp(
            "SETUP",
            "streamid=video/0/0",
            &format!("{session}\r\nSession: wrong"),
            "",
        );
        assert!(ambiguous.starts_with("RTSP/1.0 403"));
        assert!(rtsp("SETUP", "streamid=video/0/0", session, "").contains("X-SS-Ping-Payload:"));
        assert!(rtsp("SETUP", "streamid=control/13/0", session, "").contains("X-SS-Connect-Data:"));
        (rtsp, session.to_owned())
    };
    let (mut rtsp, session) = negotiate();
    let sdp = concat!(
        "v=0\r\n",
        "a=x-nv-video[0].clientViewportWd:1280\r\n",
        "a=x-nv-video[0].clientViewportHt:720\r\n",
        "a=x-nv-video[0].maxFPS:60\r\n",
        "a=x-nv-video[0].packetSize:1024\r\n",
        "a=x-nv-vqos[0].bw.maximumBitrateKbps:6000\r\n",
        "a=x-nv-vqos[0].fec.minRequiredFecPackets:2\r\n",
        "a=x-ss-general.encryptionEnabled:1\r\n",
        "a=x-nv-general.useReliableUdp:13\r\n",
        "a=x-nv-audio.surround.numChannels:2\r\n",
    );
    // A peer cannot select PyroWave when the host has not established a
    // usable route. Observe the actual encrypted RTSP refusal and its audit,
    // then use a fresh launch for the ordinary profile below.
    let pyrowave = format!("{sdp}a=x-nv-vqos[0].bitStreamFormat:3\r\n");
    let refused = rtsp("ANNOUNCE", "streamid=control/13/0", &session, &pyrowave);
    assert!(refused.starts_with("RTSP/1.0 406"), "{refused}");
    let refusal_id: u64 = refused
        .lines()
        .find_map(|line| line.strip_prefix("X-Vibeshine-Audit-ID: "))
        .unwrap()
        .parse()
        .unwrap();
    let events = recorder.snapshot().unwrap();
    let event = events
        .iter()
        .find(|event| event.id.get() == refusal_id)
        .unwrap();
    assert_eq!(
        event.condition.reason,
        ReasonCode::StreamProfileIncompatible
    );
    assert_eq!(event.decision, Decision::Reject);
    assert!(matches!(
        event.evidence,
        streaming_host_services::Evidence::Host(streaming_host_services::HostEvidence::Fallbacks(
            _
        ))
    ));
    assert_eq!(field(&tls(&device, &launch_uri), "gamesession"), "1");
    // Every PyroWave alias is subject to the same route qualification and
    // audited reservation release as HEVC and AV1.
    for format in [1, 2, 16, 64, 100, 65536] {
        let (mut rtsp, session) = negotiate();
        let unavailable = format!("{sdp}a=x-nv-vqos[0].bitStreamFormat:{format}\r\n");
        let profile = rtsp("ANNOUNCE", "streamid=control/13/0", &session, &unavailable);
        assert!(profile.starts_with("RTSP/1.0 406"), "{profile}");
        assert!(profile.contains("X-Vibeshine-Reason: STREAM_PROFILE_INCOMPATIBLE"));
        let profile_id: u64 = profile
            .lines()
            .find_map(|line| line.strip_prefix("X-Vibeshine-Audit-ID: "))
            .unwrap()
            .parse()
            .unwrap();
        let recorded = recorder.snapshot().unwrap();
        let profile_event = recorded
            .iter()
            .find(|event| event.id.get() == profile_id)
            .unwrap();
        assert_eq!(
            profile_event.condition.reason,
            ReasonCode::StreamProfileIncompatible
        );
        assert_eq!(profile_event.decision, Decision::Reject);
        assert!(matches!(
            profile_event.evidence,
            streaming_host_services::Evidence::Host(
                streaming_host_services::HostEvidence::Fallbacks(_)
            )
        ));
        assert_eq!(field(&tls(&device, &launch_uri), "gamesession"), "1");
    }
    let (mut rtsp, session) = negotiate();
    let no_encryption = sdp.replace("encryptionEnabled:1", "encryptionEnabled:0");
    let security = rtsp(
        "ANNOUNCE",
        "streamid=control/13/0",
        &session,
        &no_encryption,
    );
    assert!(security.starts_with("RTSP/1.0 403"), "{security}");
    assert!(security.contains("X-Vibeshine-Reason: ENCRYPTION_REQUIRED"));
    assert_eq!(field(&tls(&device, &launch_uri), "gamesession"), "1");
    let (mut rtsp, session) = negotiate();
    let higher_bitrate = sdp.replace("maximumBitrateKbps:6000", "maximumBitrateKbps:610000");
    assert!(
        rtsp(
            "ANNOUNCE",
            "streamid=control/13/0",
            &session,
            &higher_bitrate
        )
        .starts_with("RTSP/1.0 200")
    );
    let management = streaming_host_display_engine::MODULE_ID;
    let display_revision = catalog
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == management)
        .unwrap()["revision"]
        .as_u64()
        .unwrap();
    settings
        .save(
            management,
            display_revision,
            [("manage".into(), serde_json::json!(true))].into(),
        )
        .unwrap();
    // Discard any notifications from the optional external client above.
    notifications.try_iter().for_each(drop);
    let pending = rtsp("PLAY", "/", &session, "");
    assert!(pending.starts_with("RTSP/1.0 503"), "{pending}");
    assert!(pending.contains("Retry-After: 1"));
    let pending_id: u64 = pending
        .lines()
        .find_map(|line| line.strip_prefix("X-Vibeshine-Audit-ID: "))
        .unwrap()
        .parse()
        .unwrap();
    let events = recorder.snapshot().unwrap();
    let assessment = events
        .iter()
        .find(|event| event.id.get() == pending_id)
        .unwrap();
    assert_eq!(assessment.target.kind(), TargetKind::Request);
    assert_eq!(
        assessment.condition.reason,
        ReasonCode::StreamPreparationDeadlineExceeded
    );
    assert!(pending.contains("X-Vibeshine-Reason: STREAM_PREPARATION_DEADLINE_EXCEEDED"));
    assert_eq!(assessment.decision, Decision::Reject);
    let streaming_host_services::Evidence::Host(
        streaming_host_services::HostEvidence::PreparationDeadline {
            deadline,
            pending: Some((reason, cause_id)),
        },
    ) = assessment.evidence
    else {
        panic!("the deadline lost the unresolved provider observation")
    };
    assert!(Instant::now() >= deadline);
    assert_eq!(reason, ReasonCode::CaptureNoViableBackend);
    let cause = events.iter().find(|e| e.id == cause_id).unwrap();
    assert_eq!(cause.target, assessment.target);
    assert_eq!(cause.decision, Decision::NeedsEvidence);
    assert!(
        events
            .iter()
            .filter(|e| e.target == assessment.target && e.condition.reason == reason)
            .count()
            >= 2
    );
    let next = || notifications.recv_timeout(Duration::from_secs(2)).unwrap();
    let (stream, planning) = next();
    assert_eq!(planning, None);
    assert_eq!(
        (stream.app_id, stream.width, stream.height, stream.fps),
        (1, 1280, 720, 60)
    );
    assert_eq!(next(), (stream, Some(Phase::Preparing)));
    assert_eq!(next(), (stream, Some(Phase::Aborted)));
    assert_eq!(field(&tls(&device, "/serverinfo"), "currentgame"), "0");
    assert_eq!(field(&tls(&device, &launch_uri), "gamesession"), "1");
    assert_eq!(field(&tls(&device, "/cancel"), "cancel"), "1");
    // The operator's unpair routes use Pairing::forget directly. Repinning
    // must allow a new launch immediately, proving the old slot was retired.
    assert_eq!(field(&tls(&device, &launch_uri), "gamesession"), "1");
    let before = recorder.snapshot().unwrap().last().unwrap().id;
    s.pairing.forget(device.cert.as_ref()).unwrap();
    assert!(recorder.snapshot().unwrap().iter().any(|event| {
        event.id.get() > before.get()
            && event.target.kind() == TargetKind::Session
            && event.condition.reason == ReasonCode::AuthorizationDenied
            && event.decision == Decision::Terminate
    }));
    s.assert_denial(&tls(&device, &launch_uri), ReasonCode::AuthInvalid);
    let (_, proof, matched) = transcript(&s, &device, PIN);
    assert!(matched);
    assert_eq!(
        field(
            &pair_command(&s.server, "clientpairingsecret", &proof),
            "paired"
        ),
        "1"
    );
    assert_eq!(
        field(&https(&s.server, &pin, Some(&device), CONFIRM), "paired"),
        "1"
    );
    assert_eq!(field(&tls(&device, &launch_uri), "gamesession"), "1");
    assert_eq!(field(&tls(&device, "/cancel"), "cancel"), "1");
    // With either worker winning the race, unpairing must leave no live
    // reservation for the revoked certificate.
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let launch = scope.spawn(|| {
            start.wait();
            tls(&device, &launch_uri)
        });
        start.wait();
        assert_eq!(field(&tls(&device, "/unpair"), "paired"), "0");
        let reply = launch.join().unwrap();
        if reply.contains("<paired>0</paired>") {
            s.assert_denial(&reply, ReasonCode::AuthInvalid);
        } else {
            assert_eq!(field(&reply, "gamesession"), "1");
        }
    });
    s.assert_denial(&tls(&device, &launch_uri), ReasonCode::AuthInvalid);
    let mut after_revocation = TcpStream::connect(address).unwrap();
    after_revocation
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let request = TestSealer::new(&key, TestDirection::ClientToHost)
        .unwrap()
        .seal(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n")
        .unwrap();
    if let Err(error) = after_revocation.write_all(&request) {
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
        ));
    }
    let mut response = Vec::new();
    let closed = after_revocation.read_to_end(&mut response);
    assert!(closed.is_ok() || closed.unwrap_err().kind() == std::io::ErrorKind::ConnectionReset);
    assert!(response.is_empty());
}

// Browser fixtures belong to the embedding application's checkout.
#[cfg(target_os = "linux")]
fn app_web() -> PathBuf {
    let root = std::env::var_os("STREAMING_TEST_APP_ROOT")
        .filter(|path| !path.is_empty())
        .expect("set STREAMING_TEST_APP_ROOT to the application checkout for browser tests");
    PathBuf::from(root).join("web")
}

#[cfg(moonlight_host)]
pub(crate) mod apollo;
#[cfg(target_os = "linux")]
mod calibration_integration;
mod management;
#[cfg(target_os = "linux")]
mod package_updates;
mod phone_pairing;
mod steam_host;

#[test]
fn steam_user_grid_wins_over_remote_even_at_low_resolution() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use streaming_host_sdk::library::{Artwork, ArtworkMime};
    let db = Database::new();
    let root = db.0.with_extension("steam-custom-grid");
    std::fs::create_dir_all(root.join("steamapps")).unwrap();
    std::fs::write(
        root.join("steamapps/libraryfolders.vdf"),
        "libraryfolders { }",
    )
    .unwrap();
    let grid = root.join("userdata/1/config/grid");
    std::fs::create_dir_all(&grid).unwrap();
    let mut custom = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(20, 30)
        .write_to(&mut custom, image::ImageFormat::Png)
        .unwrap();
    std::fs::write(grid.join("42p.png"), custom.into_inner()).unwrap();
    let mut pairing = Pairing::open_with_protected(&db.0, &db.1, |_| {})
        .unwrap()
        .with_steam_library_source(Box::new(streaming_host_steam_library::SteamProvider::new(
            vec![root.clone()],
        )));
    let calls = Arc::new(AtomicUsize::new(0));
    let invoked = calls.clone();
    let mut remote = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(40, 60)
        .write_to(&mut remote, image::ImageFormat::Png)
        .unwrap();
    let remote = remote.into_inner();
    pairing.steam_artwork_broker = Some(
        crate::steam_artwork_broker::SteamArtworkBroker::with_fetch(move |_| {
            invoked.fetch_add(1, Ordering::SeqCst);
            Ok(Artwork {
                bytes: remote.clone(),
                mime: ArtworkMime::Png,
            })
        }),
    );
    let cover = crate::artwork::resolve(
        &pairing,
        &crate::artwork::CoverReference::Steam("42".into()),
    )
    .unwrap()
    .unwrap();
    assert_eq!(image::load_from_memory(&cover.bytes).unwrap().width(), 20);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let cache = root.join("appcache/librarycache");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::rename(grid.join("42p.png"), cache.join("42_library_600x900.png")).unwrap();
    let cover = crate::artwork::resolve(
        &pairing,
        &crate::artwork::CoverReference::Steam("42".into()),
    )
    .unwrap()
    .unwrap();
    assert_eq!(image::load_from_memory(&cover.bytes).unwrap().width(), 40);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(moonlight_host)]
#[path = "../../../tests/support/rtsp.rs"]
pub(crate) mod rtsp_fixture;

#[cfg(target_os = "macos")]
mod macos_streaming;

#[cfg(all(windows, target_arch = "x86_64"))]
mod windows_streaming;

#[cfg(moonlight_host)]
pub(crate) mod client_protocol;

#[cfg(moonlight_host)]
mod remote_sessions;
#[cfg(moonlight_host)]
mod usbip;

#[cfg(moonlight_host)]
fn encrypted_h264_play(xml: &str, key: &[u8; 16]) -> String {
    assert_eq!(field(xml, "gamesession"), "1", "{xml}");
    encrypted_h264_exchange(xml, key, "640", "480")
}

#[cfg(moonlight_host)]
fn encrypted_h264_exchange(xml: &str, key: &[u8; 16], width: &str, height: &str) -> String {
    use crate::moonlight::{TestDirection, TestOpener, TestSealer};
    let address: SocketAddr = field(xml, "sessionUrl0")
        .strip_prefix("rtspenc://")
        .unwrap()
        .parse()
        .unwrap();
    let mut sealer = TestSealer::new(key, TestDirection::ClientToHost).unwrap();
    let mut opener = TestOpener::new(key, TestDirection::HostToClient).unwrap();
    let mut seq = 0;
    let mut rtsp = |method: &str, target: &str, session: &str, body: &str| {
        seq += 1;
        let session = if session.is_empty() {
            String::new()
        } else {
            format!("Session: {session}\r\n")
        };
        let plain = format!(
            "{method} {target} RTSP/1.0\r\nCSeq: {seq}\r\n{session}Content-Length: {}\r\n\r\n{body}",
            body.len(),
        );
        let mut socket = TcpStream::connect(address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        socket
            .write_all(&sealer.seal(plain.as_bytes()).unwrap())
            .unwrap();
        let mut prefix = [0; 4];
        socket.read_exact(&mut prefix).unwrap();
        let length = (u32::from_be_bytes(prefix) & 0x7fff_ffff) as usize;
        assert!(length <= 128 * 1024);
        let mut bytes = vec![0; 24 + length];
        bytes[..4].copy_from_slice(&prefix);
        socket.read_exact(&mut bytes[4..]).unwrap();
        let reply = String::from_utf8(opener.open(&bytes).unwrap().plaintext).unwrap();
        if method != "PLAY" {
            assert!(
                reply.starts_with("RTSP/1.0 200"),
                "{method} failed: {reply}"
            );
        }
        assert!(reply.contains(&format!("CSeq: {seq}\r\n")));
        reply
    };
    rtsp("OPTIONS", "*", "", "");
    rtsp("DESCRIBE", "/", "", "");
    let audio = rtsp("SETUP", "streamid=audio/0/0", "", "");
    let session = audio
        .split("Session: ")
        .nth(1)
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    rtsp("SETUP", "streamid=video/0/0", session, "");
    rtsp("SETUP", "streamid=control/13/0", session, "");
    let sdp = concat!(
        "v=0\r\n",
        "a=x-nv-video[0].clientViewportWd:640\r\n",
        "a=x-nv-video[0].clientViewportHt:480\r\n",
        "a=x-nv-video[0].maxFPS:60\r\n",
        "a=x-nv-video[0].packetSize:1024\r\n",
        "a=x-nv-vqos[0].bw.maximumBitrateKbps:6000\r\n",
        "a=x-nv-vqos[0].fec.minRequiredFecPackets:2\r\n",
        "a=x-ss-general.encryptionEnabled:1\r\n",
        "a=x-nv-general.useReliableUdp:13\r\n",
        "a=x-nv-audio.surround.numChannels:2\r\n",
    );
    let sdp = sdp
        .replace("Wd:640", &format!("Wd:{width}"))
        .replace("Ht:480", &format!("Ht:{height}"));
    rtsp("ANNOUNCE", "streamid=control/13/0", session, &sdp);
    rtsp("PLAY", "/", session, "")
}

#[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
#[test]
fn console_only_rejects_stale_isolated_routes() {
    let db = Database::new();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = seen.clone();
    let mut service = Service::configure(&db, |p| {
        p.with_device_status(
            ClientFeature {
                provider: "multiuser",
                feature: "multiseat-local",
                client: "core.multiseat",
                version: 2,
                capability: || None,
                exclusive: None,
            },
            move |id| {
                observed.lock().unwrap().push(id.to_owned());
                "session-inactive"
            },
        )
        .unwrap()
    });
    service.enable_streaming();
    let device = Device::new();
    let (pin, proof, matched) = transcript(&service, &device, PIN);
    assert!(matched);
    pair_command(&service.server, "clientpairingsecret", &proof);
    let call = |path: &str| https(&service.server, &pin, Some(&device), path);
    assert_eq!(field(&call(CONFIRM), "paired"), "1");
    assert!(!http(&service.server, "/serverinfo").contains("session-inactive"));
    assert!(seen.lock().unwrap().is_empty());
    assert!(call("/serverinfo?uniqueid=spoof").contains("session-inactive"));
    assert!(call("/serverinfo").contains("session-inactive"));
    {
        let ids = seen.lock().unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0].len(), 36);
        assert_eq!(ids[0], ids[1]);
    }
    let args = "appid=1&mode=1280x720x60&rikey=88888888888888888888888888888888&rikeyid=5";
    for action in ["launch", "resume"] {
        for route in [
            format!("/seat-v2/isolated/{action}?{args}"),
            format!("/{action}?{args}&pairedSeatV2=isolated"),
        ] {
            let denied = call(&route);
            assert!(!denied.contains("<sessionUrl0>"));
            assert!(!denied.contains("status_code=\"200\""));
        }
    }
    assert_eq!(field(&call(&format!("/launch?{args}")), "gamesession"), "1");
}

#[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
#[test]
fn one_pairing_two_exclusive_channels() {
    let db = Database::new();
    let feature = ClientFeature {
        provider: "multiuser",
        feature: "multiseat-local",
        client: "core.multiseat",
        version: 2,
        capability: || Some("isolated"),
        exclusive: Some(streaming_host_sdk::session::ExclusiveLaunch {
            namespace: "seat-v2",
            selector: "pairedSeatV2",
        }),
    };
    let mut service = Service::configure(&db, |p| p.with_parallel_target(feature).unwrap());
    service.enable_streaming();
    let device = Device::new();
    let (pin, proof, matched) = transcript(&service, &device, PIN);
    assert!(matched);
    pair_command(&service.server, "clientpairingsecret", &proof);
    assert_eq!(
        field(
            &https(&service.server, &pin, Some(&device), CONFIRM),
            "paired"
        ),
        "1"
    );
    let path = "/seat-v2/isolated/launch?appid=1&mode=1280x720x60&rikey=88888888888888888888888888888888&rikeyid=5";
    assert_eq!(
        field(
            &https(&service.server, &pin, Some(&device), path),
            "gamesession"
        ),
        "0"
    );
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let host = NetworkHost::new(service.audit.clone(), Arc::new(StderrEmergencyLog));
    let mut grants = PluginNetworkGrants::default();
    grants.allow_rtsp(bind, [bind.ip()]);
    service
        .server
        .enable_parallel_streaming(&host.plugin_network("paired-test", grants), bind)
        .unwrap();
    let call = |query: &str| https(&service.server, &pin, Some(&device), query);
    assert!(call("/serverinfo").contains("multiseat-local"));
    assert!(call("/seat-v2/isolated/serverinfo").contains("multiseat-local"));
    assert!(!http(&service.server, "/serverinfo").contains("multiseat-local"));
    assert_eq!(
        field(&call(&path.replace("/isolated/", "/other/")), "gamesession"),
        "0"
    );
    let left = call(path);
    assert_eq!(field(&left, "gamesession"), "1");
    assert!(call(path).contains("status_code=\"409\""));
    let right = call(&path.replace("/seat-v2/isolated", ""));
    assert_eq!(field(&right, "gamesession"), "1");
    assert_ne!(field(&left, "sessionUrl0"), field(&right, "sessionUrl0"));
    call("/unpair");
    assert!(!call("/serverinfo").contains("multiseat-local"));
    let denied = call(path);
    assert!(denied.contains("<audit_id>") && !denied.contains("<sessionUrl0>"));
}

#[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
#[test]
fn seat_suggestions_and_independent_paired_reservations() {
    let console = ClientFeature {
        provider: "multiuser",
        exclusive: Some(streaming_host_sdk::session::ExclusiveLaunch {
            namespace: "seat-v1",
            selector: "pairedSeatV1",
        }),
        feature: "multiseat",
        version: 1,
        client: "core.multiseat",
        capability: || Some("console"),
    };
    let isolated = ClientFeature {
        capability: || Some("isolated"),
        ..console
    };
    let a = Database::new();
    let b = Database::new();
    let old = Database::new();
    let setup = |db: &Database, feature| {
        let mut service = Service::configure(db, |p| match feature {
            Some(feature) => p.with_client_feature(feature).unwrap(),
            None => p,
        });
        service.enable_streaming();
        let device = Device::new();
        let (pin, proof, matched) = transcript(&service, &device, PIN);
        assert!(matched);
        assert_eq!(
            field(
                &pair_command(&service.server, "clientpairingsecret", &proof),
                "paired"
            ),
            "1"
        );
        assert_eq!(
            field(
                &https(&service.server, &pin, Some(&device), CONFIRM),
                "paired"
            ),
            "1"
        );
        assert!(!http(&service.server, "/serverinfo").contains("VibeshinePlugins"));
        move |query: &str| https(&service.server, &pin, Some(&device), query)
    };
    let other = Database::new();
    let independent = setup(
        &other,
        Some(ClientFeature {
            provider: "test.provider",
            feature: "workspace",
            client: "test.workspaces",
            version: 3,
            capability: || Some("studio"),
            exclusive: Some(streaming_host_sdk::session::ExclusiveLaunch {
                namespace: "work-v3",
                selector: "pairedWorkspaceV3",
            }),
        }),
    );
    let first = setup(&a, Some(isolated));
    let second = setup(&b, Some(console));
    let legacy = setup(&old, None);
    assert!(
        first("/serverinfo")
            .contains(r#"client="core.multiseat" version="1" capability="isolated""#)
    );
    assert!(second("/serverinfo").contains(r#"capability="console""#));
    assert!(!legacy("/serverinfo").contains("VibeshinePlugins"));
    let args = "?appid=1&mode=1280x720x60&rikey=88888888888888888888888888888888&rikeyid=5";
    let child = format!("/seat-v1/isolated/launch{args}");
    let local = format!("/seat-v1/console/launch{args}");
    for denied in [
        second(&child),
        first(&local),
        legacy(&child),
        legacy(&format!("/launch{args}&pairedSeatV1=isolated")),
        first(&format!("/launch{args}&pairedWorkspaceV3=studio")),
        second(&format!("/launch{args}&pairedSeatV1=isolated")),
        first(&format!("{child}&pairedSeatV1=console")),
    ] {
        assert_eq!(field(&denied, "gamesession"), "0");
        assert!(denied.contains("<audit_id>"));
    }
    assert_eq!(field(&independent(&child), "gamesession"), "0");
    let work = format!("/work-v3/studio/launch{args}");
    assert_eq!(field(&first(&work), "gamesession"), "0");
    assert_eq!(
        field(
            &independent(&format!("{work}&pairedWorkspaceV3=studio")),
            "gamesession"
        ),
        "0"
    );
    assert_eq!(field(&independent(&work), "gamesession"), "1");
    assert!(independent(&work).contains("status_code=\"409\""));
    let left = first(&child);
    let right = second(&local);
    assert_eq!(field(&left, "gamesession"), "1");
    assert_eq!(field(&right, "gamesession"), "1");
    assert_ne!(field(&left, "sessionUrl0"), field(&right, "sessionUrl0"));
    assert!(first(&child).contains("status_code=\"409\""));
    assert!(second(&local).contains("status_code=\"409\""));
    assert_eq!(
        field(&legacy(&format!("/launch{args}")), "gamesession"),
        "1"
    );
}

#[cfg(target_os = "linux")]
mod client_integration;
#[cfg(target_os = "linux")]
mod hosted_viewer;

#[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
#[test]
fn retired_fields_import_once_and_stay_out_of_core_edits() {
    use streaming_host_sdk::settings::{Field, Schema};
    let (db, first) = crate::tests::moonlight_pairing_fixture();
    let field = "example_budget";
    let schema =
        || Schema::from_fields("Example", [Field::integer(field, "Budget", 60, 10..=100)]).unwrap();
    streaming_host_sdk::state::config::ConfigRecord::<crate::config::Settings>::new(
        first.host.records.clone(),
        "config/v1",
    )
    .unwrap()
    .update(None, |old| {
        let mut saved = old.clone();
        saved.options.insert(field.into(), 45.into());
        Ok(saved)
    })
    .unwrap();
    let current = first.config.snapshot().unwrap();
    assert!(current.value.wire().get(field).is_none());
    assert!(current.value.option(field).is_none());
    assert!(
        first
            .config
            .save(&serde_json::json!({(field):20}), false, None)
            .is_err()
    );
    first
        .config
        .save(&serde_json::json!({}), true, None)
        .unwrap();
    let reader = first.register_plugin_settings("example", schema()).unwrap();
    let imported = reader.snapshot().unwrap();
    assert_eq!(imported.get::<u8>(field).unwrap(), 45);
    first
        .plugin_settings()
        .save(
            "example",
            imported.revision,
            [(field.to_owned(), 73.into())].into(),
        )
        .unwrap();
    drop(first);
    let next = crate::Pairing::open_with_protected(&db.0, &db.1, |_| unreachable!()).unwrap();
    let reopened = next.register_plugin_settings("example", schema()).unwrap();
    assert_eq!(reopened.snapshot().unwrap().get::<u8>(field).unwrap(), 73);
}

#[cfg(target_os = "linux")]
mod desktop_lifecycle;

#[cfg(target_os = "linux")]
#[test]
fn desktop_retained_worker_exposes_generation_and_only_accepts_matching_quit() {
    use serde_json::{Value, json};
    let db = Database::new();
    let feature = ClientFeature {
        provider: "multiuser",
        feature: "multiseat",
        client: "core.multiseat",
        version: 1,
        capability: || Some("console"),
        exclusive: Some(streaming_host_sdk::session::ExclusiveLaunch {
            namespace: "seat-v1",
            selector: "pairedSeatV1",
        }),
    };
    let mut svc = Service::configure(&db, |p| {
        apollo::install(p)
            .with_client_feature(feature)
            .unwrap()
            .with_session_worker(
                feature.provider,
                "seat-v1",
                "isolated",
                Box::new(move |_, _, _, _| {
                    let mut cancelled = false;
                    Ok(Box::new(move |message, _, out| {
                        let request: Value = serde_json::from_slice(message)?;
                        let reply =
                            if request.get("Start").is_some() || request.get("Resume").is_some() {
                                json!({"Reserved": 50000})
                            } else if request.get("Delivered").is_some() {
                                json!("Acknowledged")
                            } else if let Some(id) = request.get("Cancel") {
                                assert_eq!(id, 1);
                                cancelled = true;
                                json!("Cancelled")
                            } else if cancelled {
                                json!("Empty")
                            } else {
                                json!("Retained")
                            };
                        out.extend(serde_json::to_vec(&reply)?);
                        Ok(())
                    }))
                }),
            )
            .unwrap()
    });
    svc.enable_streaming();
    let device = Device::new();
    let other = Device::new();
    let pin = &svc.pairing.host.cert;
    for d in [&device, &other] {
        svc.pairing.host.trust(&d.cert, None).unwrap();
    }
    let call = |path: &str| https(&svc.server, pin, Some(&device), path);
    let path = "/seat-v1/isolated/launch?appid=1&mode=1280x720x60&rikey=88888888888888888888888888888888&rikeyid=5";
    let info = "/seat-v1/isolated/serverinfo";
    assert!(call(path).contains("sessionUrl0"));
    let until = std::time::Instant::now() + Duration::from_secs(3);
    let status = loop {
        let status = call(info);
        if status.contains("WorkerGeneration") {
            break status;
        }
        assert!(std::time::Instant::now() < until, "{status}");
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(field(&status, "currentgame"), "1");
    let generation = field(&status, "WorkerGeneration");
    assert_eq!(generation.len(), 32);
    assert!(!call("/serverinfo").contains("WorkerGeneration"));
    assert!(!https(&svc.server, pin, Some(&other), info).contains("WorkerGeneration"));
    let quit = format!("/seat-v1/isolated/cancel?pairedSessionApp=1&workerGeneration={generation}");
    for bad in [
        quit.replace(&generation, "00000000000000000000000000000000"),
        quit.replace("App=1", "App=2"),
        quit.replace("/seat-v1/isolated", ""),
        quit.replace("isolated", "console"),
        format!("{quit}&pairedSessionApp=1"),
    ] {
        assert!(!call(&bad).contains("<cancel>1"), "{bad}");
    }
    assert!(!https(&svc.server, pin, Some(&other), &quit).contains("<cancel>1"));
    assert!(call(&path.replace("launch", "resume")).contains("sessionUrl0"));
    assert_eq!(field(&call(info), "WorkerGeneration"), generation);
    assert!(call(&quit).contains("<cancel>1"));
    assert!(!call(&quit).contains("<cancel>1"));
}

#[cfg(target_os = "linux")]
#[test]
fn desktop_worker_failures_reach_the_client_and_matching_audit_without_private_data() {
    use std::io;
    use streaming_host_sdk::session::WorkerDiagnostic;
    let db = Database::new();
    let feature = ClientFeature {
        provider: "multiuser",
        feature: "multiseat",
        client: "core.multiseat",
        version: 1,
        capability: || Some("console"),
        exclusive: Some(streaming_host_sdk::session::ExclusiveLaunch {
            namespace: "seat-v1",
            selector: "pairedSeatV1",
        }),
    };
    let attempt = std::sync::atomic::AtomicUsize::new(0);
    let mut svc = Service::configure(&db, |p| {
        apollo::install(p)
            .with_client_feature(feature)
            .unwrap()
            .with_session_worker(
                feature.provider,
                "seat-v1",
                "isolated",
                Box::new(move |_, _, _, _| {
                    match attempt.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                        0 => Err(io::Error::other(WorkerDiagnostic(
                            "RDP sign-in failed",
                            Some(42),
                        ))),
                        1 => Ok(Box::new(|_, _, _| {
                            Err(io::Error::new(io::ErrorKind::BrokenPipe, "private payload"))
                        })),
                        _ => Ok(Box::new(|_, _, out| {
                            out.extend_from_slice(br#"{"Failed":"Output"}"#);
                            Ok(())
                        })),
                    }
                }),
            )
            .unwrap()
    });
    svc.enable_streaming();
    let device = Device::new();
    svc.pairing.host.trust(&device.cert, None).unwrap();
    for expected in [
        "Desktop worker startup: RDP sign-in failed (code 42)",
        "Desktop launch: broken pipe",
        "Desktop worker could not prepare the remote display",
    ] {
        let reply = https(
            &svc.server,
            &svc.pairing.host.cert,
            Some(&device),
            "/seat-v1/isolated/launch?appid=1&mode=1280x720x60&rikey=88888888888888888888888888888888&rikeyid=5",
        );
        assert!(
            reply.contains("status_code=\"404\" status_message=\"STREAM_TARGET_UNAVAILABLE\""),
            "{reply}"
        );
        assert!(!reply.contains("private payload") && !reply.contains("sessionUrl0"));
        assert_eq!(field(&reply, "status_detail"), expected);
        let id: u64 = field(&reply, "audit_id").parse().unwrap();
        let events = svc.audit.snapshot().unwrap();
        let event = events.iter().find(|event| event.id.get() == id).unwrap();
        assert_eq!(event.condition.error.as_deref(), Some(expected));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn one_pin_routes_only_verified_desktop_requests_to_the_worker() {
    check_desktop_requests(simulated_desktop);
}

#[cfg(target_os = "linux")]
#[test]
fn desktop_worker_reserves_the_configured_rtsp_group_and_releases_it() {
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = tcp.local_addr().unwrap().port();
    let base = port.checked_sub(21).unwrap();
    drop(tcp);
    let address =
        check_desktop_requests(move |feature| simulated_desktop_port(feature, Some(base)));
    assert_eq!(address.port(), port);
}

#[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
fn check_desktop_requests(
    launch: impl Fn(ClientFeature) -> std::io::Result<streaming_host_sdk::session::WorkerChannel>
    + Send
    + Sync
    + 'static,
) -> SocketAddr {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct DesktopSettings;
    impl streaming_host_sdk::client::Protocol for DesktopSettings {
        fn manifest(&self) -> streaming_host_sdk::client::Manifest {
            use streaming_host_sdk::settings::{Field, FieldKind, Schema};
            let mut manifest = streaming_host_sdk::client::Manifest::default();
            manifest.device.schema = Some(
                Schema::from_fields(
                    "Multiseat",
                    [Field::new(
                        "windows_account",
                        "Account",
                        FieldKind::Text {
                            default: String::new(),
                            max_length: 20,
                        },
                    )],
                )
                .unwrap(),
            );
            manifest
        }
    }
    let db = Database::new();
    let started = Arc::new(AtomicUsize::new(0));
    let probe = started.clone();
    let feature = ClientFeature {
        provider: "multiuser",
        feature: "multiseat",
        client: "core.multiseat",
        version: 1,
        capability: || Some("console"),
        exclusive: Some(streaming_host_sdk::session::ExclusiveLaunch {
            namespace: "seat-v1",
            selector: "pairedSeatV1",
        }),
    };
    let mut svc = Service::configure(&db, |p| {
        apollo::install(p)
            .with_client_extension(feature.provider, DesktopSettings)
            .unwrap()
            .with_client_feature(feature)
            .unwrap()
            .with_session_worker(
                feature.provider,
                "seat-v1",
                "isolated",
                Box::new(move |id, w, h, preferences| {
                    assert_eq!(preferences.len(), 1);
                    assert_eq!(preferences["windows_account"], "Other User");
                    assert_eq!((w, h), (1280, 720));
                    assert_eq!(id.len(), 36);
                    probe.fetch_add(1, Ordering::SeqCst);
                    launch(feature)
                }),
            )
            .unwrap()
    });
    svc.pairing
        .config
        .save(
            &serde_json::json!({
                "pyrowave": false,
                "pyrowave_critical_fec_percentage": 37,
                "adapter_name": "test-adapter",
            }),
            false,
            None,
        )
        .unwrap();
    svc.enable_streaming();
    let device = Device::new();
    svc.pairing.host.trust(&device.cert, None).unwrap();
    let pin = &svc.pairing.host.cert;
    let call = |path: &str| https(&svc.server, pin, Some(&device), path);
    let path = "/seat-v1/isolated/launch?appid=1&mode=1280x720x60&rikey=88888888888888888888888888888888&rikeyid=5";
    assert_eq!(
        field(&call("/seat-v1/isolated/serverinfo"), "currentgame"),
        "0"
    );
    assert!(!https(&svc.server, pin, Some(&Device::new()), path).contains("sessionUrl0"));
    for bad in [
        path.replace("/launch", "/resume"),
        format!("{path}&pairedSeatV1=console"),
        path.replace("appid=1", "appid=3"),
        path.replace("1280", "0"),
        format!("{path}&pairedOtherV1=console"),
    ] {
        assert!(!call(&bad).contains("sessionUrl0"));
    }
    assert_eq!(started.load(Ordering::SeqCst), 0);
    let map = |name: &str| {
        client_protocol::save(&svc, &device, serde_json::json!({"windows_account": name}))
    };
    map("Other User");
    let worker = call(path);
    assert!(worker.contains("<gamesession>1"), "{worker}");
    assert!(call(path).contains("409"));
    let console = call(&path.replace("/isolated/", "/console/"));
    assert_ne!(
        field(&worker, "sessionUrl0"),
        field(&console, "sessionUrl0")
    );
    assert_eq!(started.load(Ordering::SeqCst), 1);
    map("");
    assert!(!call(&path.replace("/launch", "/resume")).contains("sessionUrl0"));
    assert_eq!(started.load(Ordering::SeqCst), 1);
    call("/unpair");
    assert!(!call(path).contains("sessionUrl0"));
    let addr: SocketAddr = field(&worker, "sessionUrl0")
        .strip_prefix("rtspenc://")
        .unwrap()
        .parse()
        .unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(4);
    while TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
        assert!(std::time::Instant::now() < until);
        thread::sleep(Duration::from_millis(100));
    }
    addr
}

#[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
#[test]
fn trusted_desktop_callback_routes_an_authenticated_launch_and_retires_its_channel() {
    use serde_json::{Value, json};
    // The stock Windows desktop worker acquires a real remote output. Use
    // another private pairing service for just the reservation instead.
    let database = Arc::new(Database::new());
    let (closed, events) = mpsc::channel();
    let advertised = check_desktop_requests(move |feature| {
        let mut child = Service::configure(&database, |p| {
            apollo::install(p)
                .with_client_feature(ClientFeature {
                    capability: || Some("isolated"),
                    ..feature
                })
                .unwrap()
        });
        child.enable_streaming();
        let local = Device::new();
        child.pairing.host.trust(&local.cert, None).unwrap();
        let mut reservation = None;
        let mut delivered = false;
        let closed = closed.clone();
        Ok(Box::new(move |message, _, out| {
            let request: Value = serde_json::from_slice(message)?;
            let reply = if let Some(start) = request.get("Start") {
                assert!(reservation.is_none());
                assert_eq!(start[0]["settings"]["pyrowave"], false);
                assert_eq!(start[0]["settings"]["pyrowave_critical_fec_percentage"], 37);
                assert_eq!(start[0]["settings"]["adapter_name"], "test-adapter");
                assert_eq!(start[0]["width"], 1280);
                assert_eq!(start[0]["height"], 720);
                assert!(start[0]["apps"].as_array().unwrap().is_empty());
                let fields = &start[1];
                assert_eq!(fields["appid"], "1");
                assert_eq!(fields["mode"], "1280x720x60");
                let mut query = form_urlencoded::Serializer::new(String::new());
                for key in ["appid", "mode", "rikey", "rikeyid"] {
                    query.append_pair(key, fields[key].as_str().unwrap());
                }
                let result = https(
                    &child.server,
                    &child.pairing.host.cert,
                    Some(&local),
                    &format!("/seat-v1/isolated/launch?{}", query.finish()),
                );
                assert_eq!(field(&result, "gamesession"), "1");
                let addr: SocketAddr = field(&result, "sessionUrl0")
                    .strip_prefix("rtspenc://")
                    .unwrap()
                    .parse()
                    .unwrap();
                assert!(addr.ip().is_loopback());
                drop(socket(addr));
                reservation = Some(addr);
                json!({"Reserved":addr.port()})
            } else if request.get("Delivered").is_some() {
                assert_eq!(request["Delivered"], true);
                assert!(!delivered && reservation.is_some());
                delivered = true;
                json!("Acknowledged")
            } else {
                let poll = request.get("Poll").expect("unexpected desktop operation");
                assert!(delivered);
                if poll["access"] == 0 || poll["disconnect"] == true {
                    child.server.handler.sessions.as_ref().unwrap().shutdown();
                    closed.send(reservation.take().unwrap()).unwrap();
                    json!("Empty")
                } else {
                    json!("Pending")
                }
            };
            serde_json::to_writer(out, &reply)?;
            Ok(())
        }))
    });
    let address = events.recv_timeout(Duration::from_secs(4)).unwrap();
    assert_eq!(address, advertised);
    assert!(TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_err());
    println!(
        "Trusted desktop factory reserved a distinct loopback session and acknowledged delivery. Withdrawal closed the child listener."
    );
}

#[cfg(target_os = "linux")]
fn simulated_desktop(
    feature: ClientFeature,
) -> std::io::Result<streaming_host_sdk::session::WorkerChannel> {
    simulated_desktop_port(feature, None)
}

#[cfg(target_os = "linux")]
fn simulated_desktop_port(
    feature: ClientFeature,
    base: Option<u16>,
) -> std::io::Result<streaming_host_sdk::session::WorkerChannel> {
    let (mut parent, child) = std::os::unix::net::UnixStream::pair()?;
    thread::spawn(move || {
        let host = NetworkHost::new(
            Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(32).unwrap())),
            Arc::new(StderrEmergencyLog),
        );
        crate::moonlight::worker::run_desktop_worker_with_ports(
            child,
            host,
            |_| base,
            |p| {
                let p = apollo::install(p);
                client_integration::disable_capture(&p)?;
                p.with_client_feature(ClientFeature {
                    capability: || Some("isolated"),
                    ..feature
                })
            },
        )
        .unwrap();
    });
    Ok(Box::new(move |bytes, timeout, reply| {
        parent.set_read_timeout(Some(timeout))?;
        parent.write_all(&(bytes.len() as u32).to_le_bytes())?;
        parent.write_all(bytes)?;
        let mut n = [0; 4];
        parent.read_exact(&mut n)?;
        reply.resize(u32::from_le_bytes(n) as usize, 0);
        parent.read_exact(reply)
    }))
}

#[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
mod studio_target;

#[cfg(moonlight_host)]
#[test]
fn greeter_only_admits_the_enrolled_desktop_and_observes_revocation() {
    let database = Database::new();
    let enrolled = Device::new();
    let other = Device::new();
    let pin = crate::moonlight::certificate_id(&enrolled.cert);
    let mut service = Service::configure(&database, |pairing| pairing.for_greeter(pin));
    service.enable_streaming();
    for device in [&enrolled, &other] {
        service
            .pairing
            .host
            .trust(&device.cert, Some("paired"))
            .unwrap();
    }
    let request = |device: &Device, target: &str| {
        https(
            &service.server,
            &service.pairing.host.cert,
            Some(device),
            target,
        )
    };
    let launch =
        "/launch?appid=1&mode=1280x720x60&rikey=81818181818181818181818181818181&rikeyid=-7";
    for route in ["/applist", launch, "/resume", "/cancel"] {
        assert!(request(&other, route).contains("status_code=\"403\""));
    }
    for route in ["/pair", "/unpair", "/actions/clipboard"] {
        assert!(request(&enrolled, route).contains("status_code=\"403\""));
    }
    let list = request(&enrolled, "/applist");
    assert_eq!(list.matches("<App>").count(), 1, "{list}");
    assert_eq!(field(&list, "AppTitle"), "Desktop");
    assert!(!request(&enrolled, &launch.replace("appid=1", "appid=2")).contains("<gamesession>1"));
    let response = request(&enrolled, launch);
    assert!(
        response.contains("<gamesession>1</gamesession>"),
        "{response}"
    );
    service.pairing.host.forget(&enrolled.cert).unwrap();
    assert!(request(&enrolled, "/applist").contains("status_code=\"403\""));
}

#[test]
fn greeter_accepts_all_paired_desktops_but_never_pairs_or_admits_revoked_clients() {
    let database = Database::new();
    let mut service = Service::configure(&database, |p| p.for_paired_greeter());
    service.enable_streaming();
    let first = Device::new();
    let second = Device::new();
    let request = |device: &Device, route| {
        https(
            &service.server,
            &service.pairing.host.cert,
            Some(device),
            route,
        )
    };
    for device in [&first, &second] {
        assert!(request(device, "/applist").contains("status_code=\"403\""));
        service
            .pairing
            .host
            .trust(&device.cert, Some("paired"))
            .unwrap();
        assert_eq!(field(&request(device, "/applist"), "AppTitle"), "Desktop");
        for route in ["/pair", "/unpair", "/actions/clipboard"] {
            assert!(request(device, route).contains("status_code=\"403\""));
        }
    }
    service.pairing.host.forget(&first.cert).unwrap();
    assert!(request(&first, "/applist").contains("status_code=\"403\""));
    let launch =
        "/launch?appid=1&mode=1280x720x60&rikey=81818181818181818181818181818181&rikeyid=-7";
    assert!(request(&second, launch).contains("<gamesession>1</gamesession>"));
}
