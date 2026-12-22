//! Independent request hooks. An operator can install multiple listeners
//! without replacing the client protocol or a resource provider.
//! A hook before an effect may request checks. Core evaluates them against its own
//! evidence. Hooks receiving an outcome cannot undo completed work.
use crate::{interfaces::extensions::Hook, logging::Logger, outcome::Decision};
use serde::{Deserialize, Serialize};

pub type Point = Hook<Event, Advice>;

macro_rules! points {
    ($(($stage:ident, $symbol:ident, $name:literal)),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum Stage { $($stage),+ }
        $(pub const $symbol: Point = Point::new(concat!("client.", $name, ".v1"));)+
        impl Stage {
            pub const ALL: &'static [Self] = &[$(Self::$stage),+];
            pub fn hook(self) -> Point {
                match self { $(Self::$stage => $symbol),+ }
            }
        }
    }
}

points! {
    (BeforeAuth, BEFORE_AUTH, "before_auth"),
    (AfterAuth, AFTER_AUTH, "after_auth"),
    (BeforeDispatch, BEFORE_DISPATCH, "before_dispatch"),
    (AfterDispatch, AFTER_DISPATCH, "after_dispatch"),
    (BeforeDiscovery, BEFORE_DISCOVERY, "before_discovery"),
    (AfterDiscovery, AFTER_DISCOVERY, "after_discovery"),
    (BeforeCatalog, BEFORE_CATALOG, "before_catalog"),
    (AfterCatalog, AFTER_CATALOG, "after_catalog"),
    (BeforeCancel, BEFORE_CANCEL, "before_cancel"),
    (AfterCancel, AFTER_CANCEL, "after_cancel"),
    (BeforePair, BEFORE_PAIR, "before_pair"),
    (AfterPair, AFTER_PAIR, "after_pair"),
    (BeforeLaunch, BEFORE_LAUNCH, "before_launch"),
    (AfterLaunch, AFTER_LAUNCH, "after_launch"),
    (BeforeAction, BEFORE_ACTION, "before_action"),
    (AfterAction, AFTER_ACTION, "after_action"),
}

impl Stage {
    /// Completion notifications are read-only. Checks requested before
    /// authentication are evaluated after the host verifies the certificate.
    pub fn accepts_checks(self) -> bool {
        matches!(
            self,
            Self::BeforeAuth
                | Self::AfterAuth
                | Self::BeforeDispatch
                | Self::BeforeDiscovery
                | Self::BeforeCatalog
                | Self::BeforeCancel
                | Self::BeforePair
                | Self::BeforeLaunch
                | Self::BeforeAction
        )
    }
}

/// A required check installed with the manifest. This is evaluated even
/// when the worker is unavailable, disabled or returns no advice. Use
/// these for access policy. Listeners can request additional checks.
///
/// An omitted operation matches all operations at the given stage.
/// Only BeforeLaunch and BeforeCancel have a resolved application ID.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Guard {
    pub stage: Stage,
    pub operation: Option<String>,
    pub app_id: Option<u32>,
    pub require: Requirement,
}

impl Guard {
    pub fn applies(&self, event: &Event) -> bool {
        self.stage == event.stage
            && self
                .operation
                .as_ref()
                .is_none_or(|op| op == &event.operation)
            && self.app_id.is_none_or(|id| Some(id) == event.app_id)
    }
}

/// Stages from concurrent requests can interleave. Before authentication
/// only the request ID, operation and transport are known. A device is an
/// opaque host projection, never a certificate or storage key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    /// Host-generated and shared by all stages of this one request. Valid
    /// within a host process only. This is neither a credential nor an audit ID.
    pub request_id: u64,
    pub stage: Stage,
    pub operation: String,
    pub encrypted: bool,
    pub device: Option<String>,
    pub connected: bool,
    pub app_id: Option<u32>,
    pub outcome: Option<Outcome>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    Denied,
    Failed,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Advice {
    pub require: Vec<Requirement>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Requirement {
    Encrypted,
    Paired,
    Connected,
    /// A declared permission on the committed device record. Unknown
    /// identifiers are invalid contributions, never evidence of a violation.
    Permission(String),
}

/// Register a trusted listener for selected stages. Signed participants
/// publish ordinary typed methods using the matching [Point].
pub trait Listener: Send + Sync + 'static {
    fn event(&self, event: &Event, logger: &Logger, decision: &mut Decision) -> Advice;
}
