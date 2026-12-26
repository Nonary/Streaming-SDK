# Native DualSense output on macOS

A game can use **DualSense Wireless Controller** as a normal four-channel
48 kHz CoreAudio output. Channels 3 and 4 carry left and right actuator
samples. Channels 1 and 2 are discarded. Keep game sound on the normal
speakers. A game that only writes stereo speaker audio produces no waveform
haptics. Games that need a physical device, a particular USB or audio device
identifier, or a vendor-specific driver can have additional requirements.

The SDK publishes one output while a negotiated controller is connected.
It has no input stream and cannot become the default speaker or alert output.
The installer never starts a USB sharing service. HID uses the separate
[signed MacUSBIP receiver](../../../../usbip/README.md#signed-macos-receiver).
The SDK reads the actuator channels from this HAL plug-in, sends them through
a private USB/IP audio interface on a local socket pair, then sends 5 ms
waveform effects to the owning client over its stream. Physical device
forwarding is independent and can stay off.

## Build and install

Use macOS 14 or later with Xcode command line tools. From this directory run

```sh
out="$HOME/Library/Caches/StreamingHaptics-1"
bash build.sh "$out"
bash manage.sh check "$out"
bash manage.sh install "$out"
```

The build downloads [libASPL 3.1.2](https://github.com/gavv/libASPL/releases/tag/v3.1.2)
and verifies its SHA-256. For offline builds put the matching archive at
`$out/libASPL-3.1.2.tar.gz` first. Use a fresh build directory and retain
it for removal. The local build is ad hoc signed for the current Mac.
Release distributors should sign with their own identity, notarize the
package and keep the bundled license files.

Installation and removal require local administrator approval and interrupt
other audio applications briefly while CoreAudio restarts. Close any active
stream first. The helper refuses to replace existing drivers and checks the
build identity before removing anything. Neither the SDK nor Amaterasu
installs a driver on startup. To remove this build run

```sh
bash manage.sh remove "$out"
```

## Connect and verify

Amaterasu uses this path automatically for a paired client with controller
permission and waveform support. SDK hosts can use
`usbip::with_macusbip_pcm(desktop, logger, negotiated)`. Leave the
application PCM callback unset. If the driver is missing, controller HID,
rumble, triggers and other feedback continue to work.

For a standalone check, first build the example from this directory

```sh
cargo build --manifest-path ../../../../Cargo.toml -p vibeshine-input-devices --example usbip_gamepad
cargo run --manifest-path ../../../../Cargo.toml -p vibeshine-input-devices \
  --example usbip_gamepad -- --native "/Applications/USBIP Client.app"
```

During the example's 15-second window, run `"$out/dualsense-check" --play`
in a second terminal. For a paired stream, start Tsuki with
`TSUKI_HAPTICS_PROBE=1` and run that same check on the host during playback.
The diagnostic talks only to CoreAudio. It requires exactly one matching
primary output and plays separate front, left actuator and right actuator
signals. Expect left first, both sides nonzero by the end and no simultaneous
frames. The first front-only window must stay quiet. After disconnect,
`"$out/dualsense-check"` should report zero matches on an otherwise idle host.

## Lifecycle

The render callback copies only the rear pair into a bounded ring.
A per-device SDK worker drains the ring via a private CoreAudio property
using a random reader key and the owning process ID. The key is independent
of the public device UID. A missed read interval longer than 45 ms discards
stale frames. Closing the handle releases the device. An abandoned handle
expires after two seconds. The driver supports up to 16 concurrent outputs.
The output is visible to local audio apps while active. Select the intended
device when using more than one session.
