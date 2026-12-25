//! Trusted encoder selection and recovery on the video layer. Only this
//! adapter receives managed targets and submits fallback evidence.
use crate::stream_layers::{LayerError, Pending, VideoLayer, Worker};
use crate::{
    Decision, DecisionReceipt, FallbackAssessment, FallbackCandidate, FallbackStatus, HostEvidence,
    ManagedTarget, Origin, TargetKind,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::num::NonZeroU64;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use vibeshine_network_reporting::{Condition, ReasonCode};
use vibeshine_sdk::encoder::{
    AccessUnit, Codec, ColorRange, ColorSpace, ControlResult, DrainResult, EncoderCandidate,
    EncoderConfig, EncoderControl, EncoderError, EncoderErrorKind, EncoderFrame, EncoderHooks,
    EncoderProvider, EncoderResult, EncoderSession, FrameKind, OutputReadiness, SubmitResult,
    check_control_reply, valid_backend_id,
};
use vibeshine_sdk::lifecycle::{CleanupResult, ProviderContext, RecoveryResult, RecoveryRoute};
use vibeshine_sdk::logging::{FailureAction, Logger, Warning};
use vibeshine_sdk::outcome::{
    Completion, Decision as OperationDecision, Disposition, report_violation,
};
use vibeshine_sdk::stream::{ProviderError, ProviderResult, VideoProvider};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const OPERATION_TIMEOUT: Duration = Duration::from_secs(2);
const FRAME_WAIT: Duration = Duration::from_millis(50);
const OUTPUT_PROGRESS_TIMEOUT: Duration = OPERATION_TIMEOUT;
const MAX_OUTPUTS_PER_TICK: usize = 64;
const MAX_IN_FLIGHT_FRAMES: usize = 256;
// In-process calls cannot be forcefully cancelled. Reserve independent capacity
// for host-registered builtins, and allow one replacement of a stalled ID.
const MAX_PENDING_REGULAR_CATALOGS: usize = 24;
const MAX_PENDING_BUILTIN_CATALOGS: usize = 8;
const MAX_CATALOGS_PER_ID: usize = 2;
static CATALOG_BUDGET: OnceLock<(Mutex<CatalogBudget>, Condvar)> = OnceLock::new();
type DiscoveryResult = EncoderResult<Vec<EncoderCandidate>>;
type DiscoverySlot = Arc<Mutex<Option<Arc<DiscoveryJob>>>>;

struct DiscoveryJob {
    result: Mutex<Option<DiscoveryResult>>,
    ready: Condvar,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum CatalogKey {
    Instance(usize),
    Configured(String),
    Builtin(String),
}

#[derive(Default)]
struct CatalogBudget {
    regular: usize,
    builtin: usize,
    ids: BTreeMap<CatalogKey, usize>,
}

struct CatalogPermit {
    builtin: bool,
    key: CatalogKey,
}

impl CatalogBudget {
    fn reserve(&mut self, builtin: bool, key: &CatalogKey) -> EncoderResult<()> {
        let count = if builtin { self.builtin } else { self.regular };
        let limit = if builtin {
            MAX_PENDING_BUILTIN_CATALOGS
        } else {
            MAX_PENDING_REGULAR_CATALOGS
        };
        if self.ids.get(key).copied().unwrap_or(0) >= MAX_CATALOGS_PER_ID {
            return Err(EncoderError::new(
                EncoderErrorKind::Interrupted,
                "Encoder discovery for this provider has reached its in-flight limit",
            ));
        }
        if count >= limit {
            return Err(EncoderError::new(
                EncoderErrorKind::Interrupted,
                "The host has reached its encoder discovery limit",
            ));
        }
        if builtin {
            self.builtin += 1
        } else {
            self.regular += 1
        };
        *self.ids.entry(key.clone()).or_default() += 1;
        Ok(())
    }
}

impl CatalogPermit {
    fn acquire(builtin: bool, key: &CatalogKey, deadline: Instant) -> EncoderResult<Self> {
        let (mutex, changed) =
            CATALOG_BUDGET.get_or_init(|| (Mutex::new(CatalogBudget::default()), Condvar::new()));
        let mut budget = mutex.lock().unwrap_or_else(|error| error.into_inner());
        loop {
            if Instant::now() >= deadline {
                return Err(EncoderError::new(
                    EncoderErrorKind::Interrupted,
                    "Encoder discovery did not obtain capacity before its deadline",
                ));
            }
            match budget.reserve(builtin, key) {
                Ok(()) => {
                    return Ok(Self {
                        builtin,
                        key: key.clone(),
                    });
                }
                Err(error) => {
                    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                        return Err(error);
                    };
                    if remaining.is_zero() {
                        return Err(error);
                    }
                    let (next, _) = changed
                        .wait_timeout(budget, remaining)
                        .unwrap_or_else(|error| error.into_inner());
                    budget = next;
                }
            }
        }
    }
}

impl Drop for CatalogPermit {
    fn drop(&mut self) {
        let (mutex, changed) = CATALOG_BUDGET.get().expect("catalog budget initialized");
        let mut budget = mutex.lock().unwrap_or_else(|error| error.into_inner());
        if self.builtin {
            budget.builtin -= 1
        } else {
            budget.regular -= 1
        };
        if let Some(count) = budget.ids.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                budget.ids.remove(&self.key);
            }
        }
        drop(budget);
        changed.notify_all();
    }
}

#[derive(Clone)]
struct Provider {
    id: String,
    encoder: Arc<dyn EncoderProvider>,
    logger: Logger,
    builtin: bool,
    catalog_key: CatalogKey,
    discovery: DiscoverySlot,
}

/// A preference applies only to backends compatible with the negotiated
/// configuration. Names can be backend IDs or qualified provider/backend IDs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum EncoderSelection {
    #[default]
    Auto,
    Prefer(String),
    Require(String),
    /// Prefer a backend while honoring the operator's exclusions. Exclusions
    /// are qualified provider/backend names so they cannot shadow plugins.
    PreferExcluding {
        preferred: String,
        excluded: Vec<String>,
    },
    /// An explicit adapter preference could not be resolved. CPU-to-CPU
    /// encoding can still be assessed under the original backend selection.
    WithoutVerifiedAdapter {
        selection: Box<Self>,
        reason: &'static str,
        inventory_incomplete: bool,
    },
}

impl EncoderSelection {
    fn preferred(&self) -> Option<&str> {
        match self {
            Self::Prefer(id) | Self::PreferExcluding { preferred: id, .. } => Some(id),
            Self::WithoutVerifiedAdapter { selection, .. } => selection.preferred(),
            _ => None,
        }
    }

    fn incompatible(&self, qualified: &str, id: &str) -> Option<&'static str> {
        match self {
            Self::Require(required) if required != qualified && required != id => {
                Some("The operator requires a different backend")
            }
            Self::PreferExcluding { excluded, .. }
                if excluded.iter().any(|name| name == qualified) =>
            {
                Some("This backend is excluded by the operator's encoder selection")
            }
            Self::WithoutVerifiedAdapter { selection, .. } => selection.incompatible(qualified, id),
            _ => None,
        }
    }

    fn adapter_failure(&self) -> Option<(&'static str, bool)> {
        match self {
            Self::WithoutVerifiedAdapter {
                reason,
                inventory_incomplete,
                ..
            } => Some((reason, *inventory_incomplete)),
            _ => None,
        }
    }
}

#[derive(Clone, Default)]
pub struct EncoderRegistry {
    providers: Vec<Provider>,
    backend_order: Vec<String>,
    bitrate_ceiling: Option<BitrateCeiling>,
    pending_input_alternative: bool,
}

#[derive(Clone, Copy)]
struct BitrateCeiling {
    bps: NonZeroU64,
    startup_provider: &'static str,
}

impl EncoderRegistry {
    pub fn add(
        &mut self,
        id: impl Into<String>,
        encoder: Arc<dyn EncoderProvider>,
        logger: Logger,
    ) {
        let key = CatalogKey::Instance(Arc::as_ptr(&encoder) as *const () as usize);
        self.add_provider(id, encoder, logger, false, key);
    }

    /// Register an approved configured package under its stable identity.
    /// Fresh worker instances share its bounded in-flight discovery budget.
    pub fn add_configured(
        &mut self,
        id: impl Into<String>,
        encoder: Arc<dyn EncoderProvider>,
        logger: Logger,
    ) {
        let id = id.into();
        let key = CatalogKey::Configured(id.clone());
        self.add_provider(id, encoder, logger, false, key);
    }

    /// Register a trusted host builtin with reserved discovery capacity.
    /// Untrusted packages must use `add`, never this host-owned entry point.
    pub fn add_builtin(
        &mut self,
        id: impl Into<String>,
        encoder: Arc<dyn EncoderProvider>,
        logger: Logger,
    ) {
        let id = id.into();
        let key = CatalogKey::Builtin(id.clone());
        self.add_provider(id, encoder, logger, true, key);
    }

    fn add_provider(
        &mut self,
        id: impl Into<String>,
        encoder: Arc<dyn EncoderProvider>,
        logger: Logger,
        builtin: bool,
        catalog_key: CatalogKey,
    ) {
        self.providers.push(Provider {
            id: id.into(),
            encoder,
            logger,
            builtin,
            catalog_key,
            discovery: Arc::new(Mutex::new(None)),
        });
    }

    /// Order qualified provider/backend names across provider boundaries.
    /// Unlisted backends retain registration order ahead of this list.
    pub fn set_backend_order(&mut self, order: &[&str]) {
        self.backend_order = order.iter().map(ToString::to_string).collect();
    }

    /// Keep admission evidence incomplete while the caller is assessing a
    /// different capture representation for the same requested stream.
    pub fn with_pending_input_alternative(&self) -> Self {
        Self {
            pending_input_alternative: true,
            ..self.clone()
        }
    }

    /// Apply a trusted ceiling to live bitrate controls and to the named
    /// provider's startup configuration. Other providers start at the rate
    /// already negotiated by the caller.
    pub fn with_bitrate_ceiling(&self, bps: NonZeroU64, startup_provider: &'static str) -> Self {
        let mut registry = self.clone();
        registry.bitrate_ceiling = Some(BitrateCeiling {
            bps,
            startup_provider,
        });
        registry
    }

