//! Run on an idle Mac. Optionally supply the signed USBIP Client.app path.
//! --native uses the installed Core Audio playback driver for 15 seconds.
//! --pcm tests composite USB audio instead. Both count actuator frames.
#[cfg(target_os = "macos")]
fn main() {
    use streaming_input::sdl::SdlGamepad;
    use streaming_usbip::macos::MacUsbIp;
    use vibeshine_input_devices::{Packet, decode, usbip::UsbIpGamepads};
    use vibeshine_sdk::{
        logging::Logger,
        outcome::Decision,
        stream::{
            GamepadCapabilities, GamepadEffect, GamepadFamily, InputEvent, InputProvider,
            ProviderResult,
        },
    };
    struct ControllerOnly;
    impl InputProvider for ControllerOnly {
        fn apply(&mut self, _: InputEvent, _: &mut Decision) -> ProviderResult<()> {
            unreachable!("Only controller events are submitted")
        }
    }
    let native = std::env::args_os().skip(1).any(|arg| arg == "--native");
    let pcm = native || std::env::args_os().skip(1).any(|arg| arg == "--pcm");
    let receiver = std::env::args_os()
        .skip(1)
        .find(|arg| arg != "--pcm" && arg != "--native")
        .map(MacUsbIp::new)
        .unwrap_or_default();
    assert!(receiver.available(), "Signed MacUSBIP app unavailable");
    let logger = Logger::stderr("usbip_gamepad");
    let provider = UsbIpGamepads::new(ControllerOnly, logger, move |device| {
        receiver.attach(device)
    });
    let mut provider = if native {
        provider.with_native_pcm(true)
    } else {
        provider.with_pcm(pcm)
    };
    let (mut frames, mut nonzero) = (0, 0);
    if pcm {
        provider
            .apply(
                InputEvent::GamepadConnected {
                    pad: 0,
                    family: GamepadFamily::PlayStation,
                    capabilities: GamepadCapabilities {
                        pcm_haptics: true,
                        rumble: true,
                        rgb: true,
                        ..Default::default()
                    },
                },
                &mut Decision::default(),
            )
            .unwrap();
    }
    let mut polled = false;
    let ticks = if native { 1500 } else { 800 };
    for tick in 0..=ticks {
        let state = if tick / 50 % 2 == 1 {
            SdlGamepad {
                buttons: 1,
                axes: [16384, -16384, 0, 0, 32767, 0],
            }
        } else {
            SdlGamepad::default()
        };
        let active = tick < ticks;
        let body = state.moonlight_body(0, u16::from(active)).unwrap();
        let Packet::Event(event) = decode(0x0c, &body) else {
            unreachable!()
        };
        let mut decision = Decision::default();
        provider.apply(event, &mut decision).unwrap();
        if active && decision == Decision::fulfilled() {
            polled = true
        }
        for f in provider.poll_feedback(&mut Decision::default()).unwrap() {
            if let GamepadEffect::HapticsPcm(samples) = &f.effect {
                frames += samples.len() / 4;
                nonzero += samples
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter(|frame| frame.iter().any(|&b| b != 0))
                    .count();
            } else {
                println!("{f:?}");
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    provider.cleanup().unwrap();
    if pcm {
        println!("PCM frames={frames} nonzero={nonzero}");
    }
    assert!(polled, "Receiver did not read any gamepad input");
    println!("Interrupt polling verified, controller detached");
}
#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("The MacUSBIP example requires macOS.");
}
