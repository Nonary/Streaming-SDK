//! Compare signed protocol declarations before moving the selection pointer.
//! Local playback changes do not add a destination. A paired request may
//! send data even when its response is read-only. Viewer grants, surfaces,
//! fields and channel messages are playback capabilities: a new one is a
//! new permission, even when no destination changes.
use super::*;
use serde_json::Value;

#[derive(Debug)]
pub(super) struct Hold {
    pub version: Version,
    pub token: String,
}

impl std::fmt::Display for Hold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "New permissions. Review this module in the updater before installing."
        )
    }
}
impl std::error::Error for Hold {}

fn rights(data: &Value) -> Vec<(&'static str, Value)> {
    let mut rights = Vec::new();
    for key in [
        "/query",
        "/announce",
        "/cancel",
        "/extensions/routes",
        "/extensions/announce",
        "/extensions/parameters",
        "/extensions/app_uuid",
        "/extensions/instance",
    ] {
        if let Some(value) = data.pointer(key) {
            if let Some(entries) = value.as_array() {
                for entry in entries {
                    let mut grant = entry.clone();
                    if key == "/extensions/routes"
                        && let Some(route) = grant.as_object_mut()
                    {
                        // Response capacity does not change the outbound request.
                        route.remove("max_reply");
                    }
                    rights.push((key, grant));
                }
            } else {
                rights.push((key, value.clone()));
            }
        }
    }
    // Playback capabilities, not just destinations. Each grant, surface,
    // field and channel message is compared individually, so adding one
    // holds the update while dropping one does not.
    if let Some(viewer) = data.pointer("/extensions/transport/viewer") {
        if let Some(entries) = viewer.as_array() {
            for entry in entries {
                rights.push(("transport.viewer", entry.clone()));
            }
        } else {
            rights.push(("transport.viewer", viewer.clone()));
        }
    }
    if let Some(surface) = data.pointer("/extensions/transport/viewer_surface") {
        rights.push(("transport.viewer_surface", surface.clone()));
    }
    if let Some(fields) = data.pointer("/extensions/transport/viewer_fields") {
        if let Some(entries) = fields.as_array() {
            for entry in entries {
                rights.push(("transport.viewer_fields", entry.clone()));
            }
        } else {
            rights.push(("transport.viewer_fields", fields.clone()));
        }
    }
    for (key, pointer) in [
        ("transport.samples", "/extensions/transport/samples"),
        ("transport.units", "/extensions/transport/units"),
    ] {
        if data.pointer(pointer) == Some(&Value::Bool(true)) {
            rights.push((key, Value::Bool(true)));
        }
    }
    if let Some(channels) = data
        .pointer("/extensions/transport/channels")
        .and_then(Value::as_array)
    {
        for channel in channels {
            rights.push(("transport.channels", channel.clone()));
        }
    }
    rights
}

pub(super) fn check(
    store: &Store,
    module: &Module,
    state: &State,
    offer: &Signed,
    candidate: &Installed,
    approval: Option<&str>,
) -> Result<()> {
    if module.contract != "client-protocol/1" {
        return Ok(());
    }
    let new = rights(&serde_json::from_slice(&candidate.bytes)?);
    if new.is_empty() {
        return Ok(());
    }
    let old = if let Some(current) = &state.current {
        rights(&serde_json::from_slice(
            &store.load(module, current, false)?.bytes,
        )?)
    } else {
        Vec::new()
    };
    if new.iter().all(|right| old.contains(right)) {
        return Ok(());
    }
    let token = token(store, module, state, offer)?;
    if approval == Some(&token) {
        return Ok(());
    }
    Err(Hold {
        token,
        version: candidate.version.clone(),
    }
    .into())
}

pub(super) fn token(
    store: &Store,
    module: &Module,
    state: &State,
    offer: &Signed,
) -> Result<String> {
    // Bind confirmation to both sides of the transition, including the publisher.
    let digest = Sha256::digest(serde_json::to_vec(&(
        updater::cache_key(module, store),
        &state.current,
        offer,
    ))?);
    Ok(format!("{}:{}", module.id, hex::encode(digest)))
}
