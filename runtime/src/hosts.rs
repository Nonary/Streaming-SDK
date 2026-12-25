//! Provider-neutral host operations for applications that own their UI.
use crate::{Client, Result, Stream, session::provider};
use serde::Deserialize;
use std::{
    collections::HashSet,
    sync::{Arc, atomic::AtomicBool},
};

/// A discovery hint, never evidence of host identity or pairing.
#[derive(Debug, PartialEq, Eq)]
pub enum Discovery {
    /// Browse this DNS-SD service with the application's mDNS browser.
    Service(String),
    /// Candidates reported directly by the configured host provider.
    Hosts(Vec<Candidate>),
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct Candidate {
    pub address: String,
    #[serde(default)]
    pub name: String,
}

/// Pairing state observed by the selected provider. Only a verified response
/// carries an identity. A failed check must never silently replace a pairing.
#[derive(Debug, PartialEq, Eq)]
pub enum HostStatus {
    Candidate,
    Unverified,
    Unsupported(String),
    Paired(String),
}

/// An authenticated library snapshot. Retain the snapshot used to select an
/// app so the SDK can pass that exact identity back to the host provider.
#[derive(Debug)]
pub struct Catalog {
    pub(crate) address: String,
    pub(crate) identity: String,
    pub(crate) name: String,
    pub(crate) idle: bool,
    pub(crate) apps: Vec<CatalogApp>,
}

#[derive(Debug, Deserialize)]
pub struct CatalogApp {
    /// An opaque identifier, even when the provider uses decimal numbers.
    pub id: String,
    #[serde(rename = "name")]
    pub title: String,
    pub running: bool,
}

impl Catalog {
    pub fn address(&self) -> &str {
        &self.address
    }
    pub fn identity(&self) -> &str {
        &self.identity
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn idle(&self) -> bool {
        self.idle
    }
    pub fn apps(&self) -> &[CatalogApp] {
        &self.apps
    }

    fn find(&self, id: &str) -> Result<&CatalogApp> {
        self.apps
            .iter()
            .find(|a| a.id == id)
            .ok_or_else(|| "app absent from selected library".into())
    }
}

fn selected() -> Result<Box<dyn provider::HostProvider>> {
    provider::select(&mut crate::plugins::preferences())
}

impl Client {
    /// Resolve discovery through the same provider pair used for streaming.
    /// The built-in provider returns the GameStream mDNS service name.
    pub fn discover(&self) -> Result<Discovery> {
        selected()?.discover()
    }

    pub fn host_status(&self, address: &str) -> Result<HostStatus> {
        selected()?.status(address)
    }

    /// Start the selected provider's interactive pairing flow. GameStream
    /// calls show_pin synchronously. Display the PIN only until this returns.
    /// Packaged providers own authentication and may not require a PIN.
    /// For GameStream with an independently verified fingerprint use [Self::pair].
    pub fn pair_host(&mut self, address: &str, show_pin: impl Fn(&str)) -> Result<()> {
        selected()?.pair_host(address, &show_pin)
    }

    /// Read an authenticated snapshot for either GameStream or a packaged
    /// provider. When refreshing a UI, compare identities before replacing it.
    pub fn catalog(&mut self, address: &str) -> Result<Catalog> {
        selected()?.catalog(address)
    }

    /// Start the app selected from this snapshot with its verified host ID.
    /// The host provider rechecks the selection during authorization.
    pub fn stream_app(
        &mut self,
        catalog: &Catalog,
        id: &str,
        mut request: Stream,
        stop: &Arc<AtomicBool>,
    ) -> Result<()> {
        catalog.find(id)?;
        if request
            .library_host
            .as_deref()
            .is_some_and(|host| host != catalog.identity)
        {
            return Err("stream request belongs to another library".into());
        }
        request.library_host = Some(catalog.identity.clone());
        self.stream(&catalog.address, id, request, stop)
    }

    /// Retrieve encoded cover bytes for a selected entry. Validate dimensions
    /// and format with your image reader before allocating a decoded surface.
    pub fn cover(&mut self, catalog: &Catalog, id: &str) -> Result<Vec<u8>> {
        catalog.find(id)?;
        selected()?.cover(&catalog.address, id, &hex::encode(&catalog.identity))
    }

