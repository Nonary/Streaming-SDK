//! Freeze stream metadata and a group of trusted hook factories for each
//! PLAY. No broker calls run on the media path or under the session lock.
use super::{negotiation::Config, settings::StreamSettings};
use crate::Pairing;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Instant;
use streaming_host_sdk::{
    audio::AudioHooks,
    encoder::{Codec, EncoderHooks},
    lifecycle::ProviderContext,
    session::{
        ApplicationPhase, CaptureFrame, Phase, SessionEvent, StreamHooks, StreamInfo, StreamPlan,
    },
    stream::{CaptureHooks, FeedbackHooks, InputHooks},
};

use streaming_security::callbacks::{Callback, Callbacks};

#[derive(Clone)]
struct StreamRegistration {
    factory: Arc<dyn StreamHooks>,
    callbacks: Callbacks,
}

impl StreamRegistration {
    fn trusted(factory: Arc<dyn StreamHooks>, owner: &str, points: &[Callback]) -> Self {
        Self {
            factory,
            callbacks: Callbacks::new(owner, points).expect("valid host callback list"),
        }
    }
}

mod color;
mod controls;
#[cfg(test)]
mod fixture;
mod preferences;
mod processing;
pub(super) mod targets;
pub(crate) use processing::Leased;
#[cfg(any(target_os = "linux", windows))]
mod cpu;
#[cfg(any(windows, all(test, target_os = "linux")))]
mod desktop;
mod events;
#[cfg(any(target_os = "linux", windows))]
mod graph;
#[cfg(any(target_os = "linux", windows))]
mod media_sources;
use events::Listeners;
pub(super) use events::Watch;
#[cfg(any(target_os = "linux", windows))]
pub use graph::SessionPlugins;

#[cfg(windows)]
pub(super) use streaming_host_sdk::application::windows::{
    ClientDesktopFactory, DesktopLaunch, DesktopWorker, JobLimiter,
};
pub use streaming_host_sdk::session::ClientFeature;

#[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
type ControllerPcm = Arc<dyn Fn(streaming_host_input_devices::usbip::SessionPcm) + Send + Sync>;

type DeviceStatus = Arc<dyn Fn(&str) -> &'static str + Send + Sync>;

#[derive(Clone)]
struct FeatureRegistration {
    declaration: ClientFeature,
    status: Option<DeviceStatus>,
    callbacks: Callbacks,
}

impl FeatureRegistration {
    fn probe(&self, device: Option<&str>) -> Option<&'static str> {
        let point = if self.status.is_some() {
            Callback::DeviceStatus
        } else {
            Callback::Capability
        };
        if !self.callbacks.permits(point) {
            return None;
        }
        let result = catch_unwind(AssertUnwindSafe(|| match &self.status {
            Some(status) => Some(status(device?)),
            None => (self.declaration.capability)(),
        }))
        .ok()
        .flatten();
        result.filter(|_| self.callbacks.permits(point))
    }
}

#[derive(Clone, Default)]
pub(crate) struct Extensions {
    pub(super) viewer: Option<super::library::Viewer>,
    #[cfg(any(windows, target_os = "linux"))]
    pub(super) local_video: std::sync::Arc<std::sync::Mutex<Option<super::worker::HostedVideo>>>,
    #[cfg(target_os = "linux")]
    pub(super) linux_desktop: Option<super::linux_desktop::Desktop>,
    #[cfg(any(target_os = "linux", windows))]
    media_sources: media_sources::Sources,
    #[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
    pub(super) controller_pcm: Option<ControllerPcm>,
    pub(super) managed_desktop: bool,
    #[cfg(any(windows, target_os = "linux", test))]
    pub(crate) broker: Option<Arc<super::worker::Broker>>,
    #[cfg(windows)]
    pub(super) remote_output: Option<crate::capture::CaptureOutput>,
    features: Vec<FeatureRegistration>,
    targets: Vec<targets::Offer>,
    pub(crate) parallel: Option<streaming_host_sdk::session::ExclusiveLaunch>,
    #[cfg(windows)]
    pub(super) job_limiter: Option<JobLimiter>,
    native: Arc<Vec<StreamRegistration>>,
    gamepads: Option<Arc<dyn StreamHooks>>,
    #[cfg(any(windows, test))]
    gamepad_environment: &'static [(&'static str, &'static str)],
    #[cfg(windows)]
    pub(super) desktop_launch: Option<DesktopLaunch>,
    #[cfg(windows)]
    pub(super) launch_options: streaming_host_sdk::application::windows::DesktopLaunchOptions,
    #[cfg(windows)]
    pub(super) desktops: Option<ClientDesktopFactory>,
    #[cfg(windows)]
    pub(super) worker: Option<DesktopWorker>,
    #[cfg(any(windows, all(test, target_os = "linux")))]
    session_audio: bool,
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(super) worker_audio_budget: Option<std::time::Duration>,
    listeners: Listeners,
    #[cfg(all(test, target_os = "linux"))]
    pub(super) test_frame_plan: bool,
    #[cfg(all(test, target_os = "linux"))]
    pub(super) test_synthetic_desktop: bool,
    #[cfg(all(test, target_os = "linux"))]
    pub(super) test_first_encoder: Option<Arc<std::sync::OnceLock<String>>>,
}

