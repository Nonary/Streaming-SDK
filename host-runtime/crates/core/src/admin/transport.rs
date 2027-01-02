//! The trusted side owns the accepted transport, peer, private key, account,
//! grants and audit log. A fresh worker gets one unnamed IPC channel, never
//! a listening socket or an interface for initiating arbitrary host calls.
#[cfg(test)]
#[path = "../../console-transport/src/http.rs"]
pub(super) mod http;
#[path = "../../console-transport/src/protocol.rs"]
pub(super) mod protocol;
use super::{auth::Certificates, wire::Request};
use crate::web::RequestReadError;
use protocol::{Call, Identity, Sign, Tag, invalid};
use rustls::{SignatureScheme, sign::CertifiedKey};
use std::io::{self, Read, Write};
use streaming_host_sdk::network::TcpConnection;

#[cfg(unix)]
mod process {
    use super::*;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    use std::{
        os::fd::OwnedFd,
        process::{Command, Stdio},
        time::Duration,
    };
    use std::{os::unix::net::UnixStream, process::Child};
    pub(super) struct Worker {
        pub(super) pipe: UnixStream,
        pub(super) child: Child,
    }
    impl Drop for Worker {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) fn spawn() -> io::Result<Worker> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Owner console isolation is unavailable on this platform",
        ))
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn spawn() -> io::Result<Worker> {
        let binary = include_bytes!(concat!(env!("OUT_DIR"), "/console-transport"));
        #[cfg(target_os = "linux")]
        let executable = super::super::isolated::image(binary)?;
        #[cfg(target_os = "linux")]
        let mut command = {
            use std::os::fd::AsRawFd;
            Command::new(format!("/proc/self/fd/{}", executable.as_raw_fd()))
        };
        #[cfg(target_os = "macos")]
        let mut command = {
            let path = std::env::current_exe()?.with_file_name("console-transport");
            super::verify_installed(&path, binary)?;
            Command::new(path)
        };
        let (host, child) = UnixStream::pair()?;
        host.set_read_timeout(Some(Duration::from_secs(10)))?;
        host.set_write_timeout(Some(Duration::from_secs(10)))?;
        command
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::from(OwnedFd::from(child.try_clone()?)))
            .stdout(Stdio::from(OwnedFd::from(child)))
            .stderr(Stdio::null());
        #[cfg(target_os = "linux")]
        crate::desktop_identity::restrict_console(&mut command)?;
        #[cfg(target_os = "macos")]
        crate::desktop_identity::restrict(&mut command)?;
        Ok(Worker {
            pipe: host,
            child: command.spawn()?,
        })
    }
}
#[cfg(windows)]
#[path = "transport_windows.rs"]
mod process;

#[cfg(any(windows, target_os = "macos"))]
fn verify_installed(path: &std::path::Path, bytes: &[u8]) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.len() != bytes.len() as u64 || std::fs::read(path)? != bytes {
        return Err(invalid());
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        for part in path.ancestors() {
            let m = std::fs::symlink_metadata(part)?;
            // A desktop bundle can be installed by the same verified
            // non-root user. /Applications permits the OS admin group.
            let system_apps = part == std::path::Path::new("/Applications")
                && m.uid() == 0
                && m.gid() == 80
                && m.mode() & 0o002 == 0;
            if !system_apps
                && ((m.uid() != 0 && m.uid() != rustix::process::getuid().as_raw())
                    || m.mode() & 0o022 != 0
                    || m.is_symlink())
            {
                return Err(invalid());
            }
        }
    }
    Ok(())
}

fn public(domain: Option<String>, cert: &CertifiedKey) -> Identity {
    use SignatureScheme::*;
    let schemes = [
        ECDSA_NISTP256_SHA256,
        ECDSA_NISTP384_SHA384,
        ED25519,
        RSA_PSS_SHA256,
        RSA_PSS_SHA384,
        RSA_PSS_SHA512,
    ]
    .into_iter()
    .filter(|s| cert.key.choose_scheme(&[*s]).is_some())
    .map(u16::from)
    .collect();
    Identity {
        domain,
        schemes,
        certificates: cert.cert.iter().map(|c| c.as_ref().to_vec()).collect(),
    }
}

