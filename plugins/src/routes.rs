//! Optional paired operations. Only the package declares a path, method and scope.
//! The caller chooses a granted operation by name, never a URL or undeclared headers.
use crate::{Result, plugins::client_protocol::Protocol};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

/// Maximum buffered payload for a paired operation. Streamed bodies use
/// independently declared transfer limits.
pub const MAX_HTTP: usize = 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Paired,
    Connected,
    Prepare,
    Release,
}

#[derive(Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub operation: String,
    path: String,
    method: String,
    pub scope: Scope,
    write: bool,
    #[serde(default)]
    query: Vec<String>,
    #[serde(default)]
    content_type: Option<String>,
    #[serde(default)]
    max_body: u64,
    max_reply: u64,
    #[serde(default)]
    requires: Option<String>,
    #[serde(default)]
    request_headers: Vec<String>,
    #[serde(default)]
    response_headers: Vec<String>,
    #[serde(default)]
    conditional_read: bool,
    #[serde(default)]
    timeout_secs: Option<u16>,
    // Resolve only relative to the already paired PC. No independent trust root.
    #[serde(default)]
    http_port_offset: Option<i16>,
    #[serde(default)]
    stream: bool,
}

fn segment(s: &str) -> bool {
    !matches!(s, "." | "..")
        && (1..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b))
}

fn public_headers(names: &[String]) -> bool {
    let mut distinct = BTreeSet::new();
    names.len() <= 8
        && names.iter().all(|s| {
            let key = s.to_ascii_lowercase();
            key.len() <= 64
                && key.starts_with("x-")
                && key.len() > 2
                && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && ![
                    "auth",
                    "cookie",
                    "key",
                    "token",
                    "password",
                    "secret",
                    "credential",
                    "cert",
                    "forwarded",
                    "proxy",
                    "real-ip",
                    "original",
                    "rewrite",
                    "override",
                    "signature",
                ]
                .iter()
                .any(|v| key.contains(v))
                && distinct.insert(key)
        })
}

