//! Data contract for a single, bounded administrative choice. A policy can
//! change capacity, never confer trust, approve a ticket or enable pairing.
#[cfg(target_os = "linux")]
use crate::admin::isolated::Console as WebConsole;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, OnceLock, RwLock};
#[cfg(not(target_os = "linux"))]
use streaming_host_web_console::Console as WebConsole;

pub const FIELD: &str = "pairing_max_pending";
const MAX_PENDING: usize = 8;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    version: u32,
    pending: usize,
    #[serde(default)]
    control: Option<Control>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    label: String,
    maximum: usize,
}

impl Policy {
    pub fn parse(bytes: &[u8]) -> Result<Self, &'static str> {
        let policy: Self = serde_json::from_slice(bytes).map_err(|_| "invalid pairing policy")?;
        if policy.version != 1
            || !(1..=MAX_PENDING).contains(&policy.pending)
            || policy.control.as_ref().is_some_and(|control| {
                !(policy.pending..=MAX_PENDING).contains(&control.maximum)
                    || control.label.trim().is_empty()
                    || control.label.len() > 96
                    || control.label.chars().any(char::is_control)
            })
        {
            return Err("unsupported pairing policy or invalid capacity");
        }
        Ok(policy)
    }

    pub fn control(&self) -> Option<Value> {
        self.control.as_ref().map(|control| {
            json!({
                "key": FIELD, "kind": "number", "default": self.pending,
                "label": control.label, "min": 1, "max": control.maximum, "step": 1
            })
        })
    }

    pub fn accepts(&self, value: &Value) -> bool {
        self.control.as_ref().is_some_and(|control| {
            value
                .as_u64()
                .is_some_and(|n| (1..=control.maximum as u64).contains(&n))
        })
    }

    pub fn limit(&self, value: Option<&Value>) -> usize {
        // Retain a newer writer's value across rollback without applying it
        // outside the loaded policy's range or breaking an older reader.
        value
            .filter(|v| self.accepts(v))
            .and_then(Value::as_u64)
            .map_or(self.pending, |n| n as usize)
    }

    pub fn listener_threads(&self) -> usize {
        let capacity = self.control.as_ref().map_or(self.pending, |c| c.maximum);
        (capacity + 2).max(4)
    }
}

/// One immutable pair. Each request retains its snapshot while a release is swapped.
pub struct HostData {
    policy: Arc<Policy>,
    console: Arc<WebConsole>,
}

static DEPLOYMENT: OnceLock<RwLock<HostData>> = OnceLock::new();

impl HostData {
    /// The caller authenticates both objects as a single deployment. Parse both
    /// before publishing either, including references from the console entry page.
    pub fn verified(policy: &[u8], console: Vec<u8>) -> Result<Self, crate::Error> {
        Ok(Self {
            policy: Arc::new(Policy::parse(policy)?),
            console: Arc::new(
                WebConsole::from_verified(console).map_err(|_| "invalid selected web console")?,
            ),
        })
    }

    /// Replace data only on a host already running a verified distribution.
    pub fn activate(self) -> Result<(), crate::Error> {
        let live = DEPLOYMENT.get().ok_or("no verified deployment")?;
        self.publish(live);
        Ok(())
    }

    fn publish(self, live: &RwLock<Self>) {
        let old = std::mem::replace(&mut *live.write().unwrap_or_else(|e| e.into_inner()), self);
        drop(old);
    }
}

pub fn install_host_data(policy: &[u8], console: Vec<u8>) -> Result<(), crate::Error> {
    DEPLOYMENT
        .set(RwLock::new(HostData::verified(policy, console)?))
        .map_err(|_| "host data already installed".into())
}

pub(crate) fn console() -> Option<Arc<WebConsole>> {
    DEPLOYMENT
        .get()
        .map(|d| d.read().unwrap_or_else(|e| e.into_inner()).console.clone())
}

pub(crate) fn current() -> Arc<Policy> {
    static LINKED: std::sync::LazyLock<Arc<Policy>> = std::sync::LazyLock::new(|| {
        Arc::new(Policy {
            version: 1,
            pending: 2,
            control: None,
        })
    });
    DEPLOYMENT.get().map_or_else(
        || LINKED.clone(),
        |d| d.read().unwrap_or_else(|e| e.into_inner()).policy.clone(),
    )
}

// Live capacity changes must never starve discovery and certificate confirmation.
pub(crate) fn listener_threads() -> usize {
    if DEPLOYMENT.get().is_some() {
        MAX_PENDING + 2
    } else {
        current().listener_threads()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reload_keeps_in_flight_data_and_rejects_incomplete_updates() {
        let package = |js: &[u8]| {
            let mut bytes = b"WEB01\n".to_vec();
            for (path, content) in [
                ("index.html", &br#"<script src="/app.js"></script>"#[..]),
                ("app.js", js),
            ] {
                bytes.extend_from_slice(&(path.len() as u16).to_le_bytes());
                bytes.extend_from_slice(&(content.len() as u32).to_le_bytes());
                bytes.extend_from_slice(path.as_bytes());
                bytes.extend_from_slice(content);
            }
            bytes
        };
        let policy = br#"{"version":1,"pending":2}"#;
        let next = br#"{"version":1,"pending":6}"#;
        let live = RwLock::new(HostData::verified(policy, package(b"old")).unwrap());
        let reading = live.read().unwrap().console.clone();
        let apply =
            |policy: &[u8], console| HostData::verified(policy, console).map(|d| d.publish(&live));
        assert!(apply(b"{}", package(b"bad")).is_err());
        assert!(apply(next, package(b"")).is_err());
        assert_eq!(live.read().unwrap().policy.limit(None), 2);
        assert!(Arc::ptr_eq(&reading, &live.read().unwrap().console));
        apply(next, package(b"new")).unwrap();
        assert_eq!(live.read().unwrap().policy.limit(None), 6);
        assert_eq!(
            live.read().unwrap().console.get("app.js").as_deref(),
            Some(&b"new"[..])
        );
        assert_eq!(reading.get("app.js").as_deref(), Some(&b"old"[..]));
    }

    #[test]
    fn bounded_capacity_and_downgrade() {
        let old = Policy::parse(br#"{"version":1,"pending":2}"#).unwrap();
        let new = Policy::parse(
            br#"{"version":1,"pending":3,"control":{"label":"Requests","maximum":5}}"#,
        )
        .unwrap();
        assert_eq!((old.limit(None), old.listener_threads()), (2, 4));
        assert_eq!((new.limit(None), new.listener_threads()), (3, 7));
        assert_eq!(new.limit(Some(&json!(5))), 5);
        assert_eq!(old.limit(Some(&json!(5))), 2);
        for value in [json!(-1), json!(0), json!(1.5), json!("2"), json!(6)] {
            assert!(!new.accepts(&value));
            assert_eq!(new.limit(Some(&value)), 3);
        }
    }

    #[test]
    fn cannot_change_authentication_or_exhaust_workers() {
        for invalid in [
            r#"{"version":1,"pending":0}"#,
            r#"{"version":1,"pending":9}"#,
            r#"{"version":2,"pending":2}"#,
            r#"{"version":1,"pending":2,"enable_pairing":true}"#,
            r#"{"version":1,"pending":3,"control":{"label":"Bad","maximum":2}}"#,
            r#"{"version":1,"pending":3,"control":{"label":"","maximum":5}}"#,
        ] {
            assert!(Policy::parse(invalid.as_bytes()).is_err());
        }
    }
}