    fn startup_config<'a>(
        &self,
        route: &Route,
        config: &'a EncoderConfig,
    ) -> Cow<'a, EncoderConfig> {
        if let Some(ceiling) = self.bitrate_ceiling
            && route.provider.id == ceiling.startup_provider
            && config.codec != Codec::PyroWave
            && config.bitrate_bps > ceiling.bps.get()
        {
            let mut limited = config.clone();
            limited.bitrate_bps = ceiling.bps.get();
            return Cow::Owned(limited);
        }
        Cow::Borrowed(config)
    }

    pub fn start(
        &self,
        config: EncoderConfig,
        target: ManagedTarget,
    ) -> Result<EncoderVideo, LayerError> {
        self.start_with_selection(config, target, EncoderSelection::Auto)
    }

    pub fn start_with_selection(
        &self,
        config: EncoderConfig,
        target: ManagedTarget,
        selection: EncoderSelection,
    ) -> Result<EncoderVideo, LayerError> {
        self.start_with_hooks(config, target, selection, |_| EncoderHooks::default())
    }

    pub fn start_with_hooks(
        &self,
        config: EncoderConfig,
        target: ManagedTarget,
        selection: EncoderSelection,
        hooks: impl FnOnce(&ProviderContext) -> EncoderHooks + Send + 'static,
    ) -> Result<EncoderVideo, LayerError> {
        self.start_with_logger_and_hooks(
            config,
            target,
            selection,
            Logger::stderr("encoder"),
            hooks,
        )
    }

    pub fn start_with_logger_and_hooks(
        &self,
        config: EncoderConfig,
        mut target: ManagedTarget,
        selection: EncoderSelection,
        logger: Logger,
        hooks: impl FnOnce(&ProviderContext) -> EncoderHooks + Send + 'static,
    ) -> Result<EncoderVideo, LayerError> {
        self.start_for_request(config, &mut target, selection, logger, hooks)
    }

    /// Retain the admission target so the trusted caller can reassess an
    /// unresolved attempt on the same request.
    pub fn start_for_request(
        &self,
        config: EncoderConfig,
        target: &mut ManagedTarget,
        selection: EncoderSelection,
        logger: Logger,
        hooks: impl FnOnce(&ProviderContext) -> EncoderHooks + Send + 'static,
    ) -> Result<EncoderVideo, LayerError> {
        self.try_start_for_request(config, target, selection, logger, move |context| {
            Ok(hooks(context))
        })
    }

    /// Allow a wrapper to fail partial initialization with its own error.
    pub fn try_start_for_request(
        &self,
        config: EncoderConfig,
        target: &mut ManagedTarget,
        selection: EncoderSelection,
        logger: Logger,
        hooks: impl FnOnce(&ProviderContext) -> ProviderResult<EncoderHooks> + Send + 'static,
    ) -> Result<EncoderVideo, LayerError> {
        let startup_error = |error: EncoderError| {
            warn(
                &logger,
                "encoder.start",
                &error,
                "The encoder configuration could not be opened.",
            );
            LayerError::Provider("encoder", error.into())
        };
        config.validate().map_err(startup_error)?;
        if target.id().kind() != TargetKind::Request {
            return Err(startup_error(EncoderError::new(
                EncoderErrorKind::InvalidInput,
                "Encoder admission requires an admission target",
            )));
        }
        let admission = target.id();
        let active = self
            .select(&config, &selection, target, &logger, None)
            .map_err(|error| LayerError::Provider("encoder", error.into()))?;
        let registry = self.clone();
        let video = VideoLayer::start_with_context(logger, move |context| {
            let logger = context.logger().clone();
            Ok(Runtime {
                hooks: hooks(&context).inspect_err(|_| {
                    let _ = logger.log_warning("Could not initialize the encoder wrapper",
                        "The configured hook factory failed during setup",
                        "This video layer releases its encoder and the caller receives the setup failure.");
                })?,
                state: SessionState {
                    registry,
                    config,
                    selection,
                    active: Some(active),
                    admission,
                    target: None,
                    logger,
                    recovery: None,
                    input_layout: None,
                    terminal: None,
                    draining: false,
                    backpressure: None,
                },
            })
        })?;
        Ok(EncoderVideo(video, Arc::new(Mutex::new(None))))
    }

    /// Qualify output for a host capability offer without acquiring stream
    /// enforcement authority. PLAY still verifies frames from its real source.
    pub fn qualifies_offer(
        &self,
        config: &EncoderConfig,
        selection: &EncoderSelection,
        logger: &Logger,
    ) -> bool {
        if let Err(error) = config.validate() {
            warn(
                logger,
                "encoder.offer",
                &error,
                "The host leaves this invalid profile out of discovery.",
            );
            return false;
        }
        self.discover(config, selection).routes.iter().any(|route| {
            route.status == FallbackStatus::Untested
                && Backend::probe(route, &self.startup_config(route, config))
                    .inspect_err(|error| warn(
                        &route.provider.logger, "encoder.offer", error,
                        "This route cannot qualify the offer. The host checks other compatible encoders.",
                    ))
                    .is_ok()
        })
    }

    fn discover(&self, config: &EncoderConfig, selection: &EncoderSelection) -> Inventory {
        let adapter_failure = selection.adapter_failure();
        let mut inventory = Inventory {
            complete: !adapter_failure.is_some_and(|(_, incomplete)| incomplete),
            routes: Vec::new(),
        };
        let mut provider_ids = BTreeSet::new();
        for provider in &self.providers {
            if !valid_backend_id(&provider.id) || !provider_ids.insert(provider.id.as_str()) {
                inventory.complete = false;
                warn(
                    &provider.logger,
                    "encoder.enumerate",
                    &EncoderError::new(
                        EncoderErrorKind::InvalidInput,
                        "An encoder provider ID is invalid or duplicated",
                    ),
                    "This provider cannot be selected and the backend inventory is incomplete.",
                );
                continue;
            }
            match enumerate(provider) {
                Ok(candidates) => {
                    let mut ids = BTreeSet::new();
                    for candidate in candidates {
                        if !valid_backend_id(&candidate.id) || !ids.insert(candidate.id.clone()) {
                            inventory.complete = false;
                            warn(
                                &provider.logger,
                                "encoder.enumerate",
                                &EncoderError::new(
                                    EncoderErrorKind::InvalidInput,
                                    "An encoder backend ID is invalid or duplicated",
                                ),
                                "The host will skip the invalid entry and keep the inventory incomplete.",
                            );
                            continue;
                        }
                        let name = format!("{}/{}", provider.id, candidate.id);
                        let status = if let Some(reason) =
                            selection.incompatible(&name, &candidate.id)
                        {
                            FallbackStatus::Incompatible(reason.into())
                        } else if let Some((reason, _)) = adapter_failure
                            && (candidate.hardware || !matches!(config.input, FrameKind::Cpu(_)))
                        {
                            FallbackStatus::Incompatible(reason.into())
                        } else if !candidate.codecs.contains(&config.codec) {
                            FallbackStatus::Incompatible(
                                "The backend does not offer the negotiated codec".into(),
                            )
                        } else if !candidate.inputs.contains(&config.input) {
                            FallbackStatus::Incompatible(
                                "The backend does not accept the negotiated input format".into(),
                            )
                        } else {
                            FallbackStatus::Untested
                        };
                        inventory.routes.push(Route {
                            provider: provider.clone(),
                            candidate,
                            name,
                            status,
                        });
                    }
                }
                Err(error) => {
                    inventory.complete = false;
                    warn(
                        &provider.logger,
                        "encoder.enumerate",
                        &error,
                        "Other providers can be tried. Backend discovery remains incomplete.",
                    );
                }
            }
        }
        inventory.routes.sort_by_key(|route| {
            let preferred = selection
                .preferred()
                .is_some_and(|id| id == route.name || id == route.candidate.id);
            let order = self.backend_order.iter().position(|id| id == &route.name);
            (!preferred, order.map_or(0, |index| index + 1))
        });
        inventory
    }

    fn select(
        &self,
        config: &EncoderConfig,
        selection: &EncoderSelection,
        target: &mut ManagedTarget,
        logger: &Logger,
        recovery: Option<&Recovery>,
    ) -> Result<Backend, EncoderFailure> {
        let mut inventory = self.discover(config, selection);
        let discovered_routes = match recovery {
            Some(recovery) => recovery.apply_to(&mut inventory),
            None => inventory.routes.len(),
        };
        let mut fallback =
            recovery.is_some() || !inventory.complete || selection.adapter_failure().is_some();
        if target.id().kind() == TargetKind::Request && self.pending_input_alternative {
            inventory.complete = false;
        }
        let mut cause = recovery.map(|recovery| recovery.cause.clone());
        if let Some(id) = selection.preferred()
            && !inventory.routes.iter().any(|route| {
                (route.name == id || route.candidate.id == id)
                    && route.status == FallbackStatus::Untested
            })
        {
            fallback = true;
            warn(
                logger,
                "encoder.select",
                &EncoderError::new(
                    EncoderErrorKind::Unsupported,
                    "The preferred encoder cannot meet this configuration",
                ),
                "The host can try a compatible encoder.",
            );
        }
        for index in 0..discovered_routes {
            let route = inventory.routes[index].clone();
            if route.status != FallbackStatus::Untested {
                continue;
            }
            let candidate_config = self.startup_config(&route, config);
            let bitrate_limited = candidate_config.bitrate_bps < config.bitrate_bps;
            let mut fallback_audit = None;
            let attempt = match Backend::probe(&route, &candidate_config) {
                Ok(()) => {
                    if fallback {
                        inventory.routes[index].status = FallbackStatus::Available;
                        // Keep this exact candidate and configuration correlated with the
                        // audited fallback. Open can still fail after a successful probe.
                        let receipt = inventory.assess(target);
                        if !matches!(receipt.decision, Decision::UseFallback { ref candidate } if candidate == &route.name)
                        {
                            return Err(EncoderFailure { receipt, cause });
                        }
                        fallback_audit = Some(receipt.audit_id.get());
                    }
                    Backend::open(route.clone(), candidate_config.into_owned())
                }
                Err(error) => Err(error),
            };
            match attempt {
                Ok(backend) => {
                    if bitrate_limited {
                        log_bitrate_ceiling(
                            logger,
                            "encoder.start",
                            "The selected encoder starts at the saved bitrate ceiling.",
                        );
                    }
                    return Ok(backend);
                }
                Err(mut error) => {
                    if error.audit_id().is_none()
                        && let Some(id) = fallback_audit
                    {
                        error = error.with_audit_id(id);
                    }
                    inventory.routes[index].status = match error.kind() {
                        _ if inconclusive(&error) => FallbackStatus::Untested,
                        EncoderErrorKind::Unsupported => {
                            FallbackStatus::Incompatible(error.reason().to_owned())
                        }
                        _ => FallbackStatus::Failed(error.reason().to_owned()),
                    };
                    warn(
                        &route.provider.logger,
                        "encoder.select",
                        &error,
                        "The host will assess the remaining encoder routes.",
                    );
                    fallback = true;
                    cause.get_or_insert(error);
                }
            }
        }
        let receipt = inventory.assess(target);
        let error = EncoderError::new(
            EncoderErrorKind::Unavailable,
            "No encoder opened with the negotiated configuration",
        )
        .with_audit_id(receipt.audit_id.get());
        let outcome = match receipt.decision {
            Decision::Reject => "The host rejects this stream request.",
            Decision::Terminate | Decision::AlreadyEnforced => "The host ends the affected stream.",
            _ => "The encoder is unavailable while backend evidence is incomplete.",
        };
        warn(logger, "encoder.select", &error, outcome);
        Err(EncoderFailure { receipt, cause })
    }
}

