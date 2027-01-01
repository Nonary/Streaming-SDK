use crate::web::RequestReadError;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use zeroize::Zeroizing;

#[derive(Debug, Clone, Copy)]
pub(super) enum Fault {
    Invalid,
    InvalidCover,
    WeakPassword,
    OwnerRequired,
    ProofFailed,
    EnrollmentRequired,
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    SettingsLimit,
    Csrf,
    Unavailable,
    RateLimited,
    Provider(&'static str),
}
impl Fault {
    pub fn status_message(self) -> (&'static str, &'static str) {
        match self {
            Self::WeakPassword => (
                "400 Bad Request",
                "Use at least 15 characters. Avoid common passwords and account names.",
            ),
            Self::OwnerRequired => (
                "403 Forbidden",
                "Approve this change on the host using the owner console.",
            ),
            Self::ProofFailed => (
                "403 Forbidden",
                "Approval invalid or expired. Start the action again.",
            ),
            Self::EnrollmentRequired => (
                "403 Forbidden",
                "Internet management needs a trusted HTTPS domain and a passkey enrolled on the host.",
            ),
            Self::Invalid => ("400 Bad Request", "Invalid request"),
            Self::InvalidCover => (
                "400 Bad Request",
                "The cover must be a decodable PNG within the supported image and storage limits.",
            ),
            Self::Csrf => ("400 Bad Request", "Invalid CSRF token"),
            Self::Unauthorized => ("401 Unauthorized", "Authentication required"),
            Self::Forbidden => ("403 Forbidden", "Origin unavailable"),
            Self::NotFound => ("404 Not Found", "Resource not found"),
            Self::Conflict => ("409 Conflict", "State changed. Reload and try again."),
            Self::SettingsLimit => (
                "422 Unprocessable Content",
                "Plugin settings storage limit reached",
            ),
            Self::Provider(detail) => ("501 Not Implemented", detail),
            Self::Unavailable => ("503 Service Unavailable", "Service unavailable"),
            Self::RateLimited => ("429 Too Many Requests", "Try again in one minute"),
        }
    }

    pub fn response(self) -> Response {
        let (status, message) = self.status_message();
        Response::failed(status, message)
    }
}
impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "web console: {self:?}")
    }
}
impl std::error::Error for Fault {}

pub(super) struct Request {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub query: String,
    pub(super) body: Zeroizing<Vec<u8>>,
}
impl Request {
    pub fn header(&self, key: &str) -> &str {
        self.headers.get(key).map(String::as_str).unwrap_or("")
    }
    pub fn json(&self) -> Result<Value, Fault> {
        self.json_as()
    }
    // Deserialize strict request types directly so duplicate fields are rejected.
    pub fn json_as<T: serde::de::DeserializeOwned>(&self) -> Result<T, Fault> {
        if !self
            .header("content-type")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("application/json")
        {
            return Err(Fault::Invalid);
        }
        serde_json::from_slice(&self.body).map_err(|_| Fault::Invalid)
    }
    pub fn read(wire: impl Read) -> Result<Option<Self>, RequestReadError> {
        use RequestReadError::InvalidFraming;
        const LIMIT: usize = 16384;
        let mut input = BufReader::new(wire);
        let mut bytes = Zeroizing::new(Vec::new());
        while !bytes.ends_with(b"\r\n\r\n") {
            let count = input
                .by_ref()
                .take((LIMIT - bytes.len()) as u64)
                .read_until(b'\n', &mut bytes)?;
            if count == 0 && bytes.is_empty() {
                return Ok(None);
            }
            if count == 0 || bytes.len() >= LIMIT {
                return Err(InvalidFraming);
            }
        }
        let mut buffer = [httparse::EMPTY_HEADER; 64];
        let mut req = httparse::Request::new(&mut buffer);
        if !req.parse(&bytes).map_err(|_| InvalidFraming)?.is_complete() {
            return Err(InvalidFraming);
        }
        let mut headers = HashMap::new();
        for h in req.headers.iter() {
            let name = h.name.to_ascii_lowercase();
            let value = std::str::from_utf8(h.value).map_err(|_| InvalidFraming)?;
            if name == "transfer-encoding" || headers.insert(name, value.to_owned()).is_some() {
                return Err(InvalidFraming);
            }
        }
        let len = headers
            .get("content-length")
            .map(|v| v.parse::<usize>())
            .transpose()
            .map_err(|_| InvalidFraming)?
            .unwrap_or(0);
        if len > 2 * 1024 * 1024 {
            return Err(InvalidFraming);
        }
        let mut body = Zeroizing::new(Vec::with_capacity(len));
        input.take(len as u64).read_to_end(&mut body)?;
        if body.len() != len {
            return Err(InvalidFraming);
        }
        let target = req.path.ok_or(InvalidFraming)?;
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        Ok(Some(Self {
            method: req.method.ok_or(InvalidFraming)?.into(),
            path: path.into(),
            query: query.into(),
            headers,
            body,
        }))
    }
}

