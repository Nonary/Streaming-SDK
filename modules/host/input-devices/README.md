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
application can confirm that it acted on the event. No virtual controller,
touch or pen provider is bundled. An app supplying a virtual HID driver
must handle its own device lifecycle and
[Apple entitlements](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.developer.hid.virtual.device).

The Mac unit tests use a recording device and inspect unposted Quartz events.
They never request permission, send keys to an application or move the cursor.
