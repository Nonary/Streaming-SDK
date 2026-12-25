//! Optional paired operations. Only the package declares a path, method and scope.
//! The caller chooses a granted operation by name, never a URL or undeclared headers.
use super::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Scope {
    Paired,
    Connected,
    Prepare,
    Release,
}

#[derive(Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Route {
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
pub(crate) struct Call {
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

pub(super) struct Transfer {
    pub input: io::StdinLock<'static>,
    pub output: io::StdoutLock<'static>,
}

pub(super) struct Exchange<'a> {
    pub transfer: Option<Transfer>,
    pub length: u64,
    pub response_headers: &'a [String],
    pub conditional: bool,
    pub method: &'a str,
    pub headers: String,
    pub body: Vec<u8>,
    pub limit: u64,
    pub reply: &'a mut Reply,
}

#[derive(Default, Serialize)]
pub(crate) struct Reply {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    pub status: u16,
    pub body: String,
    pub etag: Option<String>,
    pub range: Option<String>,
    pub content_type: Option<String>,
}

impl Call {
    pub fn operation(&self) -> &str {
        &self.operation
    }

    pub fn check<'a>(&self, routes: &'a [Route], scope: Scope) -> Result<&'a Route> {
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

impl Paired {
    fn call(
        &self,
        protocol: &Protocol,
        scope: Scope,
        call: &Call,
        cancel: Option<&Cancellation>,
    ) -> Result<Reply> {
        self.call_for(protocol, scope, call, cancel, None, None)
    }

    pub fn connected_call(
        &self,
        protocol: &Protocol,
        app: u32,
        call: &Call,
        cancel: &Cancellation,
    ) -> Result<Reply> {
        self.call_for(
            protocol,
            Scope::Connected,
            call,
            Some(cancel),
            Some(app),
            None,
        )
    }

    fn call_for(
        &self,
        protocol: &Protocol,
        scope: Scope,
        call: &Call,
        cancel: Option<&Cancellation>,
        app: Option<u32>,
        transfer: Option<Transfer>,
    ) -> Result<Reply> {
        let r = call.check(protocol.routes(), scope)?;
        if r.stream != transfer.is_some() {
            return Err("operation requires matching transfer mode".into());
        }
        let port = match r.http_port_offset {
            None => self.https_port,
            Some(offset) => self
                .endpoint
                .0
                .port()
                .checked_add_signed(offset)
                .filter(|&p| p >= 1024)
                .ok_or("invalid paired service port")?,
        };
        self.server_with(cancel, |server, root| {
            if let Some(id) = app {
                if id != server.app {
                    return Err("stream app changed".into());
                }
                protocol.check_current_run(root)?;
            }
            if let Some(key) = &r.requires
                && !matches!(power_field(root, key), Some("1" | "true"))
            {
                return Err("peer did not advertise the declared operation".into());
            }
            Ok(())
        })?;
        let mut path = r.path.clone();
        for (k, v) in &call.path {
            path = path.replace(&format!("{{{k}}}"), v)
        }
        let query = call.encoded_query();
        let body = hex::decode(&call.body)?;
        let length = call.length.unwrap_or(body.len() as u64);
        let mut headers = String::new();
        for (k, v) in &call.headers {
            headers.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some(v) = &call.if_none_match {
            headers.push_str(&format!("If-None-Match: {v}\r\n"));
        }
        if r.method != "GET" {
            headers.push_str(&format!("Content-Length: {length}\r\n"));
            if let Some(t) = &r.content_type {
                headers.push_str(&format!("Content-Type: {t}\r\n"))
            }
        }
        if let Some(v) = &call.if_match {
            headers.push_str(&format!("If-Match: {v}\r\n"))
        }
        if let Some([a, b]) = call.range {
            headers.push_str(&format!("Range: bytes={a}-{b}\r\n"))
        }
        if let Some([a, b, n]) = call.content_range {
            headers.push_str(&format!("Content-Range: bytes {a}-{b}/{n}\r\n"))
        }
        // A preparation that has not started is cancellable. Once sent,
        // finish the bounded exchange to release even a late success.
        if cancel.is_some_and(Cancellation::stopped) {
            return Err("cancelled before paired operation".into());
        }
        let cancel = if scope == Scope::Prepare {
            None
        } else {
            cancel
        };
        let mut reply = Reply::default();
        let data = http_bytes(
            self.endpoint.https(port),
            Some((&self.identity, &self.host_cert)),
            &self.identity.id,
            &path,
            &query,
            r.timeout_secs
                .map_or(TIMEOUT, |n| Duration::from_secs(n.into())),
            cancel,
            HttpOp::Extension(Exchange {
                transfer,
                length,
                response_headers: &r.response_headers,
                conditional: call.if_none_match.is_some(),
                method: &r.method,
                headers,
                body,
                limit: r.max_reply,
                reply: &mut reply,
            }),
        )?;
        reply.body = hex::encode(data);
        Ok(reply)
    }

    pub fn still_advertised(
        &self,
        protocol: &Protocol,
        app: u32,
        key: &str,
        values: &[String],
        stop: &Cancellation,
    ) -> bool {
        self.server_with(Some(stop), |server, root| {
            Ok(server.app == app
                && protocol.check_current_run(root).is_ok()
                && protocol.public_values(root, key).as_deref() == Some(values))
        })
        .unwrap_or(false)
    }

    pub fn prepare<'a>(
        &'a self,
        protocol: &'a Protocol,
        cancel: &Cancellation,
    ) -> Result<Option<Lease<'a>>> {
        let invocation = protocol.invocation();
        let Some(call) = &invocation.prepare else {
            return Ok(None);
        };
        if cancel.stopped() {
            return Err("cancelled before preparation".into());
        }
        let reply = self.call(protocol, Scope::Prepare, call, Some(cancel))?;
        if !(200..300).contains(&reply.status) {
            return Err("peer refused preparation".into());
        }
        Ok(Some(Lease {
            host: self,
            protocol,
            release: Some(invocation.release.as_ref().ok_or("missing release")?),
            reply,
        }))
    }
}

