// SPDX-License-Identifier: GPL-3.0-or-later
// Vibeshine Canary b8e976613424391de207a79cc8dc6685f312682f.
// See generate-windows-shader.py for the upstream path and reproduction.

// RGB -> Y'CbCr planes for the PyroWave encoder (src/platform/windows/pyrowave_d3d11_core.cpp).
//
// Ported from dimizago's Vibepollo PyroWave converter (itself built on andygrundman's
// Windows PyroWave host); display rotation and the SDR-to-PQ variant were added here.
//
// Writes three single-channel UNORM planes (R8 for 8-bit, R16 for 10-bit streams)
// that the Vulkan PyroWave encoder imports directly. Same colour math as the
// pixel-shader converters of the other encoders: CONVERT_FUNCTION comes from the
// transfer-function include selected by the defines below, and the colour matrix
// cbuffer is video::color_vectors_from_colorspace(colorspace, true), so plane values
// are normalized code values code / (2^N - 1).
//
//   PQ          FP16 scRGB capture, HDR stream: Rec. 2100 PQ
//   LINEAR      FP16 scRGB capture, SDR stream: sRGB curve
//   SDR_TO_PQ   UNORM (sRGB) capture, HDR stream: SDR white placed at sdr_white_nits
//   (none)      UNORM capture, SDR stream: values are already display encoded
//
// SUBSAMPLE_420: one thread per 2x2 luma quad, whose chroma sample is the average of
// the quad (centre sited). Otherwise one thread per pixel with full-resolution chroma.
//
// The picture is letterboxed into the output: pixels outside it, and every pixel of a
// blank frame, are black.

#if defined(TRUEHDR_PEAK)
// This is a fast sRGB approximation from Microsoft's ColorSpaceUtility.hlsli
float3 ApplySRGBCurve(float3 x)
{
    return x < 0.0031308 ? 12.92 * x : 1.13005 * sqrt(x - 0.00228) - 0.13448 * x + 0.005719;
}

float3 NitsToPQ(float3 L)
{
    // Constants from SMPTE 2084 PQ
    static const float m1 = 2610.0 / 4096.0 / 4;
    static const float m2 = 2523.0 / 4096.0 * 128;
    static const float c1 = 3424.0 / 4096.0;
    static const float c2 = 2413.0 / 4096.0 * 32;
    static const float c3 = 2392.0 / 4096.0 * 32;

    float3 Lp = pow(saturate(L / 10000.0), m1);
    return pow((c1 + c2 * Lp) / (1 + c3 * Lp), m2);
}

float3 Rec709toRec2020(float3 rec709)
{
    static const float3x3 ConvMat =
    {
        0.627402, 0.329292, 0.043306,
        0.069095, 0.919544, 0.011360,
        0.016394, 0.088028, 0.895578
    };
    return mul(ConvMat, rec709);
}

float3 scRGBTo2100PQ(float3 rgb)
{
    // Convert from Rec 709 primaries (used by scRGB) to Rec 2020 primaries (used by Rec 2100)
    rgb = Rec709toRec2020(rgb);

    // 1.0f is defined as 80 nits in the scRGB colorspace
    rgb *= 80;

    // Apply the PQ transfer function on the raw color values in nits
    return NitsToPQ(rgb);
}

cbuffer truehdr_peak_params_cbuffer : register(b1) {
    float truehdr_luminance_scale;
    float3 truehdr_peak_params_padding;
};

float3 trueHDRScRGBTo2100PQ(float3 rgb)
{
    // NVIDIA's public TrueHDR runtime clips its FP16 scRGB output near 1000 nits.
    // The caller compensates the NGX tone curve and supplies the remaining linear
    // luminance expansion here before scRGB is converted to Rec. 2100 PQ.
    return scRGBTo2100PQ(rgb * truehdr_luminance_scale);
}

#define CONVERT_FUNCTION trueHDRScRGBTo2100PQ
#elif defined(PQ)
// This is a fast sRGB approximation from Microsoft's ColorSpaceUtility.hlsli
float3 ApplySRGBCurve(float3 x)
{
    return x < 0.0031308 ? 12.92 * x : 1.13005 * sqrt(x - 0.00228) - 0.13448 * x + 0.005719;
}

