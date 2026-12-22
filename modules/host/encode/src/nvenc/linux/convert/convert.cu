// SPDX-License-Identifier: GPL-3.0-or-later
// CUDA RGB to NVENC planar or semiplanar YUV conversion.
// Viewport, source sampling and color processing from Vibeshine Canary
// b8e976613424391de207a79cc8dc6685f312682f, src/platform/linux/graphics.cpp,
// src_assets/linux/assets/shaders/opengl and src/platform/linux/truehdr_gl.cpp.
#include <cuda_runtime.h>

struct Conversion {
    unsigned width, height;
    unsigned source_width, source_height;
    unsigned left, top, fit_width, fit_height;
    unsigned bgr, ten_bit, planar;
    float sdr_white_nits;
    float matrix[3][4];
};

struct TextureSource {
    cudaTextureObject_t texture;

    __device__ float3 sample(float sx, float sy, const Conversion &args) const {
        // Unnormalized CUDA texture coordinates locate centers at half integers.
        const float4 pixel = tex2D<float4>(texture, sx, sy);
        return args.bgr ? make_float3(pixel.z, pixel.y, pixel.x)
                        : make_float3(pixel.x, pixel.y, pixel.z);
    }
};

struct Gamma {
    const unsigned short *entries;
    unsigned count;

    __device__ float channel(float value, unsigned lane) const {
        const float position = fminf(fmaxf(value, 0.f), 1.f) * (count - 1);
        const unsigned lower = min((unsigned)position, count - 1);
        const unsigned upper = min(lower + 1, count - 1);
        const float lo = entries[lower * 3 + lane];
        const float hi = entries[upper * 3 + lane];
        return (lo + (hi - lo) * (position - lower)) / 65535.f;
    }

    __device__ float3 apply(float3 rgb) const {
        return make_float3(channel(rgb.x, 0), channel(rgb.y, 1), channel(rgb.z, 2));
    }
};

struct CalibratedTexture {
    TextureSource texture;
    Gamma gamma;

    __device__ float3 sample(float sx, float sy, const Conversion &args) const {
        return gamma.apply(texture.sample(sx, sy, args));
    }
};

struct PackedPqSource {
    const unsigned char *pixels;
    size_t pitch;

    __device__ float3 read(unsigned x, unsigned y) const {
        const unsigned word = reinterpret_cast<const unsigned *>(pixels + (size_t)y * pitch)[x];
        return make_float3((word & 1023u) / 1023.f,
                           ((word >> 10) & 1023u) / 1023.f,
                           ((word >> 20) & 1023u) / 1023.f);
    }

    __device__ float3 sample(float sx, float sy, const Conversion &args) const {
        sx = fminf(fmaxf(sx - 0.5f, 0.f), args.source_width - 1);
        sy = fminf(fmaxf(sy - 0.5f, 0.f), args.source_height - 1);
        const unsigned x = (unsigned)sx, y = (unsigned)sy;
        const unsigned right = min(x + 1, args.source_width - 1);
        const unsigned bottom = min(y + 1, args.source_height - 1);
        const float3 a = read(x, y), b = read(right, y);
        const float3 c = read(x, bottom), d = read(right, bottom);
        const float wx = sx - x, wy = sy - y;
        return make_float3(
            (a.x + (b.x - a.x) * wx) * (1.f - wy) + (c.x + (d.x - c.x) * wx) * wy,
            (a.y + (b.y - a.y) * wx) * (1.f - wy) + (c.y + (d.y - c.y) * wx) * wy,
            (a.z + (b.z - a.z) * wx) * (1.f - wy) + (c.z + (d.z - c.z) * wx) * wy);
    }
};

__device__ static float linear_srgb(float value) {
    return value <= 0.04045f ? value / 12.92f : powf((value + 0.055f) / 1.055f, 2.4f);
}

__device__ static unsigned encode_neutral_pq(float value, float white_nits) {
    const float p = powf(fmaxf(value, 0.f) * white_nits / 10000.f, 2610.f / 16384.f);
    const float code = powf((3424.f / 4096.f + (2413.f / 128.f) * p) /
                            (1.f + (2392.f / 128.f) * p), 2523.f / 32.f);
    return (unsigned)floorf(fminf(code, 1.f) * 1023.f + 0.5f);
}

