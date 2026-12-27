# E1 verdict: PASS (all six). Keep SDL's pass; section 11 fallback not needed.

M3, macOS 27.3, built-in SDL Metal renderer (sdl2-compat 2.32.70 over SDL3), 3440x1440 display, release build.
Throwaway clone: `metal/e1/sdk` (patch: `metal/e1/e1.patch` plus `metal/e1/e1.m`). Nothing of it is in `mbench/sdk`.
Logs: `metal/e1/out/*.log`. Runner: `metal/e1/run.sh`. Clip 1440p120-8, HEVC, 120 fps, stats HUD and submit graph on.
Odd frames: fresh 1500x700 IOSurface texture + associated owner, drawn 2x nearest at (220,20) 3000x1400. Even frames: ordinary SDL video.

| # | Result | Evidence |
|---|---|---|
| 1 | pass | `plain`: 661 encoder fetches in a row non-NULL (every direct frame; ordinary frames alternate and fetch none). `layer.pixelFormat` 80 = BGRA8Unorm |
| 2 | pass | `read`: 21 readbacks before present, 0 wrong pixels inside or outside the rectangle, on every pixel outside the top-left quadrant (HUD). That quadrant is covered by the SDL comparison in 3 |
| 3 | pass | Same frame redrawn by SDL alone (pattern, HUD, graph): 0 differing pixels of the full output in 41 samples. 20/20 ordinary frames after a direct frame have the same lower-half hash as run `control` (no direct frames). Picture: `out/e1-241.png` |
| 4 | pass | `vplain`, `vread`, `vload`, `vwindow`: the only extra output is "Metal API Validation Enabled" and "Metal GPU Validation Enabled" |
| 5 | pass | Table below. GPU end times come from the command buffer's completion handler (SPI, experiment only) |
| 6 | pass | `window`, `vwindow`: resize x2, fullscreen on/off, minimise, restore, hide, show over 880 frames, no error, 441/441 direct frames drawn |

| run | validation | owners made = freed | peak live | drain ms | freed minus GPU end, min ms | GPU still busy when present returned |
|---|---|---|---|---|---|---|
| plain | no | 661 | 1 | 0.0 | 0.083 | 661/661 |
| vplain | yes | 661 | 1 | 1.3 | 0.121 | 661/661 |
| read | no | 251 | 1 | 0.0 | 0.080 | 230/251 |
| vread | yes | 161 | 1 | 1.3 | 0.095 | 146/161 |
| load (slow shader) | no | 251 | 2 | 26.5 | 0.130 | 251/251 |
| vload (slow shader) | yes | 161 | 2 | 10.0 | 0.168 | 161/161 |
| window | no | 441 | 1 | 3.8 | 0.055 | 441/441 |
| vwindow | yes | 441 | 1 | 3.6 | 0.066 | 385/441 |

No owner was freed before its command buffer finished on the GPU, in any run. No GPU errors.

Limits
- The first vplain, vread and vload runs had API validation only (a quoting mistake left shader validation off). They were repeated with both; the table and logs are the repeats. vwindow had both from the start.
- SDL never returned a NULL encoder, not even minimised or hidden, so `ML_METAL_NO_PASS` was not exercised here.
- The window steps were requested through SDL; their visible effect was not photographed.
- "Next SDL frame correct" was compared on the lower half only, because the HUD text varies between runs.
