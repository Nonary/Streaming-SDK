//! Launch verified executable bytes in an isolated process. Each host chooses
//! its own approval store and resources. No inherited environment or arbitrary
//! sandbox arguments. Native execution requires a separate, explicit entry point.
#![cfg(any(target_os = "linux", windows))]

#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
use std::{path::PathBuf, sync::Arc, time::Duration};
use streaming_host_sdk::{
    interfaces::Services,
    lifecycle::ResourceReuse,
    logging::Logger,
    privileges::{EffectiveGrants, Level, NativeApproval, WORKER_INTERFACE, WORKER_MAJOR},
    state::{StateStore, worker},
};

pub mod files;
pub mod peers;
pub mod unit;
/// Shared worker wire contracts. Client-only adapters can use these without
/// importing a host manager or enabling any host policy features.
pub mod protocol {
    pub use streaming_host_sdk::privileges::FileAction;
    pub use streaming_host_sdk::{interfaces, outcome, plugins, state};
}
mod process;
pub use process::WorkerProcess;
#[cfg(windows)]
pub mod windows {
    #[cfg(feature = "native")]
    pub use streaming_worker_windows::native_account;
    pub use streaming_worker_windows::{
        Child as SceneChild, account, eligible_user_session, open_data_file, open_package_file,
        open_package_file_with_id, open_package_files, read_package_dir, spawn_scene_checked,
    };
}

pub type Error = Box<dyn std::error::Error + Send + Sync>;
#[cfg(target_os = "linux")]
pub type Input = std::process::Stdio;
#[cfg(target_os = "linux")]
pub type Output = std::process::Stdio;
#[cfg(windows)]
pub type Input = std::io::PipeReader;
#[cfg(windows)]
pub type Output = std::io::PipeWriter;

#[derive(serde::Serialize)]
#[serde(untagged)]
pub enum Snapshot<'a> {
    Isolated(&'a EffectiveGrants),
    Native(&'a NativeApproval),
}

/// The host binds this instance to the verified executable and deployment.
/// Clones must refer to the same live approval. Only refresh may do I/O.
pub trait Supervision: Clone + Send + Sync + 'static {
    fn snapshot(&self) -> Snapshot<'_>;
    fn owner(&self) -> Option<&str> {
        None
    }
    /// The complete, application-reviewed common authority of this exact
    /// multi-library activation. Every member and its aggregate must supply
    /// identical values. By default an approval cannot host peers.
    fn unit_scope(&self) -> Option<&str> {
        None
    }
    fn active(&self) -> bool;
    fn stop(&self);
    fn confirm(&self) {}
    fn refresh(&self) -> bool {
        self.active()
    }
    fn allows(&self, interface: &str, major: u16, operation: &str) -> bool {
        self.active()
            && match self.snapshot() {
                Snapshot::Isolated(g) => g.allows(interface, major, operation),
                Snapshot::Native(g) => g.allows(interface, major, operation),
            }
    }
    fn allows_worker(&self, operation: &str) -> bool {
        self.allows(WORKER_INTERFACE, WORKER_MAJOR, operation)
    }
    /// Gate the private and one-shot protocols through the same connection
    /// identity. The service adapter still validates its concrete target.
    fn permits(&self, access: worker::Access<'_>) -> bool {
        match access {
            worker::Access::Worker(name) => self.allows_worker(name),
            worker::Access::Invoke(interface, name) => {
                interface.id != WORKER_INTERFACE
                    && self.allows(&interface.id, interface.major, name)
            }
            worker::Access::Resolve(interface) => {
                let grants = match self.snapshot() {
                    Snapshot::Isolated(g) => g.operations(),
                    Snapshot::Native(g) => g.operations(),
                };
                interface.id != WORKER_INTERFACE
                    && grants.iter().any(|op| {
                        op.interface == interface.id
                            && op.major == interface.major
                            && self.allows(&op.interface, op.major, &op.operation)
                    })
            }
        }
    }
    fn level(&self) -> Level {
        match self.snapshot() {
            Snapshot::Isolated(g) => g.level(),
            Snapshot::Native(_) => Level::Root,
        }
    }
}