__device__ static void write_code(unsigned char *row, unsigned x, float code, const Conversion &args) {
    if (args.ten_bit && !args.planar) {
        // Match NVIDIA's R16/RG16 draw conversion. The framebuffer truncates
        // to 20 fractional bits, then rounds to UNORM16 with half ties down.
        const unsigned fixed = __float2uint_rz(fminf(fmaxf(code, 0.f), 1.f) * (1u << 20));
        const auto unorm16 = ((unsigned long long)fixed * 65535u + ((1u << 19) - 1u)) >> 20;
        // Only the high ten bits are data in P010.
        reinterpret_cast<unsigned short *>(row)[x] = (unsigned short)(unorm16 & 0xffc0u);
    } else if (args.ten_bit) {
        const unsigned sample = (unsigned)floorf(fminf(fmaxf(code, 0.f), 1023.f) + 0.5f);
        reinterpret_cast<unsigned short *>(row)[x] = (unsigned short)(sample << 6);
    } else {
        row[x] = (unsigned char)floorf(fminf(fmaxf(code, 0.f), 255.f) + 0.5f);
    }
}

__device__ static float dot_code(float3 rgb, const float matrix[4]) {
    return rgb.x * matrix[0] + rgb.y * matrix[1] + rgb.z * matrix[2] + matrix[3];
}

__device__ static bool inside(unsigned x, unsigned y, unsigned left, unsigned top,
                              unsigned width, unsigned height) {
    return x >= left && y >= top && x - left < width && y - top < height;
}

template <typename Source>
__device__ static float3 luma_sample(Source source, const Conversion &args,
                                    unsigned x, unsigned y) {
    const float u = (x - args.left + 0.5f) / args.fit_width;
    const float v = (y - args.top + 0.5f) / args.fit_height;
    return source.sample(u * args.source_width, v * args.source_height, args);
}

template <typename Source>
__device__ static void convert(Source source, unsigned char *output,
                               size_t pitch, const Conversion &args) {
    const unsigned column = blockIdx.x * blockDim.x + threadIdx.x;
    const unsigned row = blockIdx.y * blockDim.y + threadIdx.y;
    const unsigned x = args.planar ? column : column * 2;
    const unsigned y = args.planar ? row : row * 2;
    if (x >= args.width || y >= args.height) {
        return;
    }

    if (args.planar) {
        const bool active = inside(x, y, args.left, args.top, args.fit_width, args.fit_height);
        const float3 rgb = active ? luma_sample(source, args, x, y) : make_float3(0.f, 0.f, 0.f);
        for (unsigned plane = 0; plane < 3; ++plane) {
            const float padding = plane == 0 ? 0.f : args.matrix[plane][3];
            const float code = active ? dot_code(rgb, args.matrix[plane]) : padding;
            write_code(output + ((size_t)plane * args.height + y) * pitch, x, code, args);
        }
        return;
    }

    for (unsigned dy = 0; dy < 2; ++dy) {
        unsigned char *luma = output + (size_t)(y + dy) * pitch;
        for (unsigned dx = 0; dx < 2; ++dx) {
            const bool active = inside(x + dx, y + dy, args.left, args.top,
                                       args.fit_width, args.fit_height);
            const float code = active
                ? dot_code(luma_sample(source, args, x + dx, y + dy), args.matrix[0])
                : 0.f;
            write_code(luma, x + dx, code, args);
        }
    }

    // The donor draws the chroma framebuffer independently at half viewport.
    // Calibrate each horizontal sample before averaging, as in ConvertUV.frag.
    const unsigned left_uv = args.left / 2, top_uv = args.top / 2;
    const unsigned width_uv = args.fit_width / 2, height_uv = args.fit_height / 2;
    float cb = args.ten_bit ? 0.5f : args.matrix[1][3];
    float cr = args.ten_bit ? 0.5f : args.matrix[2][3];
    if (inside(column, row, left_uv, top_uv, width_uv, height_uv)) {
        const float right_u = (column - left_uv + 0.5f) / width_uv;
        const float left_u = right_u - 1.f / args.fit_width;
        const float v = (row - top_uv + 0.5f) / height_uv * args.source_height;
        const float3 left = source.sample(left_u * args.source_width, v, args);
        const float3 right = source.sample(right_u * args.source_width, v, args);
        const float3 mean = make_float3((left.x + right.x) * 0.5f, (left.y + right.y) * 0.5f,
                                       (left.z + right.z) * 0.5f);
        cb = dot_code(mean, args.matrix[1]);
        cr = dot_code(mean, args.matrix[2]);
    }
    unsigned char *chroma = output + ((size_t)args.height + row) * pitch;
    write_code(chroma, x, cb, args);
    write_code(chroma, x + 1, cr, args);
}