type ResponseWriter = Box<dyn FnOnce(&mut dyn Write) -> io::Result<()> + Send>;

pub(super) struct Response {
    pub status: &'static str,
    pub mime: &'static str,
    pub body: Vec<u8>,
    pub cookie: Option<String>,
    pub failure: Option<String>,
    pub next_console: Option<std::sync::mpsc::Receiver<u16>>,
    stream: Option<ResponseWriter>,
}
impl Response {
    pub fn bytes(mime: &'static str, body: Vec<u8>) -> Self {
        Self {
            status: "200 OK",
            mime,
            body,
            cookie: None,
            failure: None,
            next_console: None,
            stream: None,
        }
    }
    pub fn json(value: Value) -> Self {
        Self::bytes("application/json", value.to_string().into_bytes())
    }
    pub fn failed(status: &'static str, reason: impl Into<String>) -> Self {
        let reason = reason.into();
        let mut response = Self::json(json!({"status":false,"error":reason}));
        response.status = status;
        response.failure = Some(reason);
        response
    }
    pub fn stream(
        mime: &'static str,
        write: impl FnOnce(&mut dyn Write) -> io::Result<()> + Send + 'static,
    ) -> Self {
        Self {
            status: "200 OK",
            mime,
            body: Vec::new(),
            cookie: None,
            failure: None,
            next_console: None,
            stream: Some(Box::new(write)),
        }
    }
    pub fn send(mut self, wire: &mut impl Write) -> io::Result<()> {
        write!(
            wire,
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https://images.igdb.com; connect-src 'self' https://images.igdb.com https://raw.githubusercontent.com https://api.github.com; media-src 'self' blob:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'\r\n",
            self.status, self.mime
        )?;
        if self.stream.is_none() {
            write!(wire, "Content-Length: {}\r\n", self.body.len())?;
        }
        if let Some(cookie) = &self.cookie {
            write!(wire, "Set-Cookie: {cookie}\r\n")?;
        }
        wire.write_all(b"\r\n")?;
        if let Some(stream) = self.stream.take() {
            stream(wire)?;
        } else {
            wire.write_all(&self.body)?;
        }
        wire.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn management_reader_distinguishes_short_body_from_transport_failure() {
        let partial = b"POST /api/config HTTP/1.1\r\nContent-Length: 2\r\n\r\nx".as_slice();
        assert!(matches!(
            Request::read(partial),
            Err(RequestReadError::InvalidFraming)
        ));
        assert!(matches!(Request::read(io::empty()), Ok(None)));
        struct Timeout;
        impl Read for Timeout {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::TimedOut.into())
            }
        }
        assert!(matches!(
            Request::read(partial.chain(Timeout)),
            Err(RequestReadError::Transport(e)) if e.kind() == io::ErrorKind::TimedOut
        ));
        let body = Request::read(partial.chain(b"y".as_slice()))
            .unwrap()
            .unwrap()
            .body;
        assert_eq!(body.as_slice(), b"xy");
    }
}
