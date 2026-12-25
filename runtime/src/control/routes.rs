//! Execute declared operations only on a verified paired connection.
use super::*;
use serde::Serialize;
use std::collections::BTreeMap;
use streaming_plugins::routes::{Call, Route, Scope};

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
        let r = call.request(protocol, scope)?;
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
            if let Some(key) = r.requires
                && !matches!(power_field(root, key), Some("1" | "true"))
            {
                return Err("peer did not advertise the declared operation".into());
            }
            Ok(())
        })?;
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
            &r.path,
            &r.query,
            r.timeout_secs
                .map_or(TIMEOUT, |n| Duration::from_secs(n.into())),
            cancel,
            HttpOp::Extension(Exchange {
                transfer,
                length: r.length,
                response_headers: r.response_headers,
                conditional: r.conditional,
                method: r.method,
                headers: r.headers,
                body: r.body,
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
    let protocol = Protocol::select(&mut crate::plugins::preferences())?;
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
