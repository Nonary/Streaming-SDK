# Question
Why does the zero-copy Metal path (M) show less even frame-to-frame gaps than the current player (F) at 120 fps, although it does less work per frame? Is it real, what is the mechanism, does it matter to a viewer, and what (if anything) should change?

R=SCRATCH
- Code: SCRATCH/mbench/sdk, branch metal-direct at 412b77f (runtime/src/video/bench.rs is the pacing/measuring harness; runtime/native/metal_direct.m; decoder.c; SDL renderer source or library under SCRATCH/mbench/deps if present). Design: SCRATCH/metal/DESIGN-FINAL.md.
- Raw per-frame data: SCRATCH/ft/results-metal/full/{block1..5,extra6..10}/attempt-*/<variant>-<mode>.json ("columns" + "rows", ns; usage_start/usage_end counters). Harness/analysis: SCRATCH/mbench/run.py, analysis.py.
- Variants: F current (decode, download, export, SDL texture upload, draw). M Metal zero-copy. X control: decodes, then draws a static texture, no copies, no Metal import code.
- Machine: base M3, macOS 27.3, 3440x1440 at 165 Hz (monitor was powered off but seen as active; other software used about 1.0-1.8 cores).

# Measured (ms). Gap = period + present_late[i] - present_late[i-1], i.e. between returns of present, NOT on-screen times
Medians across runs (5 runs per 120 fps mode, 10 per 60 fps mode): p50 / p95 / p99 / max / SD
- 1440p120 F 8.35/9.18/9.78/12.03/0.64; M 8.32/9.55/10.42/12.85/0.82; X 8.33/9.46/10.28/12.78/0.79
- 4K120 F 8.31/10.05/10.44/12.31/1.07; M 8.28/10.48/11.21/13.95/1.30; X 8.32/10.25/10.90/13.38/1.22
- 4K60 F 16.68/18.65/19.98/21.37/1.42; M 16.69/19.09/20.33/23.14/1.54; X 16.70/19.03/20.33/22.27/1.53
- 1440p60 about equal for all (SD 1.21/1.11/1.11)
Work per frame p50/p95/p99: 4K120 F 6.98/7.68/8.95, M 4.81/5.85/7.34; 1440p120 F 4.36/4.98/5.79, M 3.34/4.06/4.87.
Present returning over one period after due: 4K120 F 3.38%, M 0.46%, X 0.58%.
Player clock at 4K120 about 3.5 GHz for F versus 1.3 GHz for M.
Separate event: block5 M-4k120 row 2008 has a 90 ms gap: receive_wall 6.27 ms, draw_wall 80.33 ms. Only one seen.

# Do
1. Recompute what you rely on. Test competing explanations and try to refute each; do not assume the figures or the metric are right. Split the variance by stage (release lateness, send/decode, receive, import, draw, present), including covariance between successive frames. Use run-to-run spread to say what is significant.
2. Read the pacing code and the relevant SDL Metal code. Consider the stall separately: could it be specific to the Metal path?
3. Say what is established by evidence, what is inference, and the smallest experiment that would settle the rest.
4. Say what effect, if any, a viewer would see, and recommend an action.

# Rules
- No sudo. Nothing posted or pushed. Do not quit the user's apps or change system settings. Do not edit shared files: write only in your own folder SCRATCH/why/<your name>; copy the source there to modify it.
- Analysis of existing data comes first. A short experiment (total about 3 minutes of runs) is allowed if it settles something. Another reviewer shares this Mac: hold the lock around timed runs with mkdir SCRATCH/why/runlock, and rmdir it after (only your own). If the lock is held, continue with analysis. Report if the display is asleep or locked; do not work around it.
- Do the work yourself, no subagents. Do not read the other reviewer's folder.
- Write SCRATCH/why/<your name>/REPORT.md, then reply with at most 500 words: cause, confidence, key numbers, the stall, viewer effect, recommendation.