#[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
impl Pairing {
    /// Supply controller audio from the embedding application instead of
    /// native USB playback. Called for each negotiated input provider. Move
    /// the handle to the audio producer and return promptly. Handles expire
    /// on disconnect or loss of permission and never follow another player.
    pub fn with_controller_pcm(
        mut self,
        open: impl Fn(streaming_host_input_devices::usbip::SessionPcm) + Send + Sync + 'static,
    ) -> Self {
        self.extensions.controller_pcm = Some(Arc::new(open));
        self
    }
}

#[cfg(all(test, target_os = "linux"))]
impl Pairing {
    /// No desktop or input devices for the encrypted transport fixture.
    pub(crate) fn with_synthetic_desktop(mut self) -> Self {
        self.extensions.test_synthetic_desktop = true;
        self
    }

    /// Observe the backend that actually produced the synthetic IDR.
    pub(crate) fn with_test_playback(
        mut self,
        tint: bool,
        first_encoder: Arc<std::sync::OnceLock<String>>,
    ) -> Self {
        self.extensions.test_frame_plan = tint;
        self.extensions.test_first_encoder = Some(first_encoder);
        self
    }
}

fn identifier(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-_".contains(&b))
}

// A versioned selector remains reserved when a provider is disabled or
// removed. Ignoring it would silently redirect an exclusive request.
pub(crate) fn selector_version(key: &str) -> Option<u16> {
    let (name, version) = key.strip_prefix("paired")?.rsplit_once('V')?;
    if key.len() > 64
        || !name.as_bytes().first()?.is_ascii_uppercase()
        || !name.bytes().all(|c| c.is_ascii_alphanumeric())
    {
        return None;
    }
    version.parse().ok()
}

impl Extensions {
    pub(crate) fn suggestions(&self, parallel_ready: bool, device: &str) -> String {
        let mut xml = String::new();
        for registration in &self.features {
            let f = &registration.declaration;
            if !parallel_ready
                && self
                    .parallel
                    .is_some_and(|b| f.exclusive.is_some_and(|x| x.namespace == b.namespace))
            {
                continue;
            }
            let value = registration.probe(Some(device));
            if let Some(cap) = value.filter(|s| identifier(s)) {
                xml.push_str(&format!(
                    r#"<Feature provider="{}" id="{}" client="{}" version="{}" capability="{cap}"/>"#,
                    f.provider, f.feature, f.client, f.version,
                ));
            }
        }
        for offer in &self.targets {
            offer.advertise(&mut xml);
        }
        if xml.is_empty() {
            xml
        } else {
            format!(r#"<VibeshinePlugins version="1">{xml}</VibeshinePlugins>"#)
        }
    }

    pub(crate) fn reserved_selector(&self, key: &str) -> bool {
        self.features
            .iter()
            .filter_map(|f| f.declaration.exclusive)
            .any(|b| b.selector == key)
            || self.has_selector(key)
    }

    #[cfg(any(windows, target_os = "linux", test))]
    pub(super) fn worker_target(
        &self,
        owner: &str,
        namespace: &str,
    ) -> Option<(ClientFeature, Callbacks)> {
        self.features
            .iter()
            .find(|f| {
                f.declaration.provider == owner
                    && f.declaration
                        .exclusive
                        .is_some_and(|b| b.namespace == namespace)
                    && f.callbacks.permits(Callback::Capability)
            })
            .map(|f| (f.declaration, f.callbacks.clone()))
    }

    /// Resolve local probes outside the slot lock.
    pub(crate) fn exclusive(
        &self,
        fields: &super::compatibility::Fields<'_>,
    ) -> Result<bool, crate::pairing::Failure> {
        let mut requested = false;
        for (key, value) in fields {
            if selector_version(key).is_none() {
                continue;
            }
            if requested
                || !identifier(value)
                || !(self.resolves(key, value)
                    || self.features.iter().any(|feature| {
                        feature
                            .declaration
                            .exclusive
                            .is_some_and(|b| b.selector == key.as_ref())
                            && feature.probe(None) == Some(value.as_ref())
                    }))
            {
                return Err(crate::pairing::Failure::StreamTargetUnavailable(
                    "This host does not provide the requested application target",
                ));
            }
            requested = true;
        }
        Ok(requested)
    }
}

impl Pairing {
    /// Bind an exclusive selector to its own reservation and media channel.
    pub fn with_parallel_target(self, feature: ClientFeature) -> Result<Self, crate::Error> {
        if self.extensions.parallel.is_some() {
            return Err("A parallel target is already registered".into());
        }
        let binding = feature
            .exclusive
            .ok_or("Parallel targets require an exclusive binding")?;
        let mut pairing = self.with_client_feature(feature)?;
        pairing.extensions.parallel = Some(binding);
        Ok(pairing)
    }

