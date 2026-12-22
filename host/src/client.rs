//! Client protocol extensions for a Moonlight host.
//!
//! Implement [Protocol] once. Trusted distributions can install it directly.
//! With the `worker` feature, Linux packages publish the same operations
//! through `client::worker::router`. Each call
//! is independent. The host binds the authenticated device and validates all
//! proposals against the local catalog, policy and live session. There is no
//! provision for a provider to deny a stream, run a command or receive a key.
//!
//! A [Manifest] binds optional capabilities before the first request.
//! [Request] selects a request-local [Profile]. Discovery and catalog pages
//! contain only visible metadata. A [Launch] describes one resolved target.
//! The host compiles the resulting [Plan] before opening the media path.
mod access;
mod controls;
mod datagrams;
mod dialect;
pub mod hooks;
mod http;
mod launch;
mod projection;
mod routes;
#[cfg(feature = "worker")]
pub mod worker;

pub use access::*;
pub use controls::*;
pub use datagrams::SentDatagram;
pub use dialect::*;
pub use http::*;
pub use launch::*;
pub use projection::*;
pub use routes::*;
/// Construct the same JSON values used in settings and typed responses.
pub use serde_json::{Value as Json, json};

use crate::{
    interfaces::Method,
    logging::Logger,
    outcome::{Completion, Decision},
    settings::{Schema, Values},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const INTERFACE: &str = "vibeshine.client-protocol";
pub const MAJOR: u16 = 2;
pub const CALLER: &str = "builtin:moonlight";

/// A distribution supplies the module identity. A worker cannot choose
/// its own settings namespace or borrow a different publisher's registration.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Manifest {
    pub settings: Option<Schema>,
    /// Application preferences are scoped by the installed provider identity.
    pub application: Option<Schema>,
    /// Up to 16 application fields to include in this provider's permitted
    /// catalog and listing callbacks. Omitted fields stay launch-only.
    /// Their combined maximum encoded size must fit MAX_CATALOG_FIELDS.
    pub catalog_fields: Vec<String>,
    /// Only consulted for an operator-installed dialect. Order is set by the operator.
    pub selectors: Vec<Selector>,
    /// Public, constant server-info advertisements even before detection.
    /// These are sent to unpaired clients. Never put device data here.
    pub announcements: Vec<(String, String)>,
    /// Map a public query parameter to a host-validated display preference.
    pub display_key: Option<String>,
    /// A public launch or resume parameter that explicitly requests a
    /// view-only join. Bound before optional worker callbacks.
    pub viewer: Option<ViewerBinding>,
    pub bindings: Bindings,
    /// Only an explicitly installed session menu may register these identities.
    pub sessions: Option<SessionBindings>,
    /// Extra public query fields to expose to this provider. The host
    /// reserves authentication, key exchange and transport parameters.
    pub query: Vec<String>,
    /// A public identity constraint. If supplied, it must resolve to the same
    /// target as the numeric ID. Core refuses to silently drop this field.
    pub target_key: Option<String>,
    /// Optional public query field on /cancel for a primary or dialect.
    /// When supplied, this positive decimal app ID must match the current
    /// target, even if another protocol is selected. Grants are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_app_key: Option<String>,
    /// Optional subscriptions in this provider's own worker. A standalone
    /// participant can also use a configured interface hook.
    pub listen: Vec<hooks::Stage>,
    /// Mandatory access checks are retained independently of listeners.
    pub guards: Vec<hooks::Guard>,
    pub device: DevicePolicy,
    pub invitation_proof: Option<InvitationProof>,
    pub routes: Vec<Route>,
    /// Successful operations that identify this protocol on future requests.
    /// Opt in only for distinctive actions. A denial or unrelated read never
    /// selects a provider. This cannot change an active stream or add grants.
    pub remember_on: Vec<String>,
    /// Host-wide console features are reserved for the default protocol.
    /// Every role can contribute its own settings and device fields.
    pub console: Console,
}

