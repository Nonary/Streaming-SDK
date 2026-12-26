# Desktop input on macOS

`vibeshine-input-devices` supplies a keyboard and mouse provider for an
interactive macOS login session. It uses Core Graphics on macOS 10.15 and
later. The app retains ownership of pairing, stream lifetime and grants.

1. Preflight `desktop_input_available()` before advertising input. The
   [Core Graphics check](https://developer.apple.com/documentation/coregraphics/cgpreflightposteventaccess())
   never requests access. The user controls Accessibility separately from
   Screen Recording. Viewing can continue with either input device disabled.
2. Keep one `DesktopInput::default()` per desktop and clone it for sessions.
   Use `attach(member_id, logger)` on the input worker. Give simultaneous
   connections distinct stable IDs. Call `InputProvider::cleanup` on
   cancellation, disconnect and changes to device grants. The last owner of
   a remote press releases the key or button. A failed final release blocks
   reuse of that destination.
3. Decode authenticated Moonlight packets with `decode(kind, body)`. Check
   keyboard grants for `InputEvent::Key` and `InputEvent::Text`, and mouse
   grants for pointer movement, buttons and scrolling. Recheck grants after
   any hook transforms the event. Pass only authorized events to
   `InputProvider::apply` and keep its `Decision` with the result.
4. For absolute mouse input, revalidate the client's active mouse grant and
   the pinned display identity before calling
   `position_on_display(display_id, x, y)`. Both axes are inclusive from 0
   to 65535. Quartz maps them to the display's logical coordinates.

The provider handles relative motion, five mouse buttons, dragging and
horizontal and vertical scroll. It accepts complete UTF-8 text packets of
1 to 32 bytes. [Quartz text events](https://developer.apple.com/documentation/coregraphics/cgevent/keyboardsetunicodestring(stringlength:unicodestring:))
carry UTF-16. Applications that translate physical keys themselves may
ignore committed text. The SDK never uses the clipboard for this path.

A successful post confirms submission to Quartz. Only the receiving
application can confirm that it acted on the event. For optional controllers, wrap the
desktop provider with [USB/IP gamepads](../../usbip/README.md). The gamepad
provider has its own receiver check and needs the controller grant. Touch
and pen injection remain unavailable on macOS.

The Mac unit tests use a recording device and inspect unposted Quartz events.
They never request permission, send keys to an application or move the cursor.

## Virtual gamepads

Use the [SDL and GameStream profile guide](../../usbip/README.md#choose-the-virtual-controller)
for Xbox One, Xbox Series, DualShock 4, DualSense, Switch Pro and Steam Controller.
The [macOS bundle step](macos/README.md) supplies the signed receiver and controller
components for any host application. A local SDL loop can call `PadHandle::apply_sdl`
without an SDK player or session. For two Steam surfaces, reserve bit 31 of the
contact ID for `SECOND_TOUCHPAD` and use the lower 31 bits for the finger.

## DualSense audio haptics over USB/IP

For native macOS playback, [build and install the SDK output driver](macos/hal/README.md).
Use `usbip::with_macusbip_pcm(desktop, logger, negotiated)` with the signed
MacUSBIP receiver, or `UsbIpGamepads::new(...).with_native_pcm(negotiated)`
for another HID attachment. Each game can write to a standard CoreAudio
device. The SDK bridges the rear channels through a private USB/IP audio
endpoint. Missing driver support degrades waveform feedback independently
of HID. Run the example with `--native` for a standalone check.

Set `negotiated` from the session's waveform negotiation. Each pad must also
advertise `GamepadCapabilities::pcm_haptics` in `InputEvent::GamepadConnected`.
The default provider and `with_macusbip` expose HID alone. Direct users of
`DualSenseDevice::new` supply the already negotiated capabilities and own
device lifetime.

### Composite USB Audio Class receivers

For a receiver with native isochronous OUT support, use
`UsbIpGamepads::new(...).with_pcm(negotiated)`. A capable pad adds USB Audio Class 2 playback to its HID interface. The receiver
must support isochronous OUT transfers. Route the game's four-channel, 48 kHz
S16LE stream to this device. The SDK discards the front channels, forwards the
rear channels as 5 ms stereo `GamepadEffect::HapticsPcm` blocks, and exposes no
microphone. Poll feedback frequently. At most eight pending waveform blocks
are retained per pad. Muting or closing playback discards pending waveforms.
A stereo speaker test alone will produce no actuator signal.

On an idle Mac, run the `usbip_gamepad` example with `--pcm` and optionally
the absolute path of the signed receiver bundle. During its eight-second run,
send a known four-channel signal directly to the controller's playback device.
Check both interrupt polling and the reported nonzero actuator frame count.
Neither counter measures physical controller vibration.

### Using the game's own audio

For a game integration that owns its output samples, call
`UsbIpGamepads::new(...).with_pcm_input(negotiated)`. The returned provider
attaches HID alone. The second return value, `SessionPcm`, belongs to this
session. On macOS use `with_macusbip_source` with a callback to receive the
same handle when waveform haptics were negotiated. Store the handle and
return promptly from the callback.

Open a writer with `session_pcm.open(pad)` after the controller announces
PCM support. Send interleaved four-channel S16LE slices through
`writer.write_quad(bytes)`. A writer is exclusive to its pad and expires
on removal, capability changes or provider cleanup. Open a new writer
after reconnecting. For applications already using USB/IP, serve the
writer as a separate playback-only `streaming_usbip::Device` over a private
transport. Its AudioControl interface is 0, its AudioStreaming interface is
1, and alternate setting 1 enables isochronous OUT endpoint 3. Keep the
transport scoped to this session and close it on disconnect.

The application path is optional. On macOS with MacUSBIP 0.1.58 the generic
USB receiver enumerates the composite audio interface but cannot start
playback. The native SDK output driver handles audio separately and requires
no game integration.
