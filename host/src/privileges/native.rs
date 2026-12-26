//! Startup metadata for a third-party provider with full native trust.
use super::{InterfaceError, Level, Operation};
use serde::{Deserialize, Serialize};

/// The native launcher supplies a separate snapshot from the sandbox.
pub const NATIVE_APPROVAL_ENV: &str = "VIBESHINE_NATIVE_APPROVAL";

/// The exact signed package and broker operations approved at launch.
///
/// This is a feature discovery aid. It neither authenticates a caller nor
/// restricts what the process can do directly with its operating system
/// privileges. The host independently checks every broker call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Snapshot")]
pub struct NativeApproval(Snapshot);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    level: Level,
    owner: String,
    artifact: String,
    revision: u64,
    operations: Vec<Operation>,
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl TryFrom<Snapshot> for NativeApproval {
    type Error = InterfaceError;

    fn try_from(mut snapshot: Snapshot) -> Result<Self, Self::Error> {
        let Some((publisher, id)) = snapshot
            .owner
            .strip_prefix("publisher:")
            .and_then(|rest| rest.split_once(':'))
        else {
            return Err(InterfaceError::InvalidContract);
        };
        if snapshot.level != Level::Root
            || !digest(publisher)
            || !crate::interfaces::valid_name(id)
            || !digest(&snapshot.artifact)
        {
            return Err(InterfaceError::InvalidContract);
        }
        super::validate_operations(snapshot.level, snapshot.revision, &mut snapshot.operations)?;
        Ok(Self(snapshot))
    }
}

impl NativeApproval {
    /// Construct startup metadata after verifying the signed package and
    /// local approval. Constructing this value cannot grant authority.
    pub fn new(
        owner: String,
        artifact: String,
        revision: u64,
        operations: Vec<Operation>,
    ) -> Result<Self, InterfaceError> {
        Snapshot {
            level: Level::Root,
            owner,
            artifact,
            revision,
            operations,
        }
        .try_into()
    }

    /// Canonical publisher fingerprint and module ID.
    pub fn owner(&self) -> &str {
        &self.0.owner
    }

    /// Lowercase SHA-256 digest of the entire signed artifact, including its manifest.
    pub fn artifact(&self) -> &str {
        &self.0.artifact
    }

    pub fn revision(&self) -> u64 {
        self.0.revision
    }

    /// Operations authorized through the host broker at launch.
    pub fn operations(&self) -> &[Operation] {
        &self.0.operations
    }

    /// Query the startup snapshot. Handle later denial or revocation separately.
    pub fn allows(&self, interface: &str, major: u16, operation: &str) -> bool {
        super::allows(self.operations(), interface, major, operation)
    }

    /// Read once at startup. Missing native metadata yields None. Malformed
    /// metadata and simultaneous sandbox and native snapshots are errors.
    #[cfg(feature = "worker")]
    pub fn from_env() -> Result<Option<Self>, InterfaceError> {
        let approval = super::read_snapshot(NATIVE_APPROVAL_ENV)?;
        if approval.is_some() && std::env::var_os(super::EFFECTIVE_GRANTS_ENV).is_some() {
            return Err(InterfaceError::InvalidPayload);
        }
        Ok(approval)
    }
}
