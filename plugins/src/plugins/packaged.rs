//! Only the trusted application package can choose executable providers. The
//! same resolver supplies inventory, settings editors and session factories.
//! The operator may pin signed updates for specific bundled libraries.
//! Community catalogs and plugin storage never authorize native code.
use super::{
    Descriptor, bounded_file,
    claims::{self, Claimant, Declaration, Lead, Mode, Settled, Supports},
    client_protocol::Bindings,
    dependencies::{self, Links},
    manifest::{self, Config, Setting},
    settings, store,
};
use crate::{Manager, Result};
use serde::Deserialize;
mod lock;
mod resolution;
pub use lock::release_lock;
pub use resolution::Import;
pub(super) use resolution::{Row, plan, report};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    LauncherUi,
    ClientProtocol,
    Pacing,
    Host,
    Session,
    SessionHooks,
    Decoder,
    Renderer,
    VideoFilter,
    VideoRepair,
    VideoSource,
    VideoDraw,
    Controllers,
    Desktop,
    Audio,
    Data,
}

/// Providers of one contract. Enough for any real setup, few enough that a
/// damaged directory cannot turn into an unbounded scan.
const MAX_PROVIDERS: usize = 16;

/// video-draw/2: change the picture itself, choose the part that shows, and
/// choose where it goes.
pub const EFFECT: &str = "picture.effect";
pub const VIEW: &str = "picture.view";
pub const PLACE: &str = "picture.place";
const PICTURE: [&str; 3] = [EFFECT, VIEW, PLACE];
/// desktop-input/1. One key can be claimed apart from the rest of the keyboard.
pub const KEYS: &str = "input.keys";
pub const MOUSE: &str = "input.mouse";
pub const TOUCH: &str = "input.touch";
const INPUT: [&str; 3] = [KEYS, MOUSE, TOUCH];
const KEY: &str = "input.key.";
/// SDL2 scancode names are part of the desktop binding format, including
/// on clients using a different input library. Keep the same canonical spelling.
pub fn key_claim(key: &str) -> String {
    format!("{KEY}{key}")
}

fn canonical_key(name: &str) -> Option<String> {
    include_str!("scancodes.txt")
        .lines()
        .find(|key| key.eq_ignore_ascii_case(name))
        .map(key_claim)
}

/// How the plugins of one contract live together.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Sharing {
    /// Part of the application package. It decides alone.
    Single,
    /// Replaces one function, so one plugin leads.
    Exclusive,
    /// All of them run. A binding claims what it wants to control alone.
    Shared,
}

/// Process-local entry points, never parsed from a binding.
#[derive(Clone, Copy)]
pub(crate) enum Linked {
    Media {
        get: crate::native::MediaEntry,
        feedback: Option<crate::native::extra::FeedbackFn>,
    },
    Pacing {
        get: crate::pacing::PacingEntry,
        configure: Option<crate::pacing::ConfigurePacing>,
    },
}

#[derive(Clone, Deserialize)]
pub struct Provider {
    #[serde(flatten)]
    pub descriptor: Descriptor<String>,
    #[serde(default)]
    pub settings: Vec<Setting>,
    /// ID of the provider whose artifact also implements this contract. One
    /// plugin can then share state between, say, its input and drawing halves.
    #[serde(default)]
    library: Option<String>,
    /// Plugins this one was made to work with when both want the same thing.
    #[serde(default, deserialize_with = "claims::versions")]
    supports: Supports,
    #[serde(flatten)]
    pub(super) links: Links,
    #[serde(default, deserialize_with = "dependencies::unique")]
    pub(crate) provides: BTreeMap<String, String>,
    #[serde(default, rename = "yieldTo", deserialize_with = "dependencies::unique")]
    yield_to: BTreeMap<String, String>,
    #[serde(default)]
    claims: Option<Declaration>,
    #[serde(skip)]
    modes: BTreeMap<String, Mode>,
    #[serde(skip)]
    resolved: resolution::Resolution,
    #[serde(
        default,
        rename = "privileges",
        deserialize_with = "default_privileges"
    )]
    _privileges: (),
    #[serde(default, rename = "conflicts", deserialize_with = "removed")]
    _old_conflict: (),

    /// The linked application default, or `<slot>.json` if there is none.
    #[serde(skip)]
    incumbent: bool,
    #[serde(skip)]
    slot: Option<Slot>,
    #[serde(skip)]
    pub(crate) protocol: Option<Bindings>,
    #[serde(skip)]
    path: PathBuf,
    // Only trusted application code can supply this function. Never read it
    // from package bindings, a repository or the user's settings.
    #[serde(skip)]
    pub(crate) entry: Option<Linked>,
}

fn removed<'de, D: serde::Deserializer<'de>>(_: D) -> std::result::Result<(), D::Error> {
    Err(serde::de::Error::custom("use dependencies and claims"))
}

// A core binding can document the SDK default but can never request a worker
// channel, extra operations or elevation. Require an object even for defaults.
fn default_privileges<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<(), D::Error> {
    use serde::de::Error;
    use vibeshine_sdk_security::Request;
    let fields = super::dependencies::unique::<_, serde_json::Value>(input)?;
    let request: Request =
        serde_json::from_value(serde_json::Value::Object(fields.into_iter().collect()))
            .map_err(D::Error::custom)?;
    if request != Request::default() {
        return Err(D::Error::custom(
            "core plugins require default User privileges",
        ));
    }
    Ok(())
}

fn module_for<'a>(
    slot: Slot,
    id: &'a str,
    contract: &'a str,
    bundled: &'a str,
) -> streaming_updates::Module<'a> {
    use streaming_updates::{Module, TARGET, library_format};
    let mut module = Module {
        id,
        contract,
        bundled,
        target: TARGET,
        limit: 128 << 20,
        validate: library_format,
    };
    match slot {
        Slot::LauncherUi => {
            module.validate = |bytes| {
                if bytes.starts_with(b"qres") {
                    Ok(())
                } else {
                    Err("expected a Qt resource".into())
                }
            };
        }
        Slot::ClientProtocol => {
            module.target = "any";
            module.limit = 16 * 1024;
            module.validate = |bytes| {
                serde_json::from_slice::<serde_json::Value>(bytes)?;
                Ok(())
            };
        }
        _ => (),
    }
    module
}

#[cfg(feature = "owned-descriptors")]
mod descriptors;

// Unassigned descriptors describe the application only. Executable defaults
// always have a concrete slot and are still resolved through Slot::owner.
fn metadata(manager: &Manager) -> impl Iterator<Item = Provider> + '_ {
    let defaults = manager.builtins.iter().copied().map(Provider::linked);
    #[cfg(feature = "owned-descriptors")]
    let defaults = defaults.chain(
        manager
            .linked_defaults
            .iter()
            .filter(|p| p.slot.is_none())
            .cloned(),
    );
    defaults
}

// Map the compiled identity to the existing C provider contract. The linked
// grayscale mapper predates the filter ABI. Common-C is a load-time library.
fn defaults(manager: &Manager, slot: Slot) -> impl Iterator<Item = Provider> + '_ {
    metadata(manager).filter_map(move |mut p| {
        let d = &p.descriptor;
        let contract = slot.contract();
        if d.contract != contract && !(slot == Slot::VideoFilter && d.id == "core.grayscale") {
            return None;
        }
        p.descriptor.contract = contract;
        p.slot = Some(slot);
        p.modes = slot
            .default_claims()
            .into_iter()
            .map(|name| (name, Mode::Exclusive))
            .collect();
        p.incumbent = true;
        Some(p)
    })
}

// Update IDs describe a release. Provider IDs remain stable for ABI checks,
// permissions, preferences, claims and existing package bindings.
fn modular() -> bool {
    std::env::var_os("STREAMING_MODULAR_CLIENT").is_some()
}

fn release_id(id: &str) -> &str {
    match id {
        "core.vrr" => "client.vrr",
        "core.video-repair.fsr3" => "client.frame-repair",
        "core.opus-sdl" | "core.stereo-worker" => "client.audio",
        "core.sdl-gamepad" | "core.xinput" | "core.sdl-desktop" => "client.input",
        "core.sdl-render" | "core.dxgi-render" => "client.render",
        "core.video-decoder" => "client.decode",
        _ => id,
    }
}

fn selected(
    slot: Slot,
    id: &str,
    contract: &str,
    version: &str,
) -> Result<Option<streaming_updates::Installed>> {
    let name = release_id(id);
    #[cfg(feature = "player-modules")]
    if name == "client.input" && streaming_updates::configured(&streaming_input::package::PACKAGE)?
    {
        return Ok(streaming_input::package::provider(id).cloned());
    }
    if name == "client.decode" && !cfg!(target_os = "linux")
        || matches!(name, "client.vrr" | "client.frame-repair" | "client.audio")
        || name == "client.render" && !modular()
    {
        let m = module_for(slot, name, contract, version);
        if streaming_updates::configured(&m)? {
            // Both audio workers call the same output factory.
            if id == "core.stereo-worker" {
                return Ok(None);
            }
            return streaming_updates::selected(&m);
        }
    }
    streaming_updates::selected(&module_for(slot, id, contract, version))
}

enum ModuleResult<T> {
    List(T),
    Action(streaming_updates::Outcome, bool),
    LauncherPath(Option<PathBuf>),
}