fn certificate_verify(message: &[u8]) -> bool {
    let Some(message) = message.strip_prefix(&[0x20; 64]) else {
        return false;
    };
    message
        .strip_prefix(b"TLS 1.3, server CertificateVerify\0")
        .is_some_and(|hash| matches!(hash.len(), 32 | 48))
}

pub(super) fn validated(call: Call, body: Vec<u8>) -> io::Result<Request> {
    let (method, path) = call.operation.route()?;
    let mut total = path.len() + call.query.len();
    for (key, value) in &call.headers {
        if !protocol::HEADER_NAMES.contains(&key.as_str()) || value.contains(['\r', '\n', '\0']) {
            return Err(invalid());
        }
        total += key.len() + value.len();
    }
    if total > protocol::HEAD
        || call.query.chars().any(char::is_control)
        || call.length != body.len()
        || body.len() > protocol::BODY
    {
        return Err(invalid());
    }
    Ok(Request {
        method: method.into(),
        path,
        query: call.query,
        headers: call.headers,
        body: zeroize::Zeroizing::new(body),
    })
}

fn ready() -> io::Result<process::Worker> {
    let mut worker = process::spawn()?;
    let greeting = protocol::expect(&mut worker.pipe, Tag::Ready, 32);
    #[cfg(windows)]
    let greeting = greeting.map_err(|error| worker.startup_failure(error));
    if greeting? != b"owner-console/1" {
        return Err(invalid());
    }
    Ok(worker)
}
/// Verify the sandbox before a new console generation can report ready.
/// Never fall back to handling a request inside the host.
pub(super) fn probe() -> io::Result<()> {
    ready().map(drop)
}