float3 NitsToPQ(float3 L)
{
    // Constants from SMPTE 2084 PQ
    static const float m1 = 2610.0 / 4096.0 / 4;
    static const float m2 = 2523.0 / 4096.0 * 128;
    static const float c1 = 3424.0 / 4096.0;
    static const float c2 = 2413.0 / 4096.0 * 32;
    static const float c3 = 2392.0 / 4096.0 * 32;

    float3 Lp = pow(saturate(L / 10000.0), m1);
    return pow((c1 + c2 * Lp) / (1 + c3 * Lp), m2);
}

float3 Rec709toRec2020(float3 rec709)
{
    static const float3x3 ConvMat =
    {
        0.627402, 0.329292, 0.043306,
        0.069095, 0.919544, 0.011360,
        0.016394, 0.088028, 0.895578
    };
    return mul(ConvMat, rec709);
}

float3 scRGBTo2100PQ(float3 rgb)
{
    // Convert from Rec 709 primaries (used by scRGB) to Rec 2020 primaries (used by Rec 2100)
    rgb = Rec709toRec2020(rgb);

    // 1.0f is defined as 80 nits in the scRGB colorspace
    rgb *= 80;

    // Apply the PQ transfer function on the raw color values in nits
    return NitsToPQ(rgb);
}

#define CONVERT_FUNCTION scRGBTo2100PQ
#elif defined(LINEAR)
// This is a fast sRGB approximation from Microsoft's ColorSpaceUtility.hlsli
float3 ApplySRGBCurve(float3 x)
{
    return x < 0.0031308 ? 12.92 * x : 1.13005 * sqrt(x - 0.00228) - 0.13448 * x + 0.005719;
}

float3 NitsToPQ(float3 L)
{
    // Constants from SMPTE 2084 PQ
    static const float m1 = 2610.0 / 4096.0 / 4;
    static const float m2 = 2523.0 / 4096.0 * 128;
    static const float c1 = 3424.0 / 4096.0;
    static const float c2 = 2413.0 / 4096.0 * 32;
    static const float c3 = 2392.0 / 4096.0 * 32;

    float3 Lp = pow(saturate(L / 10000.0), m1);
    return pow((c1 + c2 * Lp) / (1 + c3 * Lp), m2);
}

float3 Rec709toRec2020(float3 rec709)
{
    static const float3x3 ConvMat =
    {
        0.627402, 0.329292, 0.043306,
        0.069095, 0.919544, 0.011360,
        0.016394, 0.088028, 0.895578
    };
    return mul(ConvMat, rec709);
}

float3 scRGBTo2100PQ(float3 rgb)
{
    // Convert from Rec 709 primaries (used by scRGB) to Rec 2020 primaries (used by Rec 2100)
    rgb = Rec709toRec2020(rgb);

    // 1.0f is defined as 80 nits in the scRGB colorspace
    rgb *= 80;

    // Apply the PQ transfer function on the raw color values in nits
    return NitsToPQ(rgb);
}

float3 CONVERT_FUNCTION(float3 input)
{
    return ApplySRGBCurve(saturate(input));
}
#elif defined(SDR_TO_PQ)
// This is a fast sRGB approximation from Microsoft's ColorSpaceUtility.hlsli
float3 ApplySRGBCurve(float3 x)
{
    return x < 0.0031308 ? 12.92 * x : 1.13005 * sqrt(x - 0.00228) - 0.13448 * x + 0.005719;
}

float3 NitsToPQ(float3 L)
{
    // Constants from SMPTE 2084 PQ
    static const float m1 = 2610.0 / 4096.0 / 4;
    static const float m2 = 2523.0 / 4096.0 * 128;
    static const float c1 = 3424.0 / 4096.0;
    static const float c2 = 2413.0 / 4096.0 * 32;
    static const float c3 = 2392.0 / 4096.0 * 32;

    float3 Lp = pow(saturate(L / 10000.0), m1);
    return pow((c1 + c2 * Lp) / (1 + c3 * Lp), m2);
}

float3 Rec709toRec2020(float3 rec709)
{
    static const float3x3 ConvMat =
    {
        0.627402, 0.329292, 0.043306,
        0.069095, 0.919544, 0.011360,
        0.016394, 0.088028, 0.895578
    };
    return mul(ConvMat, rec709);
}

