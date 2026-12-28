# Presenter frame repair

Use [native](native.md) on the presenter thread. The application authorizes the selected `video-repair/2` package through `native.authorize`. The provider must be enabled in its settings. Keep rendering, pacing and presentation under the application's control.

## Linux Vulkan example

Call `media.open` with a video layout, flags and the interval tolerance in microseconds. Flag 8 negotiates Vulkan FSR. The application owns all Vulkan resources.

```json
{"contract":"video-repair/2","width":3840,"height":2160,"fps":60,"format":524288,"flags":9,"detail":500}
```

Check the selected count, then call `media.repair.capabilities` with an empty body. It returns `backend` (`vulkan`, `sdl` or `d3d11`), `vulkan_fsr` and `deadline_swap`. A provider advertising deadline swap delegates scheduled Vulkan VRR to a whole-frame host policy when that policy is active.

Set `media.metadata` to the current original picture's [frame metadata](../client/include/frame_timing.h). For example, the first two tags here identify the frame and its RTP timestamp.

```json
{"tags":[23,34500,1,1],"receive_us":1381333,"reassembled_us":1383333,"decode_submit_us":1383433}
```

Call `media.repair.plan` once for this slot before the HUD. The SDK builds the versioned [repair request](../client/include/repair_provider.h) and borrows its inputs and outputs for the synchronous provider call.

```json
{"epoch":1,"id":23,"now_us":1383753,"previous_target_us":1374000,"decoded_us":1383743,"refresh_us":8333,"adaptive":true,"predict":true,"gpu_decode_us":4300,"gpu_draw_us":1200,"handoff_us":1374050,"overlap_us":150,"observe_only":false}
```

Supply `epoch`, `id` and `now_us` as unsigned integers. Preserve full 64-bit IDs and absolute local microsecond timestamps. The remaining numbers default to zero and booleans to false. Use `previous_target_us` only for a successful prior presentation. Report overlap with the previous deliberate hold, the last handoff and measurements from a completed GPU slot. Set `adaptive` for active Wayland VRR. Set `predict` to offer a writable stall suggestion and `observe_only` to keep history warm during a bypass. Both options require Vulkan.

The reply includes these fields.

| Field | Use |
| --- | --- |
| `reconstructed`, `rtp` | A repaired phase and its 32-bit RTP time. Use the original when false. |
| `fraction` | The Vulkan shader phase relative to the two originals, zero when no pass is requested. |
| `source_period_us`, `target_us` | The provider's proposed cadence and absolute deadline, including proposals on original frames. Zero leaves scheduling to the ordinary planner. |
| `earliest_us` | Provider's lower bound for display retiming, zero when absent. |
| `stall` | Null or a single optional prediction with `wait_us` from confirmed presentation and `fraction` in (1, 1.75]. |

Treat all timing outputs as suggestions. The presenter validates a proposal against its scheduling budget before using `pacing.propose` or `pacing.plan`. Only predict when the next original misses its slot. Generated pictures cannot enter this history. Call `media.reset` after a discontinuity and supply fresh metadata. A failed provider call disables that provider. Keep the original picture and check `media.active` for remaining coverage.

## SDL and D3D11

With SDL, omit flag 8 and bind the renderer at open as `repair.sdl.device`. Draw the original first. The provider may alter the current framebuffer during the plan.

On Windows, open with an opaque `repair.d3d11.device`. Pass `scheduled` to select a writable schedule or a null schedule. Supply `context`, `back` and `target` as names bound to opaque `repair.d3d11.context`, `repair.d3d11.back` and `repair.d3d11.target` resources. These refer to the immediate context, back texture and render target view for the same device. Keep them valid throughout the call. Windows accepts `overlap_us` and omits the Wayland and GPU observation fields.

Use [resource registrations](include/streaming_resources.h) for all device objects. Native applications already constructing their own frame can continue using `media.repair` with the registered frame name.

## Replay test

Run `STREAMING_REPAIR_SCENARIO=1 tests/peers/check.sh` from `abi` against a Linux shared library with `viewer-managers` and the other peer domains enabled. CMake, OpenGL and SDL 3 development files are required to build the SDK's repair provider. The test compares the selected language bindings with direct C calls on the same provider across 310 synthetic 4K timing samples. It exercises scheduling and shader decisions without rendering pixels or measuring a display.
