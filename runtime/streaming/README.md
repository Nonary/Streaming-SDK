# PyroWave negotiation and reception

Set the [client stream profile](../src/stream.rs) to `pyrowave` or pass `--profile=pyrowave` to the SDK client. The built-in GameStream session uses the paired server's codec mask and this launch's DESCRIBE response to choose ANNOUNCE fields and a receiver. No host-specific plugin is required.

## Host variants

| Evidence for this launch | SDK answer | Receiver |
| --- | --- | --- |
| Vibeshine V3 or Pyroshine with explicit profiles and dialects | Advertised format 100, 16 or 3, preferring records when offered | Records or complete native bitstream |
| Compatible payload 99 hosts, including Vibepollo, Solarflare, Rubylight and Punktfunk | Format 3, record feature, adaptive controls off | Protected prefix and optional detail loss |
| Older paired host with PyroWave probe or budget fields and no SDP marker | Format 3 without record features | Complete length-prefixed packet list |
| Polaris payload 99 and a matching SDR or HDR profile token | Format 3, full-range BT.709 or BT.2020 PQ | Complete native picture |
| Hermes or Ares payload 98 and bit 0x40000000, including a shared AV1 mapping | Format 64 | Complete SDR 4:2:0 picture |
| VipleStream payload 100 and matching depth and chroma bit | Format 3 | Complete picture |
| Helios payload 99 with `version=1` in fmtp | Format 3 and packet size preference | Variable-size codec packets with no short frame header |
| Foundation protocol 2, bitstream 2, payload 3 and matching capabilities | Format 65536 with the selected transfer and range | PYRF groups with XOR recovery |

A codec bit by itself cannot identify the layout. Mismatched bitstream revisions and ambiguous offers fail before ANNOUNCE. The SDK keeps ordinary GameStream on unmodified common-c. Extended sessions need control encryption v2. Complete-picture paths discard incomplete frames and resume at the next picture. The Foundation path accepts protected optional metadata. It does not implement required metadata, dynamic HDR mapping or partial decode.

## Implementation and tests

The built-in session calls [offer selection](src/offer.rs), [video reception](src/video.rs) and [controller helpers](src/controller.rs) directly. The `stream-compat` crate has no native media dependencies. Its [public C interface](../../client/include/stream_compat.h) lets callers drive the receiver without launching a viewer. Frame data and packet maps are borrowed for the callback. Use one serialized receiver per stream and destroy it when the session ends.

From the SDK root, run `cargo test --manifest-path runtime/Cargo.toml --locked -p stream-compat` for [protocol fixtures](tests/compat.rs). To exercise the [standalone C consumer](tests/public_api.c) on Linux, run

```sh
cargo build --manifest-path runtime/Cargo.toml --locked -p stream-compat
cc -std=c11 -Iclient/include runtime/streaming/tests/public_api.c \
    "${CARGO_TARGET_DIR:-runtime/target}/debug/libstream_compat.a" \
    -ldl -lpthread -lm -o "${CARGO_TARGET_DIR:-runtime/target}/debug/check-stream-compat"
"${CARGO_TARGET_DIR:-runtime/target}/debug/check-stream-compat"
```

The client workspace suite also runs encrypted RTSP loopbacks with synthetic media. See the [client runtime guide](../README.md) for native codec prerequisites. The host checkout's `scripts/check_stream_compat.py` drives the actual V3 packetizer and can check decoded pixels. These local checks do not establish live playback on every host.

## Source and license

GPL-3.0-or-later. See [LICENSE.txt](LICENSE.txt). The capture tracker and PCM protocol headers are adapted from Nonary/moonlight-common-c at `f0de13cb6e6b7ac5b81c91ad4f9107398e86a024`. The Foundation layout follows [PyrowaveProtocol.h](https://github.com/qiin2333/moonlight-common-c/blob/819c721657926e961f74af957fce734c06d0a695/src/PyrowaveProtocol.h).
