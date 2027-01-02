use super::*;

fn descriptor(module: streaming_updates::Module<'_>) -> Value {
    serde_json::json!({
        "id": module.id, "target": module.target, "contract": module.contract,
        "bundled": module.bundled, "limit": module.limit
    })
}

pub(super) fn add(out: &mut Values<'_>) -> Result<()> {
    #[cfg(feature = "host-console")]
    console(out)?;
    #[cfg(any(feature = "host-protocol-values", feature = "client-modules"))]
    media(out)?;
    Ok(())
}

#[cfg(any(feature = "host-protocol-values", feature = "client-modules"))]
fn media(out: &mut Values<'_>) -> Result<()> {
    values!(out, "streaming_usbip", streaming_usbip, MAX_TRANSFER);
    #[cfg(feature = "host-protocol-values")]
    {
        // Reading constants must never activate a signed keyboard selection.
        out.put(
            "streaming_host_input::host::KEYS",
            streaming_host_input::BUNDLED_KEYS,
        )?;
        out.put(
            "streaming_host_input::managed::HOST",
            descriptor(streaming_host_input::HOST),
        )?;
        host_protocol(out)?;
    }
    #[cfg(feature = "host-values")]
    host_providers(out)?;
    #[cfg(feature = "client-modules")]
    {
        out.put(
            "streaming_client_input::policy::menu::MENU_OPEN",
            streaming_client_input::policy::MENU_OPEN,
        )?;
        out.put(
            "streaming_client_input::managed::CLIENT",
            descriptor(streaming_client_input::CLIENT),
        )?;
        out.put(
            "streaming_client_input::package::PACKAGE",
            descriptor(streaming_client_input::package::PACKAGE),
        )?;
        out.put(
            "streaming_client_input::policy::MODULE",
            descriptor(streaming_client_input::policy::MODULE),
        )?;
        out.put(
            "streaming_client_decode::MODULE",
            descriptor(streaming_client_decode::MODULE),
        )?;
        out.put(
            "streaming_client_hud::MODULE",
            descriptor(streaming_client_hud::MODULE),
        )?;
        out.put(
            "streaming_redirection::client::MODULE",
            descriptor(streaming_redirection::client::MODULE),
        )?;
    }
    Ok(())
}

#[cfg(feature = "host-protocol-values")]
fn host_protocol(out: &mut Values<'_>) -> Result<()> {
    use streaming_host_remote_sessions::Control;
    values!(
        out,
        "streaming_host_apollo",
        streaming_host_apollo,
        CLIPBOARD,
        CLIPBOARD_PATH,
        COMMAND,
        CONSOLE_PREFERENCES,
        FILE_NONCE,
        MODULE_ID
    );
    values!(
        out,
        "streaming_host_apollo::catalog",
        streaming_host_apollo,
        DESKTOP,
        DESKTOP_UUID,
        INPUT,
        INPUT_UUID,
        TERMINATE,
        TERMINATE_UUID,
        VIRTUAL,
        VIRTUAL_UUID
    );
    values!(
        out,
        "streaming_host_apollo::permissions",
        streaming_host_apollo,
        CONTROLLER,
        KEYBOARD,
        LAUNCH,
        LIST,
        MOUSE,
        NATIVE,
        PEN,
        READ_TEXT,
        SERVER_COMMAND,
        SUPPORTED,
        TOUCH,
        VIEW,
        WRITE_TEXT
    );
    values!(
        out,
        "streaming_host_remote_sessions",
        streaming_host_remote_sessions,
        MODULE_ID
    );
    out.put(
        "streaming_host_remote_sessions::Control::SYSTEM_APPS",
        Control::SYSTEM_APPS.map(|(name, action)| (name, action.id())),
    )
}

#[cfg(feature = "host-values")]
fn host_providers(out: &mut Values<'_>) -> Result<()> {
    values!(
        out,
        "streaming_host_desktop_clipboard",
        streaming_redirection::clipboard,
        ID,
        READ,
        TEXT_LIMIT,
        WRITE
    );
    values!(
        out,
        "streaming_host_display_engine",
        streaming_host_display_engine,
        MODULE_ID
    );
    values!(
        out,
        "streaming_host_virtual_screen::settings",
        streaming_host_virtual_screen::settings,
        MODULE_ID
    );
    values!(
        out,
        "streaming_host_encode_pyrowave::PyroWaveProvider",
        streaming_host_encode_pyrowave::PyroWaveProvider,
        CANDIDATE
    );
    #[cfg(target_os = "linux")]
    values!(
        out,
        "streaming_host_encode_pyrowave::PyroWaveProvider",
        streaming_host_encode_pyrowave::PyroWaveProvider,
        PREPARE_RTX_HDR
    );
    #[cfg(windows)]
    values!(
        out,
        "streaming_host_encode::amf",
        streaming_host_encode::amf,
        ID
    );
    values!(
        out,
        "streaming_host_input_devices",
        streaming_host_input_devices,
        SECOND_TOUCHPAD
    );
    values!(
        out,
        "streaming_host_input_devices::snapshot",
        streaming_host_input_devices::snapshot,
        BUTTONS
    );
    values!(
        out,
        "streaming_host_input_devices::dualsense_usb",
        streaming_host_input_devices::dualsense_report,
        DESCRIPTOR
    );
    out.put(
        "streaming_host_device_output::POINTER",
        descriptor(streaming_host_device_output::POINTER),
    )?;
    #[cfg(any(windows, target_os = "linux"))]
    out.put(
        "streaming_host_device_output::desktop::DESKTOP",
        descriptor(streaming_host_device_output::DESKTOP),
    )?;
    #[cfg(windows)]
    out.put(
        "streaming_host_device_output::VHF",
        descriptor(streaming_host_device_output::VHF),
    )?;
    if let Some(module) = streaming_host_encode::update_module() {
        out.put("streaming_host_encode::MODULE", descriptor(module))?;
    }
    Ok(())
}

#[cfg(feature = "host-console")]
fn console(out: &mut Values<'_>) -> Result<()> {
    values!(
        out,
        "streaming_host_seat_helpers",
        streaming_host_seat_helpers,
        RELEASE_PREFIX,
        SEAT_EXECUTABLE,
        WORKER_SCRIPT
    );
    out.put(
        "streaming_host_seat_helpers::MODULE",
        descriptor(streaming_host_seat_helpers::MODULE),
    )?;
    out.put(
        "streaming_host_web_console::MODULE",
        descriptor(streaming_host_web_console::MODULE),
    )?;
    let p = streaming_host_seat_helpers::PacingPolicy::BUNDLED;
    out.put(
        "streaming_host_seat_helpers::policy::PacingPolicy::BUNDLED",
        serde_json::json!({
            "overload_samples": p.overload_samples, "contention_samples": p.contention_samples,
            "recovery_samples": p.recovery_samples, "overload_floor": p.overload_floor,
            "contention_floor": p.contention_floor, "recovery_multiplier": p.recovery_multiplier,
        }),
    )
}
