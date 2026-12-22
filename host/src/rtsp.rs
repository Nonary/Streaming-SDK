//! Structured RTSP/1.0 control exchanges on the host's TCP transport.

use std::error::Error;
use std::fmt;
use std::net::SocketAddr;

use crate::network::NetworkResult;

pub const MAX_HEADER_BYTES: usize = 8 * 1024;
pub const MAX_BODY_BYTES: usize = 16 * 1024;

pub trait RtspServer: Send {
    fn local_addr(&self) -> SocketAddr;

    /// Polls for one connection. The host checks the peer before admitting it.
    fn try_accept(&self) -> NetworkResult<Option<Box<dyn RtspConnection>>>;
}

pub trait RtspConnection: Send {
    fn peer_addr(&self) -> SocketAddr;

    /// Reads one request and sends its matching response. Returns `false` at
    /// end of stream. The host enforces framing and I/O deadlines.
    fn serve_next(
        &mut self,
        reply: &mut dyn FnMut(&RtspRequest) -> RtspResponse,
    ) -> NetworkResult<bool>;
}

#[derive(Debug, PartialEq, Eq)]
pub struct RtspRequest {
    pub method: String,
    pub target: String,
    pub cseq: u32,
    pub headers: Vec<Header>,
    pub body: Vec<u8>,
}

impl RtspRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|header| header.name().eq_ignore_ascii_case(name))
            .map(Header::value)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Header {
    name: String,
    value: String,
}

impl Header {
    pub fn new(name: &str, value: &str) -> Result<Self, InvalidResponse> {
        if !is_token(name)
            || !value
                .bytes()
                .all(|byte| matches!(byte, b'\t' | b' '..=b'~'))
        {
            return Err(InvalidResponse::InvalidHeader);
        }
        Ok(Self {
            name: name.to_owned(),
            value: value.to_owned(),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn value(&self) -> &str {
        &self.value
    }
}

/// Validates an RTSP method or header-name token.
pub fn is_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

/// A successful RTSP reply. The host writes the status line, CSeq and body length.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RtspResponse {
    headers: Vec<Header>,
    header_bytes: usize,
    body: Vec<u8>,
}

impl RtspResponse {
    pub fn ok() -> Self {
        Self::default()
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Result<Self, InvalidResponse> {
        if [
            "CSeq",
            "Content-Length",
            "Transfer-Encoding",
            "Connection",
            "Upgrade",
        ]
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
        {
            return Err(InvalidResponse::ReservedHeader);
        }
        // Reserve space for the status line, host headers and final CRLF.
        let remaining = MAX_HEADER_BYTES - 64 - self.header_bytes;
        if name.len().saturating_add(value.len()).saturating_add(4) > remaining {
            return Err(InvalidResponse::HeadersTooLarge);
        }
        let header = Header::new(name, value)?;
        self.header_bytes += name.len() + value.len() + 4;
        self.headers.push(header);
        Ok(self)
    }

    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Result<Self, InvalidResponse> {
        let body = body.into();
        if body.len() > MAX_BODY_BYTES {
            return Err(InvalidResponse::BodyTooLarge);
        }
        self.body = body;
        Ok(self)
    }

    pub fn headers(&self) -> &[Header] {
        &self.headers
    }

    pub fn body(&self) -> &[u8] {
        &self.body
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidResponse {
    InvalidHeader,
    ReservedHeader,
    HeadersTooLarge,
    BodyTooLarge,
}

impl fmt::Display for InvalidResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidHeader => "invalid RTSP header name or value",
            Self::ReservedHeader => "RTSP header is reserved for the host",
            Self::HeadersTooLarge => "RTSP response headers exceed the size limit",
            Self::BodyTooLarge => "RTSP response body exceeds the size limit",
        })
    }
}

impl Error for InvalidResponse {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_framing_belongs_to_the_host() {
        for name in [
            "CSeq",
            "CONTENT-LENGTH",
            "transfer-encoding",
            "connection",
            "Upgrade",
        ] {
            assert_eq!(
                RtspResponse::ok().with_header(name, "1"),
                Err(InvalidResponse::ReservedHeader),
            );
        }
        assert_eq!(
            RtspResponse::ok().with_header("Public", "OPTIONS\r\nCSeq: 0"),
            Err(InvalidResponse::InvalidHeader),
        );
        assert_eq!(
            RtspResponse::ok().with_header("Public", &"x".repeat(MAX_HEADER_BYTES)),
            Err(InvalidResponse::HeadersTooLarge),
        );
        assert_eq!(
            RtspResponse::ok().with_body(vec![0; MAX_BODY_BYTES + 1]),
            Err(InvalidResponse::BodyTooLarge),
        );
    }
}
