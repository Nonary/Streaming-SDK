//! Operator-supplied configuration for one session of signed workers.
use crate::{
    ConfiguredPackage as Package, Database, Error, PluginSettings, VerifiedModule, WorkerLaunch,
    interfaces::{
        Grant, HookConfig, SessionInterfaces, TopicConfig, WorkerAccess, WorkerAccount, WorkerMedia,
    },
};
use serde::Deserialize;
use std::path::Path;
use vibeshine_sdk::logging::Logger;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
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
            std::iter::once(registration.package)
                .chain(registration.layers.into_iter().map(|layer| layer.package))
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
    let session = read(config)?;
    if !session.consumers.is_empty() {
        return Err("Live interface sessions cannot contain one-shot consumers".into());
    }
    let interfaces = SessionInterfaces::with_network(session.worker_account, network)?;
    compose(
        config,
        settings,
        interfaces,
        session,
        "The host will not activate this interface configuration.",
    )
}

fn compose(
    config: &Path,
    settings: PluginSettings,
    interfaces: SessionInterfaces,
    session: Session,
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
        let module = verify(
            directory,
            &logger,
            &provider.package,
            "provider",
            provider_outcome,
        )?;
        let mut layers = Vec::with_capacity(provider.layers.len());
        for layer in &provider.layers {
            let module = verify(
                directory,
                &logger,
                &layer.package,
                "layer",
                provider_outcome,
            )?;
            layers.push(module);
        }
        let provider_launch = prepare(&db, &provider.package, module.as_ref());
        let layer_launches: Vec<_> = provider
            .layers
            .iter()
            .zip(&layers)
            .map(|(layer, module)| prepare(&db, &layer.package, module.as_ref()))
            .collect();
        let Some(provider_launch) = provider_launch else {
            let _ = logger.log_warning(
                "Configured interface provider is unavailable",
                "The provider could not prepare its driver dependencies",
                "The host will leave this interface unregistered and continue with other providers.",
            );
            continue;
        };
        register(
            &logger,
            &provider.package,
            "provider",
            provider_outcome,
            interfaces.register_with_access(
                provider_launch,
                &provider.interface,
                provider.major,
                &provider.media,
                &provider.access,
            ),
        )?;
        for (layer, launch) in provider.layers.into_iter().zip(layer_launches) {
            let result = match launch {
                Some(launch) => interfaces.register_layer_with_access(
                    launch,
                    &provider.interface,
                    provider.major,
                    &layer.operations,
                    &layer.media,
                    &layer.access,
                ),
                None => interfaces.mark_layer_unavailable(
                    &provider.interface,
                    provider.major,
                    &layer.operations,
                ),
            };
            register(&logger, &layer.package, "layer", provider_outcome, result)?;
        }
    }
    Ok(interfaces)
}

/// Run configured consumers in order against the same graph.
pub fn run(database: &Path, config: &Path) -> Result<(), Error> {
    let mut session = read(config)?;
    let consumers = std::mem::take(&mut session.consumers);
    let db = Database::open(database)?;
    let interfaces = SessionInterfaces::new(session.worker_account)?;
    let interfaces = compose(
        config,
        PluginSettings::new(db.clone()),
        interfaces,
        session,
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