    pub fn has_parallel_target(&self) -> bool {
        self.extensions.parallel.is_some()
    }

    /// A read-only feature visible to the authenticated device with launch
    /// grants. It cannot bind a selector or override admission policy.
    pub fn with_device_status(
        self,
        feature: ClientFeature,
        status: impl Fn(&str) -> &'static str + Send + Sync + 'static,
    ) -> Result<Self, crate::Error> {
        if feature.exclusive.is_some() {
            return Err("Device status cannot grant a launch route".into());
        }
        let callbacks = Callbacks::new(feature.provider, &[Callback::DeviceStatus])?;
        self.install_feature(feature, Some(Arc::new(status)), callbacks)
    }

    pub fn with_client_feature(self, feature: ClientFeature) -> Result<Self, crate::Error> {
        let callbacks = Callbacks::new(feature.provider, &[Callback::Capability])?;
        self.with_mediated_client_feature(feature, callbacks)
    }

    pub fn with_mediated_client_feature(
        self,
        feature: ClientFeature,
        callbacks: Callbacks,
    ) -> Result<Self, crate::Error> {
        self.install_feature(feature, None, callbacks)
    }

    fn install_feature(
        mut self,
        feature: ClientFeature,
        status: Option<DeviceStatus>,
        callbacks: Callbacks,
    ) -> Result<Self, crate::Error> {
        if let Some(binding) = feature.exclusive {
            let valid_namespace =
                binding
                    .namespace
                    .rsplit_once("-v")
                    .is_some_and(|(name, version)| {
                        identifier(name) && version == feature.version.to_string()
                    });
            if self.extensions.is_target(binding.namespace)
                || self.extensions.has_selector(binding.selector)
                || !valid_namespace
                || !identifier(binding.namespace)
                || selector_version(binding.selector) != Some(feature.version)
                || self
                    .extensions
                    .features
                    .iter()
                    .filter_map(|f| f.declaration.exclusive)
                    .any(|b| b.namespace == binding.namespace || b.selector == binding.selector)
            {
                return Err("Invalid or duplicate exclusive application binding".into());
            }
        }
        let features = &mut self.extensions.features;
        if features.len() + self.extensions.targets.len() >= 16
            || self
                .extensions
                .targets
                .iter()
                .any(|o| o.feature == feature.feature)
            || feature.version == 0
            || ![feature.provider, feature.feature, feature.client]
                .into_iter()
                .all(identifier)
            || features
                .iter()
                .any(|f| f.declaration.feature == feature.feature)
        {
            return Err("Invalid or duplicate client feature".into());
        }
        features.push(FeatureRegistration {
            declaration: feature,
            status,
            callbacks,
        });
        Ok(self)
    }

    /// Request a best-effort endpoint check before the first worker launch.
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub fn with_worker_audio_budget(mut self, budget: std::time::Duration) -> Self {
        self.extensions.worker_audio_budget = Some(budget);
        self
    }