/// Only host-approved, committed operator settings drive these actions.
/// The privileged pairing preset and both command lists must default off.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Bindings {
    pub pairing: Option<String>,
    pub discovery: Option<String>,
    pub shortcuts: Option<String>,
    pub transitions: Option<String>,
    /// Suppress extension routes when a choice has this value. Pairing and
    /// discovery settings remain host-wide.
    pub disable_when: Option<(String, String)>,
}

/// Console presentation uses host controls, never executable plugin content.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Console {
    /// Plain text names for optional host-rendered sections.
    pub name: String,
    pub invitation_title: Option<String>,
    pub applications: bool,
    pub devices: bool,
    pub launch: bool,
    pub reorder: bool,
    pub links: Option<ClientLinks>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientLinks {
    pub name: String,
    pub scheme: String,
    pub file_extension: String,
    pub pairing: PairingLink,
    pub shortcut: Shortcut,
}

pub type Fields = BTreeMap<String, String>;

/// How this operation arrived. Distinctive hints only select a dialect.
/// They do not authenticate the request or add capabilities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Signal {
    #[default]
    Ordinary,
    Discovery,
    Exclusive,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Request {
    pub path: String,
    pub fields: Fields,
    pub signal: Signal,
    pub paired: bool,
    pub remembered: bool,
    /// The same opaque handle a paired action sees, for one-shot preferences.
    pub device_handle: Option<String>,
    /// Only this provider's public, validated device values.
    pub attributes: Values,
    pub device: DevicePreferences,
    /// This provider's settings, excluding commands and host-only actions.
    pub settings: Values,
}

/// One request's proposals. An empty profile retains normal host behavior.
/// Claims apply to this request only. Remembering a claim requires a trusted
/// device and never changes its permissions.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
    pub active: bool,
    pub remember: bool,
    pub catalog: Catalog,
    pub selection: Selection,
    pub direct_pointers: bool,
    pub suppress_rumble: bool,
    /// Private, non-secret input to later calls in this request. The host
    /// treats this as opaque data and never persists it as an authority.
    pub context: Values,
}

/// The provider selects extensions to existing host operations. Numeric IDs
/// and UUIDs are resolved by the host against its own pinned catalog.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Selection {
    pub missing_id: Option<String>,
    pub display: Option<DisplayMode>,
    pub default_display: Option<DisplayMode>,
    pub resume_matching: bool,
    pub allow_viewers: bool,
    pub resize_stream: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AssetRequest {
    pub id: u32,
    pub offset: u32,
}

/// JSON arrays of bytes need up to four payload bytes per input byte.
pub const CHUNK: usize = 12 * 1024;