// Keep package discovery, release aliases and operator pins identical for
// embedded callers, the CLI and the updater. Collect the trusted descriptors
// before invoking a batch so every release uses the original validator.
fn module_operation<T>(
    manager: &Manager,
    action: &str,
    id: &str,
    inventory: impl FnOnce(&[streaming_updates::Module<'_>]) -> Result<T>,
) -> Result<ModuleResult<T>> {
    let mut modules = Vec::new();
    let mut bindings = Vec::new();
    let run = |module: &streaming_updates::Module<'_>| {
        let native_only = manager.requires_native_mode(module.contract);
        streaming_updates::execute(module, action)
            .map(|outcome| ModuleResult::Action(outcome, native_only))
    };
    let launcher_path = |module: &streaming_updates::Module<'_>| {
        if manager.bundled_providers_only {
            return Ok(ModuleResult::LauncherPath(None));
        }
        let path = streaming_updates::selected(module)?.map(|update| update.path);
        Ok(ModuleResult::LauncherPath(path))
    };
    let list = action == "list" && id.is_empty();
    #[cfg(feature = "player-modules")]
    if !manager.builtins.is_empty() || manager.linked_defaults.iter().any(|p| p.slot.is_none()) {
        const LAUNCHER_INPUT: &str = "client.launcher-input";
        let launcher_input = streaming_updates::Module {
            id: LAUNCHER_INPUT,
            contract: "launcher-input/1",
            bundled: "1.0.0",
            target: streaming_updates::TARGET,
            limit: 8 << 20,
            validate: streaming_updates::library_format,
        };
        for module in [
            streaming_redirection::client::MODULE,
            streaming_input::policy::MODULE,
            streaming_hud::MODULE,
            launcher_input,
        ] {
            if list {
                modules.push(module);
            } else if id == module.id {
                // Only the Qt launcher needs a path across the process boundary.
                if action == "launcher-path" && id == LAUNCHER_INPUT {
                    return launcher_path(&module);
                }
                return run(&module);
            }
        }
        if list || id == streaming_input::package::PACKAGE.id {
            let input = if streaming_updates::configured(&streaming_input::CLIENT)? {
                streaming_input::CLIENT
            } else {
                streaming_input::package::PACKAGE
            };
            if !list {
                return run(&input);
            }
            modules.push(input);
        }
        #[cfg(target_os = "linux")]
        if !modular() {
            if id == streaming_decode::MODULE.id {
                return run(&streaming_decode::MODULE);
            }
            if list {
                modules.push(streaming_decode::MODULE);
            }
        }
    }
    if !list && !valid_core_id(id) && !id.starts_with("client.") {
        return Err("unknown module".into());
    }
    // Resolve only distribution bindings here. A damaged selection must never
    // prevent status/rollback or become the base version of the next update.
    for &slot in Slot::HOST.iter().chain(Slot::MEDIA) {
        let sources = match slot.directory(manager)? {
            Some(root) => slot.resolve_all(&root)?,
            None => Vec::new(),
        };
        let linked = sources.is_empty();
        let candidates = sources
            .into_iter()
            .flatten()
            .chain(defaults(manager, slot).filter(|_| linked));
        for p in candidates {
            let d = &p.descriptor;
            let name = release_id(&d.id);
            let grouped = name == "client.input"
                || d.id == "core.stereo-worker"
                || name == "client.decode" && (cfg!(target_os = "linux") || modular())
                || name == "client.render" && modular();
            if list {
                if !grouped
                    && p.library.is_none()
                    && let Some(version) = p.descriptor.version
                {
                    bindings.push((slot, p.descriptor.id, p.descriptor.contract, version));
                }
                continue;
            }
            // Keep legacy commands available for operators with existing pins.
            if d.id != id && (name != id || grouped) {
                continue;
            }
            if let Some(owner) = &p.library {
                return Err(format!("update the shared library owner {owner}").into());
            }
            let version = d.version.as_deref().ok_or("missing bundled version")?;
            let m = module_for(slot, id, &d.contract, version);
            if slot == Slot::LauncherUi && action == "launcher-path" {
                return launcher_path(&m);
            }
            return run(&m);
        }
    }
    if list {
        for (slot, id, contract, version) in &bindings {
            modules.push(module_for(*slot, release_id(id), contract, version));
        }
        Ok(ModuleResult::List(inventory(&modules)?))
    } else {
        Err("no matching built-in or package binding".into())
    }
}

impl Manager {
    /// Restrict executable provider selection to bundled implementations.
    /// A player using isolated workers can still stage and roll back updates.
    /// Client-protocol JSON is validated data and remains eligible.
    /// This selection policy does not itself sandbox a native implementation.
    pub fn with_bundled_providers_only(mut self, bundled_only: bool) -> Self {
        self.bundled_providers_only = bundled_only;
        self
    }

    fn requires_native_mode(&self, contract: &str) -> bool {
        self.bundled_providers_only
            && (matches!(
                contract,
                "launcher-input/1"
                    | "client-input/1"
                    | "client-input-policy/1"
                    | "ml-ffmpeg/1"
                    | "hud-presentation/1"
            ) || Slot::from_contract(contract).is_some_and(|slot| slot != Slot::ClientProtocol))
    }

    fn annotate_update_report(&self, mut report: serde_json::Value) -> serde_json::Value {
        if self.bundled_providers_only
            && let Some(modules) = report
                .get_mut("modules")
                .and_then(serde_json::Value::as_array_mut)
        {
            for entry in modules {
                if entry["contract"]
                    .as_str()
                    .is_some_and(|c| self.requires_native_mode(c))
                {
                    entry["requires_native_mode"] = true.into();
                }
            }
        }
        report
    }

    /// Make one linked application implementation the default for a media
    /// slot. The binding uses the ordinary package schema without `library`
    /// or `supports`. Registration reads metadata only. A package can wrap
    /// this implementation by declaring `supports` or compete via `choose`.
    /// Register before cloning or taking preferences for a new session.
    ///
    /// # Safety
    /// `entry` must return null or a static, immutable table for this contract. Its
    /// code, strings and callbacks must live for all manager clones, snapshots
    /// and sessions. Follow the threading and lifetime rules in media_provider.h.
    pub unsafe fn register_media(
        &mut self,
        binding: &str,
        entry: crate::native::MediaEntry,
    ) -> Result<()> {
        self.register_default(
            binding,
            Linked::Media {
                get: entry,
                feedback: None,
            },
        )
    }

    /// Register a desktop-input or audio-output table advertising
    /// `M7_LOCAL_FEEDBACK_SOURCE`, with its separate feedback callback.
    ///
    /// # Safety
    /// Follow [`Self::register_media`]. The feedback entry must implement
    /// `M7PollLocalFeedbackV1` and remain available through the last close.
    pub unsafe fn register_media_with_feedback(
        &mut self,
        binding: &str,
        get: crate::native::MediaEntry,
        feedback: crate::native::extra::FeedbackFn,
    ) -> Result<()> {
        self.register_default(
            binding,
            Linked::Media {
                get,
                feedback: Some(feedback),
            },
        )
    }

    /// Register the application's existing video-pacing/1 implementation as
    /// the default for [`Self::pacing`]. Provide `configure` if the binding
    /// declares settings. Registration itself never runs these callbacks.
    ///
    /// # Safety
    /// `get` must return null or a static M7PacingV1 table. The table,
    /// functions and strings must live for the lifetime of every manager,
    /// snapshot and loaded stack. Use the ABI in pacing_provider.h and
    /// copy any settings before `configure` returns.
    pub unsafe fn register_pacing(
        &mut self,
        binding: &str,
        get: crate::pacing::PacingEntry,
        configure: Option<crate::pacing::ConfigurePacing>,
    ) -> Result<()> {
        if !cfg!(target_pointer_width = "64") {
            return Err("video-pacing/1 requires a 64-bit process".into());
        }
        self.register_default(binding, Linked::Pacing { get, configure })
    }

    fn register_default(&mut self, binding: &str, entry: Linked) -> Result<()> {
        let limit = match entry {
            Linked::Media { .. } => 64 * 1024,
            Linked::Pacing { .. } => 4096,
        };
        if binding.len() > limit {
            return Err("linked provider binding too large".into());
        }
        let mut p: Provider = serde_json::from_str(binding)?;
        let slot = Slot::from_contract(&p.descriptor.contract)
            .filter(|s| match entry {
                Linked::Media { feedback, .. } => {
                    Slot::MEDIA.contains(s)
                        && s.sharing() != Sharing::Single
                        && (feedback.is_none() || matches!(s, Slot::Desktop | Slot::Audio))
                }
                Linked::Pacing { .. } => *s == Slot::Pacing,
            })
            .ok_or("incompatible linked provider contract")?;
        if !p.settings.is_empty()
            && matches!(
                entry,
                Linked::Pacing {
                    configure: None,
                    ..
                }
            )
        {
            return Err("pacing settings require a configure callback".into());
        }
        // Linked callbacks have no trusted artifact to pin or export.
        if p.links != Links::default() || !p.provides.is_empty() {
            return Err("linked defaults cannot name package dependencies or exports".into());
        }
        if p.library.is_some() || !p.supports.is_empty() {
            return Err("linked defaults cannot name a library or support another provider".into());
        }
        if p.descriptor
            .version
            .as_deref()
            .is_some_and(|v| v.len() > 128 || semver::Version::parse(v).is_err())
        {
            return Err("invalid linked provider version".into());
        }
        slot.validate_binding(&mut p, "")?;
        if slot.owner(self).is_some() {
            return Err("a linked default is already registered for this contract".into());
        }
        p.entry = Some(entry);
        // Reject a collision now as well as when the package changes later.
        slot.with_default(self, Some(&p))?;
        std::sync::Arc::make_mut(&mut self.linked_defaults).push(p);
        Ok(())
    }

    /// List or update native and data modules from the trusted distribution.
    /// This is separate from community repositories. Actions other than
    /// `list` require a module ID. Updates use operator pins in `STREAMING_MODULES`.
    ///
    /// * `module("list", "")` returns `modules` with each module's `id`, `contract`,
    ///   `target` and `bundled` version.
    /// * `status`, `check`, `update` and `rollback` return `id`, `version` and
    ///   `status` (`current`, `available`, `already_installed` or `selected`).
    /// * `launcher-path` returns the launcher module's `id` and selected `path`,
    ///   or a null path when the bundled resource is in use.
    ///
    /// No output is written to stdout. An installed update takes effect on
    /// the next eligible launch. A module marked `requires_native_mode` keeps
    /// its bundled implementation while provider isolation is active.
    pub fn module(&self, action: &str, id: &str) -> Result<serde_json::Value> {
        match module_operation(self, action, id, |inventory| {
            let modules: Vec<_> = inventory
                .iter()
                .map(|m| {
                    serde_json::json!({
                        "id": m.id, "contract": m.contract, "target": m.target, "bundled": m.bundled
                    })
                })
                .collect();
            Ok(serde_json::json!({ "modules": modules }))
        })? {
            ModuleResult::List(report) => Ok(self.annotate_update_report(report)),
            ModuleResult::Action(outcome, native_only) => {
                let mut report = serde_json::to_value(outcome)?;
                if native_only {
                    report["requires_native_mode"] = true.into();
                }
                Ok(report)
            }
            ModuleResult::LauncherPath(path) => Ok(serde_json::json!({
                "id": id, "path": serde_json::to_value(path)?
            })),
        }
    }

    /// Run a signed core update operation against the application's inventory.
    /// A check, update or due tick can contact pinned sources. Call from a worker.
    pub fn module_updater(
        &self,
        action: &str,
        argument: Option<&str>,
    ) -> Result<serde_json::Value> {
        match module_operation(self, "list", "", |modules| {
            streaming_updates::updater::run("client", modules, action, argument)
        })? {
            ModuleResult::List(report) => Ok(self.annotate_update_report(report)),
            _ => unreachable!("inventory requests cannot perform a single module action"),
        }
    }
}

