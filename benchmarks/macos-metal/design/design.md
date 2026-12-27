# DESIGN-FINAL: zero-copy VideoToolbox frames in SDL's Metal pass

Paths are relative to `bench/sdk`. `V` = `runtime/src/video`. Nothing here has been built or run; a benchmark is using this Mac, so E1 and all builds wait for it to finish.

## 1. Summary

- The decoder offers each VideoToolbox frame's `CVPixelBuffer` to an import callback before the download. On success the download, export and upload are skipped; on failure the **same frame** is downloaded as today.
- Import creates two fresh `MTLTexture`s from the buffer's IOSurface and attaches one owner object to both. The owner holds the only pixel-buffer retain and dies when SDL's command buffer lets go of the textures.
- `SdlRenderer::submit` draws those planes through `SDL_RenderGetMetalCommandEncoder` after `canvas.clear()`. HUD, graph, pacing and `canvas.present()` are untouched.
- 8-bit 4:2:0 SDR only. Off by default.
- `Frame`, `FrameMeta`, `DecoderHandle` and the `Decoder` struct are **not** changed. The picture sits in a one-slot pending store, matched to the frame by `FrameMeta.tags[0..2]`.

## 2. File-by-file changes

| File | Owner | Change |
|---|---|---|
| `runtime/native/metal_direct.h` (new) | A | Section 3 |
| `runtime/native/metal_direct.m` (new, ARC) | A | Open, import, owner, draw, counters, drain, MSL source string |
| `modules/client/decoder.c` | A | Factor 524-605 into `static receive_common`; add `ml_decoder_receive_direct` under `__APPLE__` |
| `V/metal.rs` (new) | A | Section 4, including `impl Decoder { fn receive_direct }` |
| `V.rs` | A | `#[cfg(metal_direct)] mod metal;`; `Output.metal: Policy` set from env in `open` (1318); pass to `SdlRenderer` in `playback` (1350); eligibility branch in `receive_frames` (1787); log text (1818-1823) |
| `V/layers.rs` | A | `Renderer::direct()` default `None`; `SdlRenderer.metal` field; branch in `submit` (259-270); `reset_timing` calls `Direct::reset` |
| `runtime/build.rs` | A | When `macos && shared_transport.is_none()` (same condition as decoder.c, 87-89): emit checked `cfg(metal_direct)`, compile `metal_direct.m` in a **separate** `cc::Build` with `-fobjc-arc`, link Metal, QuartzCore, CoreVideo, IOSurface |
| `runtime/tests/metal_direct.rs`, `runtime/tests/metal/*` (new) | B | Section 8 |
| `V/bench.rs` | C | Variant M (section 7) |
| `../run.py`, `../analysis.py`, `../test_analysis.py` | C | Shuffle X/F/M, F−M and M−X |

Nobody edits another owner's file. `bench.rs` reaches A's code only through `Output.metal`, `Renderer::direct()` and the `Direct` items below.

## 3. Native contract