pub(crate) fn validate(routes: &[Route], files: usize) -> Result<()> {
    let mut ids = BTreeSet::new();
    if routes.len() > 32 * files {
        return Err("too many paired operations".into());
    }
    for r in routes {
        let mut parts = r.path.split('/');
        let first = parts.next().unwrap_or_default();
        let mut keys = BTreeSet::new();
        if !segment(&r.operation)
            || !ids.insert(&r.operation)
            || !segment(first)
            || matches!(
                first.to_ascii_lowercase().as_str(),
                "pair"
                    | "unpair"
                    | "serverinfo"
                    | "applist"
                    | "appasset"
                    | "launch"
                    | "resume"
                    | "cancel"
                    | "power-actions"
                    | "pyrowave-udp-probe"
            )
            || r.path.len() > 512
            || !parts.all(|v| {
                segment(v)
                    || v.strip_prefix('{')
                        .and_then(|v| v.strip_suffix('}'))
                        .is_some_and(segment)
            })
            || !matches!(
                r.method.as_str(),
                "GET" | "PUT" | "POST" | "DELETE" | "PATCH"
            )
            || (!r.write && r.method != "GET")
            || (r.method == "GET" && r.max_body != 0)
            || matches!(r.scope, Scope::Prepare | Scope::Release) && !r.write
            // The declared grant bounds both paths. Only the buffered path
            // needs an additional limit on resident bytes.
            || (!r.stream && r.max_body.max(r.max_reply) > MAX_HTTP as u64)
            || (r.stream && r.scope != Scope::Paired)
            || (r.conditional_read && (r.write || r.method != "GET"))
            || !public_headers(&r.request_headers)
            || !public_headers(&r.response_headers)
            || r.timeout_secs.is_some_and(|s| !(1..=180).contains(&s))
            || r.http_port_offset
                .is_some_and(|p| p == 0 || !(-32..=32).contains(&p))
            || r.query.len() > 16
            || r.query.iter().any(|s| {
                !segment(s)
                    || matches!(s.to_lowercase().as_str(), "uniqueid" | "uuid")
                    || !keys.insert(s.to_ascii_lowercase())
            })
            || r.content_type.as_ref().is_some_and(|s| {
                !s.split_once('/')
                    .is_some_and(|(a, b)| segment(a) && segment(b))
            })
            || r.requires.as_ref().is_some_and(|s| !segment(s))
        {
            return Err("invalid paired operation declaration".into());
        }
    }
    Ok(())
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Call {
    operation: String,
    write: bool,
    path: BTreeMap<String, String>,
    query: BTreeMap<String, String>,
    body: String,
    if_match: Option<String>,
    if_none_match: Option<String>,
    headers: BTreeMap<String, String>,
    length: Option<u64>,
    range: Option<[u64; 2]>,
    content_range: Option<[u64; 3]>,
}

impl Call {
    pub fn operation(&self) -> &str {
        &self.operation
    }

    pub(crate) fn check<'a>(&self, routes: &'a [Route], scope: Scope) -> Result<&'a Route> {
        let r = routes
            .iter()
            .find(|r| r.operation == self.operation && r.scope == scope && r.write == self.write)
            .ok_or("operation or effect is not granted in this scope")?;
        let length = self.length.unwrap_or((self.body.len() / 2) as u64);
        if r.stream != self.length.is_some()
            || (r.stream && !self.body.is_empty())
            || length > r.max_body
            || self.headers.iter().any(|(k, v)| {
                !r.request_headers.contains(k)
                    || v.is_empty()
                    || v.len() > 512
                    || !v.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
            })
            || self.if_none_match.as_ref().is_some_and(|s| {
                !r.conditional_read
                    || s.is_empty()
                    || s.len() > 256
                    || !s.bytes().all(|b| b.is_ascii_graphic())
            })
            || !self.body.len().is_multiple_of(2)
            || !self.body.bytes().all(|b| b.is_ascii_hexdigit())
            || self
                .query
                .iter()
                .any(|(k, v)| !r.query.contains(k) || v.len() > 2048)
            || self
                .path
                .iter()
                .any(|(k, v)| !segment(k) || !segment(v) || !r.path.contains(&format!("{{{k}}}")))
            || !r
                .path
                .split('/')
                .filter_map(|v| v.strip_prefix('{')?.strip_suffix('}'))
                .all(|key| self.path.contains_key(key))
            || self.if_match.as_ref().is_some_and(|s| {
                !self.write || s.len() > 256 || !s.bytes().all(|b| b.is_ascii_graphic())
            })
            || self
                .range
                .is_some_and(|[a, b]| r.method != "GET" || b < a || b - a >= r.max_reply)
            || self
                .content_range
                .is_some_and(|[a, b, n]| !self.write || b < a || b >= n || b - a + 1 != length)
        {
            return Err("invalid paired operation arguments".into());
        }
        // Validate even the release call before allowing its preparation.
        if self.encoded_query().len() > 8192 {
            return Err("paired operation query is too long".into());
        }
        Ok(r)
    }

    fn encoded_query(&self) -> String {
        self.query
            .iter()
            .map(|(k, v)| format!("{k}={}", escape(v)))
            .collect::<Vec<_>>()
            .join("&")
    }
}

pub(crate) fn escape(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char)
        } else {
            write!(out, "%{b:02X}").unwrap()
        }
    }
    out
}

/// Data for a single operation checked against the selected protocol.
/// The application still verifies the paired peer, current session and any
/// required advertisement before sending the request. No connection is opened.
pub struct Request<'a> {
    pub stream: bool,
    pub http_port_offset: Option<i16>,
    pub requires: Option<&'a str>,
    pub path: String,
    pub query: String,
    pub method: &'a str,
    pub timeout_secs: Option<u16>,
    pub response_headers: &'a [String],
    pub conditional: bool,
    pub headers: String,
    pub body: Vec<u8>,
    pub length: u64,
    pub max_reply: u64,
}

