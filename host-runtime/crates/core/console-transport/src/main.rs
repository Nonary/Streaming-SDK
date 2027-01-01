#![cfg_attr(windows, windows_subsystem = "windows")]
mod http;
mod protocol;
mod sandbox;
use protocol::*;
use rustls::{
    ServerConfig, ServerConnection, SignatureAlgorithm, SignatureScheme, StreamOwned,
    server::{ClientHello, ResolvesServerCert},
    sign::{CertifiedKey, Signer, SigningKey},
};
use std::{
    io::{self, Read, Write},
    sync::Arc,
};

fn send(tag: Tag, payload: &[u8]) -> io::Result<()> {
    protocol::write(&mut io::stdout().lock(), tag, payload)
}
fn receive(tag: Tag, max: usize) -> io::Result<Vec<u8>> {
    expect(&mut io::stdin().lock(), tag, max)
}
struct Network;
impl Read for Network {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let size = out.len().min(RECORD);
        if size == 0 {
            return Ok(0);
        }
        send(Tag::Receive, &(size as u32).to_be_bytes())?;
        let v = receive(Tag::Payload, size)?;
        out[..v.len()].copy_from_slice(&v);
        Ok(v.len())
    }
}
impl Write for Network {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(RECORD);
        send(Tag::Send, &buf[..n])?;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
struct Key {
    sni: Option<String>,
    schemes: Vec<SignatureScheme>,
}
#[derive(Debug)]
struct Signing {
    sni: Option<String>,
    scheme: SignatureScheme,
}
impl SigningKey for Key {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        let scheme = *self.schemes.iter().find(|s| offered.contains(s))?;
        Some(Box::new(Signing {
            sni: self.sni.clone(),
            scheme,
        }))
    }
    fn algorithm(&self) -> SignatureAlgorithm {
        match self.schemes[0] {
            SignatureScheme::ED25519 => SignatureAlgorithm::ED25519,
            SignatureScheme::ECDSA_NISTP256_SHA256 | SignatureScheme::ECDSA_NISTP384_SHA384 => {
                SignatureAlgorithm::ECDSA
            }
            _ => SignatureAlgorithm::RSA,
        }
    }
}
impl Signer for Signing {
    fn scheme(&self) -> SignatureScheme {
        self.scheme
    }
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        let signature = || -> io::Result<Vec<u8>> {
            let req = Sign {
                sni: self.sni.clone(),
                scheme: self.scheme.into(),
                message: message.into(),
            };
            send(Tag::Sign, &serde_json::to_vec(&req)?)?;
            receive(Tag::Signature, 4096)
        };
        signature().map_err(|_| rustls::Error::General("server signing unavailable".into()))
    }
}
struct Certificates(Vec<Identity>);
impl std::fmt::Debug for Certificates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Console certificates")
    }
}
impl ResolvesServerCert for Certificates {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let sni = hello.server_name();
        let cert = self
            .0
            .iter()
            .find(|v| v.domain.as_deref() == sni)
            .or_else(|| self.0.first())?;
        if cert.schemes.is_empty() {
            return None;
        }
        let key = Key {
            sni: sni.map(str::to_string),
            schemes: cert
                .schemes
                .iter()
                .copied()
                .map(SignatureScheme::from)
                .collect(),
        };
        Some(Arc::new(CertifiedKey::new(
            cert.certificates.iter().cloned().map(Into::into).collect(),
            Arc::new(key),
        )))
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    sandbox::enter()?;
    send(Tag::Ready, b"owner-console/1")?;
    let certificates = serde_json::from_slice(&receive(Tag::Identities, 1 << 20)?)?;
    let config = ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(Certificates(certificates)));
    let mut wire = StreamOwned::new(ServerConnection::new(Arc::new(config))?, Network);
    match http::parse(&mut wire) {
        Ok(Some((call, body))) => {
            let metadata = serde_json::to_vec(&call)?;
            if metadata.len() > METADATA {
                return Err(invalid().into());
            }
            send(Tag::Call, &metadata)?;
            send(Tag::Payload, &body)?;
        }
        Ok(None) => return Ok(send(Tag::Eof, &[])?),
        Err(_) if !wire.conn.is_handshaking() => send(Tag::Invalid, &[])?,
        Err(_) => return Err(invalid().into()),
    }
    loop {
        let (tag, v) = protocol::read(&mut io::stdin().lock(), RECORD)?;
        match tag {
            Tag::Reply => {
                wire.write_all(&v)?;
                wire.flush()?;
                send(Tag::Ack, &[])?;
            }
            Tag::Close if v.is_empty() => {
                wire.conn.send_close_notify();
                wire.flush()?;
                return Ok(send(Tag::Closed, &[])?);
            }
            _ => return Err(invalid().into()),
        }
    }
}
fn main() {
    if run().is_err() {
        let _ = send(Tag::Failure, &[]);
        std::process::exit(1);
    }
}