```c
/* metal_direct.h. All calls on the SDL renderer's thread unless stated.
   MlMetal never stores sdl_renderer. Statuses: 0 ok, 1 transient, <0 failure. */
enum { ML_METAL_OK = 0, ML_METAL_NO_PASS = 1,
       ML_METAL_SETUP = -1, ML_METAL_FORMAT = -2, ML_METAL_IMPORT = -3,
       ML_METAL_BUSY = -4, ML_METAL_STATE = -5, ML_METAL_METADATA = -16 };
typedef struct MlMetal MlMetal;
typedef struct { int32_t x, y; uint32_t w, h; } MlMetalRect;   /* output pixels, top-left */
typedef struct { uint64_t imported, import_failed, cap_timeouts, drawn, no_pass,
                 owners_created, owners_destroyed, peak_live; } MlMetalCounts;

int32_t ml_metal_open(void *sdl_renderer, uint32_t width, uint32_t height,
                      int32_t linear, MlMetal **out);          /* *out +1 on 0 only */
/* Borrows pixel_buffer. On 0 the planes are pending, replacing any earlier pending. */
int32_t ml_metal_import(void *ctx /* MlMetal* */, void *pixel_buffer, int32_t full_range);
/* Consumes pending. dst NULL = whole output. NO_PASS: nothing drawn, pending dropped. */
int32_t ml_metal_draw(MlMetal *, void *sdl_renderer, const MlMetalRect *dst);
void    ml_metal_reset(MlMetal *);                             /* drop pending */
void    ml_metal_close(MlMetal *);
const char *ml_metal_error(const MlMetal *);                   /* until next call */
uint32_t ml_metal_pixel_format(const MlMetal *);               /* FourCC of last import */
void    ml_metal_counts(MlMetalCounts *out);                   /* any thread, process-wide */
uint64_t ml_metal_drain(uint32_t timeout_ms);                  /* returns owners still live */

/* decoder.c, __APPLE__. As ml_decoder_receive, plus: if import != NULL and the frame
   passes the metadata checks, calls import(ctx, data[3], full_range). import == 0:
   *direct = 1, out untouched, returns out_len. Otherwise the same frame is downloaded
   and exported, *direct = 0, *reason = import's status or ML_METAL_METADATA. */
typedef int32_t (*MlSurfaceImport)(void *ctx, void *pixel_buffer, int32_t full_range);
int ml_decoder_receive_direct(Decoder *, uint8_t *out, int out_len, M7FrameMeta *meta,
                              MlSurfaceImport import, void *ctx, int *direct, int *reason);
```

`decoder.c` never names a renderer symbol; the callback keeps the standalone build (modules/build-media.py:45) intact. The import attempt sits after `hardware_frames` is counted (decoder.c:572) and before the `BENCH_STAGE(NO_DOWNLOAD)` test.

**Metadata checks in `decoder.c`** (every frame): `colorspace` is BT.709 or unspecified (unspecified logged once as assumed 709); `color_trc` is not PQ or HLG; `color_primaries` is not BT.2020; no crop; progressive. `full_range` is taken from `color_range`.

**Import checks in `metal_direct.m`** (every frame): IOSurface present; format `420v` or `420f` and consistent with `full_range`; two planes; buffer size equals the mode, even, with plane 1 exactly half. Texture coordinates run 0..1 with no stride correction, since plane textures use plane pixel dimensions.

**Owner.**

```objc
@interface MlMetalOwner : NSObject      /* init: CVPixelBufferRetain, owners_created++, live++, peak */
@end                                    /* dealloc: CVPixelBufferRelease, owners_destroyed++, live--, signal */
```

- One owner per frame, attached to both plane textures with `objc_setAssociatedObject` under a private static key, `OBJC_ASSOCIATION_RETAIN`. It holds no texture reference. Associations are never replaced; textures are never reused.
- Import and draw each run inside an `@autoreleasepool`; local texture references are dropped at draw or reset.
- Counters and a 4-permit `dispatch_semaphore` are process globals, atomic, and outlive `MlMetal`. Import waits up to 50 ms for a permit, else returns `ML_METAL_BUSY` and counts `cap_timeouts`.
- Owner counts state how many buffers are held. They are never reported as GPU completion.

## 4. Rust contract (`V/metal.rs`, `cfg(metal_direct)`)

