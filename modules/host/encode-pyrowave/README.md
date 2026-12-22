# PyroWave encoder provider

`PyroWaveProvider` implements the Vibeshine SDK encoder contract on Linux and
Windows. It emits the frozen v1 bitstream (`186f0393`) with the negotiated
record or length-prefixed framing. The session supplies the video-only wire
allowance after applying the link limit and reserving room for audio and
control. The provider computes a codec payload budget and passes the critical
prefix, optional detail parity percentage, and corresponding wire allowance to
the host with each access unit.

The provider uses the PyroWave 1.0.0 C API from
`third-party/pyrowave/pyrowave` in Vibeshine Canary
`b8e976613424391de207a79cc8dc6685f312682f`. The vendored PyroWave commit
is `a32b05e03d70826b19d4d11ff74fe166ed74371b`. Build the dependency from
that complete vendor tree, including its license and notice files. The
[Linux service install procedure](https://github.com/Nonary/Amaterasu/blob/main/docs/web-console.md#persistent-linux-service)
builds and installs the library in the `pyrowave` directory beside
`vibeshine-core`. Linux developer builds can use an absolute
`VIBESHINE_PYROWAVE_LIBRARY` override. Windows startup uses that override
to select the trusted DLL.

## Build the native dependency

In a throwaway source directory, extract the pinned vendor tree from a
Vibeshine checkout. The DMA-BUF extension adds descriptor ownership, color
conversion and fence verification. The Linux TrueHDR extension adds CUDA
buffer sharing and neutral SDR-to-PQ conversion. The native ABI supports a
shared Vulkan and CUDA timeline and a compatibility path using completion
fences. The Linux conversion paths apply a captured CRTC gamma LUT before
changing the source color space or packing input for NVIDIA TrueHDR.
For calibrated SDR and native PQ frames, GPUs that support RGBA16 UNORM
storage images let the calibration shader write directly into the scaler's
input image. Other devices use the buffer and transfer path. Both paths
apply calibration once and retire the source on the encode fence. The
image belongs to the encoder session and never crosses the SDK boundary.
The Linux dispatch extension retains one compatibility Vulkan instance for
the process. Render-node discovery and DMA-BUF import use that instance's
loader. Each session owns its logical device and retains its resources through
GPU retirement. For Linux, use the `libpyrowave-shared.so.1.0.0` built with all
three patches in the order shown below.

```sh
mkdir -p /tmp/vibeshine-pyrowave-src
git -C /path/to/legacy-vibeshine archive b8e976613424391de207a79cc8dc6685f312682f \
  third-party/pyrowave/pyrowave | tar -x -C /tmp/vibeshine-pyrowave-src
pyrowave_src=/tmp/vibeshine-pyrowave-src/third-party/pyrowave/pyrowave
git -C "$pyrowave_src" apply /path/to/Streaming-SDK/modules/host/encode-pyrowave/native/canary-dmabuf.patch
git -C "$pyrowave_src" apply /path/to/Streaming-SDK/modules/host/encode-pyrowave/native/canary-truehdr.patch
git -C "$pyrowave_src" apply /path/to/Streaming-SDK/modules/host/encode-pyrowave/native/canary-dispatch.patch
cmake -S "$pyrowave_src" -B /tmp/vibeshine-pyrowave-build -G Ninja \
  -DCMAKE_BUILD_TYPE=Release -DGRANITE_TOOLS=OFF -DGRANITE_AUDIO=OFF \
  -DGRANITE_BULLET=OFF -DGRANITE_HIDDEN=ON
cmake --build /tmp/vibeshine-pyrowave-build --target pyrowave-shared
```

CPU frames and the Windows conversion paths use the public 1.0.0 C API. Linux DMA-BUF
import requires an explicit sampleable modifier, an RGB plane layout on a
single allocation and a matching render device. While a valid SDK acquire
fence is pending, the provider can bind the DMA-BUF to a Vulkan image.
It waits for every plane's fence to succeed before submitting any GPU read.
A rejected frame releases the unused import and returns its original descriptors
to the caller. An accepted frame retains the allocation through confirmed GPU
completion. It applies the captured CRTC gamma table to RGB values before
transfer conversion or RTX HDR processing. The Windows route accepts ready and
timeline-fenced shared D3D11 textures and takes a synchronized snapshot of
keyed-mutex textures. By default
it asks for a high-priority D3D12 compute queue on the selected DXGI adapter.
Canary's conversion shader writes three GPU-local planes, and a Vulkan release
timeline confirms the encoder has returned them before the next write. Queue
priority refusal or a conversion setup failure yields a scoped warning with the
route attempted next. Set `VIBESHINE_PYROWAVE_CONVERSION=d3d11` to select the
D3D11 conversion at startup. The Windows probe encodes a shared timeline-fenced
texture on the selected DXGI adapter. It accepts `dxgi:<high>:<low>` and the
raw eight-byte hexadecimal `luid:` representation.

The runtime encoder supports 8-bit SDR and 10-bit SDR or PQ with 4:2:0 and
4:4:4, subject to the selected input route. On Windows, shared FP16 scRGB input
can supply SDR through the sRGB transfer curve or HDR through the PQ transfer
curve. SDR RGB input can supply HDR through neutral SDR-to-PQ conversion at the
configured SDR white level.

The v1 sequence header can signal BT.709 or BT.2020 primaries and matrices,
BT.709 or PQ transfer, and full or limited range. It cannot identify a BT.601
matrix or an sRGB transfer curve; the provider keeps the negotiated conversion
and logs this limitation when either is requested. Moonlight uses the stream's
negotiated SDR matrix, while a receiver that relies only on the sequence header
may render those formats with different colors.

On Linux, use the pinned NVIDIA Video Effects runtime from Canary. The provider
looks for the installed bundle in `/usr/lib/vibeshine/truehdr` and in the
Canary user's configuration directory. Set `VIBESHINE_TRUEHDR_RUNTIME` to a
trusted absolute runtime directory to choose a different installation. The
host supplies RTX HDR eligibility and 10-bit BT.2020 PQ output. The provider
matches CUDA to the selected Vulkan device UUID and transfers both model
buffers on the GPU. A shared CUDA/Vulkan timeline is preferred, with synchronous
GPU completion fences available for compatibility. When the model is
unavailable, the encoder logs a warning and keeps the negotiated PQ format
using neutral SDR expansion. Native PQ frames bypass the NVIDIA effect.

The Linux library coordinates destruction of its owned devices on NVIDIA's
proprietary driver. Each encoder waits up to 200 ms to start that retirement.
If the wait expires, the provider logs a cleanup warning and the untouched
native device stays retained until process exit. The host also bounds its
wait for retirement that stalls inside the driver, so stream closure and
replacement can proceed. The host receives a probe result before that probe's
device retires.

Windows RTX HDR uses Canary's `vibeshine_truehdr.dll` shim and its
`nvngx_truehdr.dll` NVIDIA feature runtime. Use the trusted Canary runtime
bundle beside the host executable, or set `VIBESHINE_TRUEHDR_LIBRARY` to the
absolute path of the shim with its feature runtime in the same directory.
The application must negotiate 10-bit BT.2020 PQ and supply RTX HDR eligibility
for the captured application. The D3D11 provider gives the model a private GPU
snapshot. Initialization or conversion failures log a warning and use neutral
SDR-to-PQ. Already-HDR input keeps its native transfer. The host can apply live
tuning with `EncoderControl::SetRtxHdr` and reopen the conversion route when its
activation changes.

For a synthetic encode/decode check on a GPU usable by the service account,
run the opt-in test with the library and device selected. The example uses a
Linux render node.

```sh
VIBESHINE_PYROWAVE_LIBRARY=/tmp/vibeshine-pyrowave-build/libpyrowave-shared.so.1.0.0 \
VIBESHINE_TEST_PYROWAVE_ADAPTER=/dev/dri/renderD128 \
cargo test --locked -p vibeshine-encode-pyrowave -- --ignored actual_cpu_session_decodes_known_image
```

Run the same command with `actual_dmabuf_import_decodes_known_pixels` and the
patched library to exercise a GBM DMA-BUF and its acquire fence. The test
allocates a synthetic surface on the selected render node and decodes the
result without using an active display or stream.

With NVIDIA hardware and the pinned runtime, the Linux test
`actual_dmabuf_truehdr_differs_from_neutral_pq` compares independently decoded
10-bit luma from the real effect and the neutral conversion. Set
`VIBESHINE_TEST_PYROWAVE_EXPECT_TIMELINE=1` to require the GPU timeline in this
test. The tests `actual_dmabuf_truehdr_falls_back_to_neutral_pq` and
`actual_dmabuf_native_pq_bypasses_truehdr` also work with the runtime unavailable.
The tests `actual_dmabuf_gamma_lut_matches_calibrated_pixels` and
`actual_dmabuf_gamma_lut_reaches_truehdr_once` compare decoded calibrated
frames against equivalent RGB values provided directly, including native PQ
and neutral HDR conversion. The test
`actual_calibrated_frames_refresh_the_same_encoder_image` checks consecutive
submissions with changes to the source pixels and calibration table, including
a frame with no calibration. The test
`actual_calibrated_sessions_can_probe_and_encode_concurrently` opens two
hardware encoder sessions together, verifies both decoded outputs, and lets
each worker exit as soon as its own session retires.

On Windows, set `VIBESHINE_TEST_PYROWAVE_ADAPTER` to the exact
`dxgi:<high>:<low>` adapter name. The ignored test
`actual_high_priority_d3d12_decodes_known_image` verifies that the queue has
high priority and decodes a synthetic GPU frame through the encoder session.
The test
`actual_d3d11_scrgb_sdr_decodes_letterboxed_luma` checks the decoded SDR luma
and narrow-range black bars. The test `actual_d3d11_truehdr_decodes_synthesized_pq`
also requires the trusted NVIDIA runtime and waits for a coded frame from the
actual TrueHDR path before decoding its ten-bit luma.