    /// Require a verified render endpoint on non-console Windows desktops.
    #[cfg(windows)]
    pub fn with_windows_session_audio(mut self) -> Self {
        self.extensions.session_audio = true;
        self
    }

    /// Install a trusted factory for all new Moonlight providers. Earlier
    /// registrations wrap later ones. Reopens build fresh, local hook stacks.
    pub fn with_stream_hooks(self, hooks: impl StreamHooks) -> Self {
        let owner = format!("builtin:stream-{}", self.extensions.native.len());
        let callbacks = Callbacks::new(owner, &Callback::STREAM).expect("valid host callback list");
        self.with_mediated_stream_hooks(hooks, callbacks)
    }

    /// The host selects the permitted entry points and retains a clone for
    /// revocation. In-process hooks still require full native trust.
    pub fn with_mediated_stream_hooks(
        mut self,
        hooks: impl StreamHooks,
        callbacks: Callbacks,
    ) -> Self {
        Arc::make_mut(&mut self.extensions.native).push(StreamRegistration {
            factory: Arc::new(hooks),
            callbacks,
        });
        self
    }
}

impl Extensions {
    #[cfg(any(windows, test))]
    pub(super) fn replaces_gamepads(&self) -> bool {
        #[cfg(windows)]
        if self.desktops.is_some() {
            return true;
        }
        self.gamepads.is_some()
    }

    #[cfg(any(windows, test))]
    pub(super) fn gamepad_environment(
        &self,
        session: Option<&crate::client::stream::Session>,
    ) -> &'static [(&'static str, &'static str)] {
        if session.is_some_and(|s| s.controller_allowed()) {
            self.gamepad_environment
        } else {
            &[]
        }
    }

    // The session belongs to this PLAY's verified reservation. Use the same
    // certificate fingerprint as the device list and the host's assigned
    // channel. These selectors stay out of the worker's StreamInfo.
    fn subject(
        &self,
        session: &crate::client::stream::Session,
        primary: bool,
    ) -> streaming_security::session::Subject {
        use super::remote::Role;
        if session.client.id.is_empty() {
            return Default::default();
        }
        let seat = match session.remote {
            Some(Role::Monitor(monitor)) => format!("monitor-{}", monitor.slot),
            Some(Role::Input) => "input".into(),
            None if session.input_only => "input".into(),
            None if self.managed_desktop => "managed".into(),
            None if session.parallel_display => "parallel".into(),
            None if primary => "primary".into(),
            None => "viewer".into(),
        };
        streaming_security::session::Subject {
            client: Some(session.client.id.clone()),
            seat: Some(seat),
        }
    }

