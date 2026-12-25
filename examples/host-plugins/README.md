# Standalone plugin host

This application owns a synthetic 160×90 capture source, buffers, two
encoders and the TCP connection. It calls the [SDK manager](../../host-plugins/README.md)
only around capture. Its sole direct Rust dependency is `streaming-host-plugins`.

In [main.rs](src/main.rs), `capture` retains its original signature.
`bind` calls it on the application's own buffer. A brightness decorator calls
the selected source once and modifies the result. A test pattern can replace
the source entirely. The RLE and FFmpeg paths share the same call site.

From the Streaming-SDK root run the default check with Rust alone.

```sh
cargo run --manifest-path examples/host-plugins/Cargo.toml --locked
```

Each stream sends 24 frames. A second manager changes settings halfway
through the stream. The receiver verifies the sequence and every pixel.
The host checks that the original capture function ran exactly 24 times
when selected and zero times when replaced.

| Stream | Source | Brightness gain |
| --- | --- | --- |
| 1 | Application | Off |
| 2 | Application | 9 |
| 3 | Application | 21 |
| 4 | Test pattern | 21 |
| 5 | Test pattern | Off |
| 6 | Application | Off |

For a clean build, copy only the SDK host sources and this example to a
temporary directory with the following check. It verifies Cargo's dependency
graph and tests Rust, C11 and C++17 callers. The optional checks need Unix
compilers, Python 3, OpenSSL 3 and FFmpeg with `libx264rgb`.

```sh
python3 scripts/test-host-plugins.py --ffmpeg --c
```

The [H.264 receiver](verify_h264.py) runs each host in a separate process.
The host pipes RGB frames to its own FFmpeg encoder and streams lossless
H.264 over loopback. The receiver independently decodes and checks all
144 frames. To run this part alone, pass the path to `standalone-plugin-host`
to `verify_h264.py`. No display, paired device or player is required.

For an existing C or C++ encoder, see [owner_operation.c](../../host-plugins/capi/tests/owner_operation.c).
For signed Linux workers see the [service example](../../host-plugins/owner-interfaces.md).

## Adopt the SDK desktop session

[The desktop example](examples/desktop.rs) opens three capture workers in
one session. It verifies the decorator runs on both sources, a replacement
skips the original factory, and reopening keeps the timeline increasing.
It uses generated CPU frames and needs no screen permission.

```sh
cargo run --locked --manifest-path examples/host-plugins/Cargo.toml --example desktop
```

In a local Terminal on an unlocked Mac, append `--features macos-keychain`
to also create, reopen and retire a disposable record in the example's
Keychain namespace. The example continues to have one direct dependency.
See [host credentials](../../host-plugins/README.md#macos-host-credentials)
for the distinction between an application ID and Keychain access.

## Pair it with the standalone viewer

On Linux, use the [standalone C viewer](../plugin-only/README.md)
at the receiving end. It has its own client manager and settings. These
commands use Cargo's default target directories and need the viewer's
build dependencies and Python 3.9 or later. Only the two plugin managers and
the example sources are needed. Both applications keep their own stream loops.

```sh
cargo build --locked --manifest-path examples/host-plugins/Cargo.toml
cargo build --locked --manifest-path plugins/Cargo.toml -p streaming-plugins-c
python3 -B scripts/test-plugin-pair.py \
  --host examples/host-plugins/target/debug/standalone-plugin-host \
  --library plugins/target/debug/libstreaming_plugins.so
```

The test checks each H.264 stream before converting it to the viewer's
720p I420 layout. It checks every output byte across the plain viewer,
a packaged filter, the viewer's own implementation, a packaged decorator,
a replacement and a restored decorator. It also checks which callbacks opened.
