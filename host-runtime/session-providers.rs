//! Distribution wiring for optional desktop providers. Bind the identity,
//! grants and callbacks here. All mode and protocol choices belong to the plugin.
use super::*;
#[cfg(all(target_os = "linux", feature = "multiuser"))]
use streaming_host_linux_seat as linux;
#[cfg(all(windows, target_arch = "x86_64", feature = "multiuser"))]
use streaming_host_multiuser as plugin;

pub(super) fn configure(pairing: Pairing, _host: &NetworkHost) -> Result<(Pairing, bool), Error> {
    let Some(_value) = std::env::var_os("VIBESHINE_MULTIUSER").filter(|v| v != "0") else {
        return Ok((pairing, false));
    };
    #[cfg(not(all(
        any(target_os = "linux", all(windows, target_arch = "x86_64")),
        feature = "multiuser"
    )))]
    return Err("multiuser requires a Linux or Windows x64 host with the multiuser plugin".into());

    #[cfg(all(target_os = "linux", feature = "multiuser"))]
    {
        let schema =
            streaming_host_sdk::settings::Schema::from_fields("Multiuser", linux::fields())?;
        let settings = pairing.register_plugin_settings_with_peer_edits(
            linux::ID,
            schema,
            streaming_host_sdk::settings::PeerEdits::Deny,
        )?;
        let r = linux::configure_with_settings(
            streaming_host_core::serve_desktop_verification,
            settings.clone(),
            &_value,
            std::env::current_exe()?,
            None,
        )?;
        if r.feature.provider != linux::ID || r.status.provider != linux::ID {
            return Err("Desktop declarations must belong to the linked provider".into());
        }
        let binding = r.feature.exclusive.ok_or("Missing desktop selector")?;
        let pairing = pairing
            .with_client_feature(r.feature)?
            .with_device_status(r.status, r.device_status)?
            .with_desktop_worker_retention(
                linux::ID,
                binding.namespace,
                r.target,
                r.factory,
                r.replace_idle,
            )?
            .with_local_viewer(
                linux::ID,
                binding.namespace,
                r.target,
                linux::viewer::launcher(settings),
            )?;
        Ok((pairing, false))
    }
    #[cfg(all(windows, target_arch = "x86_64", feature = "multiuser"))]
    {
        let (controller, feature) = plugin::configure(&_value, || {
            let bind = SocketAddr::from(([127, 0, 0, 1], 0));
            let mut grants = PluginNetworkGrants::default();
            grants.allow_tcp_listen(bind, [bind.ip()]);
            let network = _host.plugin_network(plugin::MODULE_ID, grants);
            move |purpose: &streaming_host_sdk::network::Purpose| {
                network.listen_persistent_tcp(bind, purpose)
            }
        })
        .inspect_err(|reason| {
            let _ = Logger::stderr(plugin::MODULE_ID).log_warning(
                "Multiuser configuration failed",
                reason,
                "The requested desktop configuration was not installed.",
            );
        })?;
        let pairing = install(pairing, controller, feature, || {
            streaming_host_module_state::protected::builtin_store(plugin::MODULE_ID)
        })?;
        let logger = streaming_host_module_state::diagnostic_logger(crate::log_owner::SERVICE);
        for (resource, owner) in pairing.windows_provider_owners() {
            let _ = logger.info(format!(
                "Linked desktop provider: {} = {owner}",
                resource.name()
            ));
        }
        Ok((pairing, true))
    }
}

