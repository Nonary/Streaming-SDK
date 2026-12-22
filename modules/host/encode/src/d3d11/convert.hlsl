// RGB to GPU-resident NV12, P010, or AYUV.
// The scRGB reference white and BT.709-to-BT.2020 matrix follow Vibeshine
// Canary b8e976613424, src_assets/windows/assets/shaders/directx/include/common.hlsl.
Texture2D<float4> source_texture : register(t0);
SamplerState linear_clamp : register(s0);

cbuffer conversion : register(b0) {
    float4 image_rect;
    float4 luma_coefficients;
    float4 code_range;
    float4 output_info; // reciprocal width, height, storage multiplier, max code
    float4 transfer; // transform, SDR diffuse white, scRGB luminance multiplier, padding
};

struct Vertex {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
};

Vertex fullscreen(uint id : SV_VertexID) {
    Vertex result;
    result.uv = float2((id << 1) & 2, id & 2);
    result.position = float4(result.uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return result;
}

float3 sample_source(float2 uv) {
    float2 image_uv = (uv - image_rect.xy) / image_rect.zw;
    if (any(image_uv < 0.0) || any(image_uv > 1.0)) {
        return 0.0;
    }
    return source_texture.SampleLevel(linear_clamp, image_uv, 0).rgb;
}

float srgb_encode(float value) {
    value = saturate(value);
    return value <= 0.0031308 ? 12.92 * value : 1.055 * pow(value, 1.0 / 2.4) - 0.055;
}

float srgb_decode(float value) {
    value = saturate(value);
    return value <= 0.04045 ? value / 12.92 : pow((value + 0.055) / 1.055, 2.4);
}

float bt709_encode(float value) {
    value = saturate(value);
    return value < 0.018 ? 4.5 * value : 1.099 * pow(value, 0.45) - 0.099;
}

float bt709_decode(float value) {
    value = saturate(value);
    return value < 0.081 ? value / 4.5 : pow((value + 0.099) / 1.099, 1.0 / 0.45);
}

float3 to_pq(float3 linear709, float white_nits) {
    const float3x3 to_bt2020 = float3x3(
        0.627402, 0.329292, 0.043306,
        0.069095, 0.919544, 0.011360,
        0.016394, 0.088028, 0.895578);
    const float m1 = 2610.0 / 16384.0;
    const float m2 = 2523.0 / 32.0;
    const float c1 = 3424.0 / 4096.0;
    const float c2 = 2413.0 / 128.0;
    const float c3 = 2392.0 / 128.0;
    float3 luminance = mul(to_bt2020, linear709) * (white_nits / 10000.0);
    float3 powered = pow(saturate(luminance), m1);
    return pow((c1 + c2 * powered) / (1.0 + c3 * powered), m2);
}

float3 transfer_color(float3 rgb) {
    if (transfer.x == 1.0) {
        return float3(srgb_encode(rgb.r), srgb_encode(rgb.g), srgb_encode(rgb.b));
    }
    if (transfer.x == 2.0) {
        return to_pq(rgb, 80.0 * transfer.z);
    }
    if (transfer.x == 3.0) {
        return to_pq(float3(srgb_decode(rgb.r), srgb_decode(rgb.g), srgb_decode(rgb.b)), transfer.y);
    }
    if (transfer.x == 4.0) {
        return float3(bt709_encode(srgb_decode(rgb.r)), bt709_encode(srgb_decode(rgb.g)),
                      bt709_encode(srgb_decode(rgb.b)));
    }
    if (transfer.x == 5.0) {
        return float3(srgb_encode(bt709_decode(rgb.r)), srgb_encode(bt709_decode(rgb.g)),
                      srgb_encode(bt709_decode(rgb.b)));
    }
    if (transfer.x == 6.0) {
        return float3(bt709_encode(rgb.r), bt709_encode(rgb.g), bt709_encode(rgb.b));
    }
    if (transfer.x == 7.0) {
        return to_pq(float3(bt709_decode(rgb.r), bt709_decode(rgb.g), bt709_decode(rgb.b)), transfer.y);
    }
    return saturate(rgb);
}

float3 quantize(float3 rgb) {
    float y = dot(luma_coefficients.xyz, rgb);
    float u = (rgb.b - y) / (2.0 * (1.0 - luma_coefficients.z));
    float v = (rgb.r - y) / (2.0 * (1.0 - luma_coefficients.x));
    return clamp(round(float3(y * code_range.x + code_range.y,
        u * code_range.z + code_range.w, v * code_range.z + code_range.w)), 0, output_info.w);
}

float luma(Vertex input) : SV_Target {
    return quantize(transfer_color(sample_source(input.uv))).x * output_info.z;
}

float2 chroma(Vertex input) : SV_Target {
    float2 delta = output_info.xy * 0.5;
    float3 rgb = sample_source(input.uv + float2(-delta.x, -delta.y))
        + sample_source(input.uv + float2(delta.x, -delta.y))
        + sample_source(input.uv + float2(-delta.x, delta.y))
        + sample_source(input.uv + delta);
    return quantize(transfer_color(rgb * 0.25)).yz * output_info.z;
}

uint4 ayuv(Vertex input) : SV_Target {
    return uint4((uint3)quantize(transfer_color(sample_source(input.uv))).zyx, 0);
}

uint4 y410(Vertex input) : SV_Target {
    // DXGI Y410 stores U, Y and V from the least to most significant ten
    // bits. A compatible R10G10B10A2_UINT view writes them in that order.
    uint3 codes = (uint3)quantize(transfer_color(sample_source(input.uv)));
    return uint4(codes.y, codes.x, codes.z, 0);
}

// The CUDA-backed NVENC route reads one R16_UINT texture with Y, U and V
// stored as three stacked planes. NVENC consumes their high ten bits.
uint planar10(Vertex input) : SV_Target {
    float row = input.uv.y * 3.0;
    uint plane = min((uint)row, 2);
    float2 uv = float2(input.uv.x, row - plane);
    uint3 codes = (uint3)quantize(transfer_color(sample_source(uv)));
    return codes[plane] << 6;
}