fn enumerate(provider: &Provider) -> EncoderResult<Vec<EncoderCandidate>> {
    enumerate_with_timeout(provider, STARTUP_TIMEOUT)
}

fn enumerate_with_timeout(
    provider: &Provider,
    timeout: Duration,
) -> EncoderResult<Vec<EncoderCandidate>> {
    let interrupted = |reason| EncoderError::new(EncoderErrorKind::Interrupted, reason);
    let deadline = Instant::now() + timeout;
    // A short-lived lock protects only the job pointer. Waiters share a job
    // for this exact instance but never wait for a plugin while holding it.
    let (job, start) = {
        let mut slot = provider
            .discovery
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match slot.as_ref() {
            Some(job) => (job.clone(), false),
            None => {
                let job = Arc::new(DiscoveryJob {
                    result: Mutex::new(None),
                    ready: Condvar::new(),
                });
                *slot = Some(job.clone());
                (job, true)
            }
        }
    };
    if start {
        let completion = job.clone();
        let trace =
            vibeshine_sdk::trace::Trace::bind(provider.logger.owner().unwrap_or(&provider.id));
        let discovery = trace.action("encoder.enumerate", timeout);
        let started = CatalogPermit::acquire(provider.builtin, &provider.catalog_key, deadline)
            .and_then(|permit| {
                let encoder = provider.encoder.clone();
                thread::Builder::new()
                    .name("vibe-encoder-catalog".into())
                    .spawn(move || {
                        let _scope = discovery.enter();
                        let result = catch_unwind(AssertUnwindSafe(|| encoder.enumerate()))
                            .unwrap_or_else(|_| {
                                Err(EncoderError::new(
                                    EncoderErrorKind::Interrupted,
                                    "Encoder discovery panicked",
                                ))
                            })
                            .map_err(EncoderError::validated);
                        discovery.result(&result);
                        drop(permit);
                        *completion
                            .result
                            .lock()
                            .unwrap_or_else(|error| error.into_inner()) = Some(result);
                        completion.ready.notify_all();
                    })
                    .map(|_| ())
                    .map_err(|_| interrupted("The host could not start encoder discovery"))
            });
        if let Err(error) = started {
            *job.result
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(Err(error));
            job.ready.notify_all();
        }
    }
    let mut result = job.result.lock().unwrap_or_else(|error| error.into_inner());
    loop {
        if let Some(ready) = result.as_ref() {
            let ready = ready.clone();
            drop(result);
            // Clear only this job: another completed waiter may already have
            // installed a fresh catalog attempt for the same provider.
            let mut slot = provider
                .discovery
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if slot
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &job))
            {
                *slot = None;
            }
            return ready;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(interrupted(
                "Encoder discovery did not return a complete catalog",
            ));
        };
        if remaining.is_zero() {
            return Err(interrupted(
                "Encoder discovery did not return a complete catalog",
            ));
        }
        let (next, _) = job
            .ready
            .wait_timeout(result, remaining)
            .unwrap_or_else(|error| error.into_inner());
        result = next;
    }
}

fn warn(logger: &Logger, operation: &str, error: &EncoderError, outcome: &str) {
    error.warn(logger, operation, "Encoder operation affected", outcome);
}

fn failed_control(logger: &Logger, error: &EncoderError, outcome: &str) -> OperationDecision {
    OperationDecision::explained(
        logger,
        error.warning(
            "encoder.control",
            FailureAction::FailOperation,
            "Encoder operation affected",
            outcome,
        ),
    )
}

fn log_bitrate_ceiling(logger: &Logger, operation: &str, outcome: &str) -> OperationDecision {
    OperationDecision::explained(
        logger,
        Warning::new(
            "Encoder bitrate was capped",
            "The requested rate exceeds the saved host bitrate ceiling",
            outcome,
        )
        .for_operation(operation, FailureAction::Degrade),
    )
}

#[derive(Clone)]
struct Route {
    provider: Provider,
    candidate: EncoderCandidate,
    name: String,
    status: FallbackStatus,
}

struct Inventory {
    complete: bool,
    routes: Vec<Route>,
}

impl Inventory {
    fn assess(&self, target: &mut ManagedTarget) -> DecisionReceipt {
        let routes = self
            .routes
            .iter()
            .map(|route| FallbackCandidate {
                name: route.name.clone(),
                status: route.status.clone(),
            })
            .collect();
        let assessment = if self.complete {
            FallbackAssessment::Complete(routes)
        } else {
            FallbackAssessment::Incomplete(routes)
        };
        target.assess(
            Origin::component("encoder"),
            Condition::new(ReasonCode::EncoderNoViableBackend),
            HostEvidence::Fallbacks(assessment),
        )
    }
}

/// Admission or recovery could not establish a viable encoder. The receipt
/// identifies the original host decision for this request or session.
#[derive(Clone, Debug)]
pub struct EncoderFailure {
    pub receipt: DecisionReceipt,
    pub cause: Option<EncoderError>,
}

impl EncoderFailure {
    pub fn reason(&self) -> ReasonCode {
        ReasonCode::EncoderNoViableBackend
    }
}

impl fmt::Display for EncoderFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({:?}, audit {})",
            self.reason().as_str(),
            self.receipt.decision,
            self.receipt.audit_id.get()
        )
    }
}

impl std::error::Error for EncoderFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause.as_ref().map(|cause| cause as _)
    }
}

type BackendCall = Box<dyn FnOnce(&mut dyn EncoderSession) + Send>;

struct CheckedSession {
    readiness: OutputReadiness,
    session: Box<dyn EncoderSession>,
    codec: Codec,
    first: bool,
    pending: VecDeque<(u64, u64)>,
    stalled_since: Option<Instant>,
    capacity_blocked: bool,
    draining: bool,
}

impl CheckedSession {
    fn clear_stall(&mut self) {
        self.stalled_since = None;
        self.capacity_blocked = false;
    }

    fn check(&mut self, unit: AccessUnit) -> EncoderResult<AccessUnit> {
        if unit.bytes.is_empty()
            || (self.codec == Codec::PyroWave) != unit.pyrowave.is_some()
            || unit
                .pyrowave
                .is_some_and(|metadata| metadata.critical_bytes > unit.bytes.len())
        {
            return Err(EncoderError::new(
                EncoderErrorKind::Failed,
                "The encoder returned invalid access unit data",
            ));
        }
        if self.first && !unit.keyframe {
            return Err(EncoderError::new(
                EncoderErrorKind::Failed,
                "The new encoder did not begin with a keyframe",
            ));
        }
        let stamp = (unit.sequence, unit.timestamp_ns);
        let Some(index) = self.pending.iter().position(|pending| *pending == stamp) else {
            return Err(EncoderError::new(
                EncoderErrorKind::Failed,
                "The encoder output has no matching accepted frame",
            )
            .with_requirement("Preserve the accepted frame sequence and presentation timestamp"));
        };
        let _ = self.pending.remove(index);
        self.first = false;
        self.clear_stall();
        if self.draining {
            self.stalled_since = Some(Instant::now());
        }
        Ok(unit)
    }

    fn check_output_progress(&mut self) -> EncoderResult<()> {
        if self.pending.is_empty() && !self.draining {
            self.clear_stall();
            return Ok(());
        }
        let output_due =
            self.capacity_blocked || self.draining || self.readiness.query(self.session.as_mut());
        if !output_due {
            self.stalled_since = None;
            return Ok(());
        }
        let since = *self.stalled_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= OUTPUT_PROGRESS_TIMEOUT {
            let (reason, requirement) = if self.draining && self.pending.is_empty() {
                (
                    "The encoder did not complete draining within the progress deadline",
                    "Complete draining or report an encoding failure within the progress deadline",
                )
            } else {
                (
                    "The encoder produced no output after its accepted frame became due",
                    "Make output progress or report an encoding failure after accepted output is due, at host capacity, or during drain",
                )
            };
            return Err(EncoderError::new(EncoderErrorKind::Interrupted, reason)
                .with_requirement(requirement));
        }
        Ok(())
    }
}

impl EncoderSession for CheckedSession {
    fn submit_reported(
        &mut self,
        frame: EncoderFrame,
        decision: &mut vibeshine_sdk::outcome::Decision,
    ) -> EncoderResult<SubmitResult> {
        if self.pending.len() >= MAX_IN_FLIGHT_FRAMES {
            self.capacity_blocked = true;
            self.stalled_since.get_or_insert_with(Instant::now);
            *decision = vibeshine_sdk::outcome::Decision::fulfilled();
            return Ok(SubmitResult::Busy(frame));
        }
        let stamp = (frame.sequence(), frame.timestamp_ns());
        match self.session.submit_reported(frame, decision)? {
            SubmitResult::Accepted => {
                self.pending.push_back(stamp);
                if self.pending.len() >= MAX_IN_FLIGHT_FRAMES {
                    self.capacity_blocked = true;
                    self.stalled_since.get_or_insert_with(Instant::now);
                }
                Ok(SubmitResult::Accepted)
            }
            SubmitResult::Busy(frame) => Ok(SubmitResult::Busy(frame)),
        }
    }
    fn poll(&mut self) -> EncoderResult<Option<AccessUnit>> {
        let output = self
            .session
            .poll()?
            .map(|unit| self.check(unit))
            .transpose()?;
        if output.is_none() {
            self.check_output_progress()?;
        }
        Ok(output)
    }
    fn control(&mut self, control: EncoderControl) -> EncoderResult<ControlResult> {
        self.session.control(control)
    }
    fn control_reported(
        &mut self,
        control: EncoderControl,
        logger: &Logger,
        decision: &mut OperationDecision,
    ) -> EncoderResult<ControlResult> {
        self.session.control_reported(control, logger, decision)
    }
    fn output_due(&mut self) -> EncoderResult<bool> {
        Ok(self.readiness.query(self.session.as_mut()))
    }
    fn drain(&mut self) -> EncoderResult<DrainResult> {
        if !self.draining {
            self.draining = true;
            self.clear_stall();
            self.stalled_since = Some(Instant::now());
        }
        match self.session.drain()? {
            DrainResult::Output(unit) => self.check(unit).map(DrainResult::Output),
            DrainResult::Pending => {
                self.check_output_progress()?;
                Ok(DrainResult::Pending)
            }
            DrainResult::Complete if !self.pending.is_empty() => Err(EncoderError::new(
                EncoderErrorKind::Failed,
                "The encoder completed draining before producing every accepted frame",
            )
            .with_requirement(
                "Return one coded access unit for each accepted frame or report an encoding failure",
            )),
            DrainResult::Complete => {
                self.clear_stall();
                self.draining = false;
                Ok(DrainResult::Complete)
            }
        }
    }
    fn cleanup(&mut self) -> CleanupResult {
        self.session.cleanup()
    }
}