    pub(super) fn for_connection(
        &self,
        pairing: &Arc<Pairing>,
        session: Option<&Arc<crate::client::stream::Session>>,
        primary: bool,
    ) -> Self {
        let mut scoped = self.clone();
        #[cfg(any(target_os = "linux", windows))]
        {
            scoped.listeners.connection = session.map(Arc::downgrade).unwrap_or_default();
        }
        scoped.listeners.subject = session
            .map(|session| self.subject(session, primary))
            .unwrap_or_default();
        // CURRENT has one active and one retained slot for the primary
        // game. Other connections still run their plans and event hooks.
        #[cfg(any(target_os = "linux", windows))]
        if !primary {
            scoped.listeners.monitor = None;
        }
        if let Some(session) = session {
            #[cfg(windows)]
            if let Some(factory) = &self.desktops {
                let desktop = session
                    .desktop
                    .get_or_init(|| factory(&session.client.uuid(), &session.client.name));
                scoped.worker = Some(desktop.worker.clone());
                scoped.job_limiter = Some(desktop.limiter.clone());
                scoped.gamepads = Some(desktop.gamepads.clone());
                Arc::make_mut(&mut scoped.native).push(StreamRegistration::trusted(
                    desktop.preparation.clone(),
                    "builtin:desktop",
                    &Callback::STREAM,
                ));
            }
            if pairing.protocol.has_controls() {
                pairing.protocol.actions.prepare(pairing);
            }
            if let Some(listener) = session.protocol_listener() {
                scoped.listeners.add(listener, &pairing.protocol.logger);
            }
            if let Some(listener) = session.application_listener(pairing) {
                scoped.listeners.add(listener, &pairing.protocol.logger);
            }
            if let Some(listener) = session.listener(pairing) {
                scoped.listeners.add(listener, &pairing.protocol.logger);
            }
        }
        scoped
    }
    pub(super) fn begin(
        &self,
        config: Config,
        settings: &StreamSettings,
        app_id: u32,
        retained: Option<u64>,
        deadline: Instant,
    ) -> (Bindings, Watch) {
        if self.native.is_empty() && self.gamepads.is_none() && !self.listeners.needs_watch() {
            return Default::default();
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let generation = NEXT.fetch_add(1, Ordering::Relaxed);
        let (codec, chroma, bit_depth) = match config.pyrowave {
            Some(wire) => (Codec::PyroWave, wire.chroma, wire.bit_depth),
            None => (
                config.video.codec,
                config.video.chroma,
                config.video.bit_depth,
            ),
        };
        let info = StreamInfo {
            session_id: retained.unwrap_or(generation),
            generation,
            resuming: retained.is_some(),
            app_id,
            width: config.mode.width,
            height: config.mode.height,
            fps: config.encoding_fps(),
            bitrate_bps: config.bitrate_bps,
            codec,
            bit_depth,
            chroma,
            hdr_requested: config.hdr_requested,
            audio: settings.audio,
            audio_duration_ms: config.audio_duration_ms,
            controller: settings.controller,
            haptics_pcm: config.haptics_pcm,
        };
        let (plan, color, processing, watch) = self.listeners.prepare(info, deadline);
        #[cfg(any(target_os = "linux", windows))]
        let media_source = self.media_sources.begin(&info);
        // A report-only graph needs a gate too. Before queuing the first
        // desktop report, bind it to this exact PLAY's retirement path.
        #[cfg(windows)]
        let media_source = media_source.or_else(|| {
            (processing.captures.enabled()
                || processing.observations.enabled()
                || processing.pcm_filter.enabled()
                || processing.pcm.enabled()
                || processing.pads.enabled()
                || processing.haptics.enabled())
            .then(|| Arc::new(media_sources::Source::new()))
        });
        #[cfg(any(target_os = "linux", windows))]
        let watch = watch.with_media_source(media_source.clone());
        let bound = Bound {
            #[cfg(any(target_os = "linux", windows))]
            media_source,
            info,
            native: self.native.clone(),
            gamepads: self.gamepads.as_ref().map(|factory| {
                StreamRegistration::trusted(
                    factory.clone(),
                    "builtin:controller",
                    &[Callback::Input, Callback::Feedback],
                )
            }),
            listeners: self.listeners.clone(),
            color,
            processing,
            plan,
        };
        (
            Bindings {
                #[cfg(windows)]
                session_audio: self.session_audio,
                bound: Some(Arc::new(bound)),
                ..Default::default()
            },
            watch,
        )
    }
}

#[derive(Clone, Default)]
pub(crate) struct Bindings {
    #[cfg(target_os = "linux")]
    pub(super) linux_desktop: Option<super::linux_desktop::Desktop>,
    pub(super) connection_id: Option<u64>,
    bound: Option<Arc<Bound>>,
    #[cfg(target_os = "macos")]
    pub(super) controller_pcm: Option<ControllerPcm>,
    #[cfg(any(windows, target_os = "macos"))]
    pub(super) desktop_input: super::input::DesktopInput,
    #[cfg(windows)]
    pub(super) session_audio: bool,
    pub(super) client: Option<Arc<crate::client::stream::Session>>,
    pub(super) activity: Option<crate::activity::Lease>,
}

struct Bound {
    #[cfg(any(target_os = "linux", windows))]
    media_source: Option<Arc<media_sources::Source>>,
    listeners: Listeners,
    info: StreamInfo,
    native: Arc<Vec<StreamRegistration>>,
    gamepads: Option<StreamRegistration>,
    color: Option<Leased<streaming_host_sdk::session::ColorMatrix>>,
    processing: processing::Plans,
    plan: StreamPlan,
}

impl Bindings {
    pub(super) fn filter_feedback(
        &self,
        messages: &mut Vec<streaming_host_sdk::stream::GamepadFeedback>,
    ) {
        if let Some(session) = &self.client
            && session.client.profile.suppress_rumble
        {
            messages.retain(|m| {
                !matches!(
                    m.effect,
                    streaming_host_sdk::stream::GamepadEffect::Rumble { .. }
                )
            });
        }
    }

