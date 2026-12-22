# NVENC CUDA color conversion

The kernel uses normalized RGB texture samples, writes pitched NV12, P010 or
planar YUV 4:4:4 directly into CUDA memory, and preserves the source aspect ratio.
Ten-bit samples use NVENC's high-bit alignment. Conversion follows the
viewport and chroma sampling used by Vibeshine Canary revision
`b8e976613424391de207a79cc8dc6685f312682f` in `src/platform/linux/graphics.cpp`
and the corresponding OpenGL conversion shaders. The luma and 4:2:0 chroma
viewports are truncated independently. An optional presentation gamma table
calibrates each filtered RGB sample before YUV conversion. Uncalibrated
frames use the identity kernel, and repeated tables reuse the uploaded RGB16
entries.

The native and FFmpeg-backed Linux NVENC providers share an OpenGL P010
renderer. It samples the EGL-imported capture and hardware-filtered RGB16 LUT
at Canary's luma and chroma coordinates, then renders R16 and RG16 planes.
CUDA transfers their high ten bits into the pitched NVENC surface and clears
the six padding bits. On the RTX 4090, full-range gray 128 produces luma code
515. The clear chroma value is 511 outside the fitted viewport. Lossless HEVC
and AV1 encodes with independent decode verified that clearing the padding
preserves all decoded samples.

For neutral PQ, OpenGL first renders the calibrated SDR input into a
source-resolution RGB10A2 texture. Active TrueHDR feeds calibrated RGBA8 to
NvVFX, then uses a GPU pixel buffer to upload its packed PQ output. Both use
the same P010 planes. The capture lease remains owned until the GPU work is
settled. If OpenGL cannot render or hand off the planes, the provider warns
and uses CUDA conversion when available. The CUDA and CPU fallback writes
reproduce the observed NVIDIA R16/RG16 quantization, with their own RGB and
LUT interpolators.

The TrueHDR result uses a pitched RGB10A2 CUDA allocation in BT.2020 PQ, with
red in bits 0–9, green in bits 10–19 and blue in bits 20–29. When a stream
stays in PQ and the HDR effect is disabled or unavailable, the neutral kernel
follows Canary's sRGB linearization, BT.2020 matrix and ST 2084 transfer. It maps
SDR white to 100 nits plus the brightness setting. A full-resolution pass
calibrates and converts each source texel into a pitched 10-bit RGB10A2
surface. CUDA then samples that surface at the fitted output size.

The source and its generated PTX follow the Canary source license. The
package includes PTX so a runtime build needs the NVIDIA driver and its
PTX JIT but does not need a CUDA compiler. Regenerate with Clang 23.1.5 and CUDA
13.4 headers from this directory. PTX 7.0 and SM 5.0 retain compatibility with
older CUDA drivers and NVENC devices. The compiler defaults to PTX 9.2 for
this toolkit, so disable that feature before selecting 7.0.

```sh
clang++ --cuda-path=/opt/cuda --cuda-gpu-arch=sm_50 --no-cuda-version-check \
  --cuda-device-only -S -O2 -std=c++17 \
  -Xclang -target-feature -Xclang -ptx92 -Xclang -target-feature -Xclang +ptx70 \
  convert.cu -o convert.ptx
```

The Rust driver ABI uses the CUDA 64-bit resource and texture descriptor
layouts. The parameter block carries the negotiated matrix, code range,
dimensions, and channel order. A failed CUDA synchronization leaves cleanup
to the quarantined provider instance because it cannot establish that the
producer's array is safe to reuse.
