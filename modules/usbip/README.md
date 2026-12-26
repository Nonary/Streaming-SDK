# USB/IP and virtual gamepads

The SDK can turn controller input into a USB device on the streaming host. A client can keep its existing controller transport. Only the host needs a USB receiver. The same USB/IP protocol library can also be used directly in either application.

## Client with its own SDL loop

Depend on `streaming-input` from `sdk/modules/input`. Read the logical gamepad buttons and axes in one SDL poll. A pressed button sets the bit at its SDL button index. SDL2 GameController and SDL3 Gamepad use this order, which can differ from raw joystick indices.

```rust
use streaming_input::sdl::SdlGamepad;

let pad = SdlGamepad {
    buttons: 1,  // south
    axes: [16384, -16384, 0, 0, 32767, 0], // LX, LY, RX, RY, LT, RT
};
let state = pad.moonlight(); // for an existing Moonlight send function
let body = pad.moonlight_body(0, 1).unwrap(); // alternatively send kind 0x0c
```

Use one of those outputs. The 26-byte body excludes the packet header and encryption. Use the existing session's protected control channel. Assign a stable slot from 0 through 15 per connection. Send a final body for that slot with its bit cleared on removal. The receiver ignores unrelated mask bits because slots can arrive out of order. Send controller capabilities, touch, motion and battery separately when available.

## Choose the virtual controller

Use `SdlModel::from_sdl2(type_id, vendor, product)` or `SdlModel::from_sdl3(type_id, vendor, product)` with the mapped controller's type and USB IDs. Both functions take an integer type and two 16-bit IDs. Pass zero for unknown values. The SDK also uses this mapping in its desktop SDL client. The client can keep sending ordinary GameStream packets.

| Client source | Direct SDL translation | Automatic GameStream selection |
| --- | --- | --- |
| Xbox 360 or One | Xbox One | Xbox Series |
| Xbox Series | Xbox Series | Xbox Series |
| DualShock 3 or 4 | DualShock 4 | DualSense |
| DualSense | DualSense | DualSense |
| Switch Pro or Joy-Con | Switch Pro | Switch Pro |
| Steam controller | Steam Controller (2026) | Steam Controller (2026) |
| Unknown or no arrival | DualSense | DualSense |

A GameStream arrival (kind `0x55000004`) identifies a family and capabilities. It cannot distinguish generations within a family. Decode arrivals as well as state packets. Use `UsbIpGamepads::with_profile` to pin a particular model for the session. On macOS, `with_macusbip_profile` accepts this override together with negotiated waveform support. Changing the announced family replaces only the affected USB slot. Existing `DualSenseDevice::new` callers retain the DualSense layout.

Xbox uses wired Xbox input frames on macOS and standard HID reports elsewhere. Xbox 360 uses a compatible model without XUSB. Xbox trigger motors are separate from the supported body motors. Switch Pro has digital triggers and maps HD rumble to two motors. The Steam profile emits native gamepad reports only. It supports two touch surfaces, mapped paddles and rumble. Finite pulse effects and haptic scripts are omitted. Only DualSense exposes waveform playback. Motion, touch and output effects depend on both the controller and the client's capabilities.

### Xbox rumble and native motion on macOS

The default Xbox One and Series profiles use SDL HIDAPI with wired Xbox reports. The virtual product IDs are `045e:02fd` and `045e:0b13`. This allows an SDL game to send independent low and high motor commands through the bundled receiver. A timed stop is a separate feedback event. Drain feedback throughout playback, including when the controller is idle.

For games that require Apple GameController, pass `MacGamepadOptions { profile: None, xbox_route: MacXboxRoute::GameController }` to `with_macusbip_options`. Direct exporters can call `device.with_mac_xbox_route(MacXboxRoute::GameController)` before attachment. This selects the original wired IDs (`02ea` and `0b12`). GameController may accept a rumble request without sending a motor command. This choice applies only to Xbox devices and is independent of automatic or fixed model selection.

DualShock 4, DualSense, Switch Pro and Steam Controller expose native motion. The session provider requests only sensors advertised by the client, at 100 Hz. With your own transport, forward `GamepadEffect::MotionRate` to the source and send back `InputEvent::GamepadMotion` in milli-degrees/s for gyro or mm/s² for acceleration. Xbox profiles request neither sensor and leave stick input unchanged.