struct Backend {
    route: Route,
    worker: Worker<BackendCall>,
}

impl Backend {
    fn probe(route: &Route, config: &EncoderConfig) -> EncoderResult<()> {
        let id = route.candidate.id.clone();
        let config = config.clone();
        let encoder = route.provider.encoder.clone();
        Worker::<()>::start_bounded(
            "encoder-probe",
            0,
            route.provider.logger.clone(),
            Some(STARTUP_TIMEOUT),
            move |context| {
                context
                    .reserve(encoder.resource_reuse(&id, &config))
                    .map_err(EncoderError::from)?;
                encoder.probe(&id, &config, &context)?;
                Ok(())
            },
            |_| Ok(()),
            |_, ()| {},
        )
        .map_err(backend_error)?;
        Ok(())
    }

    fn open(route: Route, config: EncoderConfig) -> EncoderResult<Self> {
        let encoder = route.provider.encoder.clone();
        let id = route.candidate.id.clone();
        let worker = Worker::start_bounded(
            "encoder-backend",
            0,
            route.provider.logger.clone(),
            Some(STARTUP_TIMEOUT),
            move |context| {
                context
                    .reserve(encoder.resource_reuse(&id, &config))
                    .map_err(EncoderError::from)?;
                Ok(CheckedSession {
                    readiness: OutputReadiness::new(context.logger().clone()),
                    session: encoder.open(&id, &config, &context)?,
                    codec: config.codec,
                    first: true,
                    pending: VecDeque::new(),
                    stalled_since: None,
                    capacity_blocked: false,
                    draining: false,
                })
            },
            |backend| backend.cleanup(),
            |backend, call: BackendCall| call(backend),
        )
        .map_err(backend_error)?;
        Ok(Self { worker, route })
    }

    fn call<R: Send + 'static>(
        &self,
        operation: &'static str,
        call: impl FnOnce(&mut dyn EncoderSession) -> EncoderResult<R> + Send + 'static,
    ) -> EncoderResult<R> {
        self.worker
            .dispatch(operation, OPERATION_TIMEOUT, |reply| {
                Box::new(move |backend| {
                    let result = call(backend);
                    if result.is_err() {
                        vibeshine_sdk::trace::observe_outcome(
                            vibeshine_sdk::trace::Outcome::Failed,
                        );
                    }
                    let _ = reply.send(Ok(result));
                })
            })
            .and_then(|pending| pending.wait_timeout(OPERATION_TIMEOUT))
            .map_err(backend_error)?
            .map_err(EncoderError::validated)
    }
}

fn backend_error(error: LayerError) -> EncoderError {
    if let LayerError::Provider(_, cause) = error
        && let Ok(error) = cause.downcast::<EncoderError>()
    {
        return error.validated();
    }
    EncoderError::new(
        EncoderErrorKind::Interrupted,
        "The encoder worker did not complete the operation",
    )
}

fn inconclusive(error: &EncoderError) -> bool {
    // SDK 0.3 normalizes absent and unsafe diagnostics to the same message.
    // That message describes the diagnostic, not a failed route. Obtain it
    // from the pinned SDK so a wording change cannot turn it into evidence.
    error.kind() == EncoderErrorKind::Interrupted
        || error.reason() == EncoderError::new(error.kind(), "").reason()
}

struct SessionState {
    registry: EncoderRegistry,
    config: EncoderConfig,
    selection: EncoderSelection,
    active: Option<Backend>,
    admission: crate::TargetId,
    target: Option<ManagedTarget>,
    logger: Logger,
    recovery: Option<Recovery>,
    input_layout: Option<InputLayout>,
    terminal: Option<EncoderFailure>,
    draining: bool,
    backpressure: Option<vibeshine_sdk::outcome::Decision>,
}

#[derive(PartialEq, Eq)]
struct InputLayout {
    kind: FrameKind,
    size: (u32, u32),
    color: Option<(ColorSpace, ColorRange)>,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    dma_buf: Option<DmaBufLayout>,
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[derive(PartialEq, Eq)]
struct DmaBufLayout {
    fourcc: u32,
    modifier: u64,
    planes: [Option<(u32, u32, bool)>; 4],
    calibrated: bool,
}

impl InputLayout {
    fn of(frame: &EncoderFrame) -> Self {
        Self {
            kind: frame.kind(),
            size: frame.dimensions(),
            color: frame.color().map(|color| (color.space, color.range)),
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            dma_buf: match frame {
                EncoderFrame::DmaBuf(frame) => Some(DmaBufLayout {
                    fourcc: frame.fourcc,
                    modifier: frame.modifier,
                    planes: std::array::from_fn(|index| {
                        frame
                            .planes
                            .get(index)
                            .map(|plane| (plane.pitch, plane.offset, plane.acquire_fence.is_some()))
                    }),
                    calibrated: frame.gamma_lut.is_some(),
                }),
                _ => None,
            },
        }
    }
}

struct RuntimeFailure {
    route: Route,
    error: EncoderError,
    can_retry: bool,
}

struct Recovery {
    original_route: String,
    cause: EncoderError,
    failures: Vec<RuntimeFailure>,
}

impl Recovery {
    fn record(&mut self, route: Route, error: EncoderError) {
        if self.failures.is_empty() {
            self.cause = error.clone();
        }
        if let Some(failure) = self
            .failures
            .iter_mut()
            .find(|failure| failure.route.name == route.name)
        {
            failure.error = error;
            failure.can_retry = false;
        } else {
            self.failures.push(RuntimeFailure {
                route,
                error,
                can_retry: true,
            });
        }
    }

    fn apply_to(&self, inventory: &mut Inventory) -> usize {
        let mut discovered_routes = inventory.routes.len();
        let mut retries = Vec::new();
        for failure in &self.failures {
            let interrupted = inconclusive(&failure.error);
            if let Some(index) = inventory.routes[..discovered_routes]
                .iter()
                .position(|route| route.name == failure.route.name)
            {
                let route = &mut inventory.routes[index];
                if route.status != FallbackStatus::Untested {
                    continue;
                }
                if interrupted {
                    // Try a fresh instance once after independent routes. A
                    // second interruption remains inconclusive in the audit.
                    let route = inventory.routes.remove(index);
                    discovered_routes -= 1;
                    if failure.can_retry {
                        retries.push(route);
                    } else {
                        inventory.routes.push(route);
                    }
                } else {
                    route.status = FallbackStatus::Failed(failure.error.reason().to_owned());
                }
            } else {
                let mut route = failure.route.clone();
                route.status = match (interrupted, inventory.complete) {
                    (true, true) => FallbackStatus::Incompatible(
                        "The backend is no longer registered after rediscovery".into(),
                    ),
                    (true, false) => FallbackStatus::Untested,
                    (false, _) => FallbackStatus::Failed(failure.error.reason().to_owned()),
                };
                // Rediscovery supplied no active candidate for this entry.
                inventory.routes.push(route);
            }
        }
        let attempt_count = discovered_routes + retries.len();
        inventory
            .routes
            .splice(discovered_routes..discovered_routes, retries);
        attempt_count
    }
}

impl SessionState {
    fn drain(&mut self) -> ProviderResult<DrainResult> {
        self.draining = true;
        let result = self
            .active()?
            .call("encoder.drain", |backend| backend.drain());
        match result {
            Ok(result) => {
                if matches!(result, DrainResult::Output(_)) {
                    self.recovery = None;
                }
                Ok(result)
            }
            Err(error) => {
                warn(
                    &self.logger,
                    "encoder.drain",
                    &error,
                    "The drain ends with incomplete encoder output.",
                );
                drop(self.active.take());
                Err(error.into())
            }
        }
    }
}

impl SessionState {
    fn active(&self) -> EncoderResult<&Backend> {
        self.active.as_ref().ok_or_else(|| {
            EncoderError::new(
                EncoderErrorKind::Unavailable,
                "No encoder is open for this stream",
            )
        })
    }

    fn recover(&mut self, error: EncoderError) -> RecoveryResult<ProviderError> {
        self.recover_reported(error, &mut Default::default())
    }
    fn recover_reported(
        &mut self,
        error: EncoderError,
        decision: &mut vibeshine_sdk::outcome::Decision,
    ) -> RecoveryResult<ProviderError> {
        if let Some(backend) = self.active.take() {
            let recovery = self.recovery.get_or_insert_with(|| Recovery {
                original_route: backend.route.name.clone(),
                cause: error.clone(),
                failures: Vec::new(),
            });
            recovery.record(backend.route.clone(), error.clone());
            drop(backend);
        }
        *decision = vibeshine_sdk::outcome::Decision::explained(
            &self.logger,
            error.warning(
                "encoder.recover",
                vibeshine_sdk::logging::FailureAction::FailOperation,
                "Encoder operation affected",
                "The failed operation ends. The host can assess a replacement encoder.",
            ),
        );
        self.reopen()
    }

    fn reopen(&mut self) -> RecoveryResult<ProviderError> {
        if let Some(error) = &self.terminal {
            return Err(error.clone().into());
        }
        if self.active.is_some() {
            return Ok(RecoveryRoute::SameInstance);
        }
        let Some(recovery) = &self.recovery else {
            return Err(EncoderError::new(
                EncoderErrorKind::Unavailable,
                "No encoder is open for this stream",
            )
            .into());
        };
        let Some(target) = &mut self.target else {
            return Err(recovery.cause.clone().into());
        };
        match self.registry.select(
            &self.config,
            &self.selection,
            target,
            &self.logger,
            Some(recovery),
        ) {
            Ok(backend) => {
                let recovered = if backend.route.name == recovery.original_route {
                    RecoveryRoute::NewInstance
                } else {
                    RecoveryRoute::Fallback
                };
                self.active = Some(backend);
                self.backpressure = None;
                Ok(recovered)
            }
            Err(error) => {
                if matches!(
                    error.receipt.decision,
                    Decision::Reject | Decision::Terminate | Decision::AlreadyEnforced
                ) {
                    self.terminal = Some(error.clone());
                }
                Err(error.into())
            }
        }
    }

    fn reset_recovery_evidence(&mut self) {
        if let Some(recovery) = &mut self.recovery {
            recovery.failures.clear();
        }
    }

