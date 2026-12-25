# Streaming protocols

A trusted package can replace the entire network protocol. The host provider finds and authenticates peers and decides who can start a session. The session provider owns negotiation, transport, recovery and shutdown. The viewer lends it a stream I/O table for playback and input. Nothing on the wire has to be GameStream.

[GameStream](src/session/gamestream.rs) is the linked reference implementation of the [viewer roles](src/session/provider.rs). It retains common-c, the paired host profile, codec negotiation, launch and resume rules, Opus worker and optional [paired extensions](../plugins/src/plugins/client_protocol.rs). Stock builds still link common-c. An external implementation uses only [stream_provider.h](../client/include/stream_provider.h) and its public includes. The [C example](native/tests/stream_provider.c) demonstrates a separate TCP protocol.

## Choosing a GameStream transport

The linked client shares pairing, app selection, launch, resume and playback. [ConnectRequest](src/session/gamestream.rs) selects one transport before OPTIONS. The session owner closes its workers and clears timing and controller state before another connection starts.

* GameStream and ordinary Sunshine use the unmodified common-c source at `94c65fd364d17b223f00a8763c9a5d94a66cb8dd`. The SDK includes [pinned copies of common-c, ENet and nanors](vendor/README.md). To build from a local checkout instead, set `MOONLIGHT_COMMON_CHECKOUT` to a repository containing those revisions and initialized dependencies. The [SDK build script](build.rs) exports the pinned revisions.
* The [extended provider](src/session/extended.rs) handles Sunshine peers with a requested PyroWave profile, paired Vibeshine session control, session hooks, custom transport attributes, forced controller support or an explicit timing request. It owns RTSP, ENet, video and audio. Control encryption v2 is required. Native feature bits 0–5 are reserved. The client leaves microphone capture disabled.
* Set `M7_EXTENDED_GAMESTREAM=1` for an older Sunshine host that needs these extensions. `MOONLIGHT_CAPTURE_TIMING=1` requests the extended route and `0` disables the timing answer. Older hosts with a PyroWave probe or wire budget and no SDP marker use the length-prefixed receiver automatically. `M7_PYROWAVE_LEGACY=1` remains a manual override for older hosts without that evidence. `M7_LINK_MBPS` supplies the route capacity. An explicit incompatible codec request fails before ANNOUNCE. A consumed launch ticket is never retried through another transport.

Selecting PyroWave enables [automatic host negotiation](streaming/README.md). M7 selects its receiver from the paired server information and current offer. Compatible peers use their existing protocol without installing an M7 component.

## Package the two providers

Put both bindings and their native libraries in `core-plugins/` beside the backend. Only install native code you trust. It runs with the privileges of your client. Each file contains one JSON object.

| Binding | Example |
| --- | --- |
| `host-provider.json` | `{"contract":"host-provider/1","id":"core.host-provider.test","name":"Room directory"}` |
| `session-provider.json` | `{"contract":"session-provider/1","id":"core.session-provider.test","name":"Room stream"}` |

Export `m7_get_media_v1` from each library, for example `core.host-provider.test.so` and `core.session-provider.test.so` on Linux. Set the base size to the size of the complete role table, capabilities to zero, and supply every callback. Use `standalone-client plugins check-media` to validate the selection. Removing both bindings restores GameStream. A partial or broken selection fails before host commands or streaming.

## Host provider

`call` receives a NUL-terminated operation name, length-delimited UTF-8 JSON and a synchronous reply writer. Return zero on success. Check every write. For commands, the JSON is an array of trailing command-line strings. The CLI streams output to stdout. The [embedded client](src/hosts.rs) collects bounded replies separately. Each backend command can run in a fresh process. The provider owns durable state.

| Operation | Arguments and response |
| --- | --- |
| `discover` | `[]` → `{"hosts":[{"address":"example:room","name":"Studio"}]}` or `{"service":"_example._tcp.local."}` to use the SDK or launcher mDNS browser. Candidates confer no trust. |
| `probe`, `pair`, `list-apps`, `quit`, `resume-status` | `["example:room"]` → human-readable CLI response. Windows GUI pairing uses the next operation. |
| `ui-pair-v1` | Establish trust for the supplied address. Return success only after completing the provider's authentication flow. |
| `ui-status-v1` | Address → `candidate -` or `paired HEX` where HEX is the lowercase hex of the verified UTF-8 identity. |
| `ui-library-v3` | Address → one authenticated JSON snapshot as below. |
| `ui-cover-v2`, `ui-quit-session-v1` | Address, app ID and hex identity → image bytes or quit result. Check identity and current selection before acting. |
| `authorize` | A stream request object → up to 1 MiB of private opaque bytes for `negotiate`. This reply stays inside the backend. |

```json
{"identity":"room-server","name":"Studio","idle":true,"apps":[{"id":"painting/demo","name":"Paint","running":false}]}
```

For Qt launchers use short address tokens that can be stored as settings keys. Discovery accepts up to 64 hosts in 64 KiB. Use distinct nonempty string app IDs other than `"0"`, at most one running app and none when idle. Identity, name, app IDs and titles must fit 512 UTF-8 bytes each. Keep protocol-specific workflows in the provider or a [custom launcher](../client/README.md). Return an error for unsupported operations.

