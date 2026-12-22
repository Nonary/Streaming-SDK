//! Extensible paired operations. Names are defined by the plugin. The same
//! operation can be bound to different authenticated transports.
use super::{Fields, Response};
use crate::{
    interfaces::{Descriptor, Requirement},
    logging::Logger,
    outcome::Decision,
    settings::Values,
};
use serde::{Deserialize, Serialize};

/// Local resource calls and explicit object routes are bounded by the host.
/// Ordinary actions carried over the JSON interface get a smaller envelope.
/// Aggregate serialized manifests must also fit the interface payload limit.
pub const MAX_ROUTES: usize = 256;
pub const MAX_BODY: usize = 1024 * 1024;
pub const MAX_INLINE: usize = 8 * 1024;
/// One occasional encrypted control message. Keep space for both
/// encryption and transport framing. This is not a media transport.
pub const MAX_PACKET: usize = 60 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub source: Source,
    pub operation: String,
    pub scope: Scope,
    pub max_body: usize,
    pub target: Target,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Source {
    /// HTTP paths have a fixed first segment and may contain named segments,
    /// e.g. GET /catalog/{game}/artwork/{kind=poster|hero|logo|icon}.
    /// Use {index:digits} for a nonempty decimal component alongside
    /// literal siblings. The handler owns numeric range checking.
    /// Captures are separate from query parameters. A finite set of up to
    /// 16 alternatives can disambiguate literal siblings. Overlapping paths
    /// for the same method in one manifest are rejected.
    Get(String),
    Post(String),
    Put(String),
    Patch(String),
    Delete(String),
    /// Legacy host-wide private controls use an exclusive range.
    Control(u16),
    /// Selected protocol only. A channel is available after the host
    /// accepts the launch plan and authenticates a matching ANNOUNCE.
    /// Incoming fixed reports can also use 0x0201 and unclaimed 0x010x
    /// slots (excluding 0x0100, 0x0109, 0x010b, 0x010e).
    /// Use a default-off device grant, a Handler or Adjust target and
    /// a nonzero exact_size equal to max_body for each accepted layout.
    Negotiated {
        channel: String,
        kind: u16,
        exact_size: Option<usize>,
    },
    /// Best-effort notification after local submission of a complete
    /// picture on this PLAY. Requires a connected Handler or Datagrams
    /// target with its own default-off device grant. Return Idle. Only one may be outstanding.
    /// Slow workers can miss notifications. No image or payload is shared.
    FrameSent,
    /// A host-scheduled observation of this live, authenticated channel.
    /// Declare at most four. Each requires an explicit default-off device
    /// grant, no body and 250..=60000 ms. Return Idle, a scoped Emit on a
    /// Handler or Packet route, or the single declared kind of Adjust.
    /// Late results are discarded. An adjustment is only a proposal.
    /// Missed ticks are skipped. No callback runs on the media thread.
    Interval {
        channel: String,
        milliseconds: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Paired,
    Connected,
}

/// A service binding is an import, never a grant. Only the operator can
/// install a resource and grant the named operation to the actual caller.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    Handler,
    /// Paired GET with an explicit default-off grant. Reuse the discovery
    /// projection for this caller and provider. Return Reply or Respond.
    /// The host also applies its normal discovery checks.
    Availability,
    /// Paired GET with an explicit default-off grant. A selected protocol
    /// can read its own live streams for this device. Requires discovery
    /// and viewing permission. Return Reply or Respond.
    LiveStreams,
    /// Only for FrameSent. Include the accepted datagrams in transmission
    /// order. Uses the same read-only callback and backpressure as Handler.
    /// Request this only if sequence ranges alone are insufficient.
    Datagrams,
    /// Paired HTTP object with an explicit, default-off device grant.
    /// The SDK assembles a complete request before calling the handler once.
    /// Return Action::Respond. Each direction is bounded by MAX_BODY.
    Object {
        max_reply: usize,
        #[serde(default)]
        headers: Option<Box<super::ObjectHeaders>>,
    },
    /// An occasional negotiated message requiring an explicit default-off
    /// device grant. Up to MAX_PACKET bytes in either direction. Use
    /// reliable or sequenced delivery for a fragmented reply. Return a
    /// scoped Emit or Idle. The SDK owns worker framing.
    Packet {
        max_reply: usize,
    },
    /// GET only. The host supplies a page of approved game identities after
    /// applying the same catalog checks as the standard application list.
    /// The named public query parameter is a zero-based offset.
    Catalog {
        offset: String,
    },
    /// A single, complete filtered game library for protocols without
    /// paging. Supports GET and POST lookups with the same grants as
    /// Catalog. The action receives a LibraryPage with offset zero and
    /// no partial list. A POST may also carry up to MAX_INLINE request
    /// bytes. The library and reply are each bounded by MAX_BODY, using
    /// the SDK object transport. No authority to launch or edit is granted.
    /// Return Action::Respond.
    Library {
        max_reply: usize,
    },
    /// GET only. The handler may request a cover by public game ID. The
    /// host resolves the persisted artwork and sends it directly to the peer.
    Cover,
    Service {
        interface: Requirement,
        operation: String,
    },
    /// Invoke one preconfigured index on a connected write or control route.
    ConfiguredShortcut,
    /// Read the approved names on a connected GET using the same operation
    /// and grants as its ConfiguredShortcut partner.
    ShortcutNames,
    /// May propose just this adjustment for the live, selected connection.
    /// Requires a default-off device rule and a connected write, negotiated control or interval.
    Adjust(AdjustmentKind),
}