#[cfg(feature = "security")]
impl Supervision for streaming_security::Mediator {
    fn owner(&self) -> Option<&str> {
        Some(&self.binding().owner)
    }
    fn unit_scope(&self) -> Option<&str> {
        Some(&self.binding().scope)
    }
    fn snapshot(&self) -> Snapshot<'_> {
        match self.grants() {
            streaming_security::Grants::Isolated(g) => Snapshot::Isolated(g),
            streaming_security::Grants::Native(g) => Snapshot::Native(g),
        }
    }
    fn active(&self) -> bool {
        self.active()
    }
    fn stop(&self) {
        self.revoke()
    }
    fn allows(&self, interface: &str, major: u16, operation: &str) -> bool {
        self.allows(interface, major, operation)
    }
}

/// A simple local approval for hosts with no external policy store.
#[derive(Clone)]
pub struct Local {
    grants: Arc<EffectiveGrants>,
    live: Arc<std::sync::atomic::AtomicBool>,
}
impl Local {
    pub fn new(grants: EffectiveGrants) -> Self {
        Self {
            grants: Arc::new(grants),
            live: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }
}
impl Supervision for Local {
    fn snapshot(&self) -> Snapshot<'_> {
        Snapshot::Isolated(&self.grants)
    }
    fn active(&self) -> bool {
        self.live.load(std::sync::atomic::Ordering::Acquire)
    }
    fn stop(&self) {
        self.live.store(false, std::sync::atomic::Ordering::Release);
    }
}

pub struct NetworkChannel {
    pub handler: Box<dyn streaming_host_sdk::network::Network>,
    pub retire: Box<dyn FnOnce() -> Option<std::io::ErrorKind> + Send>,
}

/// A snapshot for a client-side ABI adapter. Only these bytes cross the
/// boundary. No user-controlled mount points or loader paths are accepted.
pub struct ClientPlugin<'a> {
    pub library: &'a [u8],
    /// Optional host-built timing bridge. Never a second external provider.
    pub stock_vrr: Option<&'a [u8]>,
    /// Include the software rendering and SDL runtime for media providers.
    pub media: bool,
    /// A presentation preference, never the player's full command line.
    pub stats: bool,
    /// The host-built SDL facade exporting the worker's broker callbacks.
    #[cfg(windows)]
    pub sdl_proxy: Option<&'a [u8]>,
}

/// Approved local shader data for a single picture effect. No original
/// filenames or host filesystem handles are part of the worker contract.
#[derive(Clone, Copy)]
pub struct ShaderPack<'a> {
    pub data: &'a [u8],
    /// Optional translator loaded only by the confined effect.
    #[cfg(target_os = "linux")]
    pub translator: Option<&'a [u8]>,
}

impl ShaderPack<'_> {
    fn valid(self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(bytes) = self.translator
            && (!bytes.starts_with(b"\x7fELF") || bytes.len() > 32 << 20)
        {
            return false;
        }
        self.data.starts_with(b"MZ") && (64..=64 << 20).contains(&self.data.len())
    }
}

/// Restricted dispatchers can narrow a client activation, never grant
/// access to an adapter or confer any other device permission.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub enum ClientProfile {
    #[default]
    General,
    /// One approved GPU picture effect and its own optional frame copy.
    GpuEffect,
    /// Playback callbacks with a virtual SDL sink. No other media roles.
    AudioOutput,
}

/// Optional endpoints supplied by a trusted host. A grant alone never creates
/// a resource. Device endpoints are available only in the Linux launcher.
#[derive(Default)]
pub struct Resources<'a> {
    pub client_plugin: Option<ClientPlugin<'a>>,
    pub client_profile: ClientProfile,
    /// Supplied separately from the GPU choice and only for a picture worker.
    pub shader_pack: Option<ShaderPack<'a>>,
    /// Public launcher binding for a companion overlay. No launch arguments,
    /// package contents, settings or worker permissions accompany the name.
    pub overlay_launcher: Option<&'a str>,
    /// Optional SDK-built reader of four compositor timing properties.
    /// Only the dedicated client timing adapter can receive this image.
    #[cfg(target_os = "linux")]
    pub pacing_display: Option<&'a [u8]>,
    /// Single negotiated video profile for legacy Linux pacing consumers.
    /// The generic launcher never reads the host command line.
    #[cfg(target_os = "linux")]
    pub pacing_profile: Option<&'a str>,
    /// Legacy host-supplied channel on Linux. On Windows only named peers
    /// can provision this channel, after the launcher filters the approval.
    pub network: Option<NetworkChannel>,
    /// Mutually exclusive with the broad legacy network channel.
    pub named_network: Option<peers::NamedNetwork>,
    /// A host-selected Linux DRM render node, independent of frame delivery.
    pub gpu: Option<&'a std::path::Path>,
    pub encoder: Option<&'a EncoderDevice>,
    /// Approved logical names over the private broker, never filesystem mounts.
    pub files: Option<files::FileSet>,
    #[cfg(target_os = "linux")]
    pub processor: Option<&'a std::path::Path>,
    #[cfg(target_os = "linux")]
    pub encoder_channel: Option<&'a UnixStream>,
    /// Child ends of a dedicated CPU-only encoder connection. The caller
    /// owns and supervises both matching host ends. No textures or devices.
    #[cfg(windows)]
    pub encoder_channel: Option<(std::io::PipeReader, std::io::PipeWriter)>,
    pub settings: Option<Arc<dyn worker::SettingsRegistration>>,
    pub services: Option<Arc<dyn Services>>,
    /// Request the scoped provider/layer protocol. Verify the v4 handshake before dispatch.
    pub scoped_calls: bool,
    pub state: Option<Arc<dyn StateStore>>,
    pub observer_error_replies: bool,
    pub stdio_settings: bool,
}