#[cfg(all(windows, target_arch = "x86_64", feature = "multiuser"))]
fn install(
    pairing: Pairing,
    controller: plugin::Controller,
    feature: streaming_host_sdk::session::ClientFeature,
    store: impl FnOnce() -> Result<Arc<dyn streaming_host_sdk::state::ProtectedStateStore>, Error>,
) -> Result<Pairing, Error> {
    use plugin::MODULE_ID;
    use streaming_host_core::windows_providers::Provider;
    use streaming_security::callbacks::{Callback, Callbacks};
    let owned = |f: streaming_host_sdk::session::ClientFeature| -> Result<_, Error> {
        if f.provider != MODULE_ID {
            return Err("Client feature owner does not match the linked module".into());
        }
        Ok(f)
    };
    let settings = pairing.register_plugin_settings_with_peer_edits(
        MODULE_ID,
        plugin::settings()?,
        streaming_host_sdk::settings::PeerEdits::Deny,
    )?;
    let mut pairing = pairing.with_client_feature(owned(feature)?)?;
    if let Some(hooks) = controller.preparation() {
        pairing = pairing.with_mediated_stream_hooks(
            hooks,
            Callbacks::new(MODULE_ID, &[Callback::Application])?,
        );
    }
    if let Some(budget) = controller.startup_audio_budget() {
        pairing = pairing.with_worker_audio_budget(budget);
    }
    if controller.session_audio() {
        pairing = pairing.with_windows_session_audio();
    }
    let launch = plugin::handoff();
    let options = controller.launch_options();
    if matches!(controller, plugin::Controller::Managed) {
        let vault = store().inspect_err(|_| {
            let _ = Logger::stderr(MODULE_ID).log_warning(
                "Desktop account storage unavailable",
                "The host could not open protected plugin storage",
                "Managed desktops cannot be registered.",
            );
        })?;
        if plugin::offers_profiles(feature) {
            if let Some((target, start)) = plugin::session_worker(vault.clone()) {
                let binding = feature
                    .exclusive
                    .ok_or("Worker requires an exclusive launch family")?;
                pairing = pairing
                    .with_client_extension(MODULE_ID, plugin::DesktopAccounts)?
                    .with_device_status(owned(plugin::managed_status())?, plugin::worker_status())?
                    .with_session_worker(MODULE_ID, binding.namespace, target, start)?
                    .with_local_viewer(
                        MODULE_ID,
                        binding.namespace,
                        target,
                        plugin::viewer::launcher(settings.clone()),
                    )?;
            }
            pairing = pairing.with_device_status(
                owned(plugin::local_status())?,
                plugin::paired_status(vault.clone()),
            )?;
        }
        pairing.register_windows_providers_with_options(
            MODULE_ID,
            [Provider::Managed {
                launch,
                desktops: plugin::desktops(vault, settings),
            }],
            options,
        )?;
    } else {
        pairing.register_windows_providers_with_options(
            MODULE_ID,
            [
                Provider::DesktopLaunch(launch),
                Provider::JobLimiter(plugin::limiter(settings)),
                Provider::Gamepads {
                    game_environment: controller.game_environment(),
                    hooks: Arc::new(controller),
                },
            ],
            options,
        )?;
    }
    Ok(pairing)
}

pub(super) fn supervised() -> bool {
    #[cfg(all(windows, target_arch = "x86_64", feature = "multiuser"))]
    return plugin::supervised();
    #[cfg(not(all(windows, target_arch = "x86_64", feature = "multiuser")))]
    false
}

