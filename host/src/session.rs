//! Moonlight stream extension points. Factories for trusted in-process
//! providers run on the provider's owner thread. Isolated workers can
//! subscribe to session events and contribute preferences before PLAY.
//! Neither interface grants authority to refuse or terminate a stream.

mod color;
pub use color::ColorMatrix;
/// An explicitly authorized cosmetic plan, separate from v1 preferences.
/// A host requests it once per PLAY. No pixels cross this channel.
#[cfg(feature = "interfaces")]
pub const FRAME_PLAN: crate::interfaces::extensions::Hook<StreamInfo, ColorMatrix> =
    crate::interfaces::extensions::Hook::new("session.frame_plan.v1");

pub mod desktop;

/// A desktop provider's optional console launcher. The broker supplies the
/// bound port, encoded host identity and application ID after the switch.
#[derive(Clone)]
pub struct LocalViewer {
    pub uuid: &'static str,
    pub name: &'static str,
    pub switch: &'static str,
    pub executable: std::sync::Arc<dyn Fn() -> Option<String> + Send + Sync>,
}

/// Bounded media copies for an independently authorized observer process.
#[cfg(feature = "worker")]
pub mod media_copy;

/// Exchange one opaque request with a verified session worker before the
/// supplied timeout. Fill the empty reply buffer. The host owns decoding
/// and erasure. Never log payloads or share the channel between instances.
/// For a host worker pipe, frame each payload with a little-endian u32
/// byte count (1..=1 MiB). The callback sees unframed messages.
pub type WorkerChannel =
    Box<dyn FnMut(&[u8], std::time::Duration, &mut Vec<u8>) -> std::io::Result<()> + Send>;

/// A trusted worker provider may attach a client-safe explanation to its
/// I/O error. Only fixed messages and diagnostic codes belong here, never
/// account names, request fields, pipe contents or arbitrary error text.
#[derive(Debug)]
pub struct WorkerDiagnostic(pub &'static str, pub Option<i32>);

impl std::fmt::Display for WorkerDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)?;
        if let Some(code) = self.1 {
            write!(f, " (code {code})")?;
        }
        Ok(())
    }
}
impl std::error::Error for WorkerDiagnostic {}

/// Invoked only for an authorized launch. The host supplies an opaque
/// device ID, negotiated dimensions and this provider's device settings.
/// Dropping the channel releases that instance's transport.
#[cfg(feature = "json")]
pub type WorkerFactory = Box<
    dyn Fn(&str, u32, u32, &crate::settings::Values) -> std::io::Result<WorkerChannel>
        + Send
        + Sync,
>;

/// Negotiated facts for a new private desktop. Kept separate from operator
/// settings so reconnects never change the device preference comparison.
#[derive(Clone, Copy, Debug)]
pub struct DesktopMode {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub hdr: bool,
    pub playstation_mask: u16,
}

/// Like WorkerFactory, with the mode needed to create a private compositor.
#[cfg(feature = "json")]
pub type DesktopWorkerFactory = Box<
    dyn Fn(&str, DesktopMode, &crate::settings::Values) -> std::io::Result<WorkerChannel>
        + Send
        + Sync,
>;
pub mod processing;
pub mod screens;
#[cfg(feature = "worker")]
pub mod worker;

use crate::audio::AudioHooks;
use crate::encoder::{BitDepth, Chroma, Codec, EncoderHooks};
use crate::lifecycle::ProviderContext;
use crate::stream::{FeedbackHooks, InputHooks};

/// Negotiated request, before host fallback. No peer identity, input data,
/// network address, token or session key is included. IDs are process-local.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub struct StreamInfo {
    /// A resume retains the same session ID.
    pub session_id: u64,
    /// Unique for each PLAY attempt, including failed attempts and resumes.
    pub generation: u64,
    pub resuming: bool,
    pub app_id: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u64,
    pub codec: Codec,
    pub bit_depth: BitDepth,
    pub chroma: Chroma,
    pub hdr_requested: bool,
    pub audio: bool,
    pub audio_duration_ms: u32,
    pub controller: bool,
    pub haptics_pcm: bool,
}