    /// Explicitly quit a running app on its host after user confirmation.
    /// To disconnect locally use the stream's stop flag instead.
    pub fn quit_app(&mut self, catalog: &Catalog, id: &str) -> Result<()> {
        if !catalog.find(id)?.running {
            return Err("selected app is not running in this library".into());
        }
        selected()?.quit(&catalog.address, id, &hex::encode(&catalog.identity))
    }
}

pub(crate) fn valid_text(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 512 && !s.chars().any(|c| {
        c.is_control() || matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
    })
}

pub(crate) fn discovery(data: &[u8]) -> Result<Discovery> {
    #[derive(Deserialize)]
    struct Reply {
        service: Option<String>,
        hosts: Option<Vec<Candidate>>,
    }
    let reply: Reply = serde_json::from_slice(data)?;
    match (reply.service, reply.hosts) {
        (Some(service), None) => {
            let valid = service
                .strip_prefix('_')
                .and_then(|s| {
                    s.strip_suffix("._tcp.local.")
                        .or_else(|| s.strip_suffix("._udp.local."))
                })
                .is_some_and(|s| {
                    (1..=63).contains(&s.len())
                        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                });
            if valid {
                return Ok(Discovery::Service(service));
            }
        }
        (None, Some(hosts)) => {
            let mut seen = HashSet::new();
            if hosts.len() <= 64
                && hosts.iter().all(|h| {
                    valid_text(&h.address)
                        && (h.name.is_empty() || valid_text(&h.name))
                        && seen.insert(&h.address)
                })
            {
                return Ok(Discovery::Hosts(hosts));
            }
        }
        _ => {}
    }
    Err("invalid provider discovery reply".into())
}

pub(crate) fn status(data: &[u8]) -> Result<HostStatus> {
    match std::str::from_utf8(data)?.trim_end().split_once(' ') {
        Some(("candidate", "-")) => Ok(HostStatus::Candidate),
        Some(("unverified", "-")) => Ok(HostStatus::Unverified),
        Some((state @ ("paired" | "unsupported"), encoded)) => {
            let id = String::from_utf8(hex::decode(encoded)?)?;
            if !valid_text(&id) {
                return Err("invalid provider identity".into());
            }
            Ok(if state == "paired" {
                HostStatus::Paired(id)
            } else {
                HostStatus::Unsupported(id)
            })
        }
        _ => Err("invalid provider host status".into()),
    }
}

pub(crate) fn catalog(address: &str, data: &[u8]) -> Result<Catalog> {
    #[derive(Deserialize)]
    struct Reply {
        identity: String,
        name: String,
        idle: bool,
        apps: Vec<CatalogApp>,
    }
    let Reply {
        identity,
        name,
        idle,
        apps,
    } = serde_json::from_slice(data)?;
    let mut ids = HashSet::new();
    let mut busy = idle;
    if !valid_text(&identity) || !valid_text(&name) {
        return Err("invalid provider library identity or name".into());
    }
    for app in &apps {
        if !valid_text(&app.id)
            || app.id == "0"
            || !valid_text(&app.title)
            || !ids.insert(&app.id)
            || (app.running && busy)
        {
            return Err("invalid or ambiguous provider library entry".into());
        }
        busy |= app.running;
    }
    Ok(Catalog {
        address: address.into(),
        identity,
        name,
        idle,
        apps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn discovery_requires_one_source_and_bounded_unique_addresses() {
        assert_eq!(
            discovery(br#"{"service":"_nvstream._tcp.local."}"#).unwrap(),
            Discovery::Service("_nvstream._tcp.local.".into())
        );
        for reply in [
            json!({"service": "example.org"}),
            json!({"hosts": [], "service":"_both._udp.local."}),
            json!({"hosts":[{"address":"r"},{"address":"r"}]}),
            json!({"hosts":[{"address":"\r"}]}),
            json!({"hosts":(0..65).map(|n|json!({"address":n.to_string()})).collect::<Vec<_>>()}),
        ] {
            assert!(discovery(&serde_json::to_vec(&reply).unwrap()).is_err());
        }
    }

    #[test]
    fn only_verified_status_carries_an_identity() {
        assert_eq!(
            status(b"paired 61\r\n").unwrap(),
            HostStatus::Paired("a".into())
        );
        assert_eq!(status(b"unverified -").unwrap(), HostStatus::Unverified);
        for s in [
            "candidate 61",
            "paired -",
            "paired ff",
            "paired 610a",
            "paired 61\npaired 62",
        ] {
            assert!(status(s.as_bytes()).is_err());
        }
    }

    #[test]
    fn catalog_preserves_opaque_identifiers_and_rejects_ambiguous_selections() {
        let item = |id: &str, running: bool| json!({"id":id,"name":"Title","running":running});
        let reply = |idle: bool, apps: Vec<serde_json::Value>| {
            let value = json!({"identity":"server","name":"Room","idle":idle,"apps":apps});
            catalog("room:1", &serde_json::to_vec(&value).unwrap())
        };
        let catalog = reply(false, vec![item("x/y", true)]).unwrap();
        assert_eq!(catalog.address(), "room:1");
        assert_eq!(catalog.identity(), "server");
        assert!(catalog.find("x/y").unwrap().running);
        assert!(catalog.find("x").is_err());
        assert!(reply(true, vec![item("x", true)]).is_err());
        assert!(reply(false, vec![item("x", true), item("y", true)]).is_err());
        assert!(reply(false, vec![item("x", false), item("x", false)]).is_err());
        for id in ["", " ", "0", "bad\n", "reversed\u{202e}"] {
            assert!(reply(true, vec![item(id, false)]).is_err());
        }
    }
}