```rust
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Policy { Off, Try, Required }
impl Policy { pub(super) fn from_env() -> Self }       // STREAMING_METAL_DIRECT: unset/0, 1, require
#[repr(C)] #[derive(Clone, Copy, Default)]
pub(super) struct Counts { pub imported: u64, pub import_failed: u64, pub cap_timeouts: u64,
    pub drawn: u64, pub no_pass: u64, pub owners_created: u64, pub owners_destroyed: u64,
    pub peak_live: u64 }
pub(super) enum Drawn { Picture, NoPass }
pub(super) struct Direct {
    ctx: NonNull<c_void>, required: bool, failed: Cell<bool>,
    expect: Cell<Option<[u32; 2]>>,                    // tags of the pending picture
    pub(super) timer: Cell<Option<fn() -> [u64; 2]>>,  // bench sets; None otherwise
    pub(super) import_ns: Cell<[u64; 2]>,              // last import {wall, cpu}
    _local: PhantomData<Rc<()>>,
}
impl Direct {
    // Off => Ok(None). Try: failure warns once, Ok(None). Required: failure is Err.
    pub(super) fn open(canvas: &Canvas<Window>, texture: &Texture, mode: Mode,
                       profile: Profile, policy: Policy) -> Result<Option<Self>>;
    pub(super) fn ready(&self) -> bool;                // !failed
    pub(super) fn holds(&self, meta: &FrameMeta) -> bool;
    pub(super) fn draw(&self, canvas: &mut Canvas<Window>, meta: &FrameMeta,
                       dst: Option<Rect>) -> Result<Drawn>;
    pub(super) fn reset(&self);
    pub(super) fn fail(&self, reason: &str) -> Result<()>;   // Try: latch, warn once. Required: Err
    pub(super) fn required(&self) -> bool;
    pub(super) fn pixel_format(&self) -> String;
    pub(super) fn counts() -> Counts;
    pub(super) fn drain(timeout: Duration) -> u64;
}
impl Drop for Direct { /* ml_metal_close, drain(1 s), print counts, warn if any live */ }
impl Decoder {   // Linked handle only; same result mapping as receive (V.rs:740-758)
    pub(super) fn receive_direct(&mut self, frame: &mut Frame, direct: &Direct)
        -> Result<DecodeOutput>;
}
// V/layers.rs
trait Renderer { #[cfg(metal_direct)] fn direct(&self) -> Option<&metal::Direct> { None } }
// V.rs
struct Output { #[cfg(metal_direct)] metal: metal::Policy, /* … */ }
```

Rules:

- **`Frame` keeps its full-size `Vec`**, untouched on a direct frame. The renderer decides by `direct.holds(&frame.1)`, never by `frame.0`. If `expect` matches but native has no pending picture, that is `ML_METAL_STATE` and an error; a stale `Vec` is never uploaded.
- **Eligibility**, evaluated before each receive (V.rs:1787): `direct.ready()`, hardware decoder, `post.is_empty()`, no `digest`, no `processed_digest`, no `oracle`, `!stats.measure_motion`, no `deferred`, no `redraw`, `!overlap_input`. Not eligible means the ordinary `receive`, with no latch. Under `Required`, ineligibility is an error.
- **Import failure:** the frame arrives downloaded. `Try` calls `fail` (latched for the session, one `incident::warn("video.metal", …)`). `Required` returns the error.
- **Submit** (layers.rs:259-270): if `holds`, skip `bench.upload()` and `texture.update`, `canvas.clear()`, `direct.draw(canvas, &frame.1, destination)`, then continue with HUD, graph, pacing and present exactly as now. `Drawn::NoPass` still calls `present()` but returns `Submission::Skipped`. A draw error is `fail` plus `Skipped`.
- `Direct` is owned by `SdlRenderer`, so it drops before the canvas (V.rs:1350-1377).
- Filter: `linear` is read from the existing SDL texture's scale mode; other modes fail open.

## 5. Shader

Oversized triangle, viewport = destination, clear already done by SDL. Both planes sampled at the same normalised coordinate (centre-sited chroma, as SDL), clamp to edge.

- Limited: `Y = (255y − 16)/219`, `Cb = (255cb − 128)/224`, `Cr` likewise. Full: `Y = y`, `C = c − 128/255`.
- `R = Y + 1.5748 Cr`, `G = Y − 0.187324 Cb − 0.468124 Cr`, `B = Y + 1.8556 Cb`, saturated, alpha 1, no transfer conversion.

After the draw, restore the full-output viewport.

## 6. Experiment E1 (A, 45 minutes, throwaway patch)

In `submit`, after `canvas.clear()`: fetch the encoder, bind a pipeline that samples a fresh IOSurface-backed texture carrying an `MlMetalOwner`, draw a centred rectangle. HUD and graph on. Alternate direct and ordinary SDL frames.