## Host with its own streaming code

Depend on `vibeshine-input-devices` from `sdk/modules/host/input-devices`. For Moonlight, decode with `decode(0x0c, &body)`. An existing input loop can also construct SDK `InputEvent` values directly. Confirm the current controller grant after any input transforms.

On macOS, wrap the existing desktop input provider with `usbip::with_macusbip(desktop, logger)`. Create one provider per connection. Apply authorized events, poll feedback and call `InputProvider::cleanup` on revocation or disconnect. Forward feedback only to its originating session and slot. A new attachment is pending until the receiver polls its interrupt endpoint. A missing receiver degrades controller input independently of desktop input.

For a different receiver use `UsbIpGamepads::new(desktop, logger, attach)`. The callback receives a `GamepadDevice` and returns an owner implementing `Attachment`. Close must end the export and release the OS device. Drop should provide the same guarantee. The stock Linux and Windows host routes remain available.

For local SDL input without a Moonlight connection:

```rust
use streaming_usbip::macos::MacUsbIp;
use streaming_input::sdl::SdlModel;
use vibeshine_input_devices::usbip::{GamepadDevice, GamepadProfile};
use vibeshine_sdk::stream::GamepadCapabilities;

// Allocate a fresh bus ID and a distinct six-byte device address per attachment.
let model = SdlModel::from_sdl3(type_id, vendor, product);
let (device, handle) = GamepadDevice::with_profile(
    GamepadProfile::from_sdl(model), 0, &bus_id, address,
    GamepadCapabilities { rumble: true, ..Default::default() })?;
let mut attachment = MacUsbIp::default().attach(device)?;
handle.apply_sdl(pad)?; // repeat on each change
let effects = handle.feedback(); // drain regularly, even when idle
attachment.close()?; // on disconnect or loss of authorization
```

The DualSense profile accepts buttons, sticks, triggers, touch, motion and battery reports and decodes motor, adaptive trigger and lightbar output. The client's hardware and feedback route determine which effects it can reproduce. Extra paddle buttons have no dedicated standard DualSense controls. For waveform haptics, negotiate support on the session and controller and supply [native CoreAudio playback](../host/input-devices/macos/hal/README.md), [composite USB playback or application PCM](../host/input-devices/README.md#dualsense-audio-haptics-over-usbip). Before the first interrupt read the latest state wins. After enumeration, a bounded queue preserves up to eight prior button and touch transitions between reads.

## Signed macOS receiver