/// Linux dispatches leased DMA-BUF frames directly to capture hooks.
#[cfg(target_os = "linux")]
pub type CaptureFrame = crate::stream::dmabuf::DmaBufFrame;
/// Windows, macOS and Android dispatch encoder input frames. Native leases
/// are available for D3D11 on Windows and Core Video on macOS.
#[cfg(any(windows, target_os = "macos", target_os = "android"))]
pub type CaptureFrame = crate::encoder::EncoderFrame;

/// Install synchronous hooks on each new provider, including reopens.
/// Register cleanup with the supplied context. Keep callbacks bounded,
/// report degraded outcomes through its logger and never retain a frame
/// beyond its lease. The first registered group wraps later groups.
pub trait StreamHooks: Send + Sync + 'static {
    /// Attach application-scoped resources after the host reserves the
    /// authorized target and before launching its provider. Use deferred
    /// cleanup for rollback and final release. A resume retains this scope.
    fn application(&self, _stream: &StreamInfo, _context: &ProviderContext) {}

    #[cfg(any(
        target_os = "linux",
        windows,
        target_os = "macos",
        target_os = "android"
    ))]
    fn capture(
        &self,
        _stream: &StreamInfo,
        _context: &ProviderContext,
        _hooks: &mut crate::stream::CaptureHooks<CaptureFrame>,
    ) {
    }

    fn encoder(&self, _stream: &StreamInfo, _context: &ProviderContext, _hooks: &mut EncoderHooks) {
    }

    fn input(
        &self,
        _stream: &StreamInfo,
        _context: &ProviderContext,
        _input: &mut InputHooks,
        _feedback: &mut FeedbackHooks,
    ) {
    }

    fn audio(&self, _stream: &StreamInfo, _context: &ProviderContext, _hooks: &mut AudioHooks) {}
}

/// Notifications are best effort. A failed resume aborts only its generation.
/// An unresumed paused session ends with the paused generation's ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "json",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[non_exhaustive]
pub enum Phase {
    /// PLAY has claimed a stream and is about to prepare its providers.
    Preparing,
    /// The authorized application provider changed state. These callbacks
    /// keep the generation of the original launch even across a resume.
    Application(ApplicationPhase),
    /// The PLAY success response has been written.
    Activated,
    /// The media transport and authenticated control peer are ready.
    Connected,
    /// The host retained the application or desktop for a future resume.
    Paused,
    /// The attempt ended before activation or could not reattach on resume.
    Aborted,
    /// This session was released without retaining it for another resume.
    Ended,
}

/// Reports the provider acknowledgement after host validation. A status
/// query failure is distinct from an observed application exit. Retiring
/// signals the start of cleanup and never asserts successful resource release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "json",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[non_exhaustive]
pub enum ApplicationPhase {
    Starting,
    Running,
    LaunchFailed,
    StatusUnavailable,
    Exited,
    UnsuccessfulExit,
    Retiring,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub struct SessionEvent {
    pub stream: StreamInfo,
    pub phase: Phase,
}

/// Optional contributions applied by the host at PLAY. Every field defaults
/// to preserving host behavior. The first valid contribution per field wins.
/// A preference can never enable a disabled device or require a backend.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "json",
    derive(serde::Serialize, serde::Deserialize),
    serde(default, deny_unknown_fields)
)]
pub struct StreamPlan {
    /// Registered backend or provider/backend ID. Only considered
    /// for automatic selection of a standard codec.
    pub prefer_encoder: Option<String>,
    /// Independent amplitude limits from 0 to 100 percent.
    pub rumble_percent: Option<u8>,
    pub haptics_percent: Option<u8>,
    /// Suppress controller stick axes of this magnitude or less (0..=32767).
    pub stick_deadzone: Option<u16>,
    pub invert_left_y: Option<bool>,
    pub invert_right_y: Option<bool>,
}