/// A provider implements pure, bounded decisions. Settle the supplied
/// decision on each path. Use the scoped logger when degrading an operation.
/// All callbacks may run on different requests or be interleaved with layers.
pub trait Protocol: Send + Sync + 'static {
    fn manifest(&self) -> Manifest;
    fn event(
        &self,
        _event: &hooks::Event,
        _logger: &Logger,
        decision: &mut Decision,
    ) -> hooks::Advice {
        decision.fulfill(hooks::Advice::default())
    }

    fn interpret(&self, _request: &Request, _logger: &Logger, decision: &mut Decision) -> Profile {
        decision.fulfill(Profile::default())
    }

    /// Custom handlers can answer directly, further restrict a request or
    /// forward to the *fixed* host-granted operation declared on their route.
    fn action(
        &self,
        _request: &ActionRequest,
        _logger: &Logger,
        decision: &mut Decision,
    ) -> Action {
        decision.fulfill(Action::Forward)
    }

    fn validate(&self, _edits: &Values, _logger: &Logger, decision: &mut Decision) -> bool {
        decision.fulfill(true)
    }
    fn discovery(
        &self,
        facts: &DiscoveryFacts,
        _logger: &Logger,
        decision: &mut Decision,
    ) -> Discovery {
        decision.fulfill(Discovery::ordinary(facts))
    }
    fn page(&self, page: &Page, _logger: &Logger, decision: &mut Decision) -> Vec<Row> {
        decision.fulfill(page.entries.iter().map(Row::from).collect())
    }
    /// Called off the media thread, with no stream reservation held.
    fn menu(
        &self,
        _facts: &SessionFacts,
        _logger: &Logger,
        decision: &mut Decision,
    ) -> SessionMenu {
        decision.fulfill(SessionMenu::default())
    }
    fn plan(&self, _launch: &Launch, _logger: &Logger, decision: &mut Decision) -> Plan {
        decision.fulfill(Plan::default())
    }
    /// Low-frequency events for this provider's own accepted launches.
    /// Only the Preparing event may contribute stream preferences. Return
    /// the default plan for subsequent notifications. Delivery is best effort.
    fn stream(
        &self,
        _update: &StreamUpdate,
        _logger: &Logger,
        decision: &mut Decision,
    ) -> crate::session::StreamPlan {
        decision.fulfill(Default::default())
    }
    /// Only for explicitly declared synthetic entries and desktop artwork.
    fn artwork(&self, _id: u32) -> Option<&[u8]> {
        None
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StreamUpdate {
    pub event: crate::session::SessionEvent,
    pub connection: String,
    pub channels: Vec<String>,
    pub negotiated: BTreeMap<String, u32>,
    pub context: Values,
}

/// Typed declarations are shared by native dispatch, host grants, workers and layers.
pub struct Operation<I, O> {
    pub method: Method<I, O>,
    apply: fn(&dyn Protocol, &I, &Logger, &mut Decision) -> O,
}

impl<I, O> Operation<I, O> {
    const fn new(
        name: &'static str,
        apply: fn(&dyn Protocol, &I, &Logger, &mut Decision) -> O,
    ) -> Self {
        Self {
            method: Method::new(INTERFACE, MAJOR, 0, name),
            apply,
        }
    }

    pub fn run(&self, provider: &dyn Protocol, input: &I, logger: &Logger) -> Completion<O> {
        Completion::run(|decision| (self.apply)(provider, input, logger, decision))
    }
}

pub const DESCRIBE: Operation<(), Manifest> =
    Operation::new("describe", |p, _, _, d| d.fulfill(p.manifest()));
pub const EVENT: Operation<hooks::Event, hooks::Advice> =
    Operation::new("event", |p, i, l, d| p.event(i, l, d));
pub const INTERPRET: Operation<Request, Profile> =
    Operation::new("interpret", |p, i, l, d| p.interpret(i, l, d));
pub const ACTION: Operation<ActionRequest, Action> =
    Operation::new("action", |p, i, l, d| p.action(i, l, d));
pub const VALIDATE: Operation<Values, bool> =
    Operation::new("validate", |p, i, l, d| p.validate(i, l, d));
pub const DISCOVERY: Operation<DiscoveryFacts, Discovery> =
    Operation::new("discovery", |p, i, l, d| p.discovery(i, l, d));
pub const PAGE: Operation<Page, Vec<Row>> = Operation::new("page", |p, i, l, d| p.page(i, l, d));
pub const MENU: Operation<SessionFacts, SessionMenu> =
    Operation::new("menu", |p, i, l, d| p.menu(i, l, d));
pub const PLAN: Operation<Launch, Plan> = Operation::new("plan", |p, i, l, d| p.plan(i, l, d));
pub const STREAM: Operation<StreamUpdate, crate::session::StreamPlan> =
    Operation::new("stream", |p, i, l, d| p.stream(i, l, d));
pub const ARTWORK: Operation<AssetRequest, Vec<u8>> = Operation::new("artwork", |p, i, _, d| {
    let image = p.artwork(i.id).unwrap_or_default();
    let start = (i.offset as usize).min(image.len());
    d.fulfill(image[start..(start + CHUNK).min(image.len())].to_vec())
});
