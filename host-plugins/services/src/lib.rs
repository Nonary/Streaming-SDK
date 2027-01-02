//! Host-owned network decision core. Components receive only a
//! [`Reporter`] from the reporting crate.
//!
//! A transport adapter registers the rejection callback for a request, gives
//! components scoped reporters, and supplies verified evidence to the authority.
//!
//! ```
//! use std::num::NonZeroUsize;
//! use std::sync::{Arc, mpsc};
//!
//! use streaming_host_services::{
//!     Decision, HostEvidence, MemoryAuditRecorder, NetworkHost, Origin, StderrEmergencyLog,
//! };
//! use streaming_host_network_reporting::{Condition, ReasonCode};
//!
//! let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(16).unwrap()));
//! let host = NetworkHost::new(audit.clone(), Arc::new(StderrEmergencyLog));
//! let (action, observed) = mpsc::channel();
//! let mut request = host.manage_request(move |rejection| action.send(rejection).unwrap());
//!
//! request.reporter(Origin::component("display"))
//!     .report(Condition::new(ReasonCode::HdrUnavailable));
//! let receipt = request.assess(
//!     Origin::component("authentication"),
//!     Condition::new(ReasonCode::AuthInvalid),
//!     HostEvidence::VerifiedSecurityViolation,
//! );
//!
//! assert_eq!(receipt.decision, Decision::Reject);
//! let rejection = observed.try_recv().unwrap();
//! assert_eq!(rejection.target(), request.id());
//! assert_eq!(rejection.audit_id(), receipt.audit_id);
//! assert_eq!(audit.snapshot().unwrap().len(), 2);
//! ```
//!
//! The enforcement machinery is private even to consumers of this host crate.
//!
//! ```compile_fail,E0603
//! use streaming_host_services::network::executor::NetworkExecutor;
//! ```
//!
//! ```compile_fail,E0603
//! use streaming_host_services::network::authority::AuthorizedRejection;
//! ```
//!
//! ```compile_fail,E0603
//! use streaming_host_services::network::authority::AuthorizedTermination;
//! ```
//!
//! ```compile_fail,E0599
//! use streaming_host_services::ManagedTarget;
//! fn bypass(target: &mut ManagedTarget) {
//!     target.reject();
//! }
//! ```
//!
//! ```compile_fail,E0599
//! use streaming_host_network_reporting::Reporter;
//! fn bypass(reporter: &Reporter) {
//!     reporter.terminate();
//! }
//! ```

mod audit;
pub mod desktop_session;
pub mod drivers;
pub mod encoder;
mod network;
#[path = "../../../modules/host/layers/src/plugin_cleanup.rs"]
pub mod plugin_cleanup;
mod plugin_network;
mod policy;
pub mod retained_gamepad;
#[path = "../../../modules/host/layers/src/stream_layers/mod.rs"]
pub mod stream_layers;