The [SDK bundle step](../host/input-devices/macos/README.md) stages the pinned receiver, optional CoreAudio driver, diagnostic and open-source notices. For a standalone receiver use the signed app ZIP from [MacUSBIP releases](https://github.com/tarekwasfy01/MacUSBIP/releases) (tested with 0.1.58). Packaged hosts can include the original signed app under `Contents/Helpers/USBIP Client.app`. The SDK checks that location first, then `/Applications/USBIP Client.app` if the bundled executable is absent. The example accepts another absolute bundle path. The SDK checks the signing team, application identifier and entitlement before starting the CLI. Keep the original signed app intact. The receiver runs unprivileged and attaches only to a session-owned IPv4 loopback socket. Emulated controllers need no sharing daemon. Forwarding an existing physical device uses the separate bridge below.

Call `Attachment::close()` on a worker when the controller disconnects. The SDK requests a normal port disconnect from the receiver and waits for it to finish before returning. Drop uses the same path. During startup MacUSBIP can take about 1.5 seconds to settle before accepting a detach request. The controller switches to an isolated neutral state for any remaining USB requests. Stale handles cannot send input or receive new feedback. Custom devices reject transfers during shutdown unless their `Device::begin_detach` explicitly implements this isolation.

An error or a five-second timeout during detach is reported to the caller. Emergency termination applies only to the receiver child owned by the SDK. The SDK never restarts Apple services. See the [pinned CLI](https://github.com/tarekwasfy01/MacUSBIP/blob/v0.1.58/App/USBIPMacApp.swift#L1783-L1796) and [port teardown](https://github.com/tarekwasfy01/MacUSBIP/blob/v0.1.58/internal/machost/runtime_darwin.go#L882-L968).

Run this in an idle macOS login session from the SDK checkout. It creates a controller for about eight seconds and sends synthetic button, stick and trigger input. It reports feedback and checks that the receiver read the device. For independent verification, observe the input in a separate gamepad application, request rumble and check for a nonzero motor response.

```sh
cargo run --manifest-path modules/Cargo.toml -p vibeshine-input-devices \
  --example usbip_gamepad -- "/Applications/USBIP Client.app"
```

## Use USB/IP separately

The portable USB/IP implementation uses the Rust standard library. The macOS receiver also uses `rustix` for child process signals and nonblocking status reads. The exporter implements `Device` and passes a connected stream to `serve`. The importer calls `list` over one connection and `Client::import` over another. Use `submit` for control, bulk or interrupt transfers and `submit_iso` for isochronous transfers. Each isochronous packet gets an individual length and completion status. Short IN packets are packed together. See the [two-peer integration test](../host/input-devices/tests/usbip.rs). The importer returns transfer completions to the application. OS attachment is a separate operation.

The library implements synchronous USB/IP 1.1.1 with one device per export, transfers up to 64 KiB and up to 4,096 packets per isochronous transfer. Device callbacks must complete promptly. The server responds to an unlink after the current transfer has completed. Applications supply timeouts and cancellation and discard the connection on protocol errors. These local device limits apply to the synchronous implementation. The forwarding bridge carries outstanding requests, cancellations and replies between the native endpoints.

USB/IP has no built-in peer authentication or encryption. For remote use, provide an authenticated, encrypted stream and authorize the device and direction per session before calling the library. The local receiver disables device listings and uses randomized bus IDs. Those IDs appear on the command line and are not credentials.

## Forward an existing USB/IP export

An application can keep its media pipeline and depend only on `streaming-usbip`. Provide a separate, authenticated, encrypted byte stream with bounded I/O timeouts for each selected device. Set TCP_NODELAY on the underlying socket. Run these blocking calls on a worker and make `live` check the current session, user consent and controller grant. Close the underlying transport on cancellation to wake any blocked I/O.

On the client, start with a device the operator already shared using a local USB/IP daemon. Check its actual bus ID and vendor/product IDs before opting in. Binding a physical device can interrupt local access. Only expose the daemon to trusted local processes.

```rust
// Client. The bus ID and port come from local configuration.
streaming_usbip::forward::export(&mut wire, 3240, "1-2", 0x054c, 0x0ce6, live)?;
```

```rust
// macOS host. The approved IDs come from the host operator.
streaming_usbip::macos::MacUsbIp::default()
    .forward(wire, 0x054c, 0x0ce6, live)?;
```

The client checks the selected IDs before and after import on IPv4 loopback. The host checks them again. The bridge uses a private host bus ID, omits the client's local path and device list, and relays the selected device's USB/IP traffic in both directions. The SDK's framed stream carries raw USB/IP transfers and periodic idle polls. Use standard USB/IP on each loopback leg and the SDK bridge on both ends of the authenticated stream. An ID match selects a device model. Trust the exporting machine and every interface on the device, including interfaces that may appear after configuration.

Hosts that own their USB receiver can use `forward::Import::accept(wire, vendor, product, &private_bus_id)` and `serve(&mut local_receiver, live)`. Bind only to loopback, use a fresh private ID, set socket timeouts, and retire the listener, receiver and stream together. The SDK does not bind physical devices, install drivers or grant system access. An OS importer must support the device's transfer types and timing. Latency-sensitive devices can be limited by the network.

For the integrated player, see [the runtime's opt-in settings](../../runtime/README.md#forward-a-selected-usb-device). To test without hardware, run the following command on the client and use bus `1-1` and IDs `1209:0001` on port 3240. The example accepts a local listing and one import, alternates a small gamepad axis value and exits after disconnect or 60 seconds.

```sh
cargo run --manifest-path modules/Cargo.toml -p streaming-usbip --example fixture
```
