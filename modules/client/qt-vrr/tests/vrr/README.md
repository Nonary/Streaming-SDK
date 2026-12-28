# VRR controller and provider tests

From the Streaming SDK root, run `scripts/test-vrr-buffer.sh -j3`. The script
builds in a temporary directory. Set `VRR_TEST_BUILD` to an absolute build
directory to reuse it. The last arguments go to CTest. To rerun only the
provider test, use `scripts/test-vrr-buffer.sh -R '^scheduled_vrr$'`.

The Linux gate needs CMake, a C++20 compiler, Python 3, pkg-config, libavutil,
SDL 3 and Qt 6 Core and Test. Qt is used by the offline fixtures. The packaged
provider keeps its existing C++17 build, dependencies and `video-pacing/1` ABI.
The tests run on a virtual clock without a display, host or live stream.
Assertions remain enabled in Release builds.

## What each gate covers

* The controller, production and historical interval baselines, fixed refresh,
  buffer regressions, startup, impairment and stress scenarios use the Moonlight
  Qt worker configurations. The imports come from Moonlight Qt
  `648c5bed53bc93ba752bdcaa9f696b18eaad851b`. The corresponding M6 test
  sources match `61cff94a0af7d3f2db7cb8819cba5f15e8619156`.
* The inherited suite reports some known exceptions. `contracts.py` compares
  the exact 23 lines including measured event counts against `m6-known.txt`.
  Review any change, including a disappearing exception, against the original
  fixture before updating that file. The original simulator CPU and wall
  budgets still apply. The queue test also checks accounting through overload,
  latch selection, bounded depth and rejection of duplicate identities.
* Replay validation includes the historical release revisions, the current
  eight-gap RTP smoothing mode, scheduled Composition (23) and direct DXGI
  (24). The incoming-timing fixture follows the M7 host-score window.
* `tst_scheduledbuffer` exercises independent readiness, score debt, missing
  measurements, overload, continuity, fractional release and committed phase.
  `pacing_sweep` runs nine recovery legs with Reduce Judder off and on. Every
  leg must add over 0.5 ms of protection compared with its clean control
  and release over 0.5 ms after the impairment ends.
* Run `scripts/test-vrr-buffer.sh -R pacing_sweep_10 -V` for the tenth leg.
  It opens a separate 116 FPS session on a 120 Hz display. Fast and slow
  runs average 116 FPS. With either Reduce Judder setting, scheduled VRR uses bounded
  recovery to space short bursts using the last accepted deadline and
  fresh display feedback. It must still sustain five seconds of 120 FPS
  input and release the delay when 116 FPS resumes.
  The burst segment must have no modeled intervals or rolling 12-interval
  rates at or above 117.5 Hz, which rounds to 118 Hz. This also rules out
  120 Hz hits. The test uses both the half-frame and one-frame presets,
  with and without RTP averaging, prompt or 8 ms delayed feedback, and
  both late and precise timer wakes. With prompt feedback and a precise
  timer, it also injects a 420 µs late flip during each eight-gap burst
  and checks the entire recovery with a full lead and with the shorter
  lead used after repeated early display events. Separate 60 FPS segments delay 20
  flips by 8.3 or 10 ms with each Reduce Judder setting. Once reported,
  none may compress the next gap to a rounded 118 Hz. At low
  source rates this correction requires a measured flip more than one
  upload lead late. The existing carry and 40 ms admission limits apply.
  A monitor can use a different averaging window. Physical black flicker
  and OSD behavior require a panel check.
* `scheduled_vrr` loads a compiled provider and exercises actual planning,
  preparation, submission, display feedback and snapshots. It checks clean
  startup with all three presets and custom timing, abrupt changes in delivery
  cost, late submissions, variable cadence and recurring late inputs.
  The 116/120 test alternates the sender timestamp by 420 µs and varies
  delivery, buffer setup, timer wake and upload time. It starts with no
  flip history and checks that only the output which ignores the target
  and displays as soon as the upload finishes activates the extra hold.
  Each case scores 2,552 consecutive intervals after settling. With
  scheduled flips or early flips and 50 µs of upload variation, none may
  round to 110 Hz or below or 118 Hz or above. The mean absolute change
  between adjacent gaps must stay within 100 µs. A separate early-flip
  stress case varies upload time across 250 µs. Even perfectly regular
  submissions can produce fast flips here. The fast count and mean gap
  change must stay within 5% above the same uploads at exactly 116
  submissions per second, with no rounded 110 Hz dips. All cases bound
  peak latency and check that temporary delay drains when the jitter ends.
  The 48 cases include 200, 250 and 500 µs scoring bands. Two more
  cases repeat the tight bands with a second delivery sequence, delayed
  feedback and 250 µs of upload variation. Near refresh,
  the controller can smooth deviations up to 500 µs even when scoring is
  tighter. The selected scoring tolerance stays unchanged. At 500 µs the
  normal score goal applies. At 200 and 250 µs the test also accounts for
  the source error that a uniform output would incur over the same trace.
  A Windows build of the executable accepts the absolute path of a built
  `core.vrr.dll` as its sole argument.

The full Qt application, platform workers and trace recorder remain in
Moonlight Qt. Run its `tests/vrr/run_trace_contracts.py` separately for those
components. To check the M7 renderer adapter, including decoder ordering,
also run `scripts/test-pacing-adapter.sh`. Modeled flips cannot establish
physical display timing.