pub(super) fn command(_args: &[String]) -> Result<bool, Error> {
    #[cfg(all(target_os = "linux", feature = "multiuser"))]
    match linux::command(_args)? {
        linux::Invocation::Unhandled => {}
        linux::Invocation::Complete => return Ok(true),
        linux::Invocation::Serve {
            pipe,
            verification,
            feature,
            lifetime: _lifetime,
        } => {
            if feature.provider != linux::ID {
                return Err("Unexpected desktop provider".into());
            }
            let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(1024).unwrap()));
            let host = NetworkHost::new(audit, Arc::new(StderrEmergencyLog));
            streaming_host_core::install_desktop_verification(verification)?;
            streaming_host_core::run_desktop_worker_with_ports(
                pipe,
                host,
                linux::port_policy()?,
                |pairing| {
                    #[cfg(feature = "bundled")]
                    let pairing = pairing.with_client_protocol(
                        streaming_host_apollo::MODULE_ID,
                        streaming_host_apollo::Apollo,
                    )?;
                    let mut pairing = pairing;
                    pairing.register_linux_desktop(
                        linux::ID,
                        linux::Screen::open,
                        linux::Input::open,
                    )?;
                    pairing.with_client_feature(feature)
                },
            )?;
            return Ok(true);
        }
    }
    #[cfg(all(windows, target_arch = "x86_64", feature = "multiuser"))]
    {
        if let Some((pipe, controller, feature)) = plugin::worker_command(_args)? {
            let audit = Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(1024).unwrap()));
            let host = NetworkHost::new(audit, Arc::new(StderrEmergencyLog));
            streaming_host_core::run_desktop_worker(pipe, host, |pairing| {
                #[cfg(feature = "bundled")]
                let pairing = pairing.with_client_protocol(
                    streaming_host_apollo::MODULE_ID,
                    streaming_host_apollo::Apollo,
                )?;
                install(pairing, controller, feature, || {
                    Err(streaming_host_sdk::state::StateError::Unavailable.into())
                })
            })?;
            return Ok(true);
        }
        if let Some(probes) = plugin::diagnostics(_args) {
            use streaming_host_core::drivers::{self, Probe};
            let probes = probes.inspect_err(|reason| {
                let _ = Logger::stderr(plugin::MODULE_ID).log_warning(
                    "Invalid multiuser diagnostic selection",
                    reason,
                    "No diagnostic probes ran.",
                );
            })?;
            type Checks = (Probe<&'static str>, Probe<&'static str, 2000>);
            static CHECKS: std::sync::OnceLock<Vec<Checks>> = std::sync::OnceLock::new();
            let checks = CHECKS.get_or_init(|| probes.iter().map(|_| Checks::default()).collect());
            let mut report = serde_json::json!({"audio": drivers::desktop_audio_readiness()});
            for ((key, task, timeout_message, slow), (quick, long)) in
                probes.into_iter().zip(checks)
            {
                report[key] = if slow {
                    long.get(key, task)
                } else {
                    quick.get(key, task)
                }
                .unwrap_or(timeout_message)
                .into();
            }
            report["drivers"] = serde_json::to_value(drivers::inventory())?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(all(test, windows, target_arch = "x86_64", feature = "multiuser"))]
#[test]
fn distribution_binds_only_owned_features_and_worker_has_no_vault() -> Result<(), Error> {
    use super::tests::storage::Memory;
    use streaming_host_core::windows_providers::Resource;

    let database = std::env::temp_dir().join(format!("worker-test-{}.sqlite", std::process::id()));
    let memory = Memory::default();
    let pairing = || Pairing::open_with_protected(&database, &memory, |_| {});
    let worker = || plugin::Controller::Worker(plugin::session_pads());
    let store = || panic!("Worker accessed the parent vault");
    let feature = plugin::suggestion(|| Some("isolated"));
    let mut foreign = feature;
    foreign.provider = "foreign";
    assert!(install(pairing()?, worker(), foreign, store).is_err());
    let registered = install(pairing()?, worker(), feature, store)?;
    assert_eq!(registered.windows_provider_owners().len(), 3);
    assert_eq!(
        registered.windows_provider_owners()[&Resource::Gamepads],
        plugin::MODULE_ID
    );
    drop(registered);
    let managed = install(
        pairing()?,
        plugin::Controller::Managed,
        plugin::suggestion(|| Some("console")),
        || Ok(Arc::new(Memory::default())),
    )?;
    for key in Resource::MANAGED {
        assert_eq!(managed.windows_provider_owners()[key], plugin::MODULE_ID);
    }
    drop(managed);
    std::fs::remove_file(database)?;
    Ok(())
}
