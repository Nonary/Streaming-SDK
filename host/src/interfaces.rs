//! Versioned APIs owned by plugins. A client crate supplies the Rust types and
//! chooses the minimum compatible minor version for each operation.
use crate::outcome::Completion;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::BTreeSet;
use std::fmt;

#[cfg(feature = "worker")]
pub mod worker;

pub mod capture_observer;
pub mod catalog;
pub mod display;
pub mod extensions;
mod method;
pub use method::Method;

pub const MAX_PAYLOAD: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InterfaceError {
    Denied,
    MissingProvider,
    IncompatibleVersion,
    UnknownOperation,
    InvalidContract,
    InvalidPayload,
    LimitExceeded,
    Busy,
    Unavailable,
    ProviderFailed,
}
impl InterfaceError {
    /// Log-safe cause for a caller explaining the impact of a failed service call.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Denied => "The host did not grant this plugin the requested operation",
            Self::MissingProvider => "No provider is registered for this interface",
            Self::IncompatibleVersion => {
                "The registered provider does not support the required interface version"
            }
            Self::UnknownOperation => "The provider does not offer the requested operation",
            Self::InvalidContract => "The interface or operation identifier is invalid",
            Self::InvalidPayload => {
                "The request or reply does not match the operation's data format"
            }
            Self::LimitExceeded => "The operation exceeded the interface size limit",
            Self::Busy => "The provider is handling another call",
            Self::Unavailable => "The provider or its communication channel is unavailable",
            Self::ProviderFailed => "The provider reported that the operation failed",
        }
    }
}
impl fmt::Display for InterfaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "plugin interface: {self:?}")
    }
}
impl std::error::Error for InterfaceError {}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Requirement {
    pub id: String,
    pub major: u16,
    pub min_minor: u16,
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
}

impl Requirement {
    pub fn new(id: &str, major: u16, min_minor: u16) -> Self {
        Self {
            id: id.into(),
            major,
            min_minor,
        }
    }
    pub fn validate(&self) -> Result<(), InterfaceError> {
        if valid_name(&self.id) && self.major != 0 {
            Ok(())
        } else {
            Err(InterfaceError::InvalidContract)
        }
    }
    pub fn validate_call(&self, operation: &str, payload: &str) -> Result<(), InterfaceError> {
        self.validate()?;
        if !valid_name(operation) {
            return Err(InterfaceError::InvalidContract);
        }
        if payload.len() > MAX_PAYLOAD {
            return Err(InterfaceError::LimitExceeded);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Descriptor {
    pub id: String,
    pub major: u16,
    pub minor: u16,
    /// Cargo package supplying typed bindings, when the author offers one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_crate: Option<String>,
    pub operations: Vec<String>,
}
impl Descriptor {
    pub fn validate(&self) -> Result<(), InterfaceError> {
        Requirement::new(&self.id, self.major, self.minor).validate()?;
        if let Some(name) = &self.client_crate
            && (name.is_empty()
                || name.len() > 64
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c)))
        {
            return Err(InterfaceError::InvalidContract);
        }
        let mut unique = BTreeSet::new();
        if self.operations.is_empty()
            || self.operations.len() > 128
            || self
                .operations
                .iter()
                .any(|op| !valid_name(op) || !unique.insert(op))
        {
            return Err(InterfaceError::InvalidContract);
        }
        Ok(())
    }
}

/// The host provisions this capability per caller and session. Discovery only
/// returns operations visible under this caller's grant.
pub trait Services: Send + Sync {
    fn resolve(&self, interface: &Requirement) -> Result<Descriptor, InterfaceError>;
    fn invoke(
        &self,
        interface: &Requirement,
        operation: &str,
        payload: &str,
    ) -> Result<String, InterfaceError>;

    /// Invoke one provider operation and retain its validated decision. The
    /// outer error covers dispatch, transport and unavailable reporting.
    /// An implementation without reporting returns before invoking the provider.
    /// Check host support before selecting a legacy call. An unavailable
    /// reply after dispatch can still mean the provider executed the request.
    fn invoke_reported(
        &self,
        _interface: &Requirement,
        _operation: &str,
        _payload: &str,
    ) -> ReportedCall<String> {
        Err(InterfaceError::Unavailable)
    }
}

pub type ReportedCall<T> = Result<Completion<Result<T, InterfaceError>>, InterfaceError>;

/// Client crates keep the operation string, version and serialization behind
/// ordinary typed Rust methods. Domain errors can be part of the reply type.
pub fn call<Input: Serialize, Output: DeserializeOwned>(
    services: &dyn Services,
    interface: &Requirement,
    operation: &str,
    input: &Input,
) -> Result<Output, InterfaceError> {
    let payload = serde_json::to_string(input).map_err(|_| InterfaceError::InvalidPayload)?;
    interface.validate_call(operation, &payload)?;
    decode_reply(services.invoke(interface, operation, &payload)?)
}

/// Decode the typed reply while preserving the provider's explanation.
/// A payload incompatible with the client crate is a local interface error.
pub fn call_reported<Input: Serialize, Output: DeserializeOwned>(
    services: &dyn Services,
    interface: &Requirement,
    operation: &str,
    input: &Input,
) -> ReportedCall<Output> {
    let payload = serde_json::to_string(input).map_err(|_| InterfaceError::InvalidPayload)?;
    interface.validate_call(operation, &payload)?;
    let completion = services.invoke_reported(interface, operation, &payload)?;
    let result = match completion.result {
        Ok(payload) => Ok(decode_reply(payload)?),
        Err(error) => Err(error),
    };
    Ok(Completion {
        result,
        decision: completion.decision,
    })
}

fn decode_reply<Output: DeserializeOwned>(result: String) -> Result<Output, InterfaceError> {
    if result.len() > MAX_PAYLOAD {
        return Err(InterfaceError::LimitExceeded);
    }
    serde_json::from_str(&result).map_err(|_| InterfaceError::InvalidPayload)
}