    fn set_config(&mut self, updated: EncoderConfig) {
        if self.config != updated {
            self.reset_recovery_evidence();
            self.config = updated;
        }
    }

    fn encode(
        &mut self,
        frame: EncoderFrame,
        decision: &mut vibeshine_sdk::outcome::Decision,
    ) -> ProviderResult<Option<Vec<AccessUnit>>> {
        let check = frame.validate().and_then(|()| {
            if frame.kind() == self.config.input && !self.draining {
                Ok(())
            } else {
                Err(EncoderError::new(
                    EncoderErrorKind::InvalidInput,
                    "The input does not match the encoder route or its intake is closed",
                ))
            }
        });
        if let Err(error) = check {
            *decision = vibeshine_sdk::outcome::Decision::explained(
                &self.logger,
                error.warning(
                    "encoder.submit",
                    vibeshine_sdk::logging::FailureAction::FailOperation,
                    "Encoder operation affected",
                    "This frame could not be encoded.",
                ),
            );
            return Err(error.into());
        }
        let layout = InputLayout::of(&frame);
        if self.input_layout.as_ref() != Some(&layout) {
            self.reset_recovery_evidence();
            self.input_layout = Some(layout);
        }
        if self.active.is_none() {
            self.reopen().inspect_err(|failure| {
                let error = if let Some(failure) = failure.downcast_ref::<EncoderFailure>() {
                    failure
                        .cause
                        .clone()
                        .unwrap_or_else(|| {
                            EncoderError::new(
                                EncoderErrorKind::Unavailable,
                                failure.reason().as_str(),
                            )
                        })
                        .with_audit_id(failure.receipt.audit_id.get())
                } else if let Some(error) = failure.downcast_ref::<EncoderError>() {
                    error.clone()
                } else {
                    EncoderError::new(
                        EncoderErrorKind::Unavailable,
                        "The host could not reopen the encoder",
                    )
                };
                *decision = vibeshine_sdk::outcome::Decision::explained(
                    &self.logger,
                    error.warning(
                        "encoder.reopen",
                        vibeshine_sdk::logging::FailureAction::FailOperation,
                        "Could not reopen the encoder",
                        "The encoder cannot accept this frame.",
                    ),
                );
            })?;
        }
        let backend = self.active()?;
        let provider_logger = backend.route.provider.logger.clone();
        match backend.call("encoder.submit", move |backend| {
            encode(backend, frame, &provider_logger)
        }) {
            Ok(Tick {
                output,
                timed_out,
                decision: submission,
            }) => {
                if !output.is_empty() {
                    self.recovery = None;
                }
                if timed_out {
                    *decision = self.backpressure.get_or_insert_with(|| {
                        let warning = vibeshine_sdk::logging::Warning::new(
                            "Encoder input is congested",
                            "The encoder input remained busy until the frame deadline",
                            "Capture frames can be dropped until the encoder can accept input again.",
                        ).for_operation("encoder.submit", vibeshine_sdk::logging::FailureAction::Degrade);
                        vibeshine_sdk::outcome::Decision::explained(&self.logger, warning)
                    }).clone();
                } else {
                    self.backpressure = None;
                    *decision = submission;
                }
                Ok((!output.is_empty()).then_some(output))
            }
            Err(error) if error.kind() == EncoderErrorKind::InvalidInput => {
                *decision = vibeshine_sdk::outcome::Decision::explained(
                    &self.logger,
                    error.warning(
                        "encoder.submit",
                        vibeshine_sdk::logging::FailureAction::FailOperation,
                        "Encoder operation affected",
                        "This frame could not be encoded.",
                    ),
                );
                Err(error.into())
            }
            Err(error) => {
                self.recover_reported(error, decision)?;
                Ok(None)
            }
        }
    }

    fn control(
        &mut self,
        control: EncoderControl,
        decision: &mut OperationDecision,
    ) -> ProviderResult<ControlResult> {
        let requested = control;
        let control = match (control, self.registry.bitrate_ceiling) {
            (EncoderControl::SetBitrate(rate), Some(ceiling)) => {
                EncoderControl::SetBitrate(rate.min(ceiling.bps.get()))
            }
            _ => control,
        };
        let mut updated = self.config.clone();
        match control {
            EncoderControl::SetBitrate(rate) => {
                if let Some(wire) = &mut updated.pyrowave {
                    wire.wire_bitrate_bps = rate;
                    updated.bitrate_bps = updated.bitrate_bps.min(rate);
                } else {
                    updated.bitrate_bps = rate;
                }
            }
            EncoderControl::SetHdrMetadata(metadata) => updated.color.hdr = Some(metadata),
            EncoderControl::SetRtxHdr(settings) => {
                settings
                    .write_tuning(&mut updated.tuning)
                    .inspect_err(|error| {
                        *decision = failed_control(
                            &self.logger,
                            error,
                            "The requested RTX HDR change did not take effect.",
                        );
                    })?;
                // Keep HDR preparation available when the foreground app
                // becomes ineligible or the encoder reopens.
                if settings.enabled {
                    updated.tuning.insert(
                        "rtx_hdr".into(),
                        vibeshine_sdk::encoder::TuningValue::Bool(true),
                    );
                }
            }
            _ => (),
        }
        updated.validate().inspect_err(|error| {
            *decision = failed_control(
                &self.logger,
                error,
                "The requested encoder change did not take effect.",
            );
        })?;
        let backend = self.active().inspect_err(|error| {
            *decision = failed_control(
                &self.logger,
                error,
                "The host has no active encoder for this control.",
            );
        })?;
        let provider_logger = backend.route.provider.logger.clone();
        let result = match backend.call("encoder.control", move |backend| {
            let Completion {
                result,
                mut decision,
            } = Completion::run(|decision| {
                backend.control_reported(control, &provider_logger, decision)
            });
            let result = check_control_reply(result, &mut decision, &provider_logger);
            Ok(Completion { result, decision })
        }) {
            Ok(reply) => {
                *decision = reply.decision;
                reply.result
            }
            Err(error) => {
                *decision = failed_control(
                    &self.logger,
                    &error,
                    "The host could not confirm the requested encoder change.",
                );
                Err(error)
            }
        };
        let mut result = match result {
            Ok(result) => result,
            Err(error) => {
                if error.kind() == EncoderErrorKind::Interrupted {
                    self.recover(error.clone())?;
                }
                return Err(error.into());
            }
        };
        match result {
            ControlResult::Applied => self.set_config(updated),
            ControlResult::Reopen
                if !self.draining
                    && matches!(
                        control,
                        EncoderControl::SetBitrate(_)
                            | EncoderControl::SetHdrMetadata(_)
                            | EncoderControl::SetRtxHdr(_)
                    ) =>
            {
                let route = self.active()?.route.clone();
                let effective = self.registry.startup_config(&route, &updated);
                match Backend::probe(&route, &effective)
                    .and_then(|()| Backend::open(route, effective.into_owned()))
                {
                    Ok(replacement) => {
                        drop(self.active.replace(replacement));
                        self.set_config(updated);
                        self.backpressure = None;
                        let mut warning = Warning::new(
                            "Reopened the encoder to apply a control",
                            "The selected encoder required a new session for this change",
                            "The replacement encoder applies the new configuration.",
                        )
                        .for_operation("encoder.control", FailureAction::UseFallback);
                        if let Some(previous) = decision.explanation() {
                            let reason = previous.reason.trim();
                            let end = reason.floor_char_boundary(256);
                            warning.reason = if end == reason.len() {
                                reason.to_owned()
                            } else {
                                format!("{}…", &reason[..end])
                            };
                            warning.audit_id = previous.audit_id;
                        }
                        *decision = OperationDecision::explained(&self.logger, warning);
                        result = ControlResult::Applied;
                    }
                    Err(error) => {
                        let mut warning = error.warning(
                            "encoder.control",
                            FailureAction::Degrade,
                            "Encoder operation affected",
                            "The current encoder continues with its previous configuration.",
                        );
                        warning.audit_id = warning
                            .audit_id
                            .or_else(|| decision.explanation().and_then(|prior| prior.audit_id));
                        *decision = OperationDecision::explained(&self.logger, warning);
                    }
                }
            }
            ControlResult::Unsupported | ControlResult::Reopen => {
                let error = EncoderError::new(
                    EncoderErrorKind::Unsupported,
                    "The current encoder cannot apply the control in place",
                );
                warn(
                    &self.logger,
                    "encoder.control",
                    &error,
                    "The requested encoder change did not take effect.",
                );
            }
        }
        if requested != control && result == ControlResult::Applied {
            let ceiling = log_bitrate_ceiling(
                &self.logger,
                "encoder.control",
                "The encoder applies the saved bitrate ceiling.",
            );
            if decision.disposition() == Disposition::Fulfilled {
                *decision = ceiling;
            }
        }
        Ok(result)
    }
}

struct Runtime {
    hooks: EncoderHooks,
    state: SessionState,
}

impl VideoProvider<EncoderFrame> for Runtime {
    type Output = Vec<AccessUnit>;
    fn encode(
        &mut self,
        frame: EncoderFrame,
        decision: &mut vibeshine_sdk::outcome::Decision,
    ) -> ProviderResult<Option<Self::Output>> {
        self.hooks.run(
            frame,
            decision,
            vibeshine_sdk::stream::frame_observation,
            |frame, inner| self.state.encode(frame, inner),
        )
    }
    fn cleanup(&mut self) -> CleanupResult {
        drop(self.state.active.take());
        Ok(())
    }
}

struct Tick {
    decision: vibeshine_sdk::outcome::Decision,
    output: Vec<AccessUnit>,
    timed_out: bool,
}

fn encode(
    backend: &mut dyn EncoderSession,
    mut frame: EncoderFrame,
    logger: &Logger,
) -> EncoderResult<Tick> {
    let end = Instant::now() + FRAME_WAIT;
    let metadata = |frame: &EncoderFrame| {
        (
            frame.sequence(),
            frame.timestamp_ns(),
            frame.kind(),
            frame.dimensions(),
        )
    };
    let submitted = metadata(&frame);
    let mut output = Vec::new();
    let (timed_out, decision) = loop {
        let submission = Completion::run(|decision| backend.submit_reported(frame, decision));
        if let Ok(SubmitResult::Busy(returned)) = &submission.result
            && metadata(returned) != submitted
        {
            let reason = "The encoder returned different frame timing or format under backpressure";
            report_violation(
                logger,
                "encoder.submit",
                reason,
                "The host drops the returned frame and assesses a replacement encoder.",
            );
            return Err(
                EncoderError::new(EncoderErrorKind::Failed, reason).with_requirement(
                    "Preserve the submitted frame's sequence, timestamp, format and dimensions",
                ),
            );
        }
        let checked = submission.decision.check_result(submission.result.is_ok());
        if let Err(reason) = checked {
            let effect = match &submission.result {
                Ok(SubmitResult::Accepted) => {
                    "The host checks the coded output before delivering it."
                }
                Ok(SubmitResult::Busy(_)) => "The host retains the returned frame for retry.",
                Err(_) => "The host keeps the original encoder error.",
            };
            report_violation(logger, "encoder.submit", reason, effect);
        }
        // The recovery path receives the typed error. A provider can put the
        // audit ID only on its explanation, including across a worker call.
        let result = submission.result.map_err(|error| {
            if checked.is_ok()
                && error.audit_id().is_none()
                && let Some(id) = submission.decision.explanation().and_then(|w| w.audit_id)
            {
                return error.with_audit_id(id);
            }
            error
        })?;
        match result {
            SubmitResult::Accepted => {
                collect_output(backend, &mut output)?;
                break (false, submission.decision);
            }
            SubmitResult::Busy(returned) => {
                if !collect_output(backend, &mut output)? {
                    if Instant::now() >= end {
                        break (true, submission.decision);
                    }
                    thread::sleep(Duration::from_millis(1));
                } else if Instant::now() >= end {
                    break (true, submission.decision);
                }
                frame = returned;
            }
        }
    };
    Ok(Tick {
        output,
        timed_out,
        decision,
    })
}

fn collect_output(
    backend: &mut dyn EncoderSession,
    output: &mut Vec<AccessUnit>,
) -> EncoderResult<bool> {
    let before = output.len();
    while output.len() < MAX_OUTPUTS_PER_TICK {
        let Some(unit) = backend.poll()? else { break };
        output.push(unit);
    }
    Ok(output.len() != before)
}

/// Encoder attached to the ordinary video layer. Register the session target
/// after admission so a later encoder failure is assessed on that session.
pub struct EncoderVideo(
    VideoLayer<EncoderFrame, Vec<AccessUnit>>,
    Arc<Mutex<Option<ManagedTarget>>>,
);

impl EncoderVideo {
    pub fn video(&self) -> &VideoLayer<EncoderFrame, Vec<AccessUnit>> {
        &self.0
    }
    pub fn encode(&self, frame: EncoderFrame) -> Result<Option<Vec<AccessUnit>>, LayerError> {
        self.0.encode(frame)?.wait()
    }
    /// Bind the original request while qualifying captured input. Recovery
    /// during this phase has authority only over that admission request.
    pub fn bind_admission(&self, target: ManagedTarget) -> Result<(), LayerError> {
        self.bind_target(target, TargetKind::Request)
    }

