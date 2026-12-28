# Native client checks and replay tools

Run these commands from the SDK root on Linux. Use the [client build dependencies](../runtime/README.md#run-without-an-application-checkout) plus FFmpeg with ffprobe and libx264, the libavformat development package, wayland-scanner, Wayland client and server libraries, and Qt 6 Core and Test. Build the [standalone client](../examples/client) first so its Cargo dependencies are cached. The tests use temporary directories, simulated controllers and virtual clocks.

| Command | What it checks |
| --- | --- |
| `bash scripts/test-stream-compat.sh` | Build the transport library in isolation and link a public C caller. |
| `bash scripts/check-stream-mode.sh` | Compare a 1080p decode to FFmpeg and reject mismatched geometry. Optionally pass a client Cargo.toml. |
| `bash scripts/build-sdl3.sh PREFIX` | Build the pinned SDL 3 where the system has no package. |
| `bash scripts/check-sdl-hud.sh` | Render the built-in and plugin HUDs with the packaged font. |
| `bash scripts/check-wayland-feedback-lifecycle.sh` | Exercise a private compositor, frame logging, discarded and late callbacks, and teardown. |
| `bash scripts/test-dualsense-feedback.sh` | Route synthetic controller feedback through SDL. |
| `bash scripts/test-qt-pacer.sh` | Replay the Qt timing controller. |
| `bash scripts/test-pacing-adapter.sh` | Check deadlines, timing, repair, reordering, controller snapshots and buffer settings. Pass the path to a built `libstreaming_plugins.so` to also exercise the standalone C presenter. |
| `bash scripts/test-vrr-buffer.sh -j2` | Run the [complete offline VRR suite](../modules/client/qt-vrr/tests/vrr/README.md). |
| `bash scripts/replay-whole-frame.sh --self-test` | Replay the production Wayland adapter and verify the rolling HUD and frame accounting. |
| `bash scripts/replay-stalls.sh --goals=9900,9950,9995 game.time` | Compare buffering and frame repair on a trace. [Input columns and options](replay-stalls.rs) are documented at the top of the source. |
| `bash scripts/replay-vrr-tolerance.sh OLD.so NEW.so` | Compare two pacing providers on identical inputs. Optionally append DXGI `frames.csv` recordings. |

The tolerance replay prints raw changes between adjacent intervals and the provider score separately. For providers that expose an intended interval, the check compares actual modeled flips with those intervals, counts deviations beyond tolerance, and verifies the duration-weighted severity. The default tolerance is 500 µs. A separate 200 µs case tests a narrower setting. These simulations do not measure a physical display.