impl StreamPlan {
    /// Merge contributions in priority order. Only a valid field reserves
    /// its place. Each rejected field is reported with a log-safe cause.
    /// The host still owns device eligibility, fallback and enforcement.
    pub fn merge(&mut self, mut next: Self, mut invalid: impl FnMut(&'static str)) {
        if next
            .prefer_encoder
            .as_deref()
            .is_some_and(|id| !crate::encoder::valid_preference(id))
        {
            invalid("The session plan supplied an invalid encoder identifier");
            next.prefer_encoder = None;
        }
        if next.rumble_percent.is_some_and(|percent| percent > 100) {
            invalid("The rumble amplitude exceeds 100 percent");
            next.rumble_percent = None;
        }
        if next.haptics_percent.is_some_and(|percent| percent > 100) {
            invalid("The PCM amplitude exceeds 100 percent");
            next.haptics_percent = None;
        }
        if next
            .stick_deadzone
            .is_some_and(|limit| limit > i16::MAX as u16)
        {
            invalid("The controller deadzone exceeds the stick range");
            next.stick_deadzone = None;
        }
        self.prefer_encoder = self.prefer_encoder.take().or(next.prefer_encoder);
        self.rumble_percent = self.rumble_percent.or(next.rumble_percent);
        self.haptics_percent = self.haptics_percent.or(next.haptics_percent);
        self.stick_deadzone = self.stick_deadzone.or(next.stick_deadzone);
        self.invert_left_y = self.invert_left_y.or(next.invert_left_y);
        self.invert_right_y = self.invert_right_y.or(next.invert_right_y);
    }
}

/// Shared broker hook names for the version-one stream protocol.
#[cfg(feature = "interfaces")]
pub const PREPARE: crate::interfaces::extensions::Hook<StreamInfo, StreamPlan> =
    crate::interfaces::extensions::Hook::new("session.prepare.v1");
#[cfg(feature = "interfaces")]
pub const EVENT: crate::interfaces::extensions::Hook<SessionEvent, ()> =
    crate::interfaces::extensions::Hook::new("session.event.v1");

/// A host-selected listener for low-frequency stream changes. Each listener
/// runs on its own thread. Preparation has a short, shared deadline. Event
/// delivery is best effort, so keep persistent work idempotent by generation.
/// The context owns helper cancellation and cleanup for the listener's life.
pub trait SessionHooks: Send + 'static {
    fn prepare(
        &mut self,
        _stream: &StreamInfo,
        _context: &ProviderContext,
        decision: &mut crate::outcome::Decision,
    ) -> crate::stream::ProviderResult<StreamPlan> {
        decision.fulfill(Ok(StreamPlan::default()))
    }

    fn event(
        &mut self,
        _event: &SessionEvent,
        _context: &ProviderContext,
        decision: &mut crate::outcome::Decision,
    ) -> crate::stream::ProviderResult<()> {
        decision.fulfill(Ok(()))
    }

    fn cleanup(&mut self) -> crate::lifecycle::CleanupResult {
        Ok(())
    }
}

/// The primary session. A concurrent viewer or separate monitor does not
/// replace it. During a resume the retained game stays visible until the
/// new transport actually connects.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub struct SessionSnapshot {
    /// Changes monotonically for this host instance. Notifications can be
    /// missed, so re-read the snapshot when reconciling persistent effects.
    pub revision: u64,
    pub active: Option<SessionEvent>,
    pub paused: Option<StreamInfo>,
    /// Latest application observation for the active or retained session.
    pub application: Option<ApplicationPhase>,
}