    pub fn activate(&self, target: ManagedTarget) -> Result<(), LayerError> {
        self.bind_target(target, TargetKind::Session)
    }

    fn bind_target(&self, target: ManagedTarget, kind: TargetKind) -> Result<(), LayerError> {
        let binding = self.1.clone();
        let shared = target.duplicate();
        self.invoke("encoder.activate", move |state| {
            let previous = state.target.as_ref().map(|target| target.id().kind());
            let compatible = matches!(
                (previous, kind),
                (None, _) | (Some(TargetKind::Request), TargetKind::Session)
            );
            let wrong_request = kind == TargetKind::Request && target.id() != state.admission;
            if target.id().kind() != kind
                || wrong_request
                || !compatible
                || state.terminal.is_some()
            {
                let error = EncoderError::new(
                    EncoderErrorKind::InvalidInput,
                    "The requested encoder target does not match its admission phase",
                );
                warn(
                    &state.logger,
                    "encoder.activate",
                    &error,
                    "The encoder keeps its existing lifecycle binding.",
                );
                return Err(error.into());
            }
            state.target = Some(target);
            *binding.lock().unwrap_or_else(|error| error.into_inner()) = Some(shared);
            Ok(())
        })
    }

    /// Assess verified evidence from another trusted adapter on the same
    /// request or active session that owns the encoder and its recovery decisions.
    pub fn assess_target(
        &self,
        condition: vibeshine_network_reporting::Condition,
        evidence: crate::HostEvidence,
    ) -> Result<crate::DecisionReceipt, LayerError> {
        let mut target = self
            .1
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(ManagedTarget::duplicate)
            .ok_or(LayerError::Unavailable("session"))?;
        Ok(target.assess(
            crate::Origin::component("Moonlight media"),
            condition,
            evidence,
        ))
    }

    pub fn selected(&self) -> Result<String, LayerError> {
        self.invoke("encoder.selected", |state| {
            Ok(state.active()?.route.name.clone())
        })
    }
    /// Retry a pending recovery without consuming another input frame. An
    /// already usable encoder and a terminal policy receipt retain their identity.
    pub fn ensure_available(&self) -> RecoveryResult<LayerError> {
        self.invoke("encoder.recover", |state| {
            if state.draining {
                let error = EncoderError::new(
                    EncoderErrorKind::InvalidInput,
                    "Encoder intake is closed for drain",
                );
                warn(
                    &state.logger,
                    "encoder.recover",
                    &error,
                    "The host continues draining this encoder.",
                );
                return Err(error.into());
            }
            state.reopen()
        })
    }
    pub fn control(&self, control: EncoderControl) -> Result<ControlResult, LayerError> {
        self.control_reported(control)?
            .result
            .map_err(|error| LayerError::Provider("encoder", error))
    }
    /// Keep the explanation with the result of a completed control. The outer
    /// error means the video worker could not return a control reply.
    pub fn control_reported(
        &self,
        control: EncoderControl,
    ) -> Result<Completion<ProviderResult<ControlResult>>, LayerError> {
        self.invoke("encoder.control", move |state| {
            Ok(Completion::run(|decision| state.control(control, decision)))
        })
    }
    /// Queue a control without waiting for the encoder worker.
    pub fn request_control(
        &self,
        control: EncoderControl,
    ) -> Result<Pending<Completion<ProviderResult<ControlResult>>>, LayerError> {
        self.try_invoke_pending("encoder.control", move |state| {
            Ok(Completion::run(|decision| state.control(control, decision)))
        })
    }
    /// Return the effective rate from the same serialized operation that
    /// applied it. A provider refusal or a failed reopen confirms no new rate.
    pub fn request_bitrate(
        &self,
        bps: u64,
    ) -> Result<Pending<Completion<ProviderResult<Option<u64>>>>, LayerError> {
        self.try_invoke_pending("encoder.control", move |state| {
            Ok(Completion::run(|decision| {
                let status = state.control(EncoderControl::SetBitrate(bps), decision)?;
                Ok((status == ControlResult::Applied).then(|| {
                    state
                        .config
                        .pyrowave
                        .as_ref()
                        .map_or(state.config.bitrate_bps, |wire| wire.wire_bitrate_bps)
                }))
            }))
        })
    }

    /// Collect ready access units independently of capture cadence. A busy
    /// video queue leaves output untouched; retry when the worker is available.
    pub fn poll(&self) -> Result<Vec<AccessUnit>, LayerError> {
        self.request_output()?.wait()
    }

    /// Check for ready output with a receipt that supports a caller deadline.
    /// Returns `Busy` without accepting the request when another operation is
    /// already queued; callers may retry without losing output.
    pub fn request_output(&self) -> Result<Pending<Vec<AccessUnit>>, LayerError> {
        self.try_invoke_pending("encoder.poll", |state| {
            if state.active.is_none() {
                state.reopen()?;
            }
            match state.active()?.call("encoder.poll", |backend| {
                let mut output = Vec::new();
                collect_output(backend, &mut output)?;
                Ok(output)
            }) {
                Ok(output) => {
                    if !output.is_empty() {
                        state.recovery = None;
                    }
                    Ok(output)
                }
                Err(error) if !state.draining => {
                    state.recover(error)?;
                    Ok(Vec::new())
                }
                Err(error) => {
                    warn(
                        &state.logger,
                        "encoder.poll",
                        &error,
                        "The drain ends with incomplete encoder output.",
                    );
                    drop(state.active.take());
                    Err(error.into())
                }
            }
        })
    }
    pub fn drain(&self) -> Result<DrainResult, LayerError> {
        self.invoke("encoder.drain", SessionState::drain)
    }

    /// Starts a drain step if the worker queue has room, so teardown can use
    /// its remaining deadline without blocking on a queued provider operation.
    pub fn request_drain(&self) -> Result<Pending<DrainResult>, LayerError> {
        self.try_invoke_pending("encoder.drain", SessionState::drain)
    }
    fn invoke<R: Send + 'static>(
        &self,
        operation: &'static str,
        call: impl FnOnce(&mut SessionState) -> ProviderResult<R> + Send + 'static,
    ) -> Result<R, LayerError> {
        self.invoke_pending(operation, call)?.wait()
    }

    fn invoke_pending<R: Send + 'static>(
        &self,
        operation: &'static str,
        call: impl FnOnce(&mut SessionState) -> ProviderResult<R> + Send + 'static,
    ) -> Result<Pending<R>, LayerError> {
        self.0.invoke(operation, move |runtime: &mut Runtime| {
            call(&mut runtime.state).map_err(|error| LayerError::Provider("encoder", error))
        })
    }

    fn try_invoke_pending<R: Send + 'static>(
        &self,
        operation: &'static str,
        call: impl FnOnce(&mut SessionState) -> ProviderResult<R> + Send + 'static,
    ) -> Result<Pending<R>, LayerError> {
        self.0.try_invoke(operation, move |runtime: &mut Runtime| {
            call(&mut runtime.state).map_err(|error| LayerError::Provider("encoder", error))
        })
    }
}

#[cfg(test)]
mod checked_session_tests {
    use super::*;
    use vibeshine_sdk::encoder::{ColorInfo, CpuFrame, CpuPlane, PixelFormat};

    struct BudgetedSession {
        recovered: bool,
        output: Option<AccessUnit>,
    }

    struct SilentDropSession;
    struct AcceptThenBusySession {
        accepted: bool,
        output_due: bool,
    }
    struct ReadySession(Option<AccessUnit>);
    struct DrainOutputSession(Option<AccessUnit>);

    impl EncoderSession for SilentDropSession {
        fn submit_reported(
            &mut self,
            _frame: EncoderFrame,
            decision: &mut vibeshine_sdk::outcome::Decision,
        ) -> EncoderResult<SubmitResult> {
            Ok(decision.fulfill(SubmitResult::Accepted))
        }

        fn poll(&mut self) -> EncoderResult<Option<AccessUnit>> {
            Ok(None)
        }

        fn drain(&mut self) -> EncoderResult<DrainResult> {
            Ok(DrainResult::Complete)
        }

        fn output_due(&mut self) -> EncoderResult<bool> {
            Ok(false)
        }
    }