pub const MAX_CATALOG_FIELDS: usize = 1024;

/// Only the public settings selected by this provider. The optional
/// revision is an opaque content version for a stored cover. No file
/// reference is exposed, and the image still requires its own permission.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GameDetails {
    pub fields: Values,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_revision: Option<String>,
}

/// A page includes only real, visible applications, in saved order.
/// Continue with offset + entries.len() until that value reaches total.
/// Launch commands, paths, environment and configuration never cross here.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LibraryPage {
    pub entries: Vec<super::Entry>,
    /// Public application metadata keyed by an ID in this page.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub details: std::collections::BTreeMap<u32, GameDetails>,
    /// Visible current game, only when it belongs to this page.
    pub current: Option<u32>,
    pub offset: usize,
    pub total: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ActionRequest {
    pub operation: String,
    /// Only for Target::Availability. The same standard and provider-local
    /// operation names as DiscoveryFacts::available, computed for this call.
    /// This is informational. Each effect still requires authorization.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub available: std::collections::BTreeSet<String>,
    /// Only for Target::LiveStreams. Keyed by the same opaque PLAY handle as
    /// StreamUpdate::connection. An empty map is a successful idle snapshot.
    /// A handle conveys no authority to act on a stream.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub streams: std::collections::BTreeMap<String, LiveVideo>,
    /// Only the public parameters listed in this provider's manifest.
    pub fields: Fields,
    /// Only the numeric request headers declared by this Object route.
    /// Header names retain the spelling declared by the provider.
    #[serde(default)]
    pub numbers: std::collections::BTreeMap<String, u64>,
    /// Matched declarations from ObjectHeaders::request_choices only.
    /// Keys retain the provider's spelling. Values carry no authority.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub choices: Fields,
    /// Available only on a GET Object route with byte_ranges enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<super::ByteRange>,
    /// Captured immutable path components, never interpreted as filesystem paths.
    pub parameters: Fields,
    /// Stable only for this paired certificate and this verified provider.
    pub device_handle: String,
    pub attributes: Values,
    pub settings: Values,
    pub connected: bool,
    pub control: bool,
    /// Active channels for this provider on this exact connection.
    pub channels: Vec<String>,
    /// Public unsigned parameters from approved channels on this PLAY.
    pub negotiated: std::collections::BTreeMap<String, u32>,
    /// Opaque connection identity, scoped to this provider and PLAY.
    pub connection: Option<String>,
    /// Negotiated limits and last confirmed live changes, when available.
    pub tuning: Option<Tuning>,
    /// Only a FrameSent notification receives the public wire identity.
    /// Track observations, match reports or compute statistics in the plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<FrameSent>,
    /// Only Target::Datagrams receives these local observations. Gaps in
    /// notifications are possible. Index by connection and wrapping sequence.
    #[serde(skip)]
    pub datagrams: Vec<super::SentDatagram>,
    /// When the host accepted a negotiated control for dispatch, before
    /// queueing. Uses the same connection-relative clock as SentDatagram.
    /// Present for a connection observing datagrams. Never a peer timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received_ns: Option<u64>,
    /// Present only for an explicitly granted Catalog or Library target.
    pub catalog: Option<LibraryPage>,
    /// Display names only, pinned to this connection. Never command text.
    pub shortcuts: Vec<String>,
    /// Declared request bytes for handlers, controls and shortcut actions.
    /// The broker keeps service bodies private. Library lookup bytes are
    /// separate from the approved records supplied in catalog.
    pub body: Vec<u8>,
    pub size: usize,
    /// Used by the transport between the adapter and the SDK router.
    /// Protocol::action sees the complete body and no transport reference.
    #[doc(hidden)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer: Option<Transfer>,
}