/// Read-only session state. The broker requires the exact operation grant.
/// Available only when the host has installed a monitor for this graph.
#[cfg(feature = "interfaces")]
pub const CURRENT: crate::interfaces::Method<(), SessionSnapshot> =
    crate::interfaces::Method::new("streaming.session", 1, 0, "current");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_merge_rejects_invalid_fields_and_preserves_the_first_valid_value() {
        let long = "x".repeat(129);
        for name in ["", "/", "a/", "/b", "a//b", &long, "a/b/c", "a\nb", "a b"] {
            assert!(!crate::encoder::valid_preference(name), "{name:?}");
        }
        let qualified = format!("{}/{}", "a".repeat(128), "b".repeat(128));
        assert!(crate::encoder::valid_preference(&qualified));
        let mut plan = StreamPlan::default();
        let mut errors = Vec::new();
        plan.merge(
            StreamPlan {
                prefer_encoder: Some("a//b".into()),
                rumble_percent: Some(101),
                haptics_percent: Some(250),
                stick_deadzone: Some(32768),
                invert_right_y: Some(false),
                ..Default::default()
            },
            |reason| errors.push(reason),
        );
        assert_eq!(errors.len(), 4);
        let healthy = StreamPlan {
            prefer_encoder: Some(qualified),
            rumble_percent: Some(0),
            haptics_percent: Some(100),
            stick_deadzone: Some(32767),
            invert_left_y: Some(true),
            invert_right_y: Some(true),
        };
        plan.merge(healthy.clone(), |_| panic!("valid profile"));
        assert_eq!(
            plan,
            StreamPlan {
                invert_right_y: Some(false),
                ..healthy
            }
        );
    }
}

/// A linked provider's paired discovery suggestion. The probe only reads
/// local state. It is rechecked before an exclusive reservation commits.
#[derive(Clone, Copy)]
pub struct ClientFeature {
    pub provider: &'static str,
    pub feature: &'static str,
    pub client: &'static str,
    pub version: u16,
    pub capability: fn() -> Option<&'static str>,
    /// Optional versioned launch family. The host owns authorization,
    /// exclusive application reservation and same-owner resume.
    pub exclusive: Option<ExclusiveLaunch>,
}

/// Bind /{namespace}/{capability}/launch and /resume to the ordinary
/// authenticated operations. The namespace ends in `-vN` and the reserved
/// compatibility field is `pairedNameVN` with the same contract version N.
/// The selector denotes a capability, never a permission or an identity.
#[derive(Clone, Copy)]
pub struct ExclusiveLaunch {
    pub namespace: &'static str,
    pub selector: &'static str,
}

/// A read-only local probe. Return the currently available opaque key, or
/// None to withdraw it. Called outside locks on discovery and before admission
/// and commit. Do not allocate a device or contact a peer in this callback.
#[derive(Clone, Copy)]
pub struct LaunchTarget {
    pub contract: crate::launch::Contract,
    pub resolve: fn() -> Option<&'static str>,
}

impl LaunchTarget {
    pub fn current(self) -> Option<&'static str> {
        Self::resolve_key(self.resolve)
    }

    /// Run the same local probe with a call-scoped or owned identifier.
    pub fn resolve_key<T: AsRef<str>>(
        resolve: impl FnOnce() -> Option<T> + std::panic::UnwindSafe,
    ) -> Option<T> {
        std::panic::catch_unwind(resolve)
            .ok()
            .flatten()
            .filter(|key| crate::launch::identifier(key.as_ref()))
    }
}

/// Explicit requests from a linked provider. The host must grant them before
/// any device is opened. Ordinary StreamHooks are filters and claim nothing.
/// Verified capture says nothing about muting or isolating host playback.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Resources {
    pub exclusive_controller: bool,
    pub verified_audio_capture: bool,
}

/// Read-only observation for a managed application. The host keeps the job
/// and launch worker private. External handoffs have no owned workload.
/// A generation is valid only while connected. Compare again before publishing.
#[derive(Clone)]
pub struct Workload {
    active: std::sync::Arc<dyn Fn() -> Option<u64> + Send + Sync>,
    member: std::sync::Arc<dyn Fn(u32, u64) -> bool + Send + Sync>,
}

impl Workload {
    /// For trusted adapters. Bind both queries to this application's lifetime.
    pub fn new(
        active: impl Fn() -> Option<u64> + Send + Sync + 'static,
        member: impl Fn(u32, u64) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            active: std::sync::Arc::new(active),
            member: std::sync::Arc::new(member),
        }
    }
    pub fn generation(&self) -> Option<u64> {
        (self.active)()
    }
    /// Check a candidate by process ID and platform creation stamp. Reject
    /// recycled IDs, pauses and generation changes during inspection.
    pub fn owns(&self, generation: u64, pid: u32, created: u64) -> bool {
        self.generation() == Some(generation)
            && (self.member)(pid, created)
            && self.generation() == Some(generation)
    }
}
