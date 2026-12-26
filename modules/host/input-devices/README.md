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

## DualSense audio haptics over USB/IP

Use `usbip::with_macusbip_pcm(desktop, logger, negotiated)` on macOS or
`UsbIpGamepads::new(...).with_pcm(negotiated)` with an application-owned
receiver. Pass `true` only after negotiating waveform feedback on the current
session. Each pad must also advertise `GamepadCapabilities::pcm_haptics` in
`InputEvent::GamepadConnected`. The default provider and `with_macusbip` expose
HID alone. Direct users of `DualSenseDevice::new` supply the already negotiated
capabilities and own device lifetime.

A capable pad adds USB Audio Class 2 playback to its HID interface. The receiver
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

Use this application path on macOS with MacUSBIP 0.1.58. In testing, generic
USB attachment enumerated a four-channel Core Audio device but failed to
start playback before submitting any audio packets. The SDK does not install
the receiver's separate HAL driver or redirect system audio.