    #[cfg(any(target_os = "linux", windows))]
    pub(super) fn virtual_mode(&self, mode: super::Mode) -> streaming_host_display_engine::Mode {
        let plan = self.client.as_ref().and_then(|s| s.plan.as_ref());
        super::compatibility::display_mode(
            mode,
            plan.map(crate::client::stream::Plan::virtual_mode),
        )
    }

    #[cfg(any(target_os = "linux", windows))]
    pub(super) fn base_display_mode(
        &self,
        mode: super::Mode,
    ) -> streaming_host_display_engine::Mode {
        let plan = self.client.as_ref().and_then(|s| s.plan.as_ref());
        super::compatibility::display_mode(mode, plan.map(|p| p.display))
    }

    fn install<H: Default>(
        &self,
        context: &ProviderContext,
        points: &[Callback],
        configure: impl Fn(&dyn StreamHooks, &StreamInfo, &ProviderContext, &mut H),
        mut append: impl FnMut(H, &Callbacks),
    ) {
        let Some(bound) = &self.bound else { return };
        for StreamRegistration { factory, callbacks } in bound.native.iter() {
            if !points.iter().any(|point| callbacks.permits(*point)) {
                continue;
            }
            // Do not publish a partially constructed group. The provider
            // scope still owns all registered cleanup steps.
            let result = catch_unwind(AssertUnwindSafe(|| {
                let mut group = H::default();
                configure(factory.as_ref(), &bound.info, context, &mut group);
                group
            }));
            match result {
                Ok(group) => append(group, callbacks),
                Err(_) => {
                    let _ = context.logger().log_warning(
                        "A stream hook group could not be installed",
                        "The trusted hook factory panicked during initialization",
                        "The provider continues with the other configured hooks",
                    );
                }
            }
        }
    }

    #[cfg(windows)]
    fn controller_context(&self, context: &ProviderContext) -> ProviderContext {
        let hint = self
            .client
            .as_ref()
            .filter(|s| s.controller_enabled && s.controller_allowed())
            .map(|s| s.windows_gamepad.player_one_hint())
            .unwrap_or_default();
        context.clone().with_gamepad(hint)
    }

    pub(super) fn application(
        &self,
        context: &ProviderContext,
    ) -> impl FnMut(ApplicationPhase) + '_ {
        #[cfg(windows)]
        let context = &self.controller_context(context);
        self.install(
            context,
            &[Callback::Application],
            |factory, info, context, _: &mut ()| factory.application(info, context),
            |(), _| {},
        );
        let mut last = None;
        move |phase| {
            if let Some(bound) = &self.bound
                && last != Some(phase)
            {
                last = Some(phase);
                bound.listeners.send(SessionEvent {
                    stream: bound.info,
                    phase: Phase::Application(phase),
                });
            }
        }
    }

    pub(crate) fn capture(&self, context: &ProviderContext) -> CaptureHooks<CaptureFrame> {
        let mut hooks = CaptureHooks::default();
        #[cfg(any(target_os = "linux", windows))]
        if let Some(bound) = &self.bound {
            bound.processing.captures.attach_capture(&mut hooks);
        }
        self.install(
            context,
            &[Callback::Capture],
            |f, s, c, h| f.capture(s, c, h),
            |group, callbacks| callbacks.append(Callback::Capture, &mut hooks, group),
        );
        hooks
    }

    pub(super) fn prefer_encoder(&self) -> Option<&str> {
        let bound = self.bound.as_ref()?;
        bound
            .processing
            .preferences
            .active(preferences::Field::Encoder)
            .then_some(bound.plan.prefer_encoder.as_deref())
            .flatten()
    }