struct Image<'a> {
    artifact: &'a [u8],
    unit: Option<unit::TrustUnit<'a>>,
    broker_only: bool,
    logger: Logger,
    reuse: ResourceReuse,
    owner: &'a str,
}

/// Use one approval per process. The default is an isolated executable with
/// private stdio and diagnostics, without broker grants or devices.
pub struct Sandbox<'a, A = Local> {
    owner: &'a str,
    image: &'a [u8],
    authority: Option<A>,
    unit: Option<unit::TrustUnit<'a>>,
    brokered: Option<Box<Resources<'a>>>,
    pub logger: Logger,
    pub reuse: ResourceReuse,
    pub account: Option<WorkerAccount>,
    pub resources: Resources<'a>,
}

impl<'a> Sandbox<'a> {
    /// Client has explicitly selected this draw library and GPU. Linux
    /// provisions one render node. Windows continues to use AppContainer
    /// and a private D3D device, never an encoder or a frame channel.
    #[cfg(any(target_os = "linux", windows))]
    pub fn for_draw(
        owner: &'a str,
        image: &'a [u8],
        #[cfg(target_os = "linux")] node: &'a std::path::Path,
    ) -> Result<Self, Error> {
        let gpu = streaming_host_sdk::privileges::Operation {
            interface: WORKER_INTERFACE.into(),
            major: WORKER_MAJOR,
            operation: "gpu".into(),
        };
        let grants = EffectiveGrants::new(Level::User, 1, vec![gpu])?;
        let sandbox = Self::supervised(owner, image, Local::new(grants));
        #[cfg(target_os = "linux")]
        let sandbox = {
            let mut sandbox = sandbox;
            sandbox.resources.gpu = Some(node);
            sandbox
        };
        Ok(sandbox)
    }

    pub fn new(owner: &'a str, image: &'a [u8]) -> Self {
        let empty = EffectiveGrants::new(Level::User, 1, vec![]).expect("empty user grant");
        Self::supervised(owner, image, Local::new(empty))
    }
}

impl<'a, A: Supervision> Sandbox<'a, A> {
    pub fn supervised(owner: &'a str, image: &'a [u8], authority: A) -> Self {
        Self::configured(owner, image, Some(authority))
    }

    fn configured(owner: &'a str, image: &'a [u8], authority: Option<A>) -> Self {
        Self {
            owner,
            image,
            authority,
            unit: None,
            brokered: None,
            logger: Logger::stderr(owner),
            reuse: ResourceReuse::Independent,
            account: None,
            resources: Resources::default(),
        }
    }

    /// For an existing Linux host that verifies old signed images without a
    /// grant manifest. Only explicitly attached resources are accessible.
    #[cfg(all(target_os = "linux", feature = "legacy"))]
    pub fn legacy(owner: &'a str, image: &'a [u8]) -> Self {
        Self::configured(owner, image, None)
    }

    pub fn spawn_piped(self) -> Result<WorkerProcess<A>, Error> {
        self.launch_piped(false)
    }

    /// Full machine trust, with the same private pipe ownership as
    /// `spawn_piped`. Requires independent privileged startup authorization.
    #[cfg(feature = "native")]
    pub fn spawn_native_piped(self) -> Result<WorkerProcess<A>, Error> {
        self.launch_piped(true)
    }