pub(crate) struct Lease<'a> {
    host: &'a Paired,
    protocol: &'a Protocol,
    pub release: Option<&'a Call>,
    pub reply: Reply,
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let Some(release) = self.release else { return };
        // A cancelled launch socket cannot also own the cleanup attempt.
        if !self
            .host
            .call(self.protocol, Scope::Release, release, None)
            .is_ok_and(|r| (200..300).contains(&r.status))
        {
            eprintln!("paired preparation release was not confirmed")
        }
    }
}

// The command envelope includes JSON, metadata, and two hex digits per byte.
// This is a buffer budget, independent of the streamed entity size.
const CALL_BYTES: usize = 2_200_000;
pub(crate) fn proposal_capacity(routes: &[Route]) -> usize {
    if routes.iter().any(|r| r.scope == Scope::Connected) {
        CALL_BYTES
    } else {
        65536
    }
}

pub(crate) fn command(address: &str, expected: &str, stream: bool) -> Result<()> {
    let mut input = Vec::new();
    let mut stdin = io::stdin().lock();
    let mut bounded = stdin.by_ref().take(CALL_BYTES as u64 + 1);
    if stream {
        bounded.read_until(b'\n', &mut input)?;
    } else {
        bounded.read_to_end(&mut input)?;
    }
    if input.len() > CALL_BYTES {
        return Err("paired call too large".into());
    }
    let call: Call = serde_json::from_slice(&input).map_err(|_| "invalid paired call")?;
    let host = Paired::open(Endpoint::parse(address)?)?;
    if hex::encode(&host.host_id) != expected {
        return Err("selected library changed".into());
    }
    let protocol = Protocol::select(&mut Default::default())?;
    if stream {
        host.call_for(
            &protocol,
            Scope::Paired,
            &call,
            None,
            None,
            Some(Transfer {
                input: stdin,
                output: io::stdout().lock(),
            }),
        )?;
        io::stdout().lock().write_all(&0u32.to_be_bytes())?;
    } else {
        let reply = host.call(&protocol, Scope::Paired, &call, None)?;
        serde_json::to_writer(io::stdout().lock(), &reply)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