impl ActionRequest {
    /// Parse a JSON request when that is the provider's chosen wire format.
    /// The provider validates the application schema and field ranges.
    pub fn json(&self) -> Option<super::Json> {
        serde_json::from_slice(&self.body).ok()
    }
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Transfer {
    /// The staged bytes are a host-generated library, never a client body.
    pub catalog: bool,
    pub id: u64,
    pub max_reply: usize,
}

/// One bounded frame in an object call. The caller must bind every frame
/// to the same provider, device, operation and request.
#[doc(hidden)]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Segment {
    pub id: u64,
    pub operation: String,
    pub device_handle: String,
    pub offset: usize,
    /// None asks for the next response fragment.
    pub bytes: Option<Vec<u8>>,
}

#[doc(hidden)]
pub const SEGMENT: crate::interfaces::Method<Segment, Vec<u8>> =
    crate::interfaces::Method::new(super::INTERFACE, super::MAJOR, 0, "segment");

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// For a pre-bound service only. Forward once with the original bytes.
    Forward,
    /// Only allowed on a configured shortcut route.
    Shortcut(u16),
    /// Only allowed on a handler route.
    Reply(String),
    /// A public application ID. Only a Cover target can serve this.
    Cover(u32),
    /// A successful bounded HTTP representation. The host owns framing.
    /// On a connected Adjust write, return Ok with small JSON or text and
    /// no extra metadata when the report needs no change. No work is queued.
    Respond(Response),
    /// Explain a failed HTTP handler, object, adjustment or catalog lookup. Supply a
    /// JSON object up to MAX_INLINE bytes within the route's reply limit.
    /// Set a Degrade warning on this action. The host records a failed
    /// request. A problem cannot switch dialects or affect a stream.
    Problem {
        status: super::ProblemStatus,
        body: super::Json,
    },
    /// Internal framing for an object response. Providers return Respond.
    #[doc(hidden)]
    Download {
        head: Response,
        size: usize,
    },
    /// Internal framing for a control output. Providers return Emit.
    #[doc(hidden)]
    PacketDownload {
        channel: String,
        kind: u16,
        size: usize,
    },
    /// A frame observation, interval or negotiated Handler, Packet or Adjust input
    /// requiring no reply or change. HTTP adjustments cannot report Idle.
    Idle,
    /// Enqueue a bounded encrypted message on this request's own connection.
    /// Requires a matching output in the accepted launch plan and a live grant.
    Emit {
        channel: String,
        kind: u16,
        body: Vec<u8>,
    },
    /// Queue a matching change. HTTP 202 means queued. A subsequent request
    /// can read the effective value and outcome in ActionRequest::tuning.
    Adjust(Adjustment),
    /// A connected HTTP write on Target::Adjust only. Supply a small text
    /// or JSON response without extra headers. Accepted (202) is returned
    /// after queueing. Ok (200) requires the adapter to confirm this exact
    /// setting within 500 ms. Other response statuses are invalid.
    /// A timeout is inconclusive. Inspect tuning before trying again.
    /// Confirmation describes the setting, never peer delivery or quality.
    AdjustAndRespond {
        adjustment: Adjustment,
        response: Response,
    },
    /// Explain these responses as a degradation of this operation.
    Invalid,
    /// Decline this action only. This cannot reject or terminate a stream.
    Denied,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceError {
    Invalid,
    Unavailable,
}