float3 scRGBTo2100PQ(float3 rgb)
{
    // Convert from Rec 709 primaries (used by scRGB) to Rec 2020 primaries (used by Rec 2100)
    rgb = Rec709toRec2020(rgb);

    // 1.0f is defined as 80 nits in the scRGB colorspace
    rgb *= 80;

    // Apply the PQ transfer function on the raw color values in nits
    return NitsToPQ(rgb);
}

cbuffer sdr_to_pq_params_cbuffer : register(b1) {
    float sdr_white_nits;
    float3 sdr_to_pq_params_padding;
};

float3 RemoveSRGBCurve(float3 x)
{
    return x <= 0.04045 ? x / 12.92 : pow((x + 0.055) / 1.055, 2.4);
}

float3 CONVERT_FUNCTION(float3 input)
{
    float3 rgb = RemoveSRGBCurve(saturate(input));
    rgb = Rec709toRec2020(rgb);
    rgb *= sdr_white_nits;
    return NitsToPQ(rgb);
}
#else
#define CONVERT_FUNCTION saturate
#endif

Texture2D image : register(t0);
SamplerState def_sampler : register(s0);

RWTexture2D<unorm float> out_y : register(u0);
RWTexture2D<unorm float> out_u : register(u1);
RWTexture2D<unorm float> out_v : register(u2);

cbuffer color_matrix_cbuffer : register(b0) {
    float4 color_vec_y;
    float4 color_vec_u;
    float4 color_vec_v;
    float2 range_y;
    float2 range_uv;
};

cbuffer params_cbuffer : register(b2) {
    uint2 luma_size;        // output luma extent in pixels
    float2 content_offset;  // top-left of the picture in output pixels
    float2 content_scale;   // 1 / picture size in output pixels
    uint blank;             // nonzero: write black everywhere
    int rotate_texture_steps;  // quarter turns, as in base_vs.hlsl
};

// Rotate a texture coordinate about the centre, like generate_fullscreen_triangle_vertex().
float2 rotate_uv(float2 uv)
{
    switch (((rotate_texture_steps % 4) + 4) % 4) {
        case 1:
            return float2(1.0 - uv.y, uv.x);
        case 2:
            return float2(1.0 - uv.x, 1.0 - uv.y);
        case 3:
            return float2(uv.y, 1.0 - uv.x);
        default:
            return uv;
    }
}

// Unconverted source colour at an output pixel centre; black outside the picture.
float3 fetch(float2 out_pos)
{
    float2 uv = (out_pos - content_offset) * content_scale;
    if (blank != 0 || any(uv < 0.0) || any(uv > 1.0)) {
        return 0.0;
    }
    return image.SampleLevel(def_sampler, rotate_uv(uv), 0).rgb;
}

float to_y(float3 rgb)
{
    return (dot(color_vec_y.xyz, rgb) + color_vec_y.w) * range_y.x + range_y.y;
}

float2 to_uv(float3 rgb)
{
    float u = dot(color_vec_u.xyz, rgb) + color_vec_u.w;
    float v = dot(color_vec_v.xyz, rgb) + color_vec_v.w;
    return float2(u, v) * range_uv.x + range_uv.y;
}

[numthreads(8, 8, 1)]
void main_cs(uint2 id : SV_DispatchThreadID)
{
#ifdef SUBSAMPLE_420
    uint2 base = id * 2;
    if (any(base >= luma_size)) {
        return;
    }

    float3 sum = 0.0;
    [unroll] for (uint dy = 0; dy < 2; dy++) {
        [unroll] for (uint dx = 0; dx < 2; dx++) {
            uint2 pos = base + uint2(dx, dy);
            float3 raw = fetch(float2(pos) + 0.5);
            sum += raw;
            if (all(pos < luma_size)) {
                out_y[pos] = to_y(CONVERT_FUNCTION(raw));
            }
        }
    }

    // Like the pixel-shader converters, average the source samples, then convert.
    float2 uv = to_uv(CONVERT_FUNCTION(sum * 0.25));
    out_u[id] = uv.x;
    out_v[id] = uv.y;
#else
    if (any(id >= luma_size)) {
        return;
    }

    float3 rgb = CONVERT_FUNCTION(fetch(float2(id) + 0.5));
    out_y[id] = to_y(rgb);
    float2 uv = to_uv(rgb);
    out_u[id] = uv.x;
    out_v[id] = uv.y;
#endif
}