extern "C" __global__ void vibeshine_rgb_to_yuv(cudaTextureObject_t source,
    unsigned char *output, size_t pitch, Conversion args) {
    convert(TextureSource{source}, output, pitch, args);
}

extern "C" __global__ void vibeshine_calibrated_rgb_to_yuv(cudaTextureObject_t source,
    unsigned char *output, size_t pitch, Conversion args, const unsigned short *lut, unsigned count) {
    convert(CalibratedTexture{{source}, {lut, count}}, output, pitch, args);
}

extern "C" __global__ void vibeshine_sdr_to_pq(cudaTextureObject_t source,
    unsigned char *output, size_t pitch, Conversion args, const unsigned short *lut, unsigned count) {
    const unsigned x = blockIdx.x * blockDim.x + threadIdx.x;
    const unsigned y = blockIdx.y * blockDim.y + threadIdx.y;
    if (x >= args.source_width || y >= args.source_height) {
        return;
    }
    float3 rgb = TextureSource{source}.sample(x + 0.5f, y + 0.5f, args);
    if (count != 0) {
        rgb = Gamma{lut, count}.apply(rgb);
    }
    const float r = linear_srgb(rgb.x), g = linear_srgb(rgb.y), b = linear_srgb(rgb.z);
    const unsigned pq_r = encode_neutral_pq(0.627404f * r + 0.329283f * g + 0.043313f * b, args.sdr_white_nits);
    const unsigned pq_g = encode_neutral_pq(0.069097f * r + 0.919540f * g + 0.011362f * b, args.sdr_white_nits);
    const unsigned pq_b = encode_neutral_pq(0.016391f * r + 0.088013f * g + 0.895595f * b, args.sdr_white_nits);
    reinterpret_cast<unsigned *>(output + (size_t)y * pitch)[x] = pq_r | (pq_g << 10) | (pq_b << 20);
}

extern "C" __global__ void vibeshine_rgb10_pq_to_yuv(const unsigned char *source,
    size_t source_pitch, unsigned char *output, size_t pitch, Conversion args) {
    convert(PackedPqSource{source, source_pitch}, output, pitch, args);
}

extern "C" __global__ void vibeshine_transfer_p010(cudaTextureObject_t luma,
    cudaTextureObject_t chroma, unsigned char *output, size_t pitch, unsigned width, unsigned height) {
    const unsigned column = blockIdx.x * blockDim.x + threadIdx.x;
    const unsigned row = blockIdx.y * blockDim.y + threadIdx.y;
    const unsigned x = column * 2;
    const unsigned y = row * 2;
    if (x >= width || y >= height) {
        return;
    }

    // Copy the framebuffer's high ten bits and zero only the P010 padding.
    constexpr unsigned mask = 0xffc0u;
    for (unsigned dy = 0; dy < 2; ++dy) {
        auto *dst = reinterpret_cast<unsigned short *>(output + (size_t)(y + dy) * pitch);
        dst[x] = tex2D<unsigned short>(luma, x + 0.5f, y + dy + 0.5f) & mask;
        dst[x + 1] = tex2D<unsigned short>(luma, x + 1.5f, y + dy + 0.5f) & mask;
    }
    const ushort2 uv = tex2D<ushort2>(chroma, column + 0.5f, row + 0.5f);
    auto *dst = reinterpret_cast<unsigned short *>(output + ((size_t)height + row) * pitch);
    dst[x] = uv.x & mask;
    dst[x + 1] = uv.y & mask;
}