    impl EncoderSession for ReadySession {
        fn submit_reported(
            &mut self,
            _frame: EncoderFrame,
            decision: &mut vibeshine_sdk::outcome::Decision,
        ) -> EncoderResult<SubmitResult> {
            Ok(decision.fulfill(SubmitResult::Accepted))
        }

        fn poll(&mut self) -> EncoderResult<Option<AccessUnit>> {
            Ok(self.0.take())
        }

        fn drain(&mut self) -> EncoderResult<DrainResult> {
            Ok(DrainResult::Complete)
        }
    }

    impl EncoderSession for AcceptThenBusySession {
        fn submit_reported(
            &mut self,
            frame: EncoderFrame,
            decision: &mut vibeshine_sdk::outcome::Decision,
        ) -> EncoderResult<SubmitResult> {
            if self.accepted {
                Ok(decision.fulfill(SubmitResult::Busy(frame)))
            } else {
                self.accepted = true;
                Ok(decision.fulfill(SubmitResult::Accepted))
            }
        }

        fn poll(&mut self) -> EncoderResult<Option<AccessUnit>> {
            Ok(None)
        }

        fn drain(&mut self) -> EncoderResult<DrainResult> {
            Ok(DrainResult::Pending)
        }

        fn output_due(&mut self) -> EncoderResult<bool> {
            Ok(self.output_due)
        }
    }

    impl EncoderSession for DrainOutputSession {
        fn submit_reported(
            &mut self,
            _frame: EncoderFrame,
            decision: &mut vibeshine_sdk::outcome::Decision,
        ) -> EncoderResult<SubmitResult> {
            Ok(decision.fulfill(SubmitResult::Accepted))
        }

        fn poll(&mut self) -> EncoderResult<Option<AccessUnit>> {
            Ok(None)
        }

        fn drain(&mut self) -> EncoderResult<DrainResult> {
            Ok(self
                .0
                .take()
                .map_or(DrainResult::Pending, DrainResult::Output))
        }
    }

    impl EncoderSession for BudgetedSession {
        fn submit_reported(
            &mut self,
            frame: EncoderFrame,
            decision: &mut vibeshine_sdk::outcome::Decision,
        ) -> EncoderResult<SubmitResult> {
            if !self.recovered {
                return Ok(decision.fulfill(SubmitResult::Busy(frame)));
            }
            self.output = Some(AccessUnit {
                bytes: vec![1],
                sequence: frame.sequence(),
                timestamp_ns: frame.timestamp_ns(),
                keyframe: true,
                after_reference_invalidation: false,
                pyrowave: None,
            });
            Ok(decision.fulfill(SubmitResult::Accepted))
        }

        fn poll(&mut self) -> EncoderResult<Option<AccessUnit>> {
            Ok(self.output.take())
        }

        fn control(&mut self, control: EncoderControl) -> EncoderResult<ControlResult> {
            if let EncoderControl::SetBitrate(rate) = control {
                self.recovered = rate > 0;
                return Ok(ControlResult::Applied);
            }
            Ok(ControlResult::Unsupported)
        }

        fn drain(&mut self) -> EncoderResult<DrainResult> {
            Ok(DrainResult::Complete)
        }
    }

    fn frame(sequence: u64) -> EncoderFrame {
        EncoderFrame::Cpu(CpuFrame {
            width: 1,
            height: 1,
            format: PixelFormat::Rgba8,
            sequence,
            timestamp_ns: sequence * 100,
            color: Some(ColorInfo::default()),
            bytes: vec![0; 4],
            planes: vec![CpuPlane {
                offset: 0,
                stride: 4,
            }],
        })
    }

    #[test]
    fn repeated_busy_frames_do_not_fill_pending_accounting_and_can_recover() {
        let mut checked = CheckedSession {
            readiness: OutputReadiness::new(Logger::new(|_| Ok(()))),
            session: Box::new(BudgetedSession {
                recovered: false,
                output: None,
            }),
            codec: Codec::H264,
            first: true,
            pending: VecDeque::new(),
            stalled_since: None,
            capacity_blocked: false,
            draining: false,
        };

        for sequence in 1..=MAX_IN_FLIGHT_FRAMES * 2 {
            let result = checked.submit(frame(sequence as u64)).unwrap();
            assert!(matches!(
                result,
                SubmitResult::Busy(returned) if returned.sequence() == sequence as u64
            ));
            assert!(checked.pending.is_empty());
        }

        assert_eq!(
            checked.control(EncoderControl::SetBitrate(1)).unwrap(),
            ControlResult::Applied
        );
        let sequence = (MAX_IN_FLIGHT_FRAMES * 2 + 1) as u64;
        assert!(matches!(
            checked.submit(frame(sequence)).unwrap(),
            SubmitResult::Accepted
        ));
        let output = checked.poll().unwrap().expect("recovered encoder output");
        assert_eq!(
            (output.sequence, output.timestamp_ns),
            (sequence, sequence * 100)
        );
        assert!(checked.pending.is_empty());
        assert!(matches!(checked.drain().unwrap(), DrainResult::Complete));
    }

    #[test]
    fn completed_drain_rejects_accepted_frames_without_output() {
        let mut checked = CheckedSession {
            readiness: OutputReadiness::new(Logger::new(|_| Ok(()))),
            session: Box::new(SilentDropSession),
            codec: Codec::H264,
            first: true,
            pending: VecDeque::new(),
            stalled_since: None,
            capacity_blocked: false,
            draining: false,
        };

        assert!(matches!(
            checked.submit(frame(1)).unwrap(),
            SubmitResult::Accepted
        ));
        let error = checked.drain().unwrap_err();
        assert_eq!(error.kind(), EncoderErrorKind::Failed);
        assert!(
            error
                .reason()
                .contains("before producing every accepted frame")
        );
        assert!(checked.pending.contains(&(1, 100)));
    }

    #[test]
    fn polling_during_drain_rearms_timeout_after_each_output() {
        let mut checked = CheckedSession {
            readiness: OutputReadiness::new(Logger::new(|_| Ok(()))),
            session: Box::new(DrainOutputSession(Some(AccessUnit {
                bytes: vec![1],
                sequence: 1,
                timestamp_ns: 100,
                keyframe: true,
                after_reference_invalidation: false,
                pyrowave: None,
            }))),
            codec: Codec::H264,
            first: true,
            pending: VecDeque::new(),
            stalled_since: None,
            capacity_blocked: false,
            draining: false,
        };

        for sequence in 1..=2 {
            assert!(matches!(
                checked.submit(frame(sequence)).unwrap(),
                SubmitResult::Accepted
            ));
        }
        assert!(matches!(checked.drain().unwrap(), DrainResult::Output(_)));
        assert_eq!(checked.pending.len(), 1);
        assert!(checked.stalled_since.is_some());
        checked.stalled_since = Some(Instant::now() - OUTPUT_PROGRESS_TIMEOUT);
        assert_eq!(
            checked.poll().unwrap_err().kind(),
            EncoderErrorKind::Interrupted
        );
    }

    #[test]
    fn drain_pending_without_accepted_frames_has_a_bounded_deadline() {
        let mut checked = CheckedSession {
            readiness: OutputReadiness::new(Logger::new(|_| Ok(()))),
            session: Box::new(DrainOutputSession(None)),
            codec: Codec::H264,
            first: true,
            pending: VecDeque::new(),
            stalled_since: None,
            capacity_blocked: false,
            draining: false,
        };

        assert!(matches!(checked.drain().unwrap(), DrainResult::Pending));
        assert!(checked.stalled_since.is_some());
        checked.stalled_since = Some(Instant::now() - OUTPUT_PROGRESS_TIMEOUT);
        let error = checked.drain().unwrap_err();
        assert_eq!(error.kind(), EncoderErrorKind::Interrupted);
        assert!(error.reason().contains("did not complete draining"));
    }

    #[test]
    fn polling_after_completed_drain_does_not_restart_the_drain_watchdog() {
        let mut checked = CheckedSession {
            readiness: OutputReadiness::new(Logger::new(|_| Ok(()))),
            session: Box::new(SilentDropSession),
            codec: Codec::H264,
            first: true,
            pending: VecDeque::new(),
            stalled_since: None,
            capacity_blocked: false,
            draining: false,
        };

        assert!(matches!(checked.drain().unwrap(), DrainResult::Complete));
        assert!(!checked.draining);
        checked.stalled_since = Some(Instant::now() - OUTPUT_PROGRESS_TIMEOUT);
        assert!(checked.poll().unwrap().is_none());
        assert!(checked.stalled_since.is_none());
        assert!(matches!(checked.drain().unwrap(), DrainResult::Complete));
    }

    #[test]
    fn full_accepted_frame_queue_without_output_fails_after_progress_deadline() {
        let mut checked = CheckedSession {
            readiness: OutputReadiness::new(Logger::new(|_| Ok(()))),
            session: Box::new(SilentDropSession),
            codec: Codec::H264,
            first: true,
            pending: VecDeque::new(),
            stalled_since: None,
            capacity_blocked: false,
            draining: false,
        };

        for sequence in 1..=MAX_IN_FLIGHT_FRAMES {
            assert!(matches!(
                checked.submit(frame(sequence as u64)).unwrap(),
                SubmitResult::Accepted
            ));
        }
        assert_eq!(checked.pending.len(), MAX_IN_FLIGHT_FRAMES);
        assert!(checked.stalled_since.is_some());
        assert!(checked.capacity_blocked);
        assert!(matches!(
            checked.submit(frame(MAX_IN_FLIGHT_FRAMES as u64 + 1)).unwrap(),
            SubmitResult::Busy(returned) if returned.sequence() == MAX_IN_FLIGHT_FRAMES as u64 + 1
        ));
        assert!(checked.stalled_since.is_some());
        assert!(checked.capacity_blocked);
        checked.stalled_since = Some(Instant::now() - OUTPUT_PROGRESS_TIMEOUT);

        let error = checked.poll().unwrap_err();
        assert_eq!(error.kind(), EncoderErrorKind::Interrupted);
        assert!(
            error
                .reason()
                .contains("no output after its accepted frame became due")
        );
        assert_eq!(checked.pending.len(), MAX_IN_FLIGHT_FRAMES);
    }

    #[test]
    fn one_outstanding_frame_without_backpressure_does_not_timeout() {
        let mut checked = CheckedSession {
            readiness: OutputReadiness::new(Logger::new(|_| Ok(()))),
            session: Box::new(SilentDropSession),
            codec: Codec::H264,
            first: true,
            pending: VecDeque::new(),
            stalled_since: None,
            capacity_blocked: false,
            draining: false,
        };

        assert!(matches!(
            checked.submit(frame(1)).unwrap(),
            SubmitResult::Accepted
        ));
        assert!(checked.poll().unwrap().is_none());
        assert!(checked.stalled_since.is_none());
        assert_eq!(checked.pending.len(), 1);
    }

