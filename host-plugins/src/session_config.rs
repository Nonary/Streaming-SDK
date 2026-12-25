//! Operator-selected signed workers and host-supplied interface providers.
//!
//! Use [`load_with_builtins`] to expose an existing implementation as a
//! [`Router`]. Signed layers and callers use the same interface as they
//! would for a signed provider. The host retains its streaming loop.
#![doc = include_str!("../owner-interfaces.md")]
use crate::{
    ConfiguredPackage as Package, Database, Error, PluginSettings, VerifiedModule, WorkerLaunch,
    interfaces::{
        Grant, HookConfig, SessionInterfaces, TopicConfig, WorkerAccess, WorkerAccount, WorkerMedia,
    },
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    path::Path,
    sync::Arc,
};
use vibeshine_sdk::{
    interfaces::{Requirement, Services, worker::Router},
    lifecycle::ProviderContext,
    logging::Logger,
    stream::ProviderResult,
};

type Factory =
    dyn FnOnce(&ProviderContext, Arc<dyn Services>) -> ProviderResult<Router<'static>> + Send;
struct Builtin {
    interface: String,
    major: u16,
    grants: Vec<Grant>,
    init: Box<Factory>,
}

/// Host-approved, lazy provider factories for a single graph. Registration
/// alone does not start a provider. The operator chooses one source per route.
#[derive(Default)]
pub struct Builtins(BTreeMap<String, Builtin>);

impl Builtins {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind a unique name to its exact interface, major and outbound grants.
    /// Selected factories run on their own supervised provider threads, just
    /// like [`SessionInterfaces::register_builtin`]. Register resource cleanup
    /// through the supplied context. The configuration cannot add grants.
    pub fn register(
        &mut self,
        name: &str,
        interface: &str,
        major: u16,
        grants: &[Grant],
        init: impl FnOnce(&ProviderContext, Arc<dyn Services>) -> ProviderResult<Router<'static>>
        + Send
        + 'static,
    ) -> Result<(), Error> {
        crate::module::validate_id(name)?;
        Requirement::new(interface, major, 0).validate()?;
        let Entry::Vacant(slot) = self.0.entry(name.into()) else {
            return Err("duplicate built-in provider name".into());
        };
        slot.insert(Builtin {
            interface: interface.into(),
            major,
            grants: grants.to_vec(),
            init: Box::new(init),
        });
        Ok(())
    }

    // Reject missing or mismatched bindings before opening any providers.
    fn check(&self, session: &Session) -> Result<(), Error> {
        let mut selected = BTreeSet::new();
        for provider in &session.providers {
            let Registration::Builtin {
                builtin,
                interface,
                major,
                ..
            } = provider
            else {
                continue;
            };
            if !self
                .0
                .get(builtin)
                .is_some_and(|p| p.interface == *interface && p.major == *major)
            {
                return Err("no matching host-approved built-in provider".into());
            }
            if !selected.insert((interface, *major)) {
                return Err("duplicate built-in provider selection".into());
            }
        }
        // A missing signed dependency can leave its route unregistered. Don't
        // let a second entry silently substitute a built-in for that route.
        if session.providers.iter().any(|provider| {
            matches!(provider, Registration::Signed(p) if selected.contains(&(&p.interface, p.major)))
        }) {
            return Err("choose either a signed or a built-in provider per interface".into());
        }
        Ok(())
    }
}

