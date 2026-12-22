// SPDX-License-Identifier: GPL-3.0-or-later
// Derived from Vibeshine Canary b8e976613424, src/platform/linux/truehdr_peak.cu.
extern "C" __global__ void pyrowave_map_peak(unsigned char *pixels, unsigned pitch,
                                             unsigned width, unsigned height,
                                             const unsigned *lut) {
    const unsigned x = blockIdx.x * blockDim.x + threadIdx.x;
    const unsigned y = blockIdx.y * blockDim.y + threadIdx.y;
    if (x < width && y < height) {
        auto &pixel = reinterpret_cast<unsigned *>(pixels + static_cast<unsigned long long>(y) * pitch)[x];
        const unsigned value = pixel;
        pixel = (value & 0xc0000000u) | lut[value & 1023u]
            | (lut[(value >> 10) & 1023u] << 10) | (lut[(value >> 20) & 1023u] << 20);
    }
}
