//! On an idle Mac, test the six SDK profiles with mapped SDL snapshots.
//! Optional first argument points to a signed USBIP Client.app bundle.
//! See macos/test-profiles.sh to independently check the resulting HID reports.
#[cfg(target_os = "macos")]
fn main() -> std::io::Result<()> {
    use std::{thread::sleep, time::Duration};
    use streaming_input::sdl::{SdlGamepad, SdlModel};
    use streaming_usbip::{Device, macos::MacUsbIp};
    use vibeshine_input_devices::usbip::{GamepadDevice, GamepadProfile};
    use vibeshine_sdk::stream::{GamepadCapabilities, GamepadEffect, InputEvent, MotionSensor};
    let receiver = std::env::args_os()
        .nth(1)
        .map(MacUsbIp::new)
        .unwrap_or_default();
    assert!(receiver.available(), "Signed MacUSBIP app unavailable");
    let require_feedback = std::env::var_os("SDK_TEST_HID_OUTPUT").is_some();
    let observer = std::env::var_os("SDK_TEST_SDL_DIR").map(std::path::PathBuf::from);
    let check_sdl = observer.is_some();
    let hotplug = check_sdl && std::env::var_os("SDK_TEST_HOTPLUG").is_some();
    let wait_for_observer = |index| -> std::io::Result<()> {
        if let Some(dir) = &observer {
            let marker = dir.join(format!("ready-{index}"));
            for _ in 0..100 {
                if marker.try_exists()? {
                    return Ok(());
                }
                sleep(Duration::from_millis(50));
            }
            return Err(std::io::Error::other(format!(
                "SDL observer stalled before step {index}"
            )));
        }
        Ok(())
    };
    wait_for_observer(0)?;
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
        let xbox = matches!(model, SdlModel::XboxOne | SdlModel::XboxSeries);
        let motion = check_sdl && !xbox;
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
                gyroscope: motion,
                accelerometer: motion,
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
            if motion {
                // Signed milli-degrees/s and mm/s², including gravity on Y.
                let sign = if step / 12 % 2 == 0 { 1 } else { -1 };
                for (sensor, sample) in [
                    (
                        MotionSensor::Gyroscope,
                        [90_000 * sign, -45_000 * sign, 22_500 * sign],
                    ),
                    (
                        MotionSensor::Accelerometer,
                        [2500 * sign, 9807, -1250 * sign],
                    ),
                ] {
                    handle.apply(InputEvent::GamepadMotion {
                        pad: 0,
                        sensor,
                        sample,
                    })?;
                }
            }
            handle.apply_sdl(sample)?;
            sleep(Duration::from_millis(50));
        }
        handle.apply_sdl(SdlGamepad::default())?;
        sleep(Duration::from_millis(120));
        let live = !active.finished();
        let closing = std::time::Instant::now();
        active.close()?;
        let detach = closing.elapsed();
        let feedback = handle.feedback();
        if check_sdl && xbox {
            // SDL converts the two motor magnitudes to percentages over wired GIP.
            // Require each timed stop at the USB receiver, including the last one.
            let mut motors = vec![(0, 0)];
            for effect in &feedback {
                if let GamepadEffect::Rumble { low, high } = *effect {
                    motors.push((low, high));
                }
            }
            motors.dedup();
            println!("{model:?} SDL motor sequence {motors:?}");
            ok &= motors
                == [
                    (0, 0),
                    (32767, 0),
                    (0, 0),
                    (0, 49151),
                    (0, 0),
                    (65535, 32767),
                    (0, 0),
                ];
        }
        if require_feedback {
            let (low, high) = match model {
                SdlModel::XboxOne | SdlModel::XboxSeries => (32767, 65535),
                SdlModel::SwitchPro => (514, 65535),
                SdlModel::Steam => (32768, 49152),
                _ => (32896, 49344),
            };
            let received = feedback.contains(&GamepadEffect::Rumble { low, high });
            println!("{model:?} direct HID rumble={received}");
            ok &= received;
        }
        println!(
            "{model:?} {:04x}:{:04x} reads={} live={live} detach={detach:?}",
            info.vendor,
            info.product,
            handle.reads(),
        );
        ok &= live && handle.reads() > 0;
        wait_for_observer(index + 1)?;
        if !hotplug {
            sleep(Duration::from_secs(1));
        }
    }
    assert!(ok, "Controller polling, expected rumble or detach failed");
    Ok(())
}
#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("The MacUSBIP example requires macOS.");
}
