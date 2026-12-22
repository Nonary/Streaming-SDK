//! A protocol describes public wire conventions. Only the host reads private
//! pairing material. A console renders these data bindings without plugin code.
use serde::{Deserialize, Serialize};

/// Optional public launch intent for a primary or dialect. If present,
/// the value must match one of these two tokens exactly. Omission keeps
/// ordinary behavior. The view-only form can join an authorized active
/// source only. It cannot start, replace, resume a paused game, send
/// input, run commands or control host resources. This narrows one
/// connection. It never modifies the device's stored permissions.
/// A binding reserves its launch field across installed protocols. To
/// share a field, declare identical tokens. An explicit role survives
/// a different dialect selection and a failed or disabled callback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewerBinding {
    pub field: String,
    pub view_only: String,
    pub ordinary: String,
}

/// A public query field selects a dialect for this request. An omitted value
/// matches any nonempty value. This is never evidence of device identity.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selector {
    pub field: String,
    pub value: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvitationProof {
    pub field: String,
    pub transcript: Transcript,
}

/// Select a complete host verifier. A plugin cannot omit a required input,
/// read the proof, choose the PIN or confirm the certificate exchange.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transcript {
    PinSaltPassphrase,
    SaltPinPassphrase,
}

/// Parameter names for a link addressed directly to the pairing endpoint.
/// The port and address always come from the operator.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingLink {
    pub pin: String,
    pub passphrase: String,
    pub name: String,
}

/// A launch action with ordered field bindings. The same fields are
/// exported to disk. No path, shell command, script or markup is accepted.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Shortcut {
    pub action: String,
    pub fields: Vec<(String, LinkValue)>,
    pub format: ShortcutFormat,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkValue {
    HostId,
    HostUuid,
    HostName,
    AppUuid,
    AppName,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShortcutFormat {
    Bracketed { heading: String },
    Properties,
    Json,
}
