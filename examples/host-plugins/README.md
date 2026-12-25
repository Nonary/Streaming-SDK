# Standalone plugin host

The application owns a synthetic 160×90 capture source, pre-encode buffers,
run-length encoder and TCP connection. A linked brightness filter registers
with the [SDK manager](../../host-plugins/README.md). The only direct Rust
dependency is `streaming-host-plugins`.

From the Streaming-SDK root run the default check with Rust alone.

```sh
cargo run --manifest-path examples/host-plugins/Cargo.toml --locked
```

Each of four streams carries 24 frames. A second manager changes settings
halfway through each stream. The receiver checks the sequence and every
decoded pixel. The expected gains are 0, 9, 21 and 0. Settings persist
across opens and the running stack keeps its original snapshot.

For a separate clean build, the following command copies only SDK host
sources and this example to a temporary directory. It checks Cargo's
dependency graph and runs both the Rust and C hosts. The optional checks
need a Unix C compiler, Python 3, OpenSSL 3 and FFmpeg with `libx264rgb`.

```sh
python3 scripts/test-host-plugins.py --ffmpeg --c
```

The [H.264 receiver](verify_h264.py) starts the host in separate processes.
The host pipes RGB frames to its own FFmpeg encoder and streams lossless
H.264 over loopback. The receiver independently decodes the bitstream and
checks all 96 frames. To run that check on its own, pass the path to your
built `standalone-plugin-host` executable to `verify_h264.py`.

The sample needs no desktop capture permissions, streaming server, paired
device or player. Replace `capture` and the output callback in [main.rs](src/main.rs)
with your application's existing code. For a Linux host using signed worker
processes, see the [isolated observer test](../../host-plugins/tests/signed_observer.rs).

## Pair it with the standalone viewer

In a full SDK checkout on Linux, use the [standalone C viewer](../plugin-only/README.md)
at the receiving end. It has its own client manager and settings. These
commands use Cargo's default target directories and need the viewer's
build dependencies.

```sh
cargo build --locked --manifest-path examples/host-plugins/Cargo.toml
cargo build --locked --manifest-path plugins/Cargo.toml -p streaming-plugins-c
python3 -B scripts/test-plugin-pair.py \
  --host examples/host-plugins/target/debug/standalone-plugin-host \
  --library plugins/target/debug/libstreaming_plugins.so
```

The test checks the H.264 stream before converting it to the viewer's
720p I420 layout. It checks every output byte with both hooks off,
the host filter alone, both filters together and the viewer filter alone.