A stream request includes `address`, `app`, `host` (the selected library identity, if any), `resume`, `mode` (width, height and fps), `profile`, `bitrate_kbps`, `audio`, `channels`, `channel_mask`, `host_speakers`, `invocation` and `viewer` (max_video_bytes and max_pixels). Optional values can be null. Treat media preferences as hints. The host provider must verify the peer, requested app, identity and any invocation. Keep credentials out of arguments, replies to commands and logs. Only the two providers interpret the private handoff.

## Session provider

1. `negotiate` receives the same request and the borrowed handoff. Exchange capabilities with the peer and keep connection state in the instance. Write up to 64 KiB of JSON describing local playback. For example, `{"video":{"width":1280,"height":720,"fps":60,"profile":"h264"},"contacts":true}` enables video and contact input. Use `{"video":null}` for audio or data without a window. Return zero on success.
2. Once the viewer is ready, the session instance moves exclusively to its worker. Return zero from `start` when connected. Check the I/O table version and size. Borrow it only during callbacks on this thread.
3. `pump` processes bounded work. Honor `wait_us` and poll `stopped` during waits. Return 0 for idle, 2 to run again immediately, 1 for a clean remote end, or a negative value for failure. The viewer services `event` between pumps.
4. Each successful start receives one `stop`, including after cancellation or pump failure. Release any remote held inputs there. Each successful open receives one `close`. Undo partial startup in `close`, which can run on the original thread if viewer setup fails. Never retain a borrowed pointer or throw across the ABI.

## Stream I/O

* The optional `video_frame` tail accepts [VsFrameV1](../client/include/stream_compat.h). Check `io->size` through the end of this member and check the function pointer before using it. Set version 1, the full byte size, original RTP timestamp, and receive and assembly times from `now_us`. Only independent PyroWave frames may supply a packet map. Packet sizes must sum to the payload length. The viewer copies the data before returning. Older providers keep the original `video` callback and table prefix.
* `video` submits one complete coded picture with sequence, source microseconds (zero if unknown) and an independent-picture flag. Return 1 requires a fresh independent picture. Call `discontinuity` on loss. The viewer can also issue `refresh`. The stock viewer needs a supported decoder profile, 256–8192 pixels per dimension, at most 3840 × 2160 total pixels, integer 10–9999 FPS and up to 1 MiB per ordinary coded picture.
* `submit` routes a borrowed [M7DataViewV1](../client/include/provider_extensions.h) to `audio-output` or `data-output`. Describe encoding, framing, layout and rate as applicable. An opaque data stream may leave channels, rate and stride zero. A data-aware sink can accept custom encodings and fragmented records. The session provider controls record boundaries and ordering. Return 0 means accepted, 1 means dropped or busy, and −1 means failed or unsupported.
* A general data stream requires a package sink. Audio without a data-aware sink accepts complete interleaved `pcm_s16le` blocks up to 1 MiB, subject to device support. The SDL fallback queues up to eight blocks. The public interface prescribes no wire bitrate, sample cadence or speaker preset.
* `now_us` supplies a local monotonic clock. `audio_clock` returns 1 with a clocked package output's playback position in that domain, or 0 when unavailable. `feedback` requests a local controller pulse lasting 1–250 ms, subject to focus and device availability.

`event` gets one JSON object with a `kind`. Return zero to accept or ignore it. The viewer handles focus, local shortcuts and mapped input releases. If the bounded queue fills, the session fails to avoid silently losing releases.

| Kind | Fields |
| --- | --- |
| `refresh`, `presented` | Refresh has no fields. Presented carries the cumulative submission `count`, which does not measure physical display time. |
| `key`, `button`, `text` | `code, down, modifiers` or `button, down` or `text` |
| `move`, `scroll`, `position` | `x, y` with `width, height` on absolute position |
| `contact` | `pen, phase, id, x, y, pressure, major, minor, rotation, tool, buttons, tilt` using [desktop report conventions](../client/include/desktop_provider.h) |
| `controller`, `pad` | `family, touchpad, capabilities` or `active, state`. State has `buttons, lt, rt, lx, ly, rx, ry`. |
| `additional` | `pads` array with null for absent devices, otherwise `family, battery_supported, state, battery` |
| `motion`, `battery` | `sensor, value` (three axes) or `state, percent` |
| `pad_mouse`, `pad_touch` | `x, y, left, right` or `surface, finger, phase, x, y, pressure` |

## Verify a replacement

Build the [standalone client](README.md#run-without-an-application-checkout) and run `xvfb-run -a python3 runtime/tests/test-stream-providers.py --external` from the SDK root on Linux. The [loopback test](tests/test-stream-providers.py) compiles native providers using public headers, creates a separate Rust application with one dependency, and exercises discovery through shutdown. The simulated protocol supports an opaque app ID, custom audio and data, local input, refresh, cancellation and session resumption. Its ticket is a correlation marker for the test peer.