    fn launch_piped(self, native: bool) -> Result<WorkerProcess<A>, Error> {
        #[cfg(target_os = "linux")]
        {
            self.launch(Input::piped(), Output::piped(), native)
        }
        #[cfg(windows)]
        {
            let (requests, input) = std::io::pipe()?;
            let (output, replies) = std::io::pipe()?;
            let mut process = self.launch(requests, replies, native)?;
            process.stdin = Some(input);
            process.stdout = Some(output);
            Ok(process)
        }
    }

    /// The host owns both ends it supplies here. Pass dedicated, private
    /// worker channels only. Group workers require `spawn_piped`, which
    /// creates their pipes internally. An isolation failure never retries natively.
    pub fn spawn(self, input: Input, output: Output) -> Result<WorkerProcess<A>, Error> {
        if self.brokered.is_some() {
            return Err("broker-only workers require fresh private pipes".into());
        }
        self.launch(input, output, false)
    }

    /// Full machine trust. Requires separate privileged startup authorization.
    #[cfg(feature = "native")]
    pub fn spawn_native(self, input: Input, output: Output) -> Result<WorkerProcess<A>, Error> {
        self.launch(input, output, true)
    }

    fn launch(
        mut self,
        input: Input,
        output: Output,
        native: bool,
    ) -> Result<WorkerProcess<A>, Error> {
        if self.image.is_empty() || self.owner.is_empty() {
            return Err("missing verified worker image or identity".into());
        }
        if native
            != self
                .authority
                .as_ref()
                .is_some_and(|a| a.level() == Level::Root)
        {
            return Err("worker approval does not match the selected execution mode".into());
        }
        if let Some(a) = &self.authority
            && (!a.refresh()
                || a.owner().is_some_and(|owner| owner != self.owner)
                || matches!(a.snapshot(), Snapshot::Native(g) if g.owner() != self.owner))
        {
            return Err("worker approval is not current for this owner".into());
        }
        // Use only the original reviewed channels. Check before provisioning
        // anything, including callbacks which open resources.
        let broker_only = self.brokered.is_some();
        if let Some(pinned) = self.brokered.take() {
            self.resources.require_empty()?;
            self.resources = *pinned;
        }
        if let Some(unit) = &self.unit {
            unit.validate(self.authority.as_ref(), &self.resources)?;
        } else if broker_only {
            self.resources.require_brokered(self.authority.as_ref())?;
        }
        self.resources.prepare(self.authority.as_ref())?;
        let image = Image {
            artifact: self.image,
            unit: self.unit,
            broker_only,
            owner: self.owner,
            logger: self.logger,
            reuse: self.reuse,
        };
        process::spawn(
            image,
            self.account,
            self.resources,
            self.authority,
            input,
            output,
        )
    }
}
/// Dedicated non-root OS account selected by the host operator.
#[derive(Clone, Copy, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerAccount {
    #[cfg(target_os = "linux")]
    pub uid: u32,
    #[cfg(target_os = "linux")]
    pub gid: u32,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct EncoderDevice {
    /// Omitted in a software-only worker grant.
    #[serde(default)]
    pub render_node: PathBuf,
    /// Additional installed shared libraries used directly by this plugin.
    #[serde(default)]
    pub libraries: Vec<PathBuf>,
}

#[cfg(windows)]
impl WorkerAccount {
    pub fn select(account: Option<Self>) -> Result<Self, Error> {
        if account.is_some() {
            return Err("Windows workers use an isolated AppContainer under the current Windows identity. Omit worker_account.".into());
        }
        Ok(Self {})
    }
}

#[cfg(target_os = "linux")]
impl WorkerAccount {
    pub fn select(account: Option<Self>) -> Result<Self, Error> {
        let account = match account {
            Some(account) => account,
            None if rustix::process::geteuid().is_root() => {
                return Err("root host requires an explicit worker_account".into());
            }
            None => WorkerAccount {
                uid: rustix::process::geteuid().as_raw(),
                gid: rustix::process::getegid().as_raw(),
            },
        };
        if [account.uid, account.gid]
            .iter()
            .any(|id| matches!(*id, 0 | u32::MAX))
        {
            return Err("workers require a non-root UID and GID".into());
        }
        Ok(account)
    }
}

#[cfg(feature = "test-support")]
impl WorkerAccount {
    pub fn for_test() -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            Some(Self {
                uid: 65534,
                gid: 65534,
            })
        }
        #[cfg(windows)]
        {
            None
        }
    }
}

