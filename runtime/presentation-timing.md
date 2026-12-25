# Presentation diagnostics

Apps using the [client runtime](Cargo.toml) can set a stats layout, write a JSON Lines feed, or do both. The built-in Linux SDL and PyroWave Vulkan presenters and Windows DXGI support these options. Custom renderers own their displays.

```rust
use streaming_client::{Stream, timing_feed::StatsLayout};

let layout = StatsLayout::parse(br#"{
    "contract":"stats-layout/1",
    "scale_percent":115,
    "rows":["frametime_graph","cpu_submit_interval","cpu_prepare","stream_stats"]
}"#)?;
let stream = Stream {
    layout: Some(layout),
    timing_file: Some("session.jsonl".into()),
    ..Stream::default()
};
```

Pass the request to `Client::stream`. Supplying a layout makes stats visible at startup. Omit the layout and leave `stats` false to record with the overlay hidden. The same options are available as `--stats-layout=FILE` and `--timing-feed=NEW-FILE` with `stream` and `demo-video`.

## Layout

Choose one to five distinct entries. Text blocks follow the requested order. The frame graph sits above the text. The scale is 75–175 percent, clamped to the available surface. A file can contain up to 4 KiB.

| Rows | Observations |
| --- | --- |
| `stream_stats`, `compact_vrr`, `capture_latency_estimate` | Default stream summary, pacing and capture estimates |
| `vrr_policy`, `capture_latency` | Policy detail and capture coverage |
| `frametime_graph` | On Linux, up to 64 accepted frames with planned, submitted and confirmed display intervals. Gaps indicate missing evidence. |
| `cpu_submit_interval`, `cpu_prepare` | Time between accepted submissions and CPU preparation time before the pacing wait |
| `independent_flip_interval`, `flip_minus_target` | Display intervals and signed deviations from scheduled targets |
| `buffer_busy_skips` | Windows composition buffer starvation, unavailable on Linux |

## Feed

Read each record as [`timing_feed::TimingSnapshot`](../client/src/timing_feed.rs) and check for `presentation-timing/1`. Compare only within one session and epoch. The writer creates a new file, drops snapshots under pressure and writes at most four per second up to 64 MiB.

On Linux, `presenter` reports `sdl-software`, `sdl-opengl` or `pyrowave-vulkan`. A Linux display interval needs consecutive accepted frames with hardware timestamps matched by ID. The error metric additionally needs a target. CPU submissions never stand in for missing display events. Timing quantiles cover at most 120 observations from the last two seconds, and display metrics expire without a recent match for 250 ms. Unavailable metrics are null. The Windows composition skip counter stays zero on Linux. Capture latency in the feed requires a clock-mapped capture timestamp. The HUD may also show labeled estimates.

Run the headless tests from the SDK root after building the standalone example.

```sh
cargo build --manifest-path examples/client/Cargo.toml --locked
python3 runtime/check-linux-timing.py examples/client/target/debug/standalone-client
```