Pass requires all of:

1. Encoder non-NULL for 600 consecutive frames on a visible window; `layer.pixelFormat` is BGRA8Unorm.
2. Rectangle lands on the exact pixel rectangle (`SDL_RenderReadPixels` before present).
3. HUD text and graph are correct on top of it, and the next ordinary SDL frame is correct.
4. No output with `MTL_DEBUG_LAYER=1 MTL_SHADER_VALIDATION=1`.
5. Each owner deallocates after its frame's present, live owners never exceed 4, and all are gone within one second of stopping. Same result with and without validation.
6. Resize, fullscreen toggle and minimise/restore produce no error (NULL encoder while minimised is acceptable).

Failing 1-5 selects the fallback (section 11). Failing only 6 is a bug to fix.

## 7. Bench variant M (C)

- `--variant=M`; 8-bit only. `paced` sets `output.metal = Required` for M and `Off` for X and F **before** `playback`, so the environment cannot leak in and the prime frame (bench.rs:385) is direct in M only.
- For M set `direct.timer = Some(now)`.
- X and F rows and JSON are unchanged, plus `details.metal_direct: "off"`.
- M rows append `import_wall`, `import_cpu` (26 columns; `columns` in the JSON says so). `download`, `export` and `update` are zero. Copy-stage for M is `import_wall`.
- M adds:

```json
"details": { "metal_direct": "required",
  "direct": { "imports": 0, "draws": 0, "no_pass": 0, "import_failed": 0, "cap_timeouts": 0,
              "owners_created": 0, "owners_destroyed": 0, "peak_live": 0,
              "live_after_drain": 0, "drain_ms": 0,
              "pixel_format": "420v", "filter": "nearest", "session": { } } }
```

  Counts are measured-window deltas; `session` is the whole-run `Counts`. Drain happens after the end snapshot.

**M validity gates:** decoded = units = submitted = `draws` = `imports`; `uploads` = 0; download, export and update zero in every row; `hardware_frames` = decoded; `no_pass`, `import_failed`, `cap_timeouts` all 0; `live_after_drain` = 0; `peak_live` ≤ 4; decoder leases balanced; renderer `metal`; output size, destination, display mode and window flags equal to the block's X and F.

**Analysis:** X, F and M shuffled in the same block and paired by block. Report F−M and M−X for CPU cores, late-frame points, fps and `draw + present` summed per frame. The two columns are never compared separately: F executes its queue inside `present`, M flushes at the encoder fetch. F−M is described as the whole renderer change (import, shader, batching), not the copies alone.

## 8. Tests (B)

`runtime/tests/metal_direct.rs` links the native symbols and SDL directly; it builds synthetic IOSurface-backed `420v`/`420f` buffers and needs no player changes. If linking native symbols from an integration test fails (unverified), B says so and A exposes a test-only entry.

1. **Reference.** Bars, ramps, extrema, UV impulses, both ranges, drawn 1:1 nearest into a BGRA SDL target texture and read back; float64 reference; **±1** per channel. (Target-texture route unverified; else a visible window.)
2. **SDL parity.** Same content through an SDL IYUV texture and through `ml_metal_draw`, 1:1 and 4K→1440p with exact black borders; **±2**. F differences reported separately.
3. **Faults.** Wrong format, odd size, no IOSurface, range mismatch: each returns its status, creates no owner.
4. **Leases.** 1,200 import/draw/present cycles: `owners_created` = `owners_destroyed` after drain, `peak_live` ≤ 4; holding a permit artificially yields `ML_METAL_BUSY`.
5. **Window.** Resize, minimise/restore, hide/show, fullscreen during the loop: only `OK` or `NO_PASS`; test 1 passes afterwards.
6. **HUD.** SDL draws after the direct draw; both correct in readback.
7. **Validation and leaks.** Tests 4-5 under Metal validation with no output; `leaks --atExit` on a 600-frame M run.

## 9. Resolved critique points