/// Operator grants for one installed local service. Each owner is named
/// once per service. A signed module uses the verified publisher identity.
/// Only the trusted distribution can install these grants.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceGrant {
    pub owner: String,
    pub operations: Vec<String>,
}

impl ServiceGrant {
    pub fn new(owner: impl Into<String>, operations: &[&str]) -> Self {
        Self {
            owner: owner.into(),
            operations: operations.iter().map(|op| (*op).to_owned()).collect(),
        }
    }
}

/// Constructed by the host at the service dispatch point after
/// checking pairing, route, scope, version, exact grant and device policy.
pub struct Invocation<'a> {
    pub caller: &'a str,
    pub operation: &'a str,
    pub body: &'a [u8],
    pub parameters: &'a Fields,
    pub fields: &'a Fields,
    pub device_handle: &'a str,
}

/// A trusted local adapter supplied by a distribution or embedder. It is
/// intentionally independent of the requesting protocol. No session or
/// network authority is supplied. Every result requires its own disposition.
pub trait Service: Send + Sync + 'static {
    fn descriptor(&self) -> Descriptor;
    fn available(&self, _operation: &str) -> bool {
        true
    }
    /// Override for binary resources such as cover art. Only a granted local
    /// resource can use the larger body limit. A worker cannot see these bytes.
    fn respond(
        &self,
        request: Invocation<'_>,
        logger: &Logger,
        decision: &mut Decision,
    ) -> Result<Response, ServiceError> {
        self.invoke(request, logger, decision).map(Response::text)
    }
    fn invoke(
        &self,
        request: Invocation<'_>,
        logger: &Logger,
        decision: &mut Decision,
    ) -> Result<String, ServiceError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdjustmentKind {
    Bitrate,
    Fec,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Adjustment {
    /// Conventional payload rate or the negotiated codec's wire budget.
    Bitrate(u64),
    /// Target parity percentage for standard video. Parity floors remain.
    Fec(u8),
}

impl Adjustment {
    pub fn kind(self) -> AdjustmentKind {
        match self {
            Self::Bitrate(_) => AdjustmentKind::Bitrate,
            Self::Fec(_) => AdjustmentKind::Fec,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeStatus {
    Idle,
    Pending,
    Applied,
    Unconfirmed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tuning {
    pub limit_bps: u64,
    /// The last confirmed bitrate change. None before an acknowledgement.
    pub applied_bps: Option<u64>,
    /// None for formats whose encoder owns its own parity policy.
    pub fec_percent: Option<u8>,
    pub last_change: ChangeStatus,
}

/// Public identity of a video picture whose packets were accepted by
/// the local socket. The frame index and RTP fields can wrap. This says
/// nothing about delivery or display time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrameSent {
    pub index: u32,
    pub rtp_timestamp: u32,
    pub first_sequence: u16,
    pub last_sequence: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveVideo {
    pub format: StreamFormat,
    /// HDR selected during media preparation, after any fallback. This
    /// cannot certify the physical display mode or the peer's presentation.
    pub hdr: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamFormat {
    pub mode: super::DisplayMode,
    pub encoding_millihz: u32,
    pub codec: crate::encoder::Codec,
    pub chroma: crate::encoder::Chroma,
    pub bit_depth: crate::encoder::BitDepth,
}
