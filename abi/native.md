# Native client providers

The [native catalog](catalog.md#native) lists the complete wire protocol.
For a custom player, use these guides to open providers and deliver work.

| Area | Guide |
| --- | --- |
| Remote hosts and live streams | [Host and session operations](native-stream.md), [session observations](native-observations.md) |
| Output and controllers | [Audio and data](native-outputs.md), [controller input and feedback](native-pads.md) |
| Presentation | [CPU video layers](native-layers.md), [pacing and graphs](native-pacing.md), [frame repair](native-repair.md) |

Use the `native` domain with the `viewer-managers` feature (included in `managers`). The trusted application owns each handle and calls it on the thread that created it. The host provides an ID, version and optionally private data and bundled package directories.

```json
{"id":"org.example.viewer","version":"1.0.0","private_data":"/private/viewer","bundled_plugins":"/opt/viewer/core-plugins"}
```

You may instead open with only `{"shared":true}` and supply the `viewer` service from another native or viewer manager. The shared snapshot retains the original identity, paths and linked registrations. The recipient must still authorize its own loads.

The SDK validates and resolves paths through the existing client manager. Never forward untrusted configuration, native package paths or callbacks. Before any library load, the application's `native.authorize` callback receives JSON containing `id`, `version`, `bundled_plugins` and `contract`. A null directory means the platform default. Return JSON `true` only when the host trusts the entire immutable package for this operation, including selected overrides and dependencies. Missing callbacks and other replies fail closed. This check is a host decision. Native library initialization and callbacks run with all the application's privileges. The SDK's ABI checks happen after the loader runs.

Calls use UTF-8 JSON unless marked raw. Only one media session and one pacing stack can be held per endpoint. Drop the endpoint to release both. A pacing stack is exclusive across the process.

| Method | Input | Result |
| --- | --- | --- |
| layout | Contract such as `"video-filter/1"` | Native file layout and wrapping options |
| selected | Contract | Provider count, without executing the providers |
| arrange | Contract | Ordered provider metadata and claim chains |
| generated | Frame metadata | True for a locally generated frame |
| check_media | Empty | Preflight all selected providers, authorized with contract `check_media` |
| media.open | Session object | Provider count, including zero for an empty selection |
| media.active | Empty | Enabled indices |
| media.claim | `[claim,position]` | Index or null |
| media.disable | Index | True if all claims still have providers |
| media.reset, media.close | Empty | Reset the session or close it |
| media.metadata | Frame metadata | Set metadata for subsequent filter and decoder input |
| media.validate | Byte count | Validate planar filter layout |
| media.filter | Raw frame | Filtered bytes, including any enabled signed operation |
| media.send, media.keyframe | Raw coded access unit | Send an ordinary or IDR unit to the decoder |
| media.receive | Empty | Raw JSON metadata, LF and planar pixels, or zero bytes when drained |
| media.controllers | Empty | Array of up to sixteen controller readings |
| media.desktop | Focused event | Array of reports or null to delegate |
| media.audio | Raw interleaved signed 16-bit little-endian PCM | True if queued, false if dropped |
| media.feedback | `[index,now_us]` | `[low,high,duration_ms]` or null |

Open video with e.g. `{"contract":"video-filter/1","width":1280,"height":720,"fps":60,"format":1}`. Decoder uses `video-decode/1`. Both accept optional session flags from [media_provider.h](../client/include/media_provider.h). Dimensions are limited to 8192 pixels per axis. Filter frames require exact planar sizes. Decoder inputs are single units up to 64 MiB. For `audio-output/1` specify nonzero `channels` and `rate` in Hz, with batches up to 16 MiB. The selected output decides which layouts it supports. For `controller-source/1`, `desktop-input/1`, `host-provider/1`, `session-provider/1`, `session-hooks/1` or `data-output/1`, specify the contract alone. Use the operation guides above for provider extensions. Native applications can also borrow an authorized table during `media.borrow`. Desktop fields follow [desktop_provider.h](../client/include/desktop_provider.h), with nonzero width and height. After optional watcher and layer delivery, events follow the selected per-key and input.keys, input.mouse or input.touch chains until handled. The application owns keyboard focus, shortcuts and held-state release.

Metadata uses [M7FrameMeta](../client/include/frame_timing.h) field names. Omitted fields default to zero. Never replay a failed filter operation on the same frame. Reset or close the session if the provider cannot recover.

## Presentation policy

Use `pacing.load` with no input to select `video-pacing/1`. Read `pacing.status` for running providers, proposal support and open state. Pass twelve signed integers to `pacing.open` in an array. The first six are fps, refresh, adaptive, scheduled, vsync and fixed options. The remaining six are the player's settings array. One example is `[60,120,1,1,1,0,1,1000,9950,120,500,1]`. Use `pacing.close` to release the policy or `pacing.unload` to release the policy and stack together.

The methods below have the `pacing.` prefix. Pass arguments in the order from [pacing_provider.h](../client/include/pacing_provider.h), excluding the opaque policy and output pointers. Numeric arguments and results use arrays of unsigned integers. A missing optional callback or unavailable score returns UNSUPPORTED.

| Method | Input | Result |
| --- | --- | --- |
| plan | `[metadata,[decoded_us,now_us]]` | `[deadline_us,latched]` |
| propose | `[metadata,[decoded_us,now_us,flags,target_us,source_period_us,intended_rtp]]` | Same as plan |
| reset, disjoint | Empty | Empty array |
| prepared, commit, feedback, displayed | 2, 5, 5, 3 arguments respectively | Empty array |
| gpu_service, timed_ready | 3 or 5 arguments respectively | Empty array |
| timed_slot, intended_interval, repair_needed | Empty | One-element array |
| queue_horizon | `[now_us]` | One-element array |
| snapshot | `[now_us,effective]` | M7PolicyStats fields in header order, optionally applying effective_plan |
| score | `[now_us]` | M7PacingScore fields in header order |
| capture_stats | `[now_us]` | M7CaptureStats followed by window-valid flag and M7CaptureWindow |

See [policy_stats.h](../client/include/policy_stats.h) for layouts. The application still owns final frame admission and timing.

## Linked providers and resource lifetimes

Resource fields are registration names on this endpoint. Only trusted in-process code may register native resources. The host guarantees type, alignment, lifetime, thread affinity and synchronization for each object and all nested pointers. Never send addresses in a message. Releasing a registration removes its name, while an active session, factory, policy or manager can still hold a reference until teardown.

Before selection or load, `register.media` takes `{"binding":{...},"entry":"get","feedback":"poll"}`. The binding uses the SDK's linked package schema without a library or supports list. Omit feedback except for a desktop or audio implementation advertising local feedback. Use `register.pacing` with an optional `configure` field in place of feedback. Each of these resources points to **storage containing a function pointer**, with the size of that variable. Keep the code, immutable tables and strings alive through the last release.

| Field | Resource kind | C variable type |
| --- | --- | --- |
| media entry | native.media.entry | M7MediaEntryV1 |
| feedback | native.media.feedback | M7PollLocalFeedbackV1 |
| pacing entry | native.pacing.entry | M7GetPacingV1 |
| configure | native.pacing.configure | M7ConfigurePacingV1 |
| pacing clock | pacing.clock | M7CaptureClockReader |

Pass a reader name or null to `pacing.clock` to attach or detach a reader for an open policy. `pacing.graph` takes `[canvas_name,now_us]`. Its `pacing.canvas` resource points to one complete M7GraphCanvas with label and line callbacks. Capture and drawing finish synchronously on the presenter thread. A missing picture returns zero. `pacing.points` takes `[now_us,limit]` for 1–4096 graph records. `pacing.repaint_stats` takes no input and returns the M7RepaintStats fields in header order. On non-Windows systems `pacing.planner` returns path bytes as a JSON array or null for a linked planner.

## Rendering

Use video width, height, format and fps as above with the following extra fields for `media.open`. Window, owner and device resources have length zero. Keep the window, device and current graphics context valid through provider close. An optional `owner` names a `video.owner` object reserved for a linked implementation. Package providers receive the ordinary request.

* For `video-render/2`, `window` names a `video.window` SDL_Window. Send `media.submit` as JSON with id and optional overlay and decoder_output_us, LF, then one exact planar frame. The result indicates whether it was accepted.
* For `video-draw/2` or `video-source/2`, `detail` selects d3d11 (1), opengl (2), vulkan (3), gles (4) or gl21 (5). The `device` kind is `draw.<backend>.device`. Use the D3D11 device, current GL context or Vulkan device structure specified by [draw_provider.h](../client/include/draw_provider.h) and [draw_vulkan.h](../client/include/draw_vulkan.h).
* For `video-repair/2`, `detail` is interval tolerance in microseconds. Supply a `repair.d3d11.device` on Windows or `repair.sdl.device` elsewhere. For Vulkan set flags bit 8 and omit the device. Pass `media.repair` a frame name of kind `repair.<backend>.frame` (d3d11, sdl or vulkan). Provide a complete M7RepairFrameV1 with negotiated extensions and writable schedule storage per [repair_provider.h](../client/include/repair_provider.h). Read reconstructed and rtp from the reply and proposals from the schedule.

`media.viewport` takes `[index,[sx,sy,sw,sh,dx,dy,dw,dh]]` and returns the eight normalized coordinates. Use `media.redraw` with `[index,now_us]` for idle updates. Call `media.effect` or `media.layer` with `[index,frame_name,flags,[x,y,width,height]]`. Only layers use flags and area. A `draw.<backend>.frame` resource points to an M7DrawFrameV1 with live images and context. Supply the allocated byte size of each frame, including any declared tail. The presenter owns GPU completion, ordering and presentation.

`media.source` takes `[index,now_us]`. No image returns null. A CPU image returns a JSON header, LF and densely packed visible rows of four-byte pixels in the reported format. The stride field describes the original provider image. For a GPU image the peer receives `native.source` with the header and a temporary `image` view of kind `draw.<backend>.source`. Consume the image during that callback. The method returns the header alone.

## Desktop events

Pass optional watch indices in `watch`, a `layer` index and the canonical SDL key name in `key` for key events. The application controls focus, layer ownership and release of held state on failure. Use `media.focused` for extended mappers. It accepts pressure, contacts_supported, now_us and viewport (two normalized four-element rectangles). For a poll set kind to 10 and `poll` to the selected index. Both event methods require positive width and height. Null delegates to the application.

## Factories and borrowed tables

Use one managed session or one staged factory at a time. `media.len` and `media.empty` include disabled slots. For a single non-chainable provider inspect `playback_selection`, then use `factory.prepare` with a contract string and `factory.module` to read the prepared identity. For a stack use `factories.load` and `factories.empty`. Consume with `factory.open` or `factories.open` using a matching session object. Use `media.open` when borrowing an owner or negotiating renderer timing or Vulkan repair. `factory.close` releases either kind of preparation or opened instance.

Read `plugins.modules` and `plugins.running` after opening a stack. Pass a claim to `plugins.chain` or `plugins.answer`. The latter asks the peer's `native.answer` callback to accept module metadata with a JSON boolean. After `plugins.disable` refresh the indices. `plugins.reset` resets the group. Individual operations use `[index,argument]`, with zero for a single provider. Use null for `instance.module` or `instance.reset`, a status code for `instance.check` and now_us for `instance.feedback`.

The methods below return the peer's bytes. All views expire on callback return. Never retain a view, close or reopen an object through its table, or invalidate the SDK's ownership.

| Method and input | Peer event | Borrowed views |
| --- | --- | --- |
| settings.borrow, settings object | native.settings | settings of kind native.settings, a terminated M7SettingV1 array |
| media.borrow, live index | native.media | table of kind native.media.table (M7MediaV1) and context of kind native.media.context |
| instance.borrow, [index,argument] | native.media | Same views for an opened instance |
| pacing.borrow, arbitrary bytes | native.pacing | table of kind native.pacing.table (M7PacingV1) and, when open, policy of kind native.pacing.policy |

## Complete compositor

Build with the `compositor` feature to run the same [C draw stage](../modules/client/plugin_draw.c) used by application presenters. Windows uses D3D11 and D3DCompiler. Other platforms require SDL 3 and OpenGL development files. Linux defaults to desktop GL. Set `STREAMING_DRAW_GL=gl21` or `STREAMING_DRAW_GL=gles` at build time for another plugin profile. Match the profile across the stage, renderer and providers.

For example, open the compositor on the render thread with `draw.open` and this object.

```json
{"video":{"contract":"video-draw/2","width":1280,"height":720,"format":1,"fps":60},"renderer":"display"}
```

Use a length-zero `draw.sdl.renderer` SDL_Renderer or `draw.d3d11.device` ID3D11Device as display. Keep the renderer and GL context current through `draw.close`. An empty provider selection allows omitting the renderer. The optional `owner` field in `video` names a registered stream owner of kind `video.owner`. Both video-draw and video-source need host authorization. The stage owns their sessions and handles source uploads, effects, layers, viewport selection and provider retirement.

Run `draw.sdl` with `[metadata,id,now_us,target_us]` or `draw.d3d11` with `[back_texture_name,frame_name]` after rendering the picture and before the HUD. The Windows names refer to an opaque `draw.d3d11.texture` ID3D11Texture2D and a `draw.d3d11.frame` M7DrawFrameV1. Rebind D3D11 pipeline state afterward. The host presents the frame. Read `draw.count` for active draw providers and `draw.viewport` for the last source and destination rectangles. Use `draw.reset` after a discontinuity and `draw.redraw` with now_us for idle requests. Limit idle redraws to one per 16 ms.

## Timing and packet maps

`media.send_packets` carries JSON followed by LF and the coded unit. For example, `{"idr":true,"packets":[{"size":3,"flags":2},{"size":1,"flags":1}],"critical_packets":1}` describes four bytes, including a lost packet. Flags are ordinary (0), lost (1) or record start (2). A nonempty map covers exactly the unit and may contain up to 4096 packets.

The [operation catalog](contracts/native.tsv) lists the input arrays for the clock, interval and severity helpers in [capture_clock.h](../client/include/capture_clock.h), [pacing_metric.h](../client/include/pacing_metric.h) and [policy_stats.h](../client/include/policy_stats.h). Times are microseconds. Severity is `[loss_us,duration_us]` with a floating-point loss. `publish_score` consumes `[goal_ppm,score,severity]` using the nine fields from `pacing.score`. It returns evaluated duration and quality in parts per million. Query `pacing.capabilities` after opening the policy to observe which optional functions remain active.

## Lookup helpers

`setting` takes `[settings,key]` and copies the SDK's string value or returns null. The remaining lookup calls take a query such as `{"resource":"entries","borrow":true}` as the first array element. They return matching metadata or null. Omit borrow to skip the temporary callback. Supply existing host-authorized arrays with byte lengths equal to count times stride, and keep all referenced strings, objects and code valid. These lookups never discover or load additional dependencies. Unregister before the original provider borrow ends.

| Call | Input array | Resource | Optional event and view |
| --- | --- | --- | --- |
| supported | [query,index] | native.supported array of M7SupportedV1 | native.supported lends item of kind native.supported.item |
| find_api | [query,source,name,major,minimum_size] | native.imports array of M7ImportV1 from this consumer's direct dependencies | native.api lends table of kind native.api.table |
| image | [query,backend,index] | `draw.<backend>.frame` | native.image lends image of kind `draw.<backend>.image` |
| find_image | [query,backend,kind,name_or_null] | `draw.<backend>.frame` | Same as image |

The image calls take the numeric backend listed under Rendering. Image kinds 0, 1 and 2 refer to the current picture, previous picture and source respectively. The optional source name filters by provider ID.