use std::panic::Location;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub use audit::{
    AuditEvent, AuditRecorder, EmergencyLogger, MemoryAuditRecorder, RecordError,
    StderrEmergencyLog,
};
use network::{DecisionAuthority, Target};
pub use plugin_network::{
    GovernedRtspServer, PluginNetwork, PluginNetworkFinding, PluginNetworkGrants,
    PluginNetworkOperation, RtspExchangeCodec, RtspExchangeReply, RtspRefusal,
};
pub use policy::{
    Decision, Evidence, FallbackAssessment, FallbackCandidate, FallbackStatus, HostEvidence,
    POLICY_VERSION,
};
/// Reason codes, classifications and component reporting capabilities.
pub use streaming_host_network_reporting as reporting;
use streaming_host_network_reporting::{Condition, ReasonCode, Reporter};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetKind {
    Request,
    Session,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AuditId(u64);

impl AuditId {
    pub fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetId {
    serial: u64,
    kind: TargetKind,
}

impl TargetId {
    pub fn serial(self) -> u64 {
        self.serial
    }

    pub fn kind(self) -> TargetKind {
        self.kind
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    pub component: String,
    pub plugin: Option<String>,
}

impl Origin {
    pub fn component(name: impl Into<String>) -> Self {
        Self {
            component: name.into(),
            plugin: None,
        }
    }

    pub fn plugin(component: impl Into<String>, plugin: impl Into<String>) -> Self {
        Self {
            component: component.into(),
            plugin: Some(plugin.into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionReceipt {
    pub audit_id: AuditId,
    pub decision: Decision,
}

/// Details passed to the trusted adapter after the authority records its decision.
/// This receipt carries no execution capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Enforcement {
    target: TargetId,
    reason: ReasonCode,
    audit_id: AuditId,
}

impl Enforcement {
    pub fn target(self) -> TargetId {
        self.target
    }

    pub fn reason(self) -> ReasonCode {
        self.reason
    }

    pub fn audit_id(self) -> AuditId {
        self.audit_id
    }
}

/// Composition entry point for trusted service adapters. Give components a
/// reporter scoped to their work and keep the managed target with the adapter.
#[derive(Clone)]
pub struct NetworkHost {
    authority: Arc<DecisionAuthority>,
}

impl NetworkHost {
    pub fn new(recorder: Arc<dyn AuditRecorder>, emergency: Arc<dyn EmergencyLogger>) -> Self {
        Self {
            authority: Arc::new(DecisionAuthority::new(recorder, emergency)),
        }
    }

    pub fn manage_request(
        &self,
        reject: impl FnOnce(Enforcement) + Send + 'static,
    ) -> ManagedTarget {
        self.manage(TargetKind::Request, reject)
    }

    pub fn manage_session(
        &self,
        terminate: impl FnOnce(Enforcement) + Send + 'static,
    ) -> ManagedTarget {
        self.manage(TargetKind::Session, terminate)
    }

    fn manage(
        &self,
        kind: TargetKind,
        enforce: impl FnOnce(Enforcement) + Send + 'static,
    ) -> ManagedTarget {
        static NEXT_TARGET: AtomicU64 = AtomicU64::new(1);
        let id = TargetId {
            serial: next_serial(&NEXT_TARGET),
            kind,
        };
        ManagedTarget {
            authority: Arc::clone(&self.authority),
            target: Arc::new(std::sync::Mutex::new(Target::new(id, enforce))),
            settlement: Arc::new((
                std::sync::Mutex::new(Settlement::default()),
                std::sync::Condvar::new(),
            )),
            id,
            exchange: None,
            exchange_attempt: None,
        }
    }
}

/// Trusted ownership of one admission request or one active session.
/// Handles bound to the same target serialize the decisions that can enforce on it.
pub struct ManagedTarget {
    authority: Arc<DecisionAuthority>,
    target: Arc<std::sync::Mutex<Target>>,
    settlement: Arc<(std::sync::Mutex<Settlement>, std::sync::Condvar)>,
    id: TargetId,
    exchange: Option<Arc<std::sync::Mutex<ExchangeAdmission>>>,
    exchange_attempt: Option<u64>,
}

/// Scope for one preparation attempt on a governed RTSP request.
pub struct ExchangeAttempt(ManagedTarget);

impl ExchangeAttempt {
    pub fn target(&self) -> ManagedTarget {
        self.0.duplicate()
    }

    /// Retire assessment authority before waiting for provider cleanup.
    pub fn retire(&self) {
        let mut exchange = self
            .0
            .exchange
            .as_ref()
            .expect("exchange attempt")
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if exchange.active_attempt == self.0.exchange_attempt {
            exchange.active_attempt = None;
        }
    }
}

impl Drop for ExchangeAttempt {
    fn drop(&mut self) {
        self.retire();
    }
}

/// Shared trusted authority for one active session. It cannot represent an
/// admission request and carries no capability to enforce without assessment.
pub struct SharedSession(ManagedTarget);

impl SharedSession {
    /// The trusted pairing adapter verified that the operator withdrew
    /// permission for this connection. Use the same target, callback and
    /// settlement gate as media recovery, even if both race with shutdown.
    #[track_caller]
    pub fn assess_access_withdrawal(&self, origin: Origin) -> DecisionReceipt {
        self.0.duplicate().assess(
            origin,
            Condition::new(ReasonCode::AuthorizationDenied)
                .with_error("The operator withdrew access for this connection"),
            HostEvidence::VerifiedSecurityViolation,
        )
    }

    /// Close this session to new enforcement. Assessments that entered before
    /// closure can finish recording their decision. The transport receives the
    /// original enforcement even if its notification callback is still running.
    pub fn settle(&self) -> Option<Enforcement> {
        let (gate, changed) = &*self.0.settlement;
        let mut state = gate.lock().unwrap_or_else(|error| error.into_inner());
        state.closed = true;
        while state.active != 0 {
            state = changed
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
        state.enforcement
    }
}

#[derive(Default)]
struct Settlement {
    closed: bool,
    active: usize,
    enforcement: Option<Enforcement>,
}

struct AssessmentGuard<'a>(&'a (std::sync::Mutex<Settlement>, std::sync::Condvar));

impl Drop for AssessmentGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.0.0.lock().unwrap_or_else(|error| error.into_inner());
        state.active -= 1;
        self.0.1.notify_all();
    }
}

#[derive(Default)]
struct ExchangeAdmission {
    closed: bool,
    last_attempt: u64,
    active_attempt: Option<u64>,
    pending: PendingPreparation,
}

#[derive(Default)]
struct PendingPreparation {
    unresolved: Option<(ReasonCode, AuditId)>,
    cause: Option<&'static str>,
    single_use: bool,
}

impl ManagedTarget {
    pub fn id(&self) -> TargetId {
        self.id
    }

    fn open_exchange(&self) -> Option<std::sync::MutexGuard<'_, ExchangeAdmission>> {
        let exchange = self
            .exchange
            .as_ref()?
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let settlement = self
            .settlement
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        (exchange.accepts(self.exchange_attempt)
            && !settlement.closed
            && settlement.enforcement.is_none())
        .then_some(exchange)
    }

    /// Whether the original RTSP writer can still accept a prepared result.
    pub fn exchange_is_pending(&self) -> bool {
        self.open_exchange().is_some()
    }

    /// Start a new attempt without changing the original audit target.
    pub fn begin_exchange_attempt(&self, initial_cause: &'static str) -> Option<ExchangeAttempt> {
        if self.exchange_attempt.is_some() {
            return None;
        }
        let mut exchange = self.open_exchange()?;
        if exchange.pending.single_use {
            return None;
        }
        exchange.last_attempt = exchange
            .last_attempt
            .checked_add(1)
            .expect("RTSP attempt overflow");
        exchange.active_attempt = Some(exchange.last_attempt);
        if exchange.pending.cause != Some(initial_cause) {
            // A retry at the same operation can still use its last concrete
            // assessment. An earlier stage must not inherit a later failure.
            exchange.pending.unresolved = None;
            exchange.pending.cause = Some(initial_cause);
        }
        let mut target = self.duplicate();
        target.exchange_attempt = exchange.active_attempt;
        Some(ExchangeAttempt(target))
    }

    /// Move to another preparation operation on the same RTSP request.
    /// Earlier advisory evidence remains in the audit. Only the pending
    /// response changes, and an authorized refusal still takes precedence.
    pub fn advance_exchange_preparation(&self, cause: &'static str) {
        self.update_exchange_preparation(cause, false);
    }

    /// Mark the exchange before starting commands whose effects cannot be
    /// repeated safely. Later stages cannot restore automatic retry advice.
    pub fn begin_single_use_preparation(&self, cause: &'static str) {
        self.update_exchange_preparation(cause, true);
    }

    fn update_exchange_preparation(&self, cause: &'static str, single_use: bool) {
        if let Some(exchange) = &self.exchange {
            let mut exchange = exchange.lock().unwrap_or_else(|error| error.into_inner());
            if exchange.accepts(self.exchange_attempt) {
                exchange.pending.unresolved = None;
                exchange.pending.cause = Some(cause);
                exchange.pending.single_use |= single_use;
            }
        }
    }

    fn duplicate(&self) -> Self {
        Self {
            authority: self.authority.clone(),
            target: self.target.clone(),
            settlement: self.settlement.clone(),
            id: self.id,
            exchange: self.exchange.clone(),
            exchange_attempt: self.exchange_attempt,
        }
    }

    /// Obtain the settlement capability only for an active session.
    pub fn shared_session(&self) -> Option<SharedSession> {
        (self.id.kind == TargetKind::Session).then(|| SharedSession(self.duplicate()))
    }

    pub fn reporter(&self, origin: Origin) -> Reporter {
        let authority = Arc::clone(&self.authority);
        let target = self.id();
        Reporter::new(move |condition, location| {
            authority.report(target, origin.clone(), condition, location);
        })
    }

    /// Evaluates evidence verified by the trusted host adapter. A blocking
    /// decision calls this target's adapter at most once.
    #[track_caller]
    pub fn assess(
        &mut self,
        origin: Origin,
        condition: Condition,
        evidence: HostEvidence,
    ) -> DecisionReceipt {
        let mut exchange = self
            .exchange
            .as_ref()
            .map(|exchange| exchange.lock().unwrap_or_else(|error| error.into_inner()));
        if exchange
            .as_ref()
            .is_some_and(|exchange| !exchange.accepts(self.exchange_attempt))
        {
            // Late results stay observational after an attempt or exchange retires.
            drop(exchange);
            return self
                .authority
                .report(self.id(), origin, condition, Location::caller());
        }
        let mut gate = self
            .settlement
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if gate.closed {
            drop(gate);
            return self
                .authority
                .report(self.id(), origin, condition, Location::caller());
        }
        gate.active += 1;
        drop(gate);
        let guard = AssessmentGuard(&self.settlement);
        let mut state = self
            .target
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let reason = condition.reason;
        let (receipt, dispatch) =
            self.authority
                .assess(&mut state, origin, condition, evidence, Location::caller());
        if let Some(exchange) = &mut exchange {
            let pending = &mut exchange.pending.unresolved;
            match receipt.decision {
                Decision::NeedsEvidence => *pending = Some((reason, receipt.audit_id)),
                Decision::UseFallback { .. } if pending.is_some_and(|(old, _)| old == reason) => {
                    *pending = None;
                }
                _ => {}
            }
        }
        if let Some((_, enforcement)) = &dispatch {
            self.settlement
                .0
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .enforcement = Some(*enforcement);
        }
        drop(state);
        drop(guard);
        if let Some((apply, enforcement)) = dispatch {
            apply(enforcement);
        }
        // A governed RTSP request publishes its refusal through a private
        // channel. Its writer checks that channel as soon as it closes this
        // exchange. Keep both operations ordered. Session callbacks have no
        // exchange guard and remain free to reenter settlement.
        drop(exchange);
        receipt
    }
}

impl ExchangeAdmission {
    fn accepts(&self, attempt: Option<u64>) -> bool {
        !self.closed && (attempt.is_none() || attempt == self.active_attempt)
    }
}

fn next_serial(counter: &AtomicU64) -> u64 {
    let mut serial = counter.load(Ordering::Relaxed);
    loop {
        let next = serial
            .checked_add(1)
            .expect("network decision identifier space exhausted");
        match counter.compare_exchange_weak(serial, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return serial,
            Err(current) => serial = current,
        }
    }
}