// Keep the existing package schema intact. A built-in cannot also carry a
// package, worker media, private storage or operator-supplied outbound grants.
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Registration {
    Signed(Box<Signed>),
    Builtin {
        builtin: String,
        interface: String,
        major: u16,
        #[serde(default)]
        layers: Vec<Layer>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Signed {
    #[serde(default)]
    access: WorkerAccess,
    #[serde(default)]
    media: WorkerMedia,
    package: Package,
    interface: String,
    major: u16,
    #[serde(default)]
    layers: Vec<Layer>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Layer {
    #[serde(default)]
    access: WorkerAccess,
    package: Package,
    operations: Vec<String>,
    #[serde(default)]
    media: WorkerMedia,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Consumer {
    #[serde(default)]
    media: WorkerMedia,
    package: Package,
    grants: Vec<Grant>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Session {
    worker_account: Option<WorkerAccount>,
    providers: Vec<Registration>,
    #[serde(default)]
    hooks: Vec<HookConfig>,
    #[serde(default)]
    topics: Vec<TopicConfig>,
    #[serde(default)]
    consumers: Vec<Consumer>,
}

fn verify(
    directory: &Path,
    logger: &Logger,
    package: &Package,
    role: &str,
    outcome: &str,
) -> Result<Option<VerifiedModule>, Error> {
    let module = package.verify(directory).inspect_err(|_| {
        let _ = logger.log_warning(
            &format!("Could not load a configured {role}"),
            "The host could not read or verify its signed package",
            outcome,
        );
    })?;
    match module.with_configured_drivers(package.drivers.clone()) {
        Ok(module) => Ok(Some(module)),
        Err(error) => {
            let _ = crate::diagnostic_logger(&package.id).log_warning(
                "Could not combine the plugin driver declarations",
                &error.to_string(),
                "The host will skip the plugin.",
            );
            Ok(None)
        }
    }
}

fn prepare<'a>(
    db: &Database,
    package: &Package,
    module: Option<&'a VerifiedModule>,
) -> Option<WorkerLaunch<'a>> {
    module?
        .prepare_launch(Some(db), &crate::diagnostic_logger(&package.id))
        .ok()
        .flatten()
}

fn register(
    logger: &Logger,
    package: &Package,
    role: &str,
    outcome: &str,
    result: Result<(), Error>,
) -> Result<(), Error> {
    result.inspect_err(|error| {
        // Framing errors can carry the worker's raw response.
        let reason = match error.downcast_ref::<std::io::Error>() {
            Some(error) => format!(
                "Interface startup or registration I/O failed ({})",
                error.kind()
            ),
            None => error.to_string(),
        };
        let _ = logger.log_warning(
            &format!("Could not register {role} {}", package.id),
            &reason,
            outcome,
        );
    })
}

fn read(config: &Path) -> Result<Session, Error> {
    let data = crate::read_regular_file(config, 1024 * 1024)?;
    Ok(serde_json::from_slice(&data)?)
}

/// Discover the same packages as the live host without launching workers.
pub fn packages(config: &Path) -> Result<Vec<Package>, Error> {
    let session = read(config)?;
    Ok(session
        .providers
        .into_iter()
        .flat_map(|registration| {
            let (package, layers) = match registration {
                Registration::Signed(p) => (Some(p.package), p.layers),
                Registration::Builtin { layers, .. } => (None, layers),
            };
            package
                .into_iter()
                .chain(layers.into_iter().map(|layer| layer.package))
        })
        .collect())
}

/// Load the operator's long-lived provider graph into an existing host.
/// A live graph never runs one-shot consumer executables.
pub fn load(
    config: &Path,
    settings: PluginSettings,
    network: vibeshine::NetworkHost,
) -> Result<SessionInterfaces, Error> {
    load_with_builtins(config, settings, network, Builtins::new())
}

/// Load a live graph with host-supplied services. Each provider entry selects
/// either `"builtin": "name"` or `"package": {...}`. Its `layers`, allowed
/// operations and caller checks work with either source. An unavailable
/// signed route never implicitly falls through to a built-in.
pub fn load_with_builtins(
    config: &Path,
    settings: PluginSettings,
    network: vibeshine::NetworkHost,
    builtins: Builtins,
) -> Result<SessionInterfaces, Error> {
    let session = read(config)?;
    builtins.check(&session)?;
    if !session.consumers.is_empty() {
        return Err("Live interface sessions cannot contain one-shot consumers".into());
    }
    let interfaces = SessionInterfaces::with_network(session.worker_account, network)?;
    compose(
        config,
        settings,
        interfaces,
        session,
        builtins,
        "The host will not activate this interface configuration.",
    )
}

fn compose(
    config: &Path,
    settings: PluginSettings,
    interfaces: SessionInterfaces,
    session: Session,
    mut builtins: Builtins,
    provider_outcome: &str,
) -> Result<SessionInterfaces, Error> {
    let directory = config.parent().unwrap_or(Path::new("."));
    let db = settings.database().clone();
    let mut interfaces = interfaces.with_settings(settings);
    let logger = crate::diagnostic_logger("interface host");
    for topic in session.topics {
        interfaces.register_topic(topic)?;
    }
    for hook in session.hooks {
        interfaces.register_hook(hook)?;
    }
    for provider in session.providers {
        // Keep package verification and dependency preparation ahead of
        // provider startup, including when a linked provider is selected.
        let (module, layers) = match &provider {
            Registration::Signed(p) => (
                verify(directory, &logger, &p.package, "provider", provider_outcome)?,
                &p.layers,
            ),
            Registration::Builtin { layers, .. } => (None, layers),
        };
        let mut modules = Vec::with_capacity(layers.len());
        for layer in layers {
            modules.push(verify(
                directory,
                &logger,
                &layer.package,
                "layer",
                provider_outcome,
            )?);
        }
        let provider_launch = match &provider {
            Registration::Signed(p) => prepare(&db, &p.package, module.as_ref()),
            Registration::Builtin { .. } => None,
        };
        let layer_launches: Vec<_> = layers
            .iter()
            .zip(&modules)
            .map(|(layer, module)| prepare(&db, &layer.package, module.as_ref()))
            .collect();
        let (interface, major) = match &provider {
            Registration::Signed(p) => {
                let Some(launch) = provider_launch else {
                    let _ = logger.log_warning(
                        "Configured interface provider is unavailable",
                        "The provider could not prepare its driver dependencies",
                        "The host will leave this interface unregistered and continue with other providers.",
                    );
                    continue;
                };
                register(
                    &logger,
                    &p.package,
                    "provider",
                    provider_outcome,
                    interfaces.register_with_access(
                        launch,
                        &p.interface,
                        p.major,
                        &p.media,
                        &p.access,
                    ),
                )?;
                (&p.interface, p.major)
            }
            Registration::Builtin {
                builtin,
                interface,
                major,
                ..
            } => {
                let entry = builtins
                    .0
                    .remove(builtin)
                    .ok_or("duplicate built-in provider selection")?;
                interfaces
                    .register_builtin(builtin, interface, *major, &entry.grants, entry.init)
                    .inspect_err(|_| {
                        let _ = logger.log_warning(
                            "Could not register the built-in interface provider",
                            "The service could not start or did not match the approved interface",
                            provider_outcome,
                        );
                    })?;
                (interface, *major)
            }
        };
        for (layer, launch) in layers.iter().zip(layer_launches) {
            let result = match launch {
                Some(launch) => interfaces.register_layer_with_access(
                    launch,
                    interface,
                    major,
                    &layer.operations,
                    &layer.media,
                    &layer.access,
                ),
                None => interfaces.mark_layer_unavailable(interface, major, &layer.operations),
            };
            register(&logger, &layer.package, "layer", provider_outcome, result)?;
        }
    }
    Ok(interfaces)
}

/// Run configured consumers in order against the same graph.
pub fn run(database: &Path, config: &Path) -> Result<(), Error> {
    let mut session = read(config)?;
    let builtins = Builtins::new();
    builtins.check(&session)?;
    let consumers = std::mem::take(&mut session.consumers);
    let db = Database::open(database)?;
    let interfaces = SessionInterfaces::new(session.worker_account)?;
    let interfaces = compose(
        config,
        PluginSettings::new(db.clone()),
        interfaces,
        session,
        builtins,
        "The interface session will stop before any consumers run.",
    )?;
    let directory = config.parent().unwrap_or(Path::new("."));
    let logger = crate::diagnostic_logger("interface host");
    for consumer in consumers {
        let outcome =
            "The interface session will stop and any remaining consumers will be skipped.";
        let module = verify(directory, &logger, &consumer.package, "consumer", outcome)?;
        let Some(launch) = prepare(&db, &consumer.package, module.as_ref()) else {
            continue;
        };
        interfaces
            .run_consumer_with_media(&db, launch, &consumer.grants, &consumer.media)
            .inspect_err(|error| {
                let reason = match error.downcast_ref::<std::io::Error>() {
                    Some(error) => format!("The consumer channel failed ({})", error.kind()),
                    None => error.to_string(),
                };
                let _ = logger.log_warning(
                    &format!("Could not complete consumer {}", consumer.package.id),
                    &reason,
                    outcome,
                );
            })?;
    }
    Ok(())
}