| Point | Resolution |
|---|---|
| Ring proves nothing; IOSurface-ID test meaningless | Owner object; `peak_live` and drain replace both |
| NULL encoder counted as Accepted | `Skipped`; counted `no_pass`; invalidates M |
| Build gating with shared transport; ARC | `cfg(metal_direct)` tied to decoder.c's condition; separate `cc::Build` |
| Default-on contaminating X/F | Default off; bench sets policy explicitly |
| Import not timed separately | Import runs in receive; timed in Rust; M-only columns |
| Range alone picking the matrix; UV stride scaling | Per-frame metadata checks; no UV scaling; format logged |
| DESIGN-2 latch vs HUD contradiction | Per-frame ineligibility never latches; HUD and graph are eligible |
| `decoder.c` calling the renderer | Callback pointer |
| `Option<Image>` in `Frame` | Not added; pending slot keyed by tags |
| Timing feed, pacing excluded | Allowed; neither reads pixels |
| Import columns on all variants | M only |
| Own queue, permits, dispatch group | Dropped; SDL submits. One semaphore remains as the cap |
| GPU completion status | Not available in this design; not claimed |

## 10. Split and integration order

1. **A:** contracts commit: header, stub `.m` returning `ML_METAL_SETUP`, `metal.rs` signatures, `Output.metal`, `Renderer::direct`, build.rs. B and C build against it.
2. **A:** E1. In parallel, **B:** reference converter and patterns; **C:** `bench.rs` variant M, `run.py`, `analysis.py` with synthetic JSON (M stub must fail the gates).
3. E1 verdict. Pass: continue. Fail: section 11, contracts unchanged except `ml_metal_draw` semantics.
4. **A:** import, owner, counters, `receive_direct`, draw, wiring.
5. **B:** tests 1-3 against A; fix colour before anything is timed.
6. **B:** tests 4-7. **C:** one M smoke run; gates green.
7. Timer check for M (plan's 2% rule), then one shuffled X/F/M pilot block.
8. Full run only after 5-7 pass.

## 11. Fallback if E1 fails

Keep everything except who submits: `ml_metal_draw` creates its own command buffer on a queue from `layer.device`, takes `nextDrawable` from SDL's layer, draws, presents and commits, with a completion handler replacing the owner as the release point, as in DESIGN-2. `submit` then skips SDL's clear and present on direct frames, and HUD or graph being visible makes a frame ineligible. Present parity with F must then be shown by measurement before M is trusted.

## 12. Amendments from sign-off (binding; they override the sections named)

- **§3 import/permits:** Reject an occupied pending slot with `ML_METAL_STATE`. Every acquired permit transfers to exactly one owner or is returned immediately on failure. Partial imports release both textures and any owner. Reset clears native pending and the Rust expectation together.
- **§3 decoder contract:** Use `void *decoder` in any shared header; `Decoder` is an anonymous typedef in decoder.c. Initialise `*direct` and `*reason` to zero on every entry. An unspecified colour range is a sentinel, resolved from the FourCC.
- **§4 eligibility:** Require Linked hardware decode and an ordinary non-PyroWave codec. A pending-tag mismatch is fatal for that picture and never permits uploading stale bytes. Reject HDR-tagged frames. `Required` failures propagate outside decoder recovery.
- **§6 pass 5:** Owners survive GPU use and drain within one second. Don't require destruction right after present returns; readback may complete work early, so repeat without readback.
- **§7 bench:** Set `direct.timer` only when timers are on. Expose the filter through `Direct`. Measure import inside the callback. `peak_live` is a session maximum, never a delta. Require session `owners_created` = `owners_destroyed` after drain; measured-window owner counts can straddle the warm-up. Report import as import cost and keep "copy stage" for F.
- **§8 tests:** Run SDL integration tests on the process main thread with a harness-free test executable. B owns the needed Cargo.toml change. Exhaust all four permits to test the timeout.
- **§2 build:** Link Foundation explicitly; include the SDL pkg-config paths in the separate Objective-C build.
