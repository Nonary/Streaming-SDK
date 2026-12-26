//! On an idle Mac, test the six SDK profiles with mapped SDL snapshots.
//! Optional first argument points to a signed USBIP Client.app bundle.
//! See macos/test-profiles.sh to independently check the resulting HID reports.
#[cfg(target_os = "macos")]
fn main() -> std::io::Result<()> {
    use std::{thread::sleep, time::Duration};
    use streaming_input::sdl::{SdlGamepad, SdlModel};
    use streaming_usbip::{Device, macos::MacUsbIp};
    use vibeshine_input_devices::usbip::{GamepadDevice, GamepadProfile};
    use vibeshine_sdk::stream::{GamepadCapabilities, GamepadEffect};
    let receiver = std::env::args_os()
        .nth(1)
        .map(MacUsbIp::new)
        .unwrap_or_default();
    assert!(receiver.available(), "Signed MacUSBIP app unavailable");
    let require_feedback = std::env::var_os("SDK_TEST_HID_OUTPUT").is_some();
    let mut ok = true;
    for (index, model) in [
        SdlModel::XboxOne,
        SdlModel::XboxSeries,
        SdlModel::DualShock4,
        SdlModel::DualSense,
        SdlModel::SwitchPro,
        SdlModel::Steam,
    ]
    .into_iter()
    .enumerate()
    {
        let mut random = [0; 16];
        getrandom::fill(&mut random).unwrap();
        let bus = format!("1-{:024x}", u128::from_le_bytes(random) >> 32);
        let (device, handle) = GamepadDevice::with_profile(
            GamepadProfile::from_sdl(model),
            0,
            &bus,
            [index as u8, 0x44, 0x41, 0x50, 0x53, 0x02],
            GamepadCapabilities {
                rumble: true,
                ..Default::default()
            },
        )?;
        let info = device.info();
        let mut active = receiver.attach(device)?;
        for step in 0..80 {
            if active.finished() {
                break;
            }
            let sample = if (step / 8) % 2 == 1 {
                SdlGamepad {
                    buttons: 1,
                    axes: [16384, -16384, 0, 0, 32767, 0],
                }
            } else {
                SdlGamepad::default()
            };
            handle.apply_sdl(sample)?;
            sleep(Duration::from_millis(50));
        }
        handle.apply_sdl(SdlGamepad::default())?;
        sleep(Duration::from_millis(120));
        let live = !active.finished();
        let closed = active.close();
        let (low, high) = match model {
            SdlModel::XboxOne | SdlModel::XboxSeries => (32767, 65535),
            SdlModel::SwitchPro => (514, 65535),
            SdlModel::Steam => (32768, 49152),
            _ => (32896, 49344),
        };
        let received = handle
            .feedback()
            .contains(&GamepadEffect::Rumble { low, high });
        ok &= !require_feedback || received;
        println!(
            "{model:?} {:04x}:{:04x} reads={} test_rumble={received} live={live} close={closed:?}",
            info.vendor,
            info.product,
            handle.reads(),
        );
        ok &= live && closed.is_ok() && handle.reads() > 0;
        sleep(Duration::from_millis(400));
    }
    assert!(ok, "Controller polling, expected rumble or detach failed");
    Ok(())
}
#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("The MacUSBIP example requires macOS.");
}
