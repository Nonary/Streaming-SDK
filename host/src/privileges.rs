//! Authority requested by a package author. A signed declaration is never an
//! effective grant. The host selects the scope and verifies the caller.
use crate::interfaces::{InterfaceError, Requirement};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

mod native;
pub use native::{NATIVE_APPROVAL_ENV, NativeApproval};

/// Host-managed capabilities of a signed worker, separate from plugin RPC calls.
pub const WORKER_INTERFACE: &str = "vibeshine.worker";
pub const WORKER_MAJOR: u16 = 1;

/// Startup snapshot supplied by the sandbox launcher.
pub const EFFECTIVE_GRANTS_ENV: &str = "VIBESHINE_EFFECTIVE_GRANTS";

/// Independent of where the plugin runs or which desktop provider it owns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// Isolated code using approved ordinary resources.
    #[default]
    User,
    /// Isolated code requesting specific elevated operations through the host.
    Admin,
    /// Full machine trust. Grants cannot constrain unrestricted native code.
    Root,
}

/// A request for one versioned operation. Resource selectors stay host-owned.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Operation {
    pub interface: String,
    pub major: u16,
    pub operation: String,
}

impl Operation {
    fn validate(&self, level: Level) -> Result<(), InterfaceError> {
        Requirement::new(&self.interface, self.major, 0).validate_call(&self.operation, "")?;
        if self.interface == WORKER_INTERFACE {
            let valid = match self.operation.as_str() {
                "state" | "settings" | "network" | "encoder" | "observe" => true,
                "frame_plan" | "audio_plan" | "input_plan" | "gamepad_plan" | "launch_plan"
                | "process" => level == Level::User,
                "protected" => level != Level::User,
                _ => false,
            };
            if self.major != WORKER_MAJOR || !valid {
                return Err(InterfaceError::InvalidContract);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    #[serde(default)]
    pub level: Level,
    #[serde(default)]
    pub required: Vec<Operation>,
    #[serde(default)]
    pub optional: Vec<Operation>,
}

impl Request {
    /// Check contract syntax and reject ambiguous required/optional entries.
    /// Only a host can decide whether an operation is available or authorized.
    pub fn validate(&self) -> Result<(), InterfaceError> {
        let mut seen = BTreeSet::new();
        for item in self.required.iter().chain(&self.optional) {
            item.validate(self.level)?;
            if !seen.insert(item) {
                return Err(InterfaceError::InvalidContract);
            }
        }
        Ok(())
    }
}

/// Read-only view of a sandboxed worker's grants at activation. Use this for
/// feature discovery. The broker checks actual permission on every operation,
/// and the operator may revoke this revision while the worker is running.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Snapshot")]
pub struct EffectiveGrants(Snapshot);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    level: Level,
    revision: u64,
    operations: Vec<Operation>,
}

impl TryFrom<Snapshot> for EffectiveGrants {
    type Error = InterfaceError;

    fn try_from(snapshot: Snapshot) -> Result<Self, Self::Error> {
        Self::new(snapshot.level, snapshot.revision, snapshot.operations)
    }
}

impl EffectiveGrants {
    /// Validate a host-selected snapshot. Root has no sandbox execution path.
    pub fn new(
        level: Level,
        revision: u64,
        mut operations: Vec<Operation>,
    ) -> Result<Self, InterfaceError> {
        if level == Level::Root {
            return Err(InterfaceError::InvalidContract);
        }
        validate_operations(level, revision, &mut operations)?;
        Ok(Self(Snapshot {
            level,
            revision,
            operations,
        }))
    }

    pub fn level(&self) -> Level {
        self.0.level
    }

    pub fn revision(&self) -> u64 {
        self.0.revision
    }

    /// Exact operations in interface, major version and operation order.
    pub fn operations(&self) -> &[Operation] {
        &self.0.operations
    }

    /// Query this snapshot without allocation or a broker round trip.
    pub fn allows(&self, interface: &str, major: u16, operation: &str) -> bool {
        allows(self.operations(), interface, major, operation)
    }

    /// Read once at worker startup. Legacy workers receive no snapshot.
    /// A malformed value is an error. Never use worker-controlled environment
    /// data to authorize access on the host.
    #[cfg(feature = "worker")]
    pub fn from_env() -> Result<Option<Self>, InterfaceError> {
        read_snapshot(EFFECTIVE_GRANTS_ENV)
    }
}

fn validate_operations(
    level: Level,
    revision: u64,
    operations: &mut [Operation],
) -> Result<(), InterfaceError> {
    if revision == 0 {
        return Err(InterfaceError::InvalidContract);
    }
    for operation in operations.iter() {
        operation.validate(level)?;
    }
    operations.sort_unstable();
    if operations.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(InterfaceError::InvalidContract);
    }
    Ok(())
}

fn allows(operations: &[Operation], interface: &str, major: u16, operation: &str) -> bool {
    operations
        .binary_search_by(|item| {
            (item.interface.as_str(), item.major, item.operation.as_str())
                .cmp(&(interface, major, operation))
        })
        .is_ok()
}

#[cfg(feature = "worker")]
fn read_snapshot<T: serde::de::DeserializeOwned>(key: &str) -> Result<Option<T>, InterfaceError> {
    match std::env::var(key) {
        Ok(json) => serde_json::from_str(&json)
            .map(Some)
            .map_err(|_| InterfaceError::InvalidPayload),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(InterfaceError::InvalidPayload),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_explicit_and_unambiguous() {
        let mut request: Request = serde_json::from_str(
            r#"{"required":[{"interface":"display","major":1,"operation":"create"}]}"#,
        )
        .unwrap();
        assert_eq!(request.level, Level::User);
        assert!(request.validate().is_ok());
        request.optional = request.required.clone();
        assert!(request.validate().is_err());
        request.optional[0].major = 2;
        assert!(request.validate().is_ok());
        request.optional[0].major = 0;
        assert!(request.validate().is_err());
        request.optional[0].major = 1;
        request.optional[0].operation = "bad name".into();
        assert!(request.validate().is_err());
        for data in [
            r#"{"level":"unknown"}"#,
            r#"{"granted":true}"#,
            r#"{"level":"user","level":"root"}"#,
        ] {
            assert!(serde_json::from_str::<Request>(data).is_err());
        }
    }

    fn worker(operation: &str) -> Operation {
        Operation {
            interface: WORKER_INTERFACE.into(),
            major: WORKER_MAJOR,
            operation: operation.into(),
        }
    }

    #[test]
    fn user_processing_operations_reject_elevated_contexts() {
        for name in [
            "process",
            "frame_plan",
            "audio_plan",
            "input_plan",
            "gamepad_plan",
            "launch_plan",
        ] {
            let op = worker(name);
            assert!(op.validate(Level::User).is_ok());
            for level in [Level::Admin, Level::Root] {
                assert_eq!(op.validate(level), Err(InterfaceError::InvalidContract));
            }
        }
    }

    #[test]
    fn reserved_worker_operations_require_a_known_version_and_sufficient_level() {
        let mut request = Request {
            optional: ["state", "settings", "network", "encoder", "observe"]
                .map(worker)
                .into(),
            ..Request::default()
        };
        request.validate().unwrap();
        request.required.push(worker("protected"));
        assert_eq!(request.validate(), Err(InterfaceError::InvalidContract));
        request.level = Level::Admin;
        request.validate().unwrap();
        request.required[0].major = 2;
        assert!(request.validate().is_err());
        request.required[0] = worker("unknown");
        assert!(request.validate().is_err());
    }

    #[test]
    fn snapshot_checks_exact_versioned_operations_and_preserves_the_wire_shape() {
        let operations = vec![
            worker("state"),
            Operation {
                interface: "display".into(),
                major: 2,
                operation: "create".into(),
            },
            worker("protected"),
        ];
        let snapshot = EffectiveGrants::new(Level::Admin, 3, operations).unwrap();
        let json = serde_json::json!({
            "level":"admin", "revision":3,
            "operations":[
                {"interface":"display","major":2,"operation":"create"},
                {"interface":"vibeshine.worker","major":1,"operation":"protected"},
                {"interface":"vibeshine.worker","major":1,"operation":"state"}
            ]
        });
        assert_eq!(serde_json::to_value(&snapshot).unwrap(), json);
        let read: EffectiveGrants = serde_json::from_value(json).unwrap();
        assert_eq!(read, snapshot);
        assert_eq!(read.revision(), 3);
        assert_eq!(read.level(), Level::Admin);
        assert!(read.allows("display", 2, "create"));
        assert!(!read.allows("display", 1, "create"));
        assert!(!read.allows("other", 2, "create"));
        assert!(!read.allows("display", 2, "release"));
        assert!(read.allows(WORKER_INTERFACE, WORKER_MAJOR, "protected"));
        assert!(!read.allows(WORKER_INTERFACE, WORKER_MAJOR, "network"));
    }

    #[test]
    fn invalid_snapshots_fail_during_deserialization() {
        for json in [
            serde_json::json!({"level":"user","revision":1,"operations":[worker("protected")]}),
            serde_json::json!({"level":"root","revision":1,"operations":[]}),
            serde_json::json!({"level":"admin","revision":0,"operations":[]}),
            serde_json::json!({"level":"user","revision":1,"operations":[worker("state"),worker("state")]}),
            serde_json::json!({"level":"user","revision":1,"operations":[],"scope":"unknown"}),
            serde_json::json!({"level":"user","revision":1}),
        ] {
            assert!(serde_json::from_value::<EffectiveGrants>(json).is_err());
        }
    }

    #[test]
    fn native_approval_is_a_distinct_snapshot_for_one_signed_image() {
        let owner = format!("publisher:{}:example.native", "9a".repeat(32));
        let artifact = "bf".repeat(32);
        let approval = NativeApproval::new(
            owner.clone(),
            artifact.clone(),
            7,
            vec![worker("state"), worker("settings")],
        )
        .unwrap();
        assert_eq!(approval.owner(), owner);
        assert_eq!(approval.artifact(), artifact);
        assert_eq!(approval.revision(), 7);
        assert_eq!(approval.operations(), [worker("settings"), worker("state")]);
        assert!(approval.allows(WORKER_INTERFACE, 1, "state"));
        assert!(!approval.allows(WORKER_INTERFACE, 2, "state"));
        assert!(!approval.allows("other", 1, "state"));
        assert!(!approval.allows(WORKER_INTERFACE, 1, "network"));
        let data = serde_json::to_value(&approval).unwrap();
        assert_eq!(
            data,
            serde_json::json!({
                "level": "root", "owner": owner, "artifact": artifact, "revision": 7,
                "operations": [worker("settings"),worker("state")],
            })
        );
        assert_eq!(
            serde_json::from_value::<NativeApproval>(data.clone()).unwrap(),
            approval
        );
        assert!(serde_json::from_value::<EffectiveGrants>(data).is_err());
        let empty = NativeApproval::new(owner, artifact, 1, vec![]).unwrap();
        assert!(empty.operations().is_empty());
    }

    #[test]
    fn native_approval_rejects_invalid_identity_or_broker_policy() {
        use serde_json::json;
        let hash = "ab".repeat(32);
        let data = json!({
            "level": "root", "owner": format!("publisher:{hash}:example.native"), "artifact": hash,
            "revision": 1, "operations": [],
        });
        for (field, value) in [
            ("owner", json!("builtin:example.native")),
            ("owner", json!("publisher:abcd:example.native")),
            (
                "owner",
                json!(format!("publisher:{}:example.native", hash.to_uppercase())),
            ),
            ("owner", json!(format!("publisher:{hash}:"))),
            (
                "owner",
                json!(format!("publisher:{hash}:example.native:more")),
            ),
            (
                "owner",
                json!(format!("publisher:{hash}:{}", "a".repeat(129))),
            ),
            ("artifact", json!("1234")),
            ("artifact", json!("zz".repeat(32))),
            ("artifact", json!(hash.to_uppercase())),
            ("revision", json!(0)),
            ("level", json!("admin")),
            ("level", json!("user")),
            (
                "operations",
                json!([worker("settings"), worker("settings")]),
            ),
            ("operations", json!([worker("frame_plan")])),
            ("operations", json!([worker("unrecognized")])),
            ("extra", json!(true)),
        ] {
            let mut invalid = data.clone();
            invalid[field] = value;
            assert!(
                serde_json::from_value::<NativeApproval>(invalid).is_err(),
                "{field}"
            );
        }
        assert!(NativeApproval::new("builtin:example".into(), hash, 1, vec![]).is_err());
    }
}