    pub(super) fn encoder(&self, context: &ProviderContext) -> EncoderHooks {
        let mut hooks = EncoderHooks::default();
        #[cfg(any(target_os = "linux", windows))]
        if let Some(bound) = &self.bound {
            bound.processing.observations.attach(&mut hooks);
        }
        if let Some(bound) = &self.bound
            && let Some(points) = bound.listeners.cooperative.clone()
        {
            let app = bound.info.app_id;
            if points.encoder_observe.active(&app) {
                hooks.after(move |result| {
                    if let Ok(Some(units)) = result {
                        for unit in units {
                            points.encoder_observe.publish(
                                &app,
                                &streaming_host_sdk::participation::Encoded {
                                    sequence: unit.sequence,
                                    timestamp_ns: unit.timestamp_ns,
                                    bytes: unit.bytes.len(),
                                    keyframe: unit.keyframe,
                                },
                            );
                        }
                    }
                });
            }
        }
        self.install(
            context,
            &[Callback::Encoder],
            |f, s, c, h| f.encoder(s, c, h),
            |group, callbacks| callbacks.append(Callback::Encoder, &mut hooks, group),
        );
        hooks
    }

    pub(super) fn audio(&self, context: &ProviderContext) -> AudioHooks {
        let mut hooks = AudioHooks::default();
        self.install(
            context,
            &[Callback::Audio],
            |f, s, c, h| f.audio(s, c, h),
            |group, callbacks| callbacks.append(Callback::Audio, &mut hooks, group),
        );
        hooks
    }

    pub(super) fn input(
        &self,
        context: &ProviderContext,
        #[cfg(windows)] player_one: Option<super::input::PlayerOneRoute>,
    ) -> (InputHooks, FeedbackHooks) {
        let mut input = InputHooks::default();
        let mut feedback = FeedbackHooks::default();
        // Feedback flows out of the nested provider calls. Observe only
        // what survived the permission check and all attenuation.
        #[cfg(any(target_os = "linux", windows))]
        if let Some(bound) = &self.bound {
            bound
                .processing
                .haptics
                .attach_feedback(&mut feedback, bound.info.haptics_pcm);
        }
        self.install_controls(&mut input, &mut feedback);
        self.install(
            context,
            &[Callback::Input, Callback::Feedback],
            |f, s, c, (i, r)| f.input(s, c, i, r),
            |(apply, poll), callbacks| {
                callbacks.append(Callback::Input, &mut input, apply);
                callbacks.append(Callback::Feedback, &mut feedback, poll);
            },
        );
        if let Some(client) = self.client.clone() {
            #[cfg(target_os = "linux")]
            let system_pointer = self.linux_desktop.is_none();
            #[cfg(not(target_os = "linux"))]
            let system_pointer = true;
            if system_pointer && client.supports_pointer(crate::client::access::MOUSE) {
                client.pointers.attach(&client, context);
            }
            let enabled = client.controller_enabled;
            #[cfg(windows)]
            let mode = client.windows_gamepad;
            crate::client::input::protect_input(
                &mut input,
                &mut feedback,
                move || {
                    if client.live() {
                        client.grants()
                    } else {
                        crate::client::access::Grants(0)
                    }
                },
                context.logger().clone(),
            );
            #[cfg(any(target_os = "linux", windows))]
            if enabled && let Some(bound) = &self.bound {
                self.install_button_filter(&mut input);
                bound.processing.pads.attach_pad(&mut input);
            }
            // Both backends run inside the translated-event permission
            // check. Keep a failed replacement closed to the default route.
            if enabled {
                if let Some(bound) = &self.bound
                    && let Some(StreamRegistration { factory, callbacks }) = &bound.gamepads
                {
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        let mut apply = InputHooks::default();
                        let mut poll = FeedbackHooks::default();
                        if callbacks.permits(Callback::Input)
                            || callbacks.permits(Callback::Feedback)
                        {
                            #[cfg(windows)]
                            let context = &self.controller_context(context);
                            factory.input(&bound.info, context, &mut apply, &mut poll);
                        }
                        (apply, poll)
                    }));
                    match result {
                        Ok((apply, poll)) => {
                            callbacks.append(Callback::Input, &mut input, apply);
                            callbacks.append(Callback::Feedback, &mut feedback, poll);
                        }
                        Err(_) => {
                            let _ = context.logger().log_warning(
                                "Controller provider could not start",
                                "The selected controller factory panicked",
                                "Controller input is unavailable on this worker. Desktop input continues",
                            );
                        }
                    }
                } else {
                    #[cfg(windows)]
                    super::input::vhf::install(
                        context,
                        mode,
                        player_one,
                        &mut input,
                        &mut feedback,
                    );
                }
            }
        }
        (input, feedback)
    }
}

#[cfg(all(test, any(target_os = "linux", windows)))]
mod tests;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod pcm_tests;
