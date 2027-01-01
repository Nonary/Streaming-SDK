//! Publish the operator's existing policy scope, approval database and audited
//! transport together as one queue. No paths or database are reopened by clients.
use crate::{Error, Pairing, https};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use streaming_host_module_state::{
    diagnostic_logger,
    queue::{self, Inventory},
};
use streaming_host_services::NetworkHost;
use streaming_sdk::Shared;

pub(super) fn publish(
    pairing: &Pairing,
    host: NetworkHost,
    bundle: Option<&Path>,
    sessions: &[PathBuf],
    capture: Option<&Path>,
) -> Result<Shared, Error> {
    let inventory = Inventory::distribution(bundle, crate::product().version);
    #[cfg(any(target_os = "linux", windows))]
    let inventory = {
        let mut inventory = inventory;
        for path in sessions {
            inventory.add_session(path);
        }
        #[cfg(target_os = "linux")]
        if let Some(path) = capture {
            inventory.add_observers(path);
        }
        #[cfg(any(target_os = "linux", all(windows, target_arch = "x86_64")))]
        if let Some(path) = pairing.encoder().playback_source() {
            inventory.add_encoder(path);
        }
        inventory
    };
    #[cfg(not(target_os = "linux"))]
    let _ = capture;
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = sessions;
    let queue = queue::PackageUpdates::with_https(
        pairing.host.records.clone(),
        inventory,
        move |request| {
            https::get(
                &host,
                https::Request {
                    owner: "package-updates",
                    purpose: "Fetch signed plugin releases",
                    origin: request.origin,
                    path: request.path,
                    accept: "application/octet-stream, application/json",
                    limit: request.limit,
                    timeout: Duration::from_secs(120),
                    progress: request.progress,
                },
                Ok,
            )
            .map_err(|error| {
                // The broker reports only fixed diagnostics and host audit IDs.
                let _ = diagnostic_logger("package-updates").log_warning(
                    "Package repository request failed",
                    &error.to_string(),
                    "The host did not retrieve the release file.",
                );
                error.into()
            })
        },
    )?;
    Ok(register(queue.with_permissions(
        pairing.plugin_settings().database().clone(),
    )))
}

#[allow(unsafe_code)]
fn register(queue: queue::PackageUpdates) -> Shared {
    let grant = streaming_abi::export_update_queue(queue);
    // SAFETY: The linked provider just transferred a unique, owned C grant.
    // Its embedded binding uses that same runtime for the final release.
    unsafe { Shared::from_raw(grant.cast()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::{updates::PackageUpdates, wire::Fault};
    use serde_json::json;
    use streaming_host_module_state::Database;

    #[test]
    fn queue_clients_share_the_operator_policy_and_faults() -> Result<(), Error> {
        let db = Database::in_memory()?;
        let (_, records) = db.initialize_builtin("vibeshine-core", |_, _| Ok(()))?;
        let key = "packages/automatic-v1";
        records.put(key, br#"[7,"check"]"#)?;
        let queue =
            queue::PackageUpdates::new(records.clone(), Inventory::new())?.with_permissions(db);
        let control = PackageUpdates(register(queue), Default::default());
        let client = control.clone();
        let saved = std::thread::spawn(move || client.save(json!({"revision":7,"mode":"off"})))
            .join()
            .unwrap()?;
        assert_eq!(saved["revision"], 8);
        assert_eq!(
            records.get(key)?.unwrap(),
            br#"[8,{"mode":"off","previews":[]}]"#
        );
        assert_eq!(control.status()?["revision"], 8);
        assert!(matches!(
            control.save(json!({"revision":7,"mode":"off"})),
            Err(Fault::Conflict)
        ));
        assert!(matches!(
            control.save(json!({"revision":8,"mode":"bad"})),
            Err(Fault::Invalid)
        ));
        assert!(matches!(
            control.save(json!({"revision":8,"mode":"check"})),
            Err(Fault::Invalid)
        ));
        assert!(matches!(
            control.request(json!({"action":"install"})),
            Err(Fault::Conflict)
        ));
        assert!(control.endpoint()?.share("database").is_err());
        Ok(())
    }
}