pub(super) struct Connection {
    stream: Box<dyn TcpConnection>,
    worker: process::Worker,
    sni: Option<String>,
    consumed: bool,
}
impl Connection {
    pub(super) fn start(stream: Box<dyn TcpConnection>, certs: &Certificates) -> io::Result<Self> {
        let mut worker = ready()?;
        let mut ids = vec![public(None, &certs.local)];
        if let Some((name, cert)) = &certs.public {
            ids.push(public(Some(name.clone()), cert));
        }
        protocol::write(
            &mut worker.pipe,
            Tag::Identities,
            &serde_json::to_vec(&ids)?,
        )?;
        Ok(Self {
            stream,
            worker,
            sni: None,
            consumed: false,
        })
    }
    pub(super) fn server_name(&self) -> Option<&str> {
        self.sni.as_deref()
    }
    pub(super) fn request(
        &mut self,
        certs: &Certificates,
    ) -> Result<Option<Request>, RequestReadError> {
        if std::mem::replace(&mut self.consumed, true) {
            return Err(invalid().into());
        }
        let mut signed = false;
        let mut budget = protocol::BODY + 512 * 1024;
        for _ in 0..4096 {
            let (tag, bytes) = protocol::read(&mut self.worker.pipe, protocol::METADATA)?;
            match tag {
                Tag::Receive => {
                    let size =
                        u32::from_be_bytes(bytes.try_into().map_err(|_| invalid())?) as usize;
                    if !(1..=protocol::RECORD).contains(&size) || budget == 0 {
                        return Err(invalid().into());
                    }
                    let mut block = vec![0; size.min(budget)];
                    let n = self.stream.read(&mut block)?;
                    budget -= n;
                    protocol::write(&mut self.worker.pipe, Tag::Payload, &block[..n])?;
                }
                Tag::Send if bytes.len() <= protocol::RECORD && bytes.len() <= budget => {
                    budget -= bytes.len();
                    self.stream.write_all(&bytes)?;
                    self.stream.flush()?;
                }
                Tag::Sign if !signed && bytes.len() < 2048 => {
                    let req: Sign = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
                    if !certificate_verify(&req.message)
                        || req.sni.as_ref().is_some_and(|s| s.len() > 253)
                    {
                        return Err(invalid().into());
                    }
                    let key = certs
                        .public
                        .as_ref()
                        .filter(|(name, _)| Some(name) == req.sni.as_ref())
                        .map_or(&certs.local, |(_, cert)| cert);
                    if !public(None, key).schemes.contains(&req.scheme) {
                        return Err(invalid().into());
                    }
                    let signer = key
                        .key
                        .choose_scheme(&[SignatureScheme::from(req.scheme)])
                        .ok_or_else(invalid)?;
                    let signature = signer.sign(&req.message).map_err(|_| invalid())?;
                    self.sni = req.sni;
                    signed = true;
                    protocol::write(&mut self.worker.pipe, Tag::Signature, &signature)?;
                }
                Tag::Call if signed => {
                    let call: Call = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
                    if call.length > protocol::BODY {
                        return Err(invalid().into());
                    }
                    let data = protocol::expect(&mut self.worker.pipe, Tag::Payload, call.length)?;
                    return Ok(Some(validated(call, data)?));
                }
                Tag::Invalid if signed => return Err(RequestReadError::InvalidFraming),
                Tag::Eof => return Ok(None),
                Tag::Failure => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        rustls::Error::General("console TLS unavailable".into()),
                    )
                    .into());
                }
                _ => return Err(invalid().into()),
            }
        }
        Err(invalid().into())
    }
    fn deliver(&mut self, tag: Tag, data: &[u8], ack: Tag) -> io::Result<()> {
        protocol::write(&mut self.worker.pipe, tag, data)?;
        let mut budget = data.len() + 8192;
        for _ in 0..32 {
            let (kind, encrypted) = protocol::read(&mut self.worker.pipe, protocol::RECORD)?;
            if kind == ack && encrypted.is_empty() {
                return self.stream.flush();
            }
            if kind != Tag::Send || encrypted.len() > budget {
                return Err(invalid());
            }
            budget -= encrypted.len();
            self.stream.write_all(&encrypted)?;
        }
        Err(invalid())
    }
    pub(super) fn close(&mut self) -> io::Result<()> {
        self.deliver(Tag::Close, &[], Tag::Closed)
    }
}
impl Write for Connection {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let len = data.len().min(protocol::RECORD);
        if len != 0 {
            self.deliver(Tag::Reply, &data[..len], Tag::Ack)?;
        }
        Ok(len)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Operation;
    #[test]
    fn untrusted_worker_cannot_choose_policy_or_dispatch_a_freeform_path() {
        let call = |op| Call {
            operation: op,
            headers: Default::default(),
            query: String::new(),
            length: 0,
        };
        for op in [
            Operation::Static("/api/config".into()),
            Operation::EditProvider("../unlisted".into()),
            Operation::RevokeSession(String::new()),
        ] {
            assert!(validated(call(op), vec![]).is_err());
        }
        let mut forged = call(Operation::GetConfig);
        forged.headers.insert("role".into(), "local".into());
        assert!(validated(forged, vec![]).is_err());
        assert!(serde_json::from_value::<Call>(serde_json::json!({"role":"local","headers":{},"operation":"GetConfig","query":"","length":0})).is_err());
        assert!(!certificate_verify(b"fixture"));
        let mut message = vec![0x20; 64];
        message.extend_from_slice(b"TLS 1.3, server CertificateVerify\0");
        assert!(!certificate_verify(&message));
        message.extend_from_slice(&[0; 32]);
        assert!(certificate_verify(&message));
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn real_transport_has_no_privileged_filesystem_or_socket_authority() {
        let mut worker = ready().unwrap();
        let status =
            std::fs::read_to_string(format!("/proc/{}/status", worker.child.id())).unwrap();
        let uid = rustix::process::getuid().as_raw();
        assert_ne!(uid, 0);
        assert!(status.contains(&format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n")));
        for check in [
            "Seccomp:\t2",
            "CapPrm:\t0000000000000000",
            "CapEff:\t0000000000000000",
            "NoNewPrivs:\t1",
        ] {
            assert!(status.contains(check));
        }
        assert!(worker.pipe.local_addr().unwrap().is_unnamed());
        assert!(worker.pipe.peer_addr().unwrap().is_unnamed());
        protocol::write(&mut worker.pipe, Tag::Call, b"{}").unwrap();
        assert_eq!(protocol::read(&mut worker.pipe, 0).unwrap().0, Tag::Failure);
        assert!(!worker.child.wait().unwrap().success());
    }
}