impl Resources<'_> {
    fn prepare<A: Supervision>(&mut self, activation: Option<&A>) -> Result<(), Error> {
        if self.client_profile != ClientProfile::General && self.client_plugin.is_none() {
            return Err("a restricted dispatcher requires a client image".into());
        }
        if let Some(pack) = self.shader_pack
            && (!pack.valid() || self.client_profile != ClientProfile::GpuEffect)
        {
            return Err("invalid shader resources for this worker".into());
        }
        if let Some(id) = self.overlay_launcher {
            let valid = id.strip_prefix("core.launcher-ui.").is_some_and(|parts| {
                parts.split('.').all(|part| {
                    part.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                        && part
                            .bytes()
                            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'-')
                })
            });
            if id.len() > 64
                || !valid
                || self.client_profile != ClientProfile::General
                || !self.client_plugin.as_ref().is_some_and(|p| p.media)
            {
                return Err("invalid overlay launcher binding".into());
            }
        }
        #[cfg(target_os = "linux")]
        if (self.pacing_display.is_some() || self.pacing_profile.is_some())
            && (!self
                .client_plugin
                .as_ref()
                .is_some_and(|p| p.stock_vrr.is_some() && !p.media)
                || self
                    .pacing_display
                    .is_some_and(|image| image.is_empty() || image.len() > 4 << 20)
                || self.pacing_profile.is_some_and(|name| {
                    name.len() > 24
                        || !name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                        || !name
                            .bytes()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                }))
        {
            return Err("invalid isolated client timing projection".into());
        }
        #[cfg(windows)]
        if self.encoder_channel.is_some()
            && (!activation.is_some_and(|a| {
                a.owner().is_some_and(|owner| !owner.is_empty())
                    && a.level() == Level::User
                    && a.refresh()
                    && a.allows_worker("encoder")
            }) || self.encoder.is_some()
                || self.gpu.is_some()
                || self.network.is_some()
                || self.named_network.is_some()
                // CPU encoders may read pinned data via the private RPC.
                // No file handle, write or device access crosses this channel.
                || self.files.as_ref().is_some_and(|files| !files.read_only())
                || self.services.is_some()
                || self.scoped_calls
                || self.client_plugin.is_some()
                || self.stdio_settings
                || self.observer_error_replies)
        {
            return Err("Windows CPU media requires a dedicated User encoder approval".into());
        }
        #[cfg(windows)]
        if self.network.is_some() {
            return Err("Windows network access requires named peers".into());
        }
        if let Some(package) = &self.client_plugin {
            if self.client_profile == ClientProfile::AudioOutput {
                #[cfg(target_os = "linux")]
                let has_sink = package.media;
                #[cfg(windows)]
                let has_sink = package.sdl_proxy.is_some_and(|bytes| !bytes.is_empty());
                if !has_sink
                    || package.stock_vrr.is_some()
                    || package.stats
                    || self.gpu.is_some()
                    || activation.is_some_and(|a| a.allows_worker("gpu"))
                {
                    return Err("audio output requires a private playback adapter".into());
                }
            }
            if !activation.is_some_and(|a| a.level() == Level::User)
                || package.library.is_empty()
                || package.library.len() > 64 << 20
                || package
                    .stock_vrr
                    .is_some_and(|v| v.is_empty() || v.len() > 64 << 20)
                || (package.media && package.stock_vrr.is_some())
                || (self.client_profile == ClientProfile::GpuEffect
                    && (!package.media
                        || (cfg!(target_os = "linux") && self.gpu.is_none())
                        || !activation.is_some_and(|a| a.allows_worker("gpu"))))
                || (self.gpu.is_some()
                    && (!cfg!(target_os = "linux")
                        || !package.media
                        || !activation.is_some_and(|a| a.allows_worker("gpu"))))
                || self.encoder.is_some()
                || self.network.is_some()
                || self.named_network.is_some()
                || self.files.is_some()
                || self.settings.is_some()
                || self.services.is_some()
                || self.state.is_some()
            {
                return Err(
                    "client adapters require a bounded User package and explicit device approval"
                        .into(),
                );
            }
            #[cfg(target_os = "linux")]
            if self.processor.is_some() || self.encoder_channel.is_some() {
                return Err("client adapters cannot use a hardware channel".into());
            }
        }
        if let Some(named) = self.named_network.take() {
            if self.network.is_some() {
                return Err("cannot mix named and broad network channels".into());
            }
            self.network = named.prepare(activation)?;
        } else if self.network.is_some()
            && activation.is_some_and(|a| a.level() != Level::Root && !a.allows_worker("network"))
        {
            self.network = None;
        }
        if let Some(files) = &self.files {
            let approval = activation
                .filter(|a| a.level() != Level::Root)
                .ok_or("file bindings require an isolated approval")?;
            if !files
                .operations()
                .iter()
                .any(|op| approval.allows_worker(&op.operation))
            {
                self.files = None;
            } else if self.scoped_calls && !files.scoped() {
                return Err("scoped file access requires a caller check".into());
            }
        }
        if let Some(gpu) = self.gpu {
            if gpu.as_os_str().is_empty()
                || self
                    .encoder
                    .is_some_and(|d| !d.render_node.as_os_str().is_empty())
            {
                return Err("select a single GPU through the separate device grant".into());
            }
            let approval = activation
                .filter(|a| a.level() != Level::Root)
                .ok_or("GPU bindings require an isolated approval")?;
            if !approval.allows_worker("gpu") {
                self.gpu = None;
            }
        }
        #[cfg(target_os = "linux")]
        if self.processor.is_some()
            && (self.gpu.is_some()
                || self.encoder.is_some()
                || self.encoder_channel.is_some()
                || !activation.is_some_and(|a| {
                    a.level() == Level::User
                        && a.allows_worker(streaming_host_sdk::frame_processor::OPERATION)
                }))
        {
            return Err("Missing or conflicting processor device grant".into());
        }
        if let Some(approval) = activation {
            #[cfg(target_os = "linux")]
            let has_media = self.gpu.is_some()
                || self.encoder.is_some()
                || self.network.is_some()
                || self.encoder_channel.is_some()
                || self.processor.is_some();
            #[cfg(windows)]
            let has_media = self.gpu.is_some()
                || self.encoder.is_some()
                || self.network.is_some()
                || self.encoder_channel.is_some();
            if approval.level() == Level::Root
                && (self.stdio_settings || self.observer_error_replies || has_media)
            {
                return Err(
                    "native Root approval is valid only for an interface provider or layer".into(),
                );
            }
            #[cfg(target_os = "linux")]
            if (self.encoder.is_some() || self.encoder_channel.is_some())
                && !approval.allows_worker("encoder")
            {
                self.encoder = None;
                self.encoder_channel = None;
            }
            if self.state.is_some() && !approval.allows_worker("state") {
                self.state = None;
            }
            if self.settings.is_some() && !approval.allows_worker("settings") {
                self.settings = None;
            }
            if self.observer_error_replies && !approval.allows_worker("observe") {
                return Err("The worker does not have a capture observer grant".into());
            }
        }
        Ok(())
    }
}