    #[test]
    fn unready_busy_input_does_not_start_output_watchdog_before_output_is_due() {
        let mut checked = CheckedSession {
            readiness: OutputReadiness::new(Logger::new(|_| Ok(()))),
            session: Box::new(AcceptThenBusySession {
                accepted: false,
                output_due: false,
            }),
            codec: Codec::H264,
            first: true,
            pending: VecDeque::new(),
            stalled_since: None,
            capacity_blocked: false,
            draining: false,
        };

        assert!(matches!(
            checked.submit(frame(1)).unwrap(),
            SubmitResult::Accepted
        ));
        assert!(matches!(
            checked.submit(frame(2)).unwrap(),
            SubmitResult::Busy(_)
        ));
        checked.stalled_since = Some(Instant::now() - OUTPUT_PROGRESS_TIMEOUT);
        assert!(checked.poll().unwrap().is_none());
        assert!(checked.stalled_since.is_none());
        assert_eq!(checked.pending.len(), 1);
    }

    #[test]
    fn busy_submission_with_outstanding_frame_arms_progress_timeout() {
        let mut checked = CheckedSession {
            readiness: OutputReadiness::new(Logger::new(|_| Ok(()))),
            session: Box::new(AcceptThenBusySession {
                accepted: false,
                output_due: true,
            }),
            codec: Codec::H264,
            first: true,
            pending: VecDeque::new(),
            stalled_since: None,
            capacity_blocked: false,
            draining: false,
        };

        assert!(matches!(
            checked.submit(frame(1)).unwrap(),
            SubmitResult::Accepted
        ));
        assert!(checked.stalled_since.is_none());
        assert!(matches!(
            checked.submit(frame(2)).unwrap(),
            SubmitResult::Busy(_)
        ));
        assert!(checked.poll().unwrap().is_none());
        assert!(checked.stalled_since.is_some());
        checked.stalled_since = Some(Instant::now() - OUTPUT_PROGRESS_TIMEOUT);

        let error = checked.poll().unwrap_err();
        assert_eq!(error.kind(), EncoderErrorKind::Interrupted);
        assert_eq!(checked.pending.len(), 1);
    }

    #[test]
    fn output_progress_after_deadline_is_checked_before_stall_failure() {
        let mut checked = CheckedSession {
            readiness: OutputReadiness::new(Logger::new(|_| Ok(()))),
            session: Box::new(ReadySession(Some(AccessUnit {
                bytes: vec![1],
                sequence: 1,
                timestamp_ns: 100,
                keyframe: true,
                after_reference_invalidation: false,
                pyrowave: None,
            }))),
            codec: Codec::H264,
            first: true,
            pending: VecDeque::new(),
            stalled_since: None,
            capacity_blocked: false,
            draining: false,
        };

        assert!(matches!(
            checked.submit(frame(1)).unwrap(),
            SubmitResult::Accepted
        ));
        checked.stalled_since = Some(Instant::now() - OUTPUT_PROGRESS_TIMEOUT);

        let output = checked
            .poll()
            .unwrap()
            .expect("matching output is checked before the timeout");
        assert_eq!((output.sequence, output.timestamp_ns), (1, 100));
        assert!(checked.pending.is_empty());
        assert!(checked.stalled_since.is_none());
    }
}

#[cfg(test)]
mod discovery_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    struct SlowCatalog {
        calls: AtomicUsize,
        entered: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl EncoderProvider for SlowCatalog {
        fn enumerate(&self) -> EncoderResult<Vec<EncoderCandidate>> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.entered.send(()).unwrap();
                let _ = self
                    .release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3));
            }
            Ok(Vec::new())
        }
        fn probe(&self, _: &str, _: &EncoderConfig, _: &ProviderContext) -> EncoderResult<()> {
            unreachable!()
        }
        fn open(
            &self,
            _: &str,
            _: &EncoderConfig,
            _: &ProviderContext,
        ) -> EncoderResult<Box<dyn EncoderSession>> {
            unreachable!()
        }
    }

    #[test]
    fn timed_out_discovery_is_reused_until_it_finishes() {
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let encoder = Arc::new(SlowCatalog {
            calls: AtomicUsize::new(0),
            entered: entered_tx,
            release: Mutex::new(release_rx),
        });
        let mut registry = EncoderRegistry::default();
        registry.add("slow", encoder.clone(), Logger::new(|_| Ok(())));
        let provider = &registry.providers[0];
        assert_eq!(
            enumerate_with_timeout(provider, Duration::from_millis(30))
                .unwrap_err()
                .kind(),
            EncoderErrorKind::Interrupted
        );
        entered.recv_timeout(Duration::from_secs(1)).unwrap();
        for _ in 0..3 {
            assert_eq!(
                enumerate_with_timeout(provider, Duration::from_millis(10))
                    .unwrap_err()
                    .kind(),
                EncoderErrorKind::Interrupted
            );
        }
        assert_eq!(encoder.calls.load(Ordering::SeqCst), 1);
        release.send(()).unwrap();
        assert!(
            enumerate_with_timeout(provider, Duration::from_secs(1))
                .unwrap()
                .is_empty()
        );
        assert!(
            enumerate_with_timeout(provider, Duration::from_secs(1))
                .unwrap()
                .is_empty()
        );
        assert_eq!(encoder.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn rebuilt_registry_can_replace_one_stalled_provider_without_unbounded_calls() {
        let (entered_tx, entered) = mpsc::channel();
        let (release_one, release_one_rx) = mpsc::channel();
        let first = Arc::new(SlowCatalog {
            calls: AtomicUsize::new(0),
            entered: entered_tx.clone(),
            release: Mutex::new(release_one_rx),
        });
        let mut original = EncoderRegistry::default();
        original.add_configured(
            "discovery-replacement-test",
            first.clone(),
            Logger::new(|_| Ok(())),
        );
        assert!(enumerate_with_timeout(&original.providers[0], Duration::from_millis(20)).is_err());
        entered.recv_timeout(Duration::from_secs(1)).unwrap();

        // A different, healthy instance with the same identity gets its own
        // opportunity and cannot receive the old instance's catalog.
        let (_, unused_rx) = mpsc::channel();
        let replacement = Arc::new(SlowCatalog {
            calls: AtomicUsize::new(1),
            entered: entered_tx.clone(),
            release: Mutex::new(unused_rx),
        });
        let mut rebuilt = EncoderRegistry::default();
        rebuilt.add_configured(
            "discovery-replacement-test",
            replacement.clone(),
            Logger::new(|_| Ok(())),
        );
        assert!(enumerate_with_timeout(&rebuilt.providers[0], Duration::from_secs(1)).is_ok());
        assert_eq!(replacement.calls.load(Ordering::SeqCst), 2);

        // A second hanging instance fills the provider's bounded allotment.
        let (release_two, release_two_rx) = mpsc::channel();
        let second = Arc::new(SlowCatalog {
            calls: AtomicUsize::new(0),
            entered: entered_tx.clone(),
            release: Mutex::new(release_two_rx),
        });
        let mut rebuilt_again = EncoderRegistry::default();
        rebuilt_again.add_configured(
            "discovery-replacement-test",
            second.clone(),
            Logger::new(|_| Ok(())),
        );
        assert!(
            enumerate_with_timeout(&rebuilt_again.providers[0], Duration::from_millis(20)).is_err()
        );
        entered.recv_timeout(Duration::from_secs(1)).unwrap();
        for _ in 0..4 {
            let (_, unused_rx) = mpsc::channel();
            let next = Arc::new(SlowCatalog {
                calls: AtomicUsize::new(1),
                entered: entered_tx.clone(),
                release: Mutex::new(unused_rx),
            });
            let mut next_registry = EncoderRegistry::default();
            next_registry.add_configured(
                "discovery-replacement-test",
                next.clone(),
                Logger::new(|_| Ok(())),
            );
            assert!(
                enumerate_with_timeout(&next_registry.providers[0], Duration::from_millis(20))
                    .is_err()
            );
            assert_eq!(next.calls.load(Ordering::SeqCst), 1);
        }
        let (_, unused_rx) = mpsc::channel();
        let healthy = Arc::new(SlowCatalog {
            calls: AtomicUsize::new(1),
            entered: entered_tx,
            release: Mutex::new(unused_rx),
        });
        rebuilt_again.add_builtin("healthy-core", healthy.clone(), Logger::new(|_| Ok(())));
        assert!(
            enumerate_with_timeout(&rebuilt_again.providers[1], Duration::from_secs(1)).is_ok()
        );
        assert_eq!(healthy.calls.load(Ordering::SeqCst), 2);
        release_one.send(()).unwrap();
        release_two.send(()).unwrap();
        assert!(enumerate_with_timeout(&original.providers[0], Duration::from_secs(1)).is_ok());
        assert!(
            enumerate_with_timeout(&rebuilt_again.providers[0], Duration::from_secs(1)).is_ok()
        );
    }

    #[test]
    fn regular_discovery_exhaustion_keeps_reserved_builtin_capacity() {
        let mut budget = CatalogBudget::default();
        for i in 0..MAX_PENDING_REGULAR_CATALOGS {
            budget
                .reserve(false, &CatalogKey::Configured(format!("fixture-{i}")))
                .unwrap();
        }
        assert!(
            budget
                .reserve(false, &CatalogKey::Configured("another-regular".into()))
                .is_err()
        );
        assert!(
            budget
                .reserve(true, &CatalogKey::Builtin("trusted-builtin".into()))
                .is_ok()
        );
    }

    #[test]
    fn concurrent_healthy_configured_instances_wait_for_shared_capacity() {
        struct Delayed(Arc<AtomicUsize>);
        impl EncoderProvider for Delayed {
            fn enumerate(&self) -> DiscoveryResult {
                self.0.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(40));
                Ok(Vec::new())
            }
            fn probe(&self, _: &str, _: &EncoderConfig, _: &ProviderContext) -> EncoderResult<()> {
                unreachable!()
            }
            fn open(
                &self,
                _: &str,
                _: &EncoderConfig,
                _: &ProviderContext,
            ) -> EncoderResult<Box<dyn EncoderSession>> {
                unreachable!()
            }
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(4));
        std::thread::scope(|scope| {
            let mut joins = Vec::new();
            for _ in 0..4 {
                let calls = calls.clone();
                let barrier = barrier.clone();
                joins.push(scope.spawn(move || {
                    let mut registry = EncoderRegistry::default();
                    registry.add_configured(
                        "concurrent-healthy-test",
                        Arc::new(Delayed(calls)),
                        Logger::new(|_| Ok(())),
                    );
                    barrier.wait();
                    enumerate_with_timeout(&registry.providers[0], Duration::from_secs(1))
                }));
            }
            for join in joins {
                assert!(join.join().unwrap().is_ok());
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }
}