pub fn module_command(manager: &Manager, action: &str, id: &str) -> Result<()> {
    match module_operation(manager, action, id, |modules| {
        modules.iter().for_each(streaming_updates::describe);
        Ok(())
    })? {
        ModuleResult::List(()) | ModuleResult::LauncherPath(None) => (),
        ModuleResult::Action(outcome, native_only) => {
            println!("{outcome}");
            if native_only {
                eprintln!(
                    "Provider isolation is active. This module uses its bundled implementation until native mode is enabled."
                );
            }
        }
        ModuleResult::LauncherPath(Some(path)) => println!("{}", serde_json::to_string(&path)?),
    }
    Ok(())
}

impl Slot {
    /// Look up a versioned binding contract without opening its library.
    pub fn from_contract(name: &str) -> Option<Self> {
        Self::MEDIA
            .iter()
            .chain(Self::HOST)
            .copied()
            .find(|s| s.contract() == name)
    }

    /// The versioned name that bindings and provider tables declare.
    pub(crate) fn contract(self) -> String {
        format!(
            "{}/{}",
            self.layout().0,
            if self.lends_sdl() { 2 } else { 1 }
        )
    }

    /// Version 1 of these contracts lent SDL 2 objects.
    fn lends_sdl(self) -> bool {
        matches!(
            self,
            Self::Renderer | Self::VideoRepair | Self::VideoSource | Self::VideoDraw
        )
    }

    const HOST: &[Self] = &[Self::LauncherUi, Self::ClientProtocol, Self::Pacing];
    pub const MEDIA: &[Self] = &[
        Self::Host,
        Self::Session,
        Self::SessionHooks,
        Self::Decoder,
        Self::Renderer,
        Self::VideoFilter,
        Self::VideoRepair,
        Self::VideoSource,
        Self::VideoDraw,
        Self::Controllers,
        Self::Desktop,
        Self::Audio,
        Self::Data,
    ];

