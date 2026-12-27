# macOS zero-copy benchmark

Everything used to measure the Metal path in this branch: the harness, the scripts, the results and the analysis. Use, change or replace any of it.

## Status

| Piece | Where | State |
|---|---|---|
| Zero-copy Metal path | `runtime/src/video/metal.rs`, `runtime/native/metal_direct.m`, `modules/client/decoder.c` | In the live player, off unless `STREAMING_METAL_DIRECT=1` or `require` |
| Correctness tests | `runtime/tests/metal_direct.rs` | `cargo test --release --test metal_direct -- all` from `runtime/` |
| Benchmark harness | `runtime/src/video/bench.rs`, plus timers in `decoder.c`, `layers.rs` and `metal.rs` | `bench-video` command, macOS only |
| Frame-pacing fix | `bench.rs` and `runtime/native/bench_present.m` | **Benchmark only.** The live player does not use it |

The harness is its own commit, so it can be dropped without touching the Metal path.

## Run it

You need an Apple silicon Mac, Rust, CMake and pkg-config. `setup.sh` downloads the media libraries and the measured clips (about 350 MB).

```sh
cd benchmarks/macos-metal/scripts
sh setup.sh                 # libraries, player and clips, into ../work

# Frame times on the display (about 10 minutes)
sh pacing.sh confirm
python3 pacing_summary.py ../work/pacing-confirm scr_sd,scr_p99,scr_lat,late,W

# CPU, power and frame work (about 70 minutes)
python3 run.py --variants=X,F,M --clips=1440p60,1440p120,4k60,4k120
```

Leave the Mac idle and unlocked, with the screen on. The player fills the screen while it runs. Both scripts resume if you run them again. `run.py --dry-run` checks the setup with very short runs.

Set `BENCH_WORK` to use another folder. The [release](https://github.com/NickMagic25/Streaming-SDK/releases/tag/macos-metal-poc-data) has the raw data and the clips. `make_clips.py` can make similar clips (`MAKE_CLIPS=1 sh setup.sh`, needs `ffmpeg` with libx265), but not byte-identical ones.

## Versions compared

| Name | What it does |
|---|---|
| F | Current player: download, planar export, texture upload |
| M | Metal path, no copies |
| X | Control: decodes every frame, draws a static texture |
| P, Q | Paced, without a window. For testing scheduling only |
| D, T, Tr, E | Decoder stages, unpaced and without a window |

The pacing experiment adds these `bench-video` options:

| Option | Effect |
|---|---|
| `--sched=realtime` | Real-time (time constraint) policy for the video thread |
| `--wait=precise` | `mach_wait_until`, then a spin of at most 0.3 ms |
| `--hold-us=N` | Draw and present the finished picture N µs after the frame was due |
| `--burn-us=N` | Busy loop per frame, to test the effect of CPU clock speed |

The fix is `--sched=realtime --wait=precise --hold-us=N`, with 5300 at 4K120 and 3600 at 1440p120. Those holds were tuned for these clips on a base M3.

## Results and background

- [results/frame-pacing.md](results/frame-pacing.md): why frames were uneven, the fix, and what a live version still needs.
- [results/baseline.md](results/baseline.md): full CPU, power and frame-work output, also as `summary.json` and `table.json`.
- [design/](design): the design, and the experiment showing SDL's render pass can be shared. The design predates the code, so the code wins where they differ.
- [analysis/](analysis): two independent reviews of the uneven frame times, with proofs and scripts. They were written before the fix was tested. **The `fable` report names efficiency cores as the likely cause; a later on-screen test did not support that.** To rerun the scripts, set `BENCH_RAW` to the unpacked raw data.

In the raw data, folders starting with `cad-` are the frame-time runs, and `low` in `cad-confirm` and `cad-stall` is what `pacing.sh` calls `fixed`.

All numbers were measured on f968466, before this branch moved to current `main`. The decoder, renderer and harness files are the same as the measured ones.