impl Call {
    /// Resolve caller arguments using only routes from a validated package.
    pub fn request<'a>(&self, protocol: &'a Protocol, scope: Scope) -> Result<Request<'a>> {
        let r = self.check(protocol.routes(), scope)?;
        let mut path = r.path.clone();
        for (k, v) in &self.path {
            path = path.replace(&format!("{{{k}}}"), v)
        }
        let query = self.encoded_query();
        let body = hex::decode(&self.body)?;
        let length = self.length.unwrap_or(body.len() as u64);
        let mut headers = String::new();
        for (k, v) in &self.headers {
            headers.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some(v) = &self.if_none_match {
            headers.push_str(&format!("If-None-Match: {v}\r\n"));
        }
        if r.method != "GET" {
            headers.push_str(&format!("Content-Length: {length}\r\n"));
            if let Some(t) = &r.content_type {
                headers.push_str(&format!("Content-Type: {t}\r\n"))
            }
        }
        if let Some(v) = &self.if_match {
            headers.push_str(&format!("If-Match: {v}\r\n"))
        }
        if let Some([a, b]) = self.range {
            headers.push_str(&format!("Range: bytes={a}-{b}\r\n"))
        }
        if let Some([a, b, n]) = self.content_range {
            headers.push_str(&format!("Content-Range: bytes {a}-{b}/{n}\r\n"))
        }
        Ok(Request {
            stream: r.stream,
            http_port_offset: r.http_port_offset,
            requires: r.requires.as_deref(),
            path,
            query,
            method: &r.method,
            timeout_secs: r.timeout_secs,
            response_headers: &r.response_headers,
            conditional: self.if_none_match.is_some(),
            headers,
            body,
            length,
            max_reply: r.max_reply,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_selected_protocol_resolves_only_its_declared_call() -> Result<()> {
        let protocol = Protocol::fixture(
            br#"{"extensions":{"routes":[{
            "operation":"preset", "path":"controls/{id}", "method":"PUT",
            "scope":"paired", "write":true, "query":["label"],
            "max_body":16, "max_reply":32, "content_type":"application/json",
            "requires":"PresetService"
        }]}}"#,
            &[],
        );
        let call: Call = serde_json::from_value(serde_json::json!({
            "operation":"preset", "write":true, "path":{"id":"dpad"},
            "query":{"label":"A + B"}, "body":"7b7d"
        }))?;
        assert!(call.request(&protocol, Scope::Connected).is_err());
        assert!(call.request(&Protocol::default(), Scope::Paired).is_err());
        let request = call.request(&protocol, Scope::Paired)?;
        assert_eq!(request.path, "controls/dpad");
        assert_eq!(request.query, "label=A%20%2B%20B");
        assert_eq!(request.body, b"{}");
        assert_eq!(
            request.headers,
            "Content-Length: 2\r\nContent-Type: application/json\r\n"
        );
        assert_eq!(request.max_reply, 32);
        assert_eq!(request.requires, Some("PresetService"));
        Ok(())
    }

    #[test]
    fn streaming_lengths_obey_the_declared_grant_and_inclusive_ranges() {
        let mut routes: [Route; 1] = serde_json::from_value(serde_json::json!([{
            "operation": "store", "path": "object", "method": "PUT", "scope": "paired",
            "write": true, "stream": true, "max_body": u64::MAX - 1, "max_reply": u64::MAX
        }]))
        .unwrap();
        validate(&routes, 1).unwrap();
        let mut call = Call {
            operation: "store".into(),
            write: true,
            length: Some(u64::MAX - 1),
            content_range: Some([1, u64::MAX - 1, u64::MAX]),
            ..Call::default()
        };
        assert!(call.check(&routes, Scope::Paired).is_ok());
        call.content_range = Some([0, u64::MAX, u64::MAX]);
        assert!(call.check(&routes, Scope::Paired).is_err());
        call.content_range = None;
        call.length = Some(u64::MAX);
        assert!(call.check(&routes, Scope::Paired).is_err());
        routes[0].stream = false;
        assert!(validate(&routes, 1).is_err());
    }
}