    pub fn interface(self) -> &'static str {
        self.layout().0
    }

    pub fn layout(self) -> (&'static str, &'static str, &'static str) {
        let lib = std::env::consts::DLL_EXTENSION;
        match self {
            Self::LauncherUi => ("launcher-ui", "core.launcher-ui", "rcc"),
            Self::ClientProtocol => ("client-protocol", "core.client-protocol", "json"),
            Self::Pacing => ("video-pacing", "core.vrr", lib),
            Self::Host => ("host-provider", "core.host-provider", lib),
            Self::Session => ("session-provider", "core.session-provider", lib),
            Self::SessionHooks => ("session-hooks", "core.session-hooks", lib),
            Self::Decoder => ("video-decode", "core.video-decode", lib),
            Self::Renderer => ("video-render", "core.video-render", lib),
            Self::VideoFilter => ("video-filter", "core.video-filter", lib),
            Self::VideoRepair => ("video-repair", "core.video-repair", lib),
            Self::VideoSource => ("video-source", "core.video-source", lib),
            Self::VideoDraw => ("video-draw", "core.video-draw", lib),
            Self::Controllers => ("controller-source", "core.controller-source", lib),
            Self::Desktop => ("desktop-input", "core.desktop-input", lib),
            Self::Audio => ("audio-output", "core.audio-output", lib),
            Self::Data => ("data-output", "core.data-output", lib),
        }
    }

    pub fn sharing(self) -> Sharing {
        match self {
            Self::LauncherUi | Self::Host | Self::Session => Sharing::Single,
            Self::VideoSource
            | Self::VideoDraw
            | Self::Desktop
            | Self::ClientProtocol
            | Self::SessionHooks => Sharing::Shared,
            _ => Sharing::Exclusive,
        }
    }

    /// A stackable operation must support explicit handoff to the next implementation.
    pub fn can_stack(self) -> bool {
        matches!(
            self,
            Self::Pacing | Self::VideoFilter | Self::VideoDraw | Self::Desktop
        )
    }

    /// Contracts where running one plugin behind another makes sense.
    pub fn can_support(self) -> bool {
        if self == Self::Pacing {
            return true;
        }
        matches!(
            self,
            Self::VideoFilter | Self::VideoDraw | Self::Desktop | Self::ClientProtocol
        )
    }

    /// One that fails here is dropped with a warning and the rest carry on.
    /// Elsewhere going on without it could send wrong input or skip a check.
    pub fn is_extra(self) -> bool {
        if self == Self::Pacing {
            return true;
        }
        matches!(
            self,
            Self::VideoFilter | Self::VideoDraw | Self::VideoSource
        )
    }

    /// What a plugin controls if its binding does not say. A desktop mapper
    /// takes all input, as the only one always did. An empty list watches.
    fn default_claims(self) -> Vec<String> {
        match (self, self.sharing()) {
            (Self::Desktop, _) => INPUT.map(String::from).to_vec(),
            (_, Sharing::Exclusive) => vec![self.layout().0.into()],
            _ => vec![],
        }
    }

    /// The claim in its one spelling, or None if this contract has no such.
    fn claim(self, name: &str) -> Option<String> {
        match self {
            Self::VideoDraw => PICTURE.contains(&name).then(|| name.into()),
            Self::Desktop => match name.strip_prefix(KEY) {
                Some(key) => canonical_key(key),
                None => INPUT.contains(&name).then(|| name.into()),
            },
            _ => None,
        }
    }

    fn directory(self, manager: &Manager) -> Result<Option<PathBuf>> {
        if let Some(root) = crate::storage::bundled_plugins(&manager.paths)? {
            return Ok(Some(root));
        }
        let exe = std::env::current_exe()?;
        if crate::storage::system_launcher(&exe) {
            return Ok(None);
        }
        let dir = exe.parent().ok_or("cannot locate application package")?;
        Ok(Some(if cfg!(windows) && matches!(self, Self::LauncherUi) {
            dir.join("UI/core-plugins")
        } else {
            dir.join("core-plugins")
        }))
    }

    fn owner(self, manager: &Manager) -> Option<&Provider> {
        manager
            .linked_defaults
            .iter()
            .find(|p| p.slot == Some(self))
    }

    fn updates_enabled(self, manager: &Manager) -> bool {
        (!manager.bundled_providers_only || self == Self::ClientProtocol)
            && streaming_updates::sources_enabled()
    }

    pub fn beside_backend(self, manager: &Manager) -> Result<Option<Provider>> {
        if self.owner(manager).is_none() {
            let Some(root) = self.directory(manager)? else {
                return Ok(None);
            };
            if !self.updates_enabled(manager) {
                return self.resolve(&root);
            }
            if self.resolve(&root)?.is_none() && self.sharing() != Sharing::Single {
                return Ok(None);
            }
        }
        Ok(self
            .all_beside_backend(manager)?
            .into_iter()
            .flatten()
            .find(|p| p.incumbent))
    }

    fn all_beside_backend(self, manager: &Manager) -> Result<Vec<Result<Provider>>> {
        self.with_default(manager, self.owner(manager))
    }

    fn with_default(
        self,
        manager: &Manager,
        owner: Option<&Provider>,
    ) -> Result<Vec<Result<Provider>>> {
        let mut entries = self.packaged_beside_backend(manager)?;
        if let Some(owner) = owner {
            if entries.len() >= MAX_PROVIDERS {
                return Err(format!("too many {} providers", self.layout().0).into());
            }
            for p in entries.iter_mut().flatten() {
                if p.id() == owner.id() {
                    return Err(format!("{} is bound twice", owner.id()).into());
                }
                // There is just one incumbent. Even the plain package binding
                // must either support this default or win an explicit choice.
                p.incumbent = false;
            }
            entries.insert(0, Ok(owner.clone()));
        }
        Ok(entries)
    }

    /// Only a compiled identity or a trusted package binding can opt in. A
    /// secondary contract follows its library owner's selection atomically.
    fn packaged_beside_backend(self, manager: &Manager) -> Result<Vec<Result<Provider>>> {
        let Some(root) = self.directory(manager)? else {
            return Ok(Vec::new());
        };
        let mut entries = self.resolve_all(&root)?;
        if !self.updates_enabled(manager) {
            return Ok(entries);
        }
        let linked = entries.is_empty();
        if linked {
            // The built-in GameStream pair shares state. Stage a first native
            // migration until both halves are installed and verified.
            let peer = match self {
                Slot::Host => Some(Slot::Session),
                Slot::Session => Some(Slot::Host),
                _ => None,
            };
            if let Some(peer) = peer
                && peer.resolve(&root)?.is_none()
            {
                let ready = defaults(manager, peer).any(|p| {
                    let d = p.descriptor;
                    d.version.is_some_and(|v| {
                        streaming_updates::selected(&module_for(peer, &d.id, &d.contract, &v))
                            .is_ok_and(|installed| installed.is_some())
                    })
                });
                if !ready {
                    return Ok(entries);
                }
            }
            entries.extend(defaults(manager, self).map(Ok));
        }
        let mut found = Vec::new();
        for entry in entries {
            let mut p = match entry {
                Err(err) => {
                    found.push(Err(err));
                    continue;
                }
                Ok(p) => p,
            };
            let d = &p.descriptor;
            let selection = (|| -> Result<Option<streaming_updates::Installed>> {
                if let Some(owner) = &p.library {
                    for &slot in Slot::MEDIA {
                        for candidate in slot.resolve_all(&root)?.into_iter().flatten() {
                            let primary = &candidate.descriptor;
                            if primary.id == *owner
                                && candidate.library.is_none()
                                && let Some(version) = primary.version.as_deref()
                            {
                                return selected(slot, owner, &primary.contract, version);
                            }
                        }
                    }
                    return Ok(None);
                }
                let Some(version) = d.version.as_deref() else {
                    return Ok(None);
                };
                let update = selected(self, &d.id, &d.contract, version)?;
                if self == Slot::ClientProtocol
                    && let Some(u) = &update
                {
                    p.protocol = Some(Bindings::parse(&u.bytes, &p.settings)?);
                }
                Ok(update)
            })();
            match selection {
                Ok(Some(update)) => {
                    p.path = update.path;
                    p.descriptor.version = Some(update.version.to_string());
                    p.descriptor.packaged = true;
                }
                other => {
                    if other.is_err() {
                        eprintln!("{} verification failed, using bundled provider", d.id);
                    }
                    if linked {
                        continue;
                    }
                }
            }
            found.push(Ok(p));
        }
        Ok(found)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture(self, root: &Path) -> Result<Selection> {
        let provider = self.resolve(root)?.ok_or("missing fixture")?;
        let config = provider.page(&Default::default())?.config;
        Ok(Selection {
            provider,
            config,
            next: vec![],
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn arranged(self, root: &Path, picks: &[(&str, &str)]) -> Result<Arranged> {
        let picks = picks
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        let mut providers = self
            .resolve_all(root)?
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        if providers
            .iter()
            .any(|p| p.links.source.is_some() || p.links.all().next().is_some())
        {
            for slot in Self::HOST.iter().chain(Self::MEDIA).filter(|s| **s != self) {
                providers.extend(slot.resolve_all(root)?.into_iter().flatten());
            }
        }
        let found = plan(&providers, &Default::default(), &picks)
            .into_iter()
            .filter(|p| p.slot == Some(self) && !p.resolved.disabled)
            .map(|provider| {
                Ok(Selection {
                    config: provider.page(&Default::default())?.config,
                    provider,
                    next: vec![],
                })
            })
            .collect::<Result<Vec<_>>>()?;
        resolved_slot(self, found, &picks)
    }

    /// Absence selects the linked default. A broken explicit selection must
    /// not quietly run a different implementation.
    fn resolve(self, root: &Path) -> Result<Option<Provider>> {
        self.read(root, "")
    }

    /// `<slot>.json`, then each `<slot>.<name>.json` by name. The latter must
    /// bind `<family>.<name>`, so two packages can only collide by using the
    /// same file.
    fn resolve_all(self, root: &Path) -> Result<Vec<Result<Provider>>> {
        let mut found: Vec<_> = self.resolve(root).transpose().into_iter().collect();
        if self.sharing() == Sharing::Single {
            return Ok(found);
        }
        let slot = self.layout().0;
        let mut names = Vec::new();
        match fs::read_dir(root) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
            Ok(dir) => {
                for entry in dir {
                    let file = entry?.file_name();
                    if let Some(name) = file.to_str().and_then(|f| {
                        f.strip_prefix(slot)?
                            .strip_prefix('.')?
                            .strip_suffix(".json")
                    }) {
                        names.push(name.to_owned());
                    }
                }
            }
        }
        if names.len() + found.len() > MAX_PROVIDERS {
            return Err(format!("more than {MAX_PROVIDERS} {slot} bindings").into());
        }
        names.sort();
        for name in names {
            let provider = self
                .read(root, &name)
                .and_then(|p| p.ok_or_else(|| format!("{slot}.{name} binding disappeared").into()))
                .and_then(|p| {
                    if found
                        .iter()
                        .flatten()
                        .any(|other| other.descriptor.id == p.descriptor.id)
                    {
                        return Err(format!("{} is bound twice", p.descriptor.id).into());
                    }
                    Ok(p)
                });
            found.push(provider);
        }
        Ok(found)
    }

    fn read(self, root: &Path, name: &str) -> Result<Option<Provider>> {
        let (slot, _, ext) = self.layout();
        let dot = if name.is_empty() { "" } else { "." };
        let binding = root.join(format!("{slot}{dot}{name}.json"));
        match fs::symlink_metadata(&binding) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Ok(m) if m.is_file() => (),
            _ => return Err(format!("invalid {slot} binding file").into()),
        }
        let limit = match self {
            Self::LauncherUi => 4096,
            Self::Pacing => 4096,
            _ => 64 * 1024,
        };
        let bytes = bounded_file(&binding, limit)?;
        let mut p: Provider =
            serde_json::from_slice(&bytes).map_err(|_| format!("invalid {slot} binding"))?;
        self.validate_binding(&mut p, name)?;
        let d = &mut p.descriptor;
        d.packaged = true;
        p.path = root.join(format!("{}.{ext}", p.library.as_ref().unwrap_or(&d.id)));
        if !fs::symlink_metadata(&p.path).is_ok_and(|m| m.is_file()) {
            return Err(format!("missing {slot} artifact for {}", d.id).into());
        }
        if self == Self::ClientProtocol {
            // Admit the data once. A running invocation never reopens it.
            let bytes = bounded_file(&p.path, 16 * 1024)?;
            p.protocol = Some(Bindings::parse(&bytes, &p.settings)?);
        }
        Ok(Some(p))
    }

    fn validate_binding(self, p: &mut Provider, name: &str) -> Result<()> {
        let (slot, family, ext) = self.layout();
        let d = &mut p.descriptor;
        if self.lends_sdl() && d.contract == format!("{slot}/1") {
            return Err(crate::native::built_for_sdl2(&d.id).into());
        }
        if d.contract != self.contract()
            || !manifest::text(&d.name, 128, false)
            || d.id.len() > 64
            || !valid_slot_id(&d.id, family)
            || !name.is_empty() && d.id != format!("{family}.{name}")
            || p.library.as_ref().is_some_and(|id| {
                ext != std::env::consts::DLL_EXTENSION
                    || !Self::MEDIA.contains(&self)
                    || !valid_core_id(id)
            })
            || !settings::supported(&p.settings)
        {
            return Err(format!("incompatible {slot} provider or settings").into());
        }
        if !p.supports.is_empty()
            && (!self.can_support()
                || p.supports.len() > MAX_PROVIDERS
                || p.supports
                    .keys()
                    .any(|id| *id == d.id || !valid_slot_id(id, family)))
        {
            return Err(format!("{} cannot support those plugins for {slot}", d.id).into());
        }
        if !p.links.valid(&d.id, false)
            || p.provides.len() > 16
            || p.provides.iter().any(|(k, v)| {
                k.is_empty()
                    || k.len() > 64
                    || !k
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
                    || v.len() > 128
                    || semver::Version::parse(v).is_err()
            })
            || (!p.provides.is_empty() && p.links.source.is_none())
            || (self == Self::LauncherUi || self == Self::ClientProtocol)
                && (!p.provides.is_empty() || p.links.all().next().is_some())
        {
            return Err(format!("invalid dependencies or exports for {}", d.id).into());
        }
        let declared = match &p.claims {
            None => self
                .default_claims()
                .into_iter()
                .map(|k| (k, Mode::Exclusive))
                .collect(),
            Some(Declaration::Names(names)) => names
                .iter()
                .map(|k| (k.clone(), Mode::Exclusive))
                .collect::<Vec<_>>(),
            Some(Declaration::Modes(m)) => m.iter().map(|(k, v)| (k.clone(), *v)).collect(),
        };
        if declared.len() > 32 || (self.sharing() == Sharing::Exclusive && declared.len() != 1) {
            return Err(format!("invalid claims for {}", d.id).into());
        }
        for (key, mode) in declared {
            let claim = if self.sharing() == Sharing::Exclusive
                && key == slot
                && !matches!(p.claims, Some(Declaration::Names(_)))
            {
                key
            } else {
                self.claim(&key)
                    .ok_or_else(|| format!("{} claims unknown {key}", d.id))?
            };
            if (mode == Mode::Stackable && !self.can_stack())
                || p.modes.insert(claim, mode).is_some()
            {
                return Err(format!("invalid or repeated claim for {}", d.id).into());
            }
        }
        for (claim, src) in &p.yield_to {
            if !p.modes.contains_key(claim) || !p.links.all().any(|(url, _, _)| url == src) {
                return Err(format!("invalid conditional claim {claim} for {}", d.id).into());
            }
        }
        p.incumbent = name.is_empty();
        d.version = d
            .version
            .take()
            .filter(|v| v.len() <= 128 && semver::Version::parse(v).is_ok());
        if p.links.source.is_some() && d.version.is_none() {
            return Err(format!("{} needs a release version", d.id).into());
        }
        p.slot = Some(self);
        Ok(())
    }
}

impl Provider {
    fn linked(m: Descriptor) -> Self {
        Self {
            descriptor: Descriptor {
                id: m.id.into(),
                name: m.name.into(),
                contract: m.contract.into(),
                version: m.version.map(String::from),
                packaged: false,
                fields: None,
            },
            settings: m.fields.map(|make| make()).unwrap_or_default(),
            library: None,
            links: Default::default(),
            provides: Default::default(),
            yield_to: Default::default(),
            modes: Default::default(),
            resolved: Default::default(),
            _old_conflict: (),
            _privileges: (),
            supports: Supports::new(),
            claims: None,
            incumbent: false,
            slot: None,
            protocol: None,
            path: PathBuf::new(),
            entry: None,
        }
    }

    pub(super) fn page(&self, prefs: &store::CoreSettings) -> Result<settings::Page<'_>> {
        settings::Page::core(&self.descriptor, &self.settings, prefs)
    }

    pub fn id(&self) -> &str {
        &self.descriptor.id
    }

    /// True only for a process-local callback explicitly registered by the
    /// embedding application. Deserializing a package cannot set this flag.
    pub fn is_linked(&self) -> bool {
        self.entry.is_some()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn claimant(&self, claim: &str) -> Claimant<'_> {
        Claimant {
            id: &self.descriptor.id,
            version: self.descriptor.version.as_deref(),
            supports: &self.supports,
            explicit: matches!(self.claims, Some(Declaration::Modes(_)))
                || self.links.all().next().is_some(),
            stackable: self.modes.get(claim) == Some(&Mode::Stackable),
            dependencies: &self.resolved.ids,
            incompatible: &self.resolved.incompatible,
            incumbent: self.incumbent,
        }
    }

    /// What it wants to control alone, unless its own switch is off.
    pub fn claims(&self, off: bool) -> Vec<String> {
        if off {
            return Vec::new();
        }
        self.modes
            .keys()
            .filter(|c| !self.resolved.yielded.contains_key(*c))
            .cloned()
            .collect()
    }

    pub fn imports(&self) -> &[Import] {
        &self.resolved.imports
    }

    pub fn declared_claims(&self) -> Vec<String> {
        self.modes.keys().cloned().collect()
    }

    /// `off` in the binding's own settings. A plain filter reads that itself.
    fn off(&self, config: &Config) -> bool {
        config.get("enabled").and_then(|v| v.as_bool()) == Some(false)
    }
}

/// The user's answers to clashes, by claim.
pub(super) type Picks = BTreeMap<String, String>;

/// Everyone who wants each claim.
fn wanted<'a>(
    all: impl Iterator<Item = (&'a Provider, Vec<String>)>,
) -> BTreeMap<String, Vec<Claimant<'a>>> {
    let mut map = BTreeMap::<String, Vec<_>>::new();
    for (provider, claims) in all {
        for claim in claims {
            map.entry(claim.clone())
                .or_default()
                .push(provider.claimant(&claim));
        }
    }
    map
}

struct Decided<'a> {
    leads: BTreeMap<String, Lead>,
    /// Everyone still in the running for each claim that needed an answer.
    questions: BTreeMap<String, Vec<Claimant<'a>>>,
    out: BTreeSet<String>,
}