#[cfg(all(test, any(target_os = "linux", feature = "security")))]
mod tests {
    use super::*;

    #[test]
    fn isolated_audio_requires_an_exclusive_virtual_sink() {
        let mut sandbox = Sandbox::new("audio", b"worker");
        let authority = sandbox.authority.as_ref();
        let resources = &mut sandbox.resources;
        resources.client_profile = ClientProfile::AudioOutput;
        assert!(resources.prepare(authority).is_err());
        assert!(resources.require_empty().is_err());
        resources.client_plugin = Some(ClientPlugin {
            library: b"provider",
            stock_vrr: None,
            media: true,
            stats: false,
            #[cfg(windows)]
            sdl_proxy: Some(b"playback facade"),
        });
        resources.prepare(authority).unwrap();
        resources.overlay_launcher = Some("core.launcher-ui.vendor.gamepad");
        assert!(resources.prepare(authority).is_err());
        resources.overlay_launcher = None;
        resources.client_plugin.as_mut().unwrap().stats = true;
        assert!(resources.prepare(authority).is_err());
        resources.client_plugin.as_mut().unwrap().stats = false;
        #[cfg(target_os = "linux")]
        {
            let draw =
                Sandbox::for_draw("draw", b"worker", std::path::Path::new("/render")).unwrap();
            assert!(resources.prepare(draw.authority.as_ref()).is_err());
        }
        resources.client_plugin.as_mut().unwrap().media = false;
        #[cfg(windows)]
        {
            // Noninteractive Windows playback uses just the audio proxy.
            resources.prepare(authority).unwrap();
            resources.client_plugin.as_mut().unwrap().sdl_proxy = None;
        }
        assert!(resources.prepare(authority).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shader_data_needs_a_dedicated_authorized_picture_worker() {
        let mut data = [0u8; 64];
        data[..2].copy_from_slice(b"MZ");
        let pack = ShaderPack {
            data: &data,
            translator: None,
        };
        let mut sandbox =
            Sandbox::for_draw("effect", b"worker", std::path::Path::new("/render")).unwrap();
        let authority = sandbox.authority.as_ref();
        let resources = &mut sandbox.resources;
        resources.shader_pack = Some(pack);
        assert!(resources.prepare(authority).is_err());
        resources.client_plugin = Some(ClientPlugin {
            library: b"provider",
            stock_vrr: None,
            media: true,
            stats: false,
        });
        assert!(resources.prepare(authority).is_err());
        resources.client_profile = ClientProfile::GpuEffect;
        resources.prepare(authority).unwrap();
        let unapproved = Sandbox::new("ordinary", b"worker");
        assert!(resources.prepare(unapproved.authority.as_ref()).is_err());
        resources.shader_pack = Some(ShaderPack {
            data: b"MZ",
            ..pack
        });
        assert!(resources.prepare(authority).is_err());
        resources.shader_pack = Some(ShaderPack {
            translator: Some(b"invalid"),
            ..pack
        });
        assert!(resources.prepare(authority).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn launcher_hint_only_accepts_a_public_scene_id_for_media() {
        let mut sandbox = Sandbox::new("overlay", b"worker");
        let authority = sandbox.authority.as_ref();
        let resources = &mut sandbox.resources;
        let name = "core.launcher-ui.vendor.gamepad";
        resources.overlay_launcher = Some(name);
        assert!(resources.prepare(authority).is_err());
        resources.client_plugin = Some(ClientPlugin {
            library: b"provider",
            stock_vrr: None,
            media: true,
            stats: false,
        });
        resources.prepare(authority).unwrap();
        assert!(resources.gpu.is_none() && resources.network.is_none());
        for invalid in [
            "",
            "core.launcher-ui.",
            "core.launcher-ui.x..y",
            "core.controller-source.x.gamepad",
            "core.launcher-ui.x/../gamepad",
            "core.launcher-ui.x\0y",
            "core.launcher-ui.x\n",
        ] {
            resources.overlay_launcher = Some(invalid);
            assert!(resources.prepare(authority).is_err());
        }
        resources.overlay_launcher = Some(name);
        resources.client_plugin.as_mut().unwrap().media = false;
        assert!(resources.prepare(authority).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn display_view_is_exclusive_to_the_pacing_adapter() {
        let mut sandbox = Sandbox::new("timing", b"worker");
        let authority = sandbox.authority.as_ref();
        let resources = &mut sandbox.resources;
        resources.pacing_display = Some(b"view");
        assert!(resources.prepare(authority).is_err());
        resources.client_plugin = Some(ClientPlugin {
            library: b"provider",
            stock_vrr: None,
            media: false,
            stats: false,
        });
        assert!(resources.prepare(authority).is_err());
        resources.client_plugin.as_mut().unwrap().media = true;
        assert!(resources.prepare(authority).is_err());
        resources.client_plugin.as_mut().unwrap().stock_vrr = Some(b"core");
        assert!(resources.prepare(authority).is_err());
        resources.client_plugin.as_mut().unwrap().media = false;
        resources.prepare(authority).unwrap();
        assert!(resources.gpu.is_none() && resources.network.is_none());
        resources.pacing_display = Some(&[]);
        assert!(resources.prepare(authority).is_err());
        resources.pacing_display = None;
        for value in [
            "",
            "--stats",
            "a\0--stats",
            "hevc\n",
            "x/y",
            "í",
            "abcdefghijklmnopqrstuvwxyz",
        ] {
            resources.pacing_profile = Some(value);
            assert!(resources.prepare(authority).is_err());
        }
        resources.pacing_profile = Some("pyrowave10-444-hdr");
        resources.prepare(authority).unwrap();
        resources.client_plugin.as_mut().unwrap().stock_vrr = None;
        assert!(resources.prepare(authority).is_err());
        resources.client_plugin.as_mut().unwrap().media = true;
        assert!(resources.prepare(authority).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn draw_gpu_requires_user_approval_and_a_media_worker() {
        let node = std::path::Path::new("/dev/dri/renderD128");
        let mut sandbox = Sandbox::for_draw("draw", b"worker", node).unwrap();
        let plain = Sandbox::new("draw", b"worker");
        let resources = &mut sandbox.resources;
        resources.client_plugin = Some(ClientPlugin {
            library: b"provider",
            stock_vrr: None,
            media: true,
            stats: false,
        });
        assert!(resources.prepare(plain.authority.as_ref()).is_err());
        resources.prepare(sandbox.authority.as_ref()).unwrap();
        assert_eq!(resources.gpu, Some(node));
        resources.client_profile = ClientProfile::GpuEffect;
        resources.prepare(sandbox.authority.as_ref()).unwrap();
        resources.gpu = None;
        assert!(resources.prepare(sandbox.authority.as_ref()).is_err());
        assert!(resources.prepare(plain.authority.as_ref()).is_err());
        resources.gpu = Some(node);
        resources.client_plugin.as_mut().unwrap().media = false;
        assert!(resources.prepare(sandbox.authority.as_ref()).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_encoder_and_a_frame_processor_need_distinct_grants_and_devices() {
        use streaming_host_sdk::privileges::Operation;
        let activation = |name: &str| {
            let op = Operation {
                interface: WORKER_INTERFACE.into(),
                major: WORKER_MAJOR,
                operation: name.into(),
            };
            Local::new(EffectiveGrants::new(Level::User, 1, vec![op]).unwrap())
        };
        let device = EncoderDevice {
            render_node: "/dev/dri/renderD128".into(),
            libraries: Vec::new(),
        };
        let (channel, _other) = UnixStream::pair().unwrap();
        let process = activation("process");
        let encode = activation("encoder");
        let mut resources = Resources {
            encoder: Some(&device),
            encoder_channel: Some(&channel),
            ..Default::default()
        };
        resources.prepare(Some(&process)).unwrap();
        assert!(resources.encoder.is_none() && resources.encoder_channel.is_none());
        resources.prepare(Some(&encode)).unwrap();
        assert!(resources.encoder.is_none() && resources.encoder_channel.is_none());
        resources.processor = Some(&device.render_node);
        assert!(resources.prepare(Some(&encode)).is_err());
        resources.prepare(Some(&process)).unwrap();
        resources.encoder = Some(&device);
        assert!(resources.prepare(Some(&process)).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gpu_does_not_imply_frame_access_or_extra_libraries() {
        use streaming_host_sdk::privileges::Operation;
        let node = std::path::Path::new("/dev/dri/renderD128");
        let libraries = EncoderDevice {
            render_node: PathBuf::new(),
            libraries: vec!["libsample.so".into()],
        };
        let (channel, _peer) = UnixStream::pair().unwrap();
        for name in ["encoder", "gpu"] {
            let op = Operation {
                interface: WORKER_INTERFACE.into(),
                major: WORKER_MAJOR,
                operation: name.into(),
            };
            let permit = Local::new(EffectiveGrants::new(Level::Admin, 1, vec![op]).unwrap());
            let mut resources = Resources {
                gpu: Some(node),
                encoder: Some(&libraries),
                encoder_channel: Some(&channel),
                ..Default::default()
            };
            resources.prepare(Some(&permit)).unwrap();
            assert_eq!(resources.gpu.is_some(), name == "gpu");
            assert_eq!(resources.encoder.is_some(), name == "encoder");
            assert_eq!(resources.encoder_channel.is_some(), name == "encoder");
        }
    }

    #[cfg(feature = "security")]
    #[test]
    fn full_trust_approval_cannot_select_an_isolated_launch() {
        use streaming_security::{Policy, Request};
        let owner = format!("publisher:{}:example", "1".repeat(64));
        let native = NativeApproval::new(owner.clone(), "2".repeat(64), 1, vec![]).unwrap();
        let grant = Policy::default()
            .activate_native(
                "machine".into(),
                &Request {
                    level: Level::Root,
                    ..Request::default()
                },
                native,
            )
            .unwrap();
        let error = Sandbox::supervised(&owner, b"unused", grant)
            .spawn_piped()
            .err()
            .unwrap();
        assert_eq!(
            error.to_string(),
            "worker approval does not match the selected execution mode"
        );
    }

    #[cfg(feature = "native")]
    #[test]
    fn private_native_pipes_require_a_native_approval() {
        let error = Sandbox::new("example", b"unused")
            .spawn_native_piped()
            .err()
            .unwrap();
        assert_eq!(
            error.to_string(),
            "worker approval does not match the selected execution mode"
        );
    }
}
