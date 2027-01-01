//! The management listener uses the operator's live settings registry and
//! database. Each request opens its own endpoints on the handling thread.
use super::wire::Fault;
use serde_json::{Value, json};
use streaming_host_module_state::{DriverClaim, Manager, SettingsUpdate, permissions};
use streaming_sdk::{Endpoint, Shared, catalog as api, sys};

pub(super) struct Plugins(Shared);

impl Plugins {
    #[allow(unsafe_code)]
    pub(super) fn new(manager: &Manager) -> Self {
        let grant = streaming_abi::export_host_manager(manager.clone());
        // SAFETY: The embedded provider just transferred one unique C grant.
        // The binding calls the same provider to release it exactly once.
        Self(unsafe { Shared::from_raw(grant.cast()) })
    }

    fn manager(&self) -> Result<Endpoint, Fault> {
        Endpoint::open_shared(api::DOMAIN_MANAGERS, br#"{"kind":"host"}"#, &[&self.0])
            .map_err(|_| Fault::Unavailable)
    }

    fn packages(&self) -> Result<Endpoint, Fault> {
        let db = self
            .manager()?
            .share(api::SHARE_MANAGERS_DATABASE)
            .map_err(|_| Fault::Unavailable)?;
        // This is the authenticated console. Never request local operator authority.
        Endpoint::open_shared(api::DOMAIN_PACKAGES, b"{}", &[&db]).map_err(|_| Fault::Unavailable)
    }

    pub(super) fn reviews(&self) -> Result<Value, Fault> {
        self.packages()?
            .call_json_empty(api::METHOD_PACKAGES_PERMISSIONS_LIST)
            .map_err(|_| Fault::Unavailable)
    }

    pub(super) fn decide(
        &self,
        grant: super::guard::Grant,
        decision: permissions::Decision,
    ) -> Result<Value, Fault> {
        grant.require(super::auth::Action::Authority)?;
        self.packages()?
            .call_json(api::METHOD_PACKAGES_PERMISSIONS_DECIDE, &decision)
            .map_err(permission_fault)
    }

    pub(super) fn catalog(&self) -> Result<Value, Fault> {
        self.manager()?
            .call_json_empty(api::METHOD_MANAGERS_CATALOG)
            .map_err(settings_fault)
    }

    pub(super) fn save(&self, id: &str, update: SettingsUpdate) -> Result<Value, Fault> {
        let edit = json!({"id":id, "revision":update.revision, "values":update.values});
        let input = serde_json::to_vec(&edit).map_err(|_| Fault::Invalid)?;
        let reply = self
            .manager()?
            .call(api::METHOD_MANAGERS_SAVE, &input)
            .map_err(|error| {
                // An overlong wire request is invalid input. Reserve HTTP 422 for
                // edits that reached the manager and hit its storage limit.
                let fault = settings_fault(error);
                if matches!(fault, Fault::SettingsLimit)
                    && input.len() > streaming_host_sdk::state::MAX_VALUE_BYTES
                {
                    return Fault::Invalid;
                }
                fault
            })?;
        serde_json::from_slice(&reply).map_err(|_| Fault::Unavailable)
    }

    pub(super) fn driver_claims(&self) -> Result<Vec<DriverClaim>, Fault> {
        self.manager()?
            .call_json_empty(api::METHOD_MANAGERS_DATABASE_DRIVER_DEPENDENCIES)
            .map_err(|_| Fault::Unavailable)
    }
}

// Do not forward service diagnostics to HTTP or classify unrelated failures.
fn permission_fault(error: streaming_sdk::Error) -> Fault {
    if error.code == sys::STREAMING_INVALID as i32 {
        return Fault::Invalid;
    }
    if error.code == sys::STREAMING_FAILED as i32 {
        match error.message.as_str() {
            "module state: Conflict" => return Fault::Conflict,
            "module state: InvalidKey" | "module state: InvalidValue" => return Fault::Invalid,
            _ => {}
        }
    }
    Fault::Unavailable
}

fn settings_fault(error: streaming_sdk::Error) -> Fault {
    if error.code == sys::STREAMING_INVALID as i32 {
        return Fault::Invalid;
    }
    if error.code == sys::STREAMING_FAILED as i32 {
        match error.message.split_once(':') {
            Some(("invalid_schema" | "invalid_value", _)) => return Fault::Invalid,
            Some(("unknown_plugin", _)) => return Fault::NotFound,
            Some(("already_registered" | "conflict", _)) => return Fault::Conflict,
            Some(("limit_exceeded", _)) => return Fault::SettingsLimit,
            _ => {}
        }
    }
    Fault::Unavailable
}

#[cfg(test)]
mod tests {
    use super::*;
    use streaming_host_module_state::Database;

    #[test]
    fn live_registrations_and_operator_boundaries_survive_handoff() {
        let manager = Manager::new(Database::in_memory().unwrap());
        let console = Plugins::new(&manager);
        let schema = serde_json::from_value(json!({
            "title":"Gain",
            "fields":[{"key":"gain","label":"Gain","kind":"integer","default":1,"min":1,"max":4}],
            "components":[{"kind":"field","key":"gain"}]
        }))
        .unwrap();
        let reader = manager.register_builtin("linked.gain", schema).unwrap();
        let revision = reader.snapshot().unwrap().revision;
        std::thread::spawn(move || {
            assert_eq!(console.catalog().unwrap()[0]["id"], "linked.gain");
            let edit = |gain: Value| {
                serde_json::from_value(json!({
                    "revision":revision,"values":{"gain":gain}
                }))
                .unwrap()
            };
            assert!(matches!(
                console.save("missing", edit(json!(2))),
                Err(Fault::NotFound)
            ));
            assert!(matches!(
                console.save("linked.gain", edit(json!(8))),
                Err(Fault::Invalid)
            ));
            assert!(matches!(
                console.save(
                    "linked.gain",
                    edit(json!(
                        "x".repeat(streaming_host_sdk::state::MAX_VALUE_BYTES)
                    ))
                ),
                Err(Fault::Invalid)
            ));
            assert_eq!(
                console.save("linked.gain", edit(json!(3))).unwrap()["values"]["gain"],
                3
            );
            assert!(matches!(
                console.save("linked.gain", edit(json!(4))),
                Err(Fault::Conflict)
            ));
            assert_eq!(console.reviews().unwrap(), json!([]));
            assert!(console.driver_claims().unwrap().is_empty());
            let unknown = || {
                serde_json::from_value(json!({
                "owner":"unknown","scope":"test","artifact":"unknown","revision":1,"action":"deny"
            }))
            .unwrap()
            };
            assert!(matches!(
                console.decide(
                    super::super::guard::Grant::fixture(super::super::auth::Action::Preference),
                    unknown()
                ),
                Err(Fault::Forbidden)
            ));
            assert!(matches!(
                console.decide(
                    super::super::guard::Grant::fixture(super::super::auth::Action::Authority),
                    unknown()
                ),
                Err(Fault::Conflict)
            ));
            let mut endpoint = console.packages().unwrap();
            for method in ["permissions.decide_local", "permissions.approve_root"] {
                let error = endpoint.call(method, b"{}").unwrap_err();
                assert_eq!(error.code, sys::STREAMING_UNSUPPORTED as i32);
            }
        })
        .join()
        .unwrap();
        assert_eq!(reader.snapshot().unwrap().values["gain"], 3);
    }
}