/// Decide every claim of one slot. Answers count first, since a plugin they
/// leave out is no longer in the way of anyone else.
fn decide<'a>(slot: Slot, mut all: Vec<(&'a Provider, Vec<String>)>, picks: &Picks) -> Decided<'a> {
    let mut questions = BTreeMap::new();
    let mut out = BTreeSet::new();
    loop {
        let mut leads = BTreeMap::new();
        let mut open = BTreeMap::new();
        let (mut lost, mut stuck) = (BTreeSet::new(), BTreeSet::new());
        for (claim, who) in wanted(all.iter().map(|(p, claims)| (*p, claims.clone()))) {
            let Settled { lead, clash } =
                claims::settle(&who, picks.get(&claim).map(String::as_str));
            let kept: Vec<_> = lead.iter().flat_map(Lead::ids).collect();
            let losers = if clash { &mut stuck } else { &mut lost };
            losers.extend(
                who.iter()
                    .map(|c| c.id)
                    .filter(|id| !kept.contains(id))
                    .map(String::from),
            );
            if let Some(lead) = lead {
                leads.insert(claim.clone(), lead);
            }
            if clash {
                open.insert(claim, who);
            } else if claims::settle(&who, None).clash {
                questions.entry(claim).or_insert(who);
            }
        }
        // Half a picture plugin only gets in the way. A mapper that lost the
        // mouse is still a good keyboard mapper.
        if slot == Slot::Desktop {
            lost.append(&mut stuck);
            questions.append(&mut open);
            lost.retain(|id| !leads.values().any(|l| l.ids().contains(&id.as_str())));
            return Decided {
                leads,
                questions,
                out: lost,
            };
        }
        let gone = if lost.is_empty() {
            questions.append(&mut open);
            stuck
        } else {
            lost
        };
        if gone.is_empty() {
            return Decided {
                leads,
                questions,
                out,
            };
        }
        all.retain(|(p, _)| !gone.contains(p.id()));
        out.extend(gone);
    }
}

/// Questions for the user. Empty unless plugins really want the same thing and
/// their authors have not settled it.
pub(super) fn choices(
    providers: &[Provider],
    prefs: &store::CoreSettings,
    picks: &Picks,
) -> Vec<claims::Choice> {
    let providers = plan(providers, prefs, picks);
    let mut found = Vec::new();
    for slot in Slot::HOST.iter().chain(Slot::MEDIA) {
        let all = providers
            .iter()
            .filter(|p| p.slot == Some(*slot) && p.resolved.available())
            .map(|p| (p, p.claims(false)))
            .collect();
        found.extend(
            decide(*slot, all, picks)
                .questions
                .into_iter()
                .filter_map(|(claim, who)| {
                    claims::choice(&claim, &who, picks.get(&claim).map(String::as_str))
                }),
        );
    }
    found.extend(super::client_protocol::choices(&providers, picks));
    found
}

/// What a claim is called in messages and in the launcher.
pub(super) fn title(claim: &str) -> String {
    match claim {
        "video-pacing" => "Frame pacing",
        "video-decode" => "Video decoding",
        "video-render" => "Video output",
        "video-filter" => "Video filter",
        "video-repair" => "Frame smoothing",
        "controller-source" => "Controllers",
        "audio-output" => "Audio output",
        "data-output" => "Data output",
        EFFECT => "Picture effect",
        VIEW => "Which part of the picture shows",
        PLACE => "Where the picture goes",
        KEYS => "Keyboard",
        MOUSE => "Mouse",
        TOUCH => "Touch",
        _ => {
            return match claim.strip_prefix(KEY) {
                Some(key) => format!("{key} key"),
                None => super::client_protocol::title(claim),
            };
        }
    }
    .into()
}

/// Inventory is metadata only. An unavailable optional module must not prevent
/// repairing other plugins or launching a replacement UI.
pub(super) fn inventory(manager: &Manager) -> Vec<Provider> {
    let mut providers: Vec<_> = metadata(manager).collect();
    for slot in Slot::HOST.iter().chain(Slot::MEDIA) {
        let found = slot
            .all_beside_backend(manager)
            .unwrap_or_else(|e| vec![Err(e)]);
        if !found.is_empty() {
            let contract = slot.contract();
            providers.retain(|old| {
                old.descriptor.contract != contract
                    && !found
                        .iter()
                        .flatten()
                        .any(|p| p.descriptor.id == old.descriptor.id)
            });
        }
        providers.extend(found.into_iter().flatten());
    }
    if !providers
        .iter()
        .any(|p| p.descriptor.id == "core.session-provider.gamestream" && !p.descriptor.packaged)
    {
        providers.retain(|p| p.descriptor.id != "core.common-c");
    }
    providers
}

/// One immutable copy of the preferences for the current invocation, shared
/// across factories. Load lazily so a stock CLI launch needs no plugin store.
pub struct Preferences {
    manager: Manager,
    settings: Option<store::CoreSettings>,
    choices: Option<Picks>,
    planned: Option<Vec<Provider>>,
    checked_lock: bool,
}

impl Preferences {
    pub(crate) fn new(manager: Manager) -> Self {
        Self {
            manager,
            settings: None,
            choices: None,
            planned: None,
            checked_lock: false,
        }
    }

    fn config(&mut self, provider: &Provider) -> Result<Config> {
        if provider.settings.is_empty() {
            return Ok(Config::new());
        }
        if self.settings.is_none() {
            self.settings = Some(store::read_core(&self.manager)?);
        }
        let page = provider.page(self.settings.as_ref().unwrap())?;
        if page.invalid {
            return Err(format!(
                "Invalid settings for {}. Reset them in Plugins before starting.",
                page.id
            )
            .into());
        }
        Ok(page.config)
    }

    pub fn linked(&mut self, descriptor: Descriptor) -> Result<Config> {
        self.config(&Provider::linked(descriptor))
    }

    pub(super) fn picks(&mut self) -> Result<&Picks> {
        if self.choices.is_none() {
            self.choices = Some(store::read_picks(&self.manager)?);
        }
        Ok(self.choices.as_ref().unwrap())
    }

    /// The one plugin of a slot that cannot have others behind it.
    pub fn select(&mut self, slot: Slot) -> Result<Option<Selection>> {
        debug_assert!(slot.sharing() != Sharing::Shared && !slot.can_support());
        Ok(self.arrange(slot)?.plugins.pop())
    }

    /// Everything that runs for a slot.
    pub fn arrange(&mut self, slot: Slot) -> Result<Arranged> {
        if !self.checked_lock {
            if let Some(dir) = Slot::Desktop.directory(&self.manager)? {
                let lock = dir.join("plugins.lock.json");
                if lock.try_exists()? {
                    lock::verify(&inventory(&self.manager), &bounded_file(&lock, 512 * 1024)?)?;
                }
            }
            self.checked_lock = true;
        }
        let mut found = Vec::new();
        for provider in slot.all_beside_backend(&self.manager)? {
            let addon = provider.as_ref().is_ok_and(|p| !p.incumbent);
            let selected = provider.and_then(|provider| {
                let config = self.config(&provider)?;
                Ok(Selection {
                    provider,
                    config,
                    next: vec![],
                })
            });
            match selected {
                Ok(s) => found.push(s),
                Err(e) if slot.is_extra() && (addon || slot.sharing() == Sharing::Shared) => {
                    crate::incident::warn(
                        "plugin.load",
                        "Plugin unavailable",
                        e,
                        "Continuing without this plugin",
                    );
                }
                Err(e) => return Err(e),
            }
        }
        // Off means not even loaded. A lone plain binding still sees its own
        // switch, since filters have always read that themselves.
        let on = found.iter().filter(|s| !s.off()).count();
        let overlay = matches!(slot, Slot::VideoDraw | Slot::VideoSource);
        found.retain(|s| {
            !s.off() || s.provider.entry.is_none() && s.provider.incumbent && on == 0 && !overlay
        });
        let none = Picks::new();
        let needs_plan = found
            .iter()
            .any(|s| s.provider.links.source.is_some() || s.provider.links.all().next().is_some());
        if needs_plan {
            if self.planned.is_none() {
                if self.settings.is_none() {
                    self.settings = Some(store::read_core(&self.manager)?);
                }
                self.picks()?;
                self.planned = Some(plan(
                    &inventory(&self.manager),
                    self.settings.as_ref().unwrap(),
                    self.choices.as_ref().unwrap(),
                ));
            }
            for selection in &mut found {
                let resolved = self
                    .planned
                    .as_ref()
                    .unwrap()
                    .iter()
                    .find(|p| p.id() == selection.provider.id())
                    .ok_or("plugin bindings changed during selection")?;
                selection.provider.resolved = resolved.resolved.clone();
            }
        }
        resolved_slot(slot, found, if on > 1 { self.picks()? } else { &none })
    }
}

fn resolved_slot(slot: Slot, mut found: Vec<Selection>, picks: &Picks) -> Result<Arranged> {
    for s in &found {
        if let Some(problem) = &s.provider.resolved.problem {
            if !slot.is_extra() || s.provider.incumbent && slot.sharing() != Sharing::Shared {
                return Err(problem.clone().into());
            }
            crate::incident::warn(
                "plugin.dependency",
                "Plugin unavailable",
                problem,
                "Continuing without this plugin",
            );
        }
    }
    found.retain(|s| {
        s.provider.resolved.problem.is_none()
            && (slot.sharing() != Sharing::Exclusive || !s.provider.claims(false).is_empty())
    });
    Ok(settle(slot, found, picks))
}

/// Decide each claim and put every plugin before the ones it runs.
fn settle(slot: Slot, mut found: Vec<Selection>, picks: &Picks) -> Arranged {
    let all = found
        .iter()
        .map(|s| (&s.provider, s.provider.claims(false)))
        .collect();
    let Decided {
        leads,
        questions,
        out,
    } = decide(slot, all, picks);
    for (claim, who) in questions {
        let Settled { lead, clash } = claims::settle(&who, picks.get(&claim).map(String::as_str));
        if !clash {
            continue;
        }
        crate::incident::warn(
            "plugin.clash",
            "Plugins want the same thing",
            format!(
                "{} is wanted by {}",
                title(&claim),
                who.iter().map(|c| c.id).collect::<Vec<_>>().join(" and ")
            ),
            &format!(
                "{} until you pick one under Settings, Plugins, Core",
                lead.map_or("None of them runs".into(), |l| format!(
                    "Only {} runs",
                    l.id
                ))
            ),
        );
    }
    found.retain(|s| !out.contains(s.provider.id()));
    fn link(lead: &Lead, found: &mut [Selection]) {
        for next in &lead.next {
            let s = found
                .iter_mut()
                .find(|s| s.provider.id() == lead.id)
                .unwrap();
            if !s.next.contains(&next.id) {
                s.next.push(next.id.clone());
            }
            link(next, found);
        }
    }
    leads.values().for_each(|lead| link(lead, &mut found));
    // Depth first, so whatever a plugin runs is placed before it, then turned
    // around. Picks for two claims can form a circle. That one loses a link.
    let mut plugins = Vec::new();
    let mut todo: Vec<_> = found
        .iter()
        .rev()
        .map(|s| (s.provider.id().to_string(), false))
        .collect();
    while let Some((id, ready)) = todo.pop() {
        let Some(at) = found.iter().position(|s| s.provider.id() == id) else {
            continue;
        };
        if ready {
            plugins.push(found.remove(at));
        } else {
            let behind: Vec<_> = found[at]
                .next
                .iter()
                .filter(|n| !todo.iter().any(|(id, ready)| *ready && id == *n))
                .map(|n| (n.clone(), false))
                .collect();
            todo.push((id, true));
            todo.extend(behind);
        }
    }
    plugins.reverse();
    let chain = leads
        .iter()
        .map(|(claim, lead)| (claim.clone(), lead.chain()))
        .collect();
    Arranged { plugins, chain }
}

pub struct Selection {
    pub provider: Provider,
    pub config: Config,
    /// Plugins it supports and runs itself.
    pub next: Vec<String>,
}
impl Selection {
    fn off(&self) -> bool {
        self.provider.off(&self.config)
    }
}

pub struct Arranged {
    /// Each before the ones it runs.
    pub plugins: Vec<Selection>,
    /// Who answers for a claim, and who after that.
    pub chain: BTreeMap<String, Vec<String>>,
}

pub(super) fn valid_core_id(id: &str) -> bool {
    id.len() <= 64 && id != "core" && valid_slot_id(id, "core")
}

fn valid_slot_id(id: &str, family: &str) -> bool {
    id == family
        || id
            .strip_prefix(family)
            .and_then(|s| s.strip_prefix('.'))
            .is_some_and(|suffix| {
                suffix.split('.').all(|part| {
                    part.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                })
            })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn protocol_selection_distinguishes_absent_from_invalid_artifacts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let slot = Slot::ClientProtocol;
        assert!(slot.resolve(root).unwrap().is_none());
        let binding = serde_json::json!({
            "id": "core.client-protocol", "name": "Example", "contract": "client-protocol/1",
            "settings": [{"key":"enabled","kind":"boolean","label":"Mode","default":false}]
        });
        fs::write(root.join("client-protocol.json"), binding.to_string()).unwrap();
        let artifact = root.join("core.client-protocol.json");
        assert!(slot.resolve(root).is_err());
        fs::create_dir(&artifact).unwrap();
        assert!(slot.resolve(root).is_err());
        fs::remove_dir(&artifact).unwrap();
        fs::write(&artifact, b"{").unwrap();
        assert!(slot.resolve(root).is_err());
        let mut bytes =
            br#"{"query":[{"on":"launch","field":"sampleMode","setting":"enabled"}]}"#.to_vec();
        bytes.resize(16 * 1024, b' ');
        fs::write(&artifact, &bytes).unwrap();
        let selected = slot.resolve(root).unwrap().unwrap();
        bytes.push(b' ');
        fs::write(&artifact, bytes).unwrap();
        assert!(slot.resolve(root).is_err());
        assert!(selected.protocol.is_some());
    }

    struct Package(tempfile::TempDir);
    impl Package {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }
        /// `file` is `<slot>` or `<slot>.<name>`.
        fn add(&self, file: &str, more: serde_json::Value) {
            let (slot, name) = file
                .split_once('.')
                .map_or((file, String::new()), |(s, n)| (s, format!(".{n}")));
            let family = if slot == "video-pacing" {
                "core.vrr".into()
            } else {
                format!("core.{slot}")
            };
            let id = format!("{family}{name}");
            let contract = Slot::MEDIA
                .iter()
                .chain(Slot::HOST)
                .find(|s| s.layout().0 == slot)
                .unwrap()
                .contract();
            let mut b =
                serde_json::json!({"id":id,"name":file,"version":"1.9.7","contract":contract});
            b.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            fs::write(
                self.0
                    .path()
                    .join(format!("{id}.{}", std::env::consts::DLL_EXTENSION)),
                [],
            )
            .unwrap();
            fs::write(self.0.path().join(format!("{file}.json")), b.to_string()).unwrap();
        }
        fn arranged(
            &self,
            slot: Slot,
            picks: &[(&str, &str)],
        ) -> (Vec<String>, BTreeMap<String, Vec<String>>) {
            let short = |id: &str| id.rsplit('.').next().unwrap().to_string();
            let a = slot.arranged(self.0.path(), picks).unwrap();
            (
                a.plugins.iter().map(|s| short(s.provider.id())).collect(),
                a.chain
                    .into_iter()
                    .map(|(c, ids)| (c, ids.iter().map(|i| short(i)).collect()))
                    .collect(),
            )
        }
        fn questions(
            &self,
            slot: Slot,
            picks: &[(&str, &str)],
        ) -> Vec<(String, bool, Vec<String>)> {
            let all: Vec<_> = slot
                .resolve_all(self.0.path())
                .unwrap()
                .into_iter()
                .flatten()
                .collect();
            let picks = picks
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect();
            choices(&all, &Default::default(), &picks)
                .into_iter()
                .map(|c| (c.claim, c.needed, c.active))
                .collect()
        }
    }

    #[test]
    fn module_list_uses_only_versioned_distribution_bindings() {
        let package = Package::new();
        let manager = Manager::new(
            "example.client",
            "1.0.0",
            crate::Paths {
                private_data: None,
                bundled_plugins: Some(package.0.path().to_owned()),
            },
        )
        .unwrap();
        let list = || manager.module("list", "").unwrap()["modules"].take();
        assert_eq!(list(), serde_json::json!([]));
        package.add("video-pacing", serde_json::json!({}));
        package.add("video-draw.zoom", serde_json::json!({}));
        package.add("video-filter", serde_json::json!({"version": null}));
        let owner = "core.video-draw.zoom";
        package.add("desktop-input.zoom", serde_json::json!({"library": owner}));
        assert_eq!(
            list(),
            serde_json::json!([
                {"id": "client.vrr", "contract": "video-pacing/1",
                 "target": streaming_updates::TARGET, "bundled": "1.9.7"},
                {"id": owner, "contract": "video-draw/2",
                 "target": streaming_updates::TARGET, "bundled": "1.9.7"}
            ])
        );
        let shared = manager
            .module("update", "core.desktop-input.zoom")
            .unwrap_err();
        assert!(shared.to_string().contains(owner));
        assert!(manager.module("status", "core.video-filter").is_err());
        assert!(manager.module("status", "tsuki.shadow-lift").is_err());
    }

    #[test]
    fn a_slot_keeps_every_usable_provider() {
        let p = Package::new();
        let root = p.0.path();
        let ids = |slot: Slot| {
            slot.resolve_all(root)
                .unwrap()
                .into_iter()
                .map(|p| p.map(|p| p.descriptor.id).unwrap_or_default())
                .collect::<Vec<_>>()
        };
        let slot = Slot::VideoDraw;
        assert!(ids(slot).is_empty());
        assert!(slot.resolve_all(&root.join("absent")).unwrap().is_empty());
        for file in ["video-draw", "video-draw.zoom", "video-draw.cursor"] {
            p.add(file, serde_json::json!({}));
        }
        // The file name fixes the ID. One bad package leaves the rest alone.
        p.add(
            "video-draw.other",
            serde_json::json!({"id":"core.video-draw.zoom"}),
        );
        assert_eq!(
            ids(slot),
            [
                "core.video-draw",
                "core.video-draw.cursor",
                "",
                "core.video-draw.zoom"
            ]
        );
        fs::remove_file(root.join("video-draw.other.json")).unwrap();
        p.add(
            "video-draw",
            serde_json::json!({"id":"core.video-draw.zoom"}),
        );
        assert_eq!(
            ids(slot),
            ["core.video-draw.zoom", "core.video-draw.cursor", ""]
        );
        p.add("video-draw", serde_json::json!({}));

        // A shared library is another package ID, never a path.
        p.add(
            "video-draw.cursor",
            serde_json::json!({"library":"core.video-draw.zoom"}),
        );
        let shared = slot.read(root, "cursor").unwrap().unwrap();
        assert_eq!(
            shared.path(),
            root.join(format!(
                "core.video-draw.zoom.{}",
                std::env::consts::DLL_EXTENSION
            ))
        );
        for bad in ["../core.video-draw.zoom", "zoom", "core.absent", ""] {
            p.add("video-draw.cursor", serde_json::json!({"library":bad}));
            assert!(slot.read(root, "cursor").is_err(), "{bad}");
        }
        p.add("video-draw.cursor", serde_json::json!({}));
        for i in 0..MAX_PROVIDERS {
            p.add(&format!("video-draw.p{i}"), serde_json::json!({}));
        }
        assert!(slot.resolve_all(root).is_err());
    }

    #[test]
    fn claims_support_and_dependencies_are_checked_against_the_contract() {
        let p = Package::new();
        let check = |file: &str, more: serde_json::Value| {
            p.add(file, more);
            let (slot, name) = file.split_once('.').unwrap();
            Slot::HOST
                .iter()
                .chain(Slot::MEDIA)
                .find(|s| s.layout().0 == slot)
                .unwrap()
                .read(p.0.path(), name)
                .map(|p| p.unwrap().declared_claims())
        };
        use serde_json::json;
        assert_eq!(
            check(
                "video-draw.a",
                json!({"claims":["picture.view","picture.place"]})
            )
            .unwrap()
            .len(),
            2
        );
        // Keys have one spelling, whatever the author typed.
        assert_eq!(
            check("desktop-input.a", json!({"claims":["input.key.f8"]})).unwrap(),
            ["input.key.F8"]
        );
        for (file, bad) in [
            ("video-draw.a", json!({"claims":["picture"]})),
            ("video-draw.a", json!({"claims":["input.keys"]})),
            (
                "video-draw.a",
                json!({"claims":["picture.view","picture.view"]}),
            ),
            (
                "desktop-input.a",
                json!({"claims":["input.key.F8","input.key.f8"]}),
            ),
            ("desktop-input.a", json!({"claims":["input.key.Nonsense"]})),
            ("video-filter.a", json!({"claims":["video-filter"]})),
            (
                "video-filter.a",
                json!({"supports":{"core.video-filter.a":"*"}}),
            ),
            (
                "video-filter.a",
                json!({"supports":{"core.video-draw.b":"*"}}),
            ),
            (
                "video-filter.a",
                json!({"supports":{"core.video-filter.b":"latest"}}),
            ),
            // Nothing to share there.
            (
                "video-render.a",
                json!({"supports":{"core.video-render.b":"*"}}),
            ),
            (
                "video-source.a",
                json!({"supports":{"core.video-source.b":"*"}}),
            ),
            ("video-filter.a", json!({"conflicts":[]})),
            (
                "video-filter.a",
                json!({"dependencies":{"https://github.com/org/dep":"latest"}}),
            ),
            // Nothing to share there.
            (
                "video-render.a",
                json!({"claims":{"video-render":"stackable"}}),
            ),
            (
                "video-source.a",
                json!({"dependencies":{"core.video-source.b":"*"}}),
            ),
            ("video-filter.a", json!({"privileges":{"level":"root"}})),
            ("video-filter.a", json!({"provides":{"tool":"1.0.0"}})),
            (
                "video-filter.a",
                json!({"yieldTo":{"video-filter":"https://github.com/example/test"}}),
            ),
        ] {
            assert!(check(file, bad.clone()).is_err(), "{file} {bad}");
        }
    }

    #[test]
    fn an_add_on_goes_in_front_of_what_it_supports_without_a_question() {
        use serde_json::json;
        let p = Package::new();
        p.add("video-pacing", json!({}));
        assert_eq!(p.arranged(Slot::Pacing, &[]).0, ["vrr"]);
        p.add(
            "video-pacing.steady",
            json!({"supports":{"core.vrr":">=1.9, <2"}}),
        );
        let (order, chain) = p.arranged(Slot::Pacing, &[]);
        assert_eq!(
            (order, &chain["video-pacing"]),
            (
                vec!["steady".into(), "vrr".into()],
                &vec!["steady".to_string(), "vrr".into()]
            )
        );
        assert!(p.questions(Slot::Pacing, &[]).is_empty());
        // The supported plugin moved on. Until the user decides, nothing changes.
        p.add("video-pacing", json!({"version":"2.0.0"}));
        assert_eq!(p.arranged(Slot::Pacing, &[]).0, ["vrr"]);
        assert_eq!(
            p.questions(Slot::Pacing, &[]),
            [("video-pacing".into(), true, vec!["core.vrr".into()])]
        );
        let pick = [("video-pacing", "core.vrr.steady")];
        assert_eq!(p.arranged(Slot::Pacing, &pick).0, ["steady"]);
        assert_eq!(
            p.questions(Slot::Pacing, &pick),
            [("video-pacing".into(), false, vec!["core.vrr.steady".into()])]
        );
        // Contracts without support still ask instead of guessing.
        p.add("video-render.a", json!({}));
        p.add("video-render.b", json!({}));
        assert!(p.arranged(Slot::Renderer, &[]).0.is_empty());
        assert_eq!(
            p.arranged(Slot::Renderer, &[("video-render", "core.video-render.b")])
                .0,
            ["b"]
        );
    }

    /// The examples as a user would install them, all at once.
    #[test]
    fn all_drawing_examples_run_together_without_a_question() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../client/examples/draw");
        for file in std::fs::read_dir(examples)? {
            let file = file?.path();
            if file.extension().is_some_and(|e| e == "json") {
                let binding: serde_json::Value = serde_json::from_slice(&std::fs::read(&file)?)?;
                let library = binding
                    .get("library")
                    .unwrap_or(&binding["id"])
                    .as_str()
                    .unwrap();
                std::fs::write(
                    root.join(format!("{library}.{}", std::env::consts::DLL_EXTENSION)),
                    "",
                )?;
                std::fs::copy(&file, root.join(file.file_name().unwrap()))?;
            }
        }
        let draws = Slot::VideoDraw.arranged(root, &[])?;
        let ids = |claim: &str| {
            draws.chain[claim]
                .iter()
                .map(|id| id.rsplit('.').next().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(draws.plugins.len(), 6);
        assert_eq!(
            (ids(EFFECT), ids(VIEW), ids(PLACE)),
            (vec!["vignette", "warm"], vec!["zoom"], vec!["split"])
        );
        assert_eq!(Slot::VideoSource.arranged(root, &[])?.plugins.len(), 1);
        let input = Slot::Desktop.arranged(root, &[])?;
        assert_eq!(input.plugins.len(), 2);
        assert_eq!(input.chain[&key_claim("F8")], ["core.desktop-input.menu"]);
        Ok(())
    }

    #[test]
    fn plugins_only_meet_over_what_they_claim() {
        use serde_json::json;
        let p = Package::new();
        // A remapper of all input, and two that each improve half of it.
        p.add("desktop-input", json!({}));
        p.add(
            "desktop-input.keys",
            json!({"claims":["input.keys"],"supports":{"core.desktop-input":"*"}}),
        );
        p.add(
            "desktop-input.mouse",
            json!({"claims":["input.mouse"],"supports":{"core.desktop-input":"*"}}),
        );
        p.add("desktop-input.watch", json!({"claims":[]}));
        p.add("desktop-input.hot", json!({"claims":["input.key.F8"]}));
        let (order, chain) = p.arranged(Slot::Desktop, &[]);
        assert_eq!(order.len(), 5);
        let at = |id: &str| order.iter().position(|i| i == id).unwrap();
        assert!(at("keys") < at("desktop-input") && at("mouse") < at("desktop-input"));
        let chain = |c: &str| chain.get(c).map(|c| c.join(" ")).unwrap_or_default();
        assert_eq!(
            [
                chain("input.keys"),
                chain("input.mouse"),
                chain("input.touch"),
                chain("input.key.F8")
            ],
            [
                "keys desktop-input",
                "mouse desktop-input",
                "desktop-input",
                "hot"
            ]
        );
        assert!(p.questions(Slot::Desktop, &[]).is_empty());

        // Losing the keyboard leaves the mouse alone.
        p.add(
            "desktop-input.other",
            json!({"claims":["input.keys","input.touch"]}),
        );
        let pick = [
            ("input.keys", "core.desktop-input.other"),
            ("input.touch", "core.desktop-input"),
        ];
        let (order, chain) = p.arranged(Slot::Desktop, &pick);
        assert_eq!(
            (
                chain["input.keys"].join(" "),
                chain["input.mouse"].join(" "),
                chain["input.touch"].join(" ")
            ),
            (
                "other".into(),
                "mouse desktop-input".into(),
                "desktop-input".into()
            )
        );
        assert!(!order.contains(&"keys".to_string()));
        assert_eq!(p.questions(Slot::Desktop, &[]).len(), 2);

        // Zoom and split screen never meet. Half a picture plugin does not run,
        // and once it is out it is not in anyone's way.
        p.add("video-draw.menu", json!({}));
        p.add("video-draw.zoom", json!({"claims":["picture.view"]}));
        p.add("video-draw.split", json!({"claims":["picture.place"]}));
        assert!(p.questions(Slot::VideoDraw, &[]).is_empty());
        assert_eq!(p.arranged(Slot::VideoDraw, &[]).0.len(), 3);
        p.add(
            "video-draw.both",
            json!({"claims":["picture.view","picture.place"]}),
        );
        assert_eq!(p.arranged(Slot::VideoDraw, &[]).0, ["menu"]);
        assert_eq!(p.questions(Slot::VideoDraw, &[]).len(), 2);
        let pick = [("picture.view", "core.video-draw.zoom")];
        let (mut order, _) = p.arranged(Slot::VideoDraw, &pick);
        order.sort();
        assert_eq!(order, ["menu", "split", "zoom"]);
        assert_eq!(
            p.questions(Slot::VideoDraw, &pick)
                .iter()
                .filter(|q| q.1)
                .count(),
            0
        );

        // Contradicting picks over two claims still give a usable order.
        let p = Package::new();
        for (a, b) in [("a", "b"), ("b", "a")] {
            p.add(
                &format!("desktop-input.{a}"),
                json!({"supports":{format!("core.desktop-input.{b}"):"*"}}),
            );
        }
        let (order, chain) = p.arranged(
            Slot::Desktop,
            &[
                ("input.keys", "core.desktop-input.a"),
                ("input.mouse", "core.desktop-input.b"),
                ("input.touch", "core.desktop-input.a"),
            ],
        );
        assert_eq!(
            (
                order.len(),
                chain["input.keys"].join(" "),
                chain["input.mouse"].join(" ")
            ),
            (2, "a b".into(), "b a".into())
        );
    }

    #[test]
    fn bindings_for_sdl2_are_refused_before_their_library_loads() {
        let tmp = tempfile::tempdir().unwrap();
        for slot in [
            Slot::Renderer,
            Slot::VideoRepair,
            Slot::VideoSource,
            Slot::VideoDraw,
        ] {
            let (stem, family, _) = slot.layout();
            assert_eq!(Slot::from_contract(&format!("{stem}/1")), None);
            assert_eq!(Slot::from_contract(&format!("{stem}/2")), Some(slot));
            let id = format!("{family}.old");
            fs::write(
                tmp.path().join(format!("{stem}.json")),
                serde_json::json!({"id":id,"name":"Old","contract":format!("{stem}/1")})
                    .to_string(),
            )
            .unwrap();
            assert_eq!(
                slot.resolve(tmp.path()).err().unwrap().to_string(),
                format!("plugin {id}: built for SDL 2, this player needs SDL 3")
            );
        }
    }

    #[test]
    fn inventory_and_binding_follow_the_packaged_slot_only() {
        let tmp = tempfile::tempdir().unwrap();
        for (slot, stem, family, ext) in [
            (
                Slot::Pacing,
                "video-pacing",
                "core.vrr",
                std::env::consts::DLL_EXTENSION,
            ),
            (Slot::LauncherUi, "launcher-ui", "core.launcher-ui", "rcc"),
        ] {
            let bind = |id: &str, contract: &str, version: Option<&str>| {
                let mut binding = serde_json::json!({"id":id,"name":"Test","contract":contract});
                if let Some(v) = version {
                    binding["version"] = v.into();
                }
                fs::write(
                    tmp.path().join(format!("{stem}.json")),
                    serde_json::to_vec(&binding).unwrap(),
                )
                .unwrap()
            };
            let id = format!("{family}.alternative");
            let contract = slot.contract();
            bind(&id, &contract, Some("2.3.4-beta.1"));
            assert!(slot.resolve(tmp.path()).is_err());
            fs::write(tmp.path().join(format!("{id}.{ext}")), []).unwrap();
            let provider = slot.resolve(tmp.path()).unwrap().unwrap().descriptor;
            assert_eq!(provider.id, id);
            assert_eq!(provider.version.as_deref(), Some("2.3.4-beta.1"));
            for version in [None, Some("not a release")] {
                bind(&id, &contract, version);
                assert_eq!(
                    slot.resolve(tmp.path())
                        .unwrap()
                        .unwrap()
                        .descriptor
                        .version,
                    None
                );
            }
            for bad in ["core.grayscale", "core.vrr../outside", "../outside"] {
                bind(bad, &contract, None);
                assert!(slot.resolve(tmp.path()).is_err());
            }
            bind(&id, "unknown/2", None);
            assert!(slot.resolve(tmp.path()).is_err());
        }
    }

    #[test]
    fn isolated_viewers_report_staged_native_updates_and_never_return_a_scene_path() -> Result<()> {
        let p = Package::new();
        let manager = Manager::new(
            "test.bundled",
            "1.0.0",
            crate::Paths {
                private_data: None,
                bundled_plugins: Some(p.0.path().to_owned()),
            },
        )?;
        p.add("video-pacing", serde_json::json!({}));
        p.add("launcher-ui", serde_json::json!({}));
        fs::write(p.0.path().join("core.launcher-ui.rcc"), b"qres")?;
        let isolated = manager.clone().with_bundled_providers_only(true);
        assert!(!Slot::Pacing.updates_enabled(&isolated));
        assert!(!isolated.requires_native_mode("client-protocol/1"));
        assert!(!isolated.requires_native_mode("sdl-vk/1"));
        assert!(isolated.requires_native_mode("client-input/1"));
        assert!(isolated.module("launcher-path", "core.launcher-ui")?["path"].is_null());
        let report = isolated.module("list", "")?;
        let modules = report["modules"].as_array().unwrap();
        assert_eq!(modules.len(), 2);
        assert!(modules.iter().all(|m| m["requires_native_mode"] == true));
        assert!(
            manager.module("list", "")?["modules"][0]
                .get("requires_native_mode")
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn a_legacy_support_declaration_cannot_override_an_explicit_claim() {
        use serde_json::json;
        let p = Package::new();
        p.add(
            "video-pacing",
            json!({"claims":{"video-pacing":"exclusive"}}),
        );
        p.add("video-pacing.filter", json!({"supports":{"core.vrr":"*"}}));
        assert_eq!(p.arranged(Slot::Pacing, &[]).0, ["vrr"]);
        assert_eq!(p.questions(Slot::Pacing, &[]).len(), 1);
    }

    #[test]
    fn preferences_verify_the_lock_before_selecting_cross_slot_imports() -> Result<()> {
        use serde_json::json;
        let p = Package::new();
        let data = tempfile::tempdir()?;
        let manager = Manager::new(
            "test.plugin.lock",
            "1.0.0",
            crate::Paths {
                private_data: Some(data.path().to_owned()),
                bundled_plugins: Some(p.0.path().to_owned()),
            },
        )?;
        let source = "https://github.com/example/source";
        p.add(
            "video-source",
            json!({"source":source, "provides":{"picture":"1.1.0"}}),
        );
        p.add("video-filter", json!({"dependencies":{source:"^1.9"}}));
        let pins = release_lock(&manager, Some(&"a".repeat(40)))?;
        assert_eq!(pins.len(), 1);
        fs::write(
            p.0.path().join("plugins.lock.json"),
            serde_json::to_vec(&pins)?,
        )?;
        let selected = manager.preferences().arrange(Slot::VideoFilter)?;
        let imported = selected.plugins[0].provider.imports();
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].source, source);
        assert_eq!(imported[0].provides["picture"], "1.1.0");
        fs::write(&imported[0].path, b"changed")?;
        assert!(manager.preferences().arrange(Slot::VideoFilter).is_err());
        Ok(())
    }

    #[test]
    fn dependencies_do_not_override_an_exclusive_owner() {
        use serde_json::json;
        let p = Package::new();
        let url = "https://github.com/Example/VRR";
        p.add("video-pacing", json!({"source":url}));
        p.add(
            "video-pacing.steady",
            json!({"optionalDependencies":{url:">=1.9, <2"},"claims":{"video-pacing":"stackable"}}),
        );
        assert_eq!(p.arranged(Slot::Pacing, &[]).0, ["vrr"]);
        assert_eq!(
            p.questions(Slot::Pacing, &[]),
            [("video-pacing".into(), true, vec!["core.vrr".into()])]
        );
        p.add(
            "video-pacing",
            json!({"source":url,"claims":{"video-pacing":"stackable"}}),
        );
        let (order, chain) = p.arranged(Slot::Pacing, &[]);
        assert_eq!(order, ["steady", "vrr"]);
        assert_eq!(chain["video-pacing"], ["steady", "vrr"]);
        assert!(p.questions(Slot::Pacing, &[]).is_empty());
        p.add(
            "video-pacing.steady",
            json!({"optionalDependencies":{url:"^1"},"yieldTo":{"video-pacing":url}}),
        );
        assert_eq!(p.arranged(Slot::Pacing, &[]).0, ["vrr"]);
        assert!(p.questions(Slot::Pacing, &[]).is_empty());
        p.add("video-pacing", json!({"source":url,"version":"2.0.0"}));
        assert_eq!(p.questions(Slot::Pacing, &[]).len(), 1);
        let pick = [("video-pacing", "core.vrr.steady")];
        assert_eq!(p.arranged(Slot::Pacing, &pick).0, ["steady"]);
        assert_eq!(
            p.questions(Slot::Pacing, &pick),
            [("video-pacing".into(), false, vec!["core.vrr.steady".into()])]
        );
        // A renderer never runs twice.
        p.add("video-render.a", json!({}));
        p.add("video-render.b", json!({}));
        assert!(p.arranged(Slot::Renderer, &[]).0.is_empty());
        assert_eq!(
            p.arranged(Slot::Renderer, &[("video-render", "core.video-render.b")])
                .0,
            ["b"]
        );
    }

    #[test]
    fn a_release_lock_covers_identity_and_artifact() -> Result<()> {
        let p = Package::new();
        p.add(
            "video-filter",
            serde_json::json!({"source":"https://github.com/test/filter","commit":"1".repeat(40)}),
        );
        let all = vec![Slot::VideoFilter.resolve(p.0.path())?.unwrap()];
        let bytes = serde_json::to_vec(&lock::generate(&all, None, None)?)?;
        lock::verify(&all, &bytes)?;
        assert!(lock::verify(&[], &bytes).is_err());
        assert!(lock::verify(&all, b"{}").is_err());
        fs::write(all[0].path(), b"changed")?;
        assert!(lock::verify(&all, &bytes).is_err());
        Ok(())
    }

    #[test]
    fn a_plugin_cannot_displace_its_required_provider() -> Result<()> {
        let tmp = Package::new();
        let url = "https://github.com/example/owner";
        tmp.add("video-pacing", serde_json::json!({"source":url}));
        tmp.add(
            "video-pacing.other",
            serde_json::json!({"dependencies":{url:"^1"}}),
        );
        tmp.add(
            "desktop-input.keys",
            serde_json::json!({"optionalDependencies":{"https://github.com/other/tool":"^2"}}),
        );
        let mut providers = Slot::Pacing
            .resolve_all(tmp.0.path())?
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        providers.extend(
            Slot::Desktop
                .resolve_all(tmp.0.path())?
                .into_iter()
                .flatten(),
        );
        let picks = Picks::from([("video-pacing".into(), "core.vrr.other".into())]);
        let result = plan(&providers, &Default::default(), &picks);
        for p in result {
            assert_eq!(
                p.resolved.available(),
                p.id() != "core.vrr.other",
                "{}",
                p.id()
            );
        }
        Ok(())
    }

    #[test]
    fn operation_modes_and_dependency_cycles() {
        use serde_json::json;
        let p = Package::new();
        // A remapper of all input, and two that each improve half of it.
        p.add("desktop-input", json!({"source":"https://github.com/example/input",
            "claims":{"input.keys":"stackable","input.mouse":"stackable","input.touch":"exclusive"}}));
        p.add("desktop-input.keys", json!({"claims":{"input.keys":"stackable"},"optionalDependencies":{"https://github.com/example/input":"*"}}));
        p.add("desktop-input.mouse", json!({"claims":{"input.mouse":"stackable"},"optionalDependencies":{"https://github.com/example/input":"*"}}));
        p.add("desktop-input.watch", json!({"claims":[]}));
        p.add("desktop-input.hot", json!({"claims":["input.key.F8"]}));
        let (order, chain) = p.arranged(Slot::Desktop, &[]);
        assert_eq!(order.len(), 5);
        let at = |id: &str| order.iter().position(|i| i == id).unwrap();
        assert!(at("keys") < at("desktop-input") && at("mouse") < at("desktop-input"));
        let chain = |c: &str| chain.get(c).map(|c| c.join(" ")).unwrap_or_default();
        assert_eq!(
            [
                chain("input.keys"),
                chain("input.mouse"),
                chain("input.touch"),
                chain("input.key.F8")
            ],
            [
                "keys desktop-input",
                "mouse desktop-input",
                "desktop-input",
                "hot"
            ]
        );
        assert!(p.questions(Slot::Desktop, &[]).is_empty());

        // Losing the keyboard leaves the mouse alone.
        p.add(
            "desktop-input.other",
            json!({"claims":["input.keys","input.touch"]}),
        );
        let pick = [
            ("input.keys", "core.desktop-input.other"),
            ("input.touch", "core.desktop-input"),
        ];
        let (order, chain) = p.arranged(Slot::Desktop, &pick);
        assert_eq!(
            (
                chain["input.keys"].join(" "),
                chain["input.mouse"].join(" "),
                chain["input.touch"].join(" ")
            ),
            (
                "other".into(),
                "mouse desktop-input".into(),
                "desktop-input".into()
            )
        );
        assert!(!order.contains(&"keys".to_string()));
        assert_eq!(p.questions(Slot::Desktop, &[]).len(), 2);

        // Zoom and split screen never meet. Half a picture plugin does not run,
        // and once it is out it is not in anyone's way.
        p.add("video-draw.menu", json!({}));
        p.add("video-draw.zoom", json!({"claims":["picture.view"]}));
        p.add("video-draw.split", json!({"claims":["picture.place"]}));
        assert!(p.questions(Slot::VideoDraw, &[]).is_empty());
        assert_eq!(p.arranged(Slot::VideoDraw, &[]).0.len(), 3);
        p.add(
            "video-draw.both",
            json!({"claims":["picture.view","picture.place"]}),
        );
        assert_eq!(p.arranged(Slot::VideoDraw, &[]).0, ["menu"]);
        assert_eq!(p.questions(Slot::VideoDraw, &[]).len(), 2);
        let pick = [("picture.view", "core.video-draw.zoom")];
        let (mut order, _) = p.arranged(Slot::VideoDraw, &pick);
        order.sort();
        assert_eq!(order, ["menu", "split", "zoom"]);
        assert_eq!(
            p.questions(Slot::VideoDraw, &pick)
                .iter()
                .filter(|q| q.1)
                .count(),
            0
        );

        // A dependency cycle never silently changes which input is forwarded.
        let p = Package::new();
        for (a, b) in [("a", "b"), ("b", "a")] {
            p.add(
                &format!("desktop-input.{a}"),
                json!({"source":format!("https://github.com/example/{a}"),
                "dependencies":{format!("https://github.com/example/{b}"):"*"}}),
            );
        }
        assert!(
            Slot::Desktop
                .arranged(p.0.path(), &[])
                .err()
                .unwrap()
                .to_string()
                .contains("cycle")
        );
    }
}
