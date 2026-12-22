#pragma once
// Optional helper for D3D11 draw plugins: draw part of an image on part of the
// target. Not part of the ABI. Replace it with your own shaders at any time.
#define COBJMACROS
#include <d3d11.h>
#include <d3dcompiler.h>
#include <stdio.h>
#include <stdlib.h>
#include "draw_provider.h"

typedef struct {
  ID3D11VertexShader *vertex;
  ID3D11PixelShader *pixel;
  ID3D11SamplerState *sampler;
  ID3D11BlendState *blend;
  ID3D11Buffer *place;
} Quad;

static inline void quad_close(Quad *q) {
  if (q->place) ID3D11Buffer_Release(q->place);
  if (q->blend) ID3D11BlendState_Release(q->blend);
  if (q->sampler) ID3D11SamplerState_Release(q->sampler);
  if (q->pixel) ID3D11PixelShader_Release(q->pixel);
  if (q->vertex) ID3D11VertexShader_Release(q->vertex);
  *q = (Quad){0};
}

// colour is HLSL that may change c, the sampled pixel, before it is drawn. It
// can use at, the position from 0 to 1 within the part being drawn.
static inline int quad_open(Quad *q, ID3D11Device *dev, const char *colour) {
  char code[2048];
  static const char head[] =
    "cbuffer Place : register(b0) { float4 source, destination; };"
    "Texture2D image : register(t0); SamplerState linearClamp : register(s0);"
    "struct V { float4 pos : SV_Position; float2 uv : TEXCOORD0; float2 at : TEXCOORD1; };"
    "V vertex(uint id : SV_VertexID) { float2 corner = float2(id & 1, id >> 1); V v; v.at = corner;"
    "  v.uv = source.xy + corner * source.zw; float2 at = destination.xy + corner * destination.zw;"
    "  v.pos = float4(at * float2(2, -2) + float2(-1, 1), 0, 1); return v; }"
    "float4 pixel(V v) : SV_Target { float2 at = v.at; float4 c = image.Sample(linearClamp, v.uv);";
  const int length = snprintf(code, sizeof(code), "%s %s return c; }", head, colour ? colour : "");
  if (length < 0 || length >= (int)sizeof(code)) return 0;
  ID3DBlob *vs = NULL, *ps = NULL;
  int ok = SUCCEEDED(D3DCompile(code, length, "quad", NULL, NULL, "vertex", "vs_4_0", 0, 0, &vs, NULL)) &&
    SUCCEEDED(D3DCompile(code, length, "quad", NULL, NULL, "pixel", "ps_4_0", 0, 0, &ps, NULL)) &&
    SUCCEEDED(ID3D11Device_CreateVertexShader(dev, ID3D10Blob_GetBufferPointer(vs), ID3D10Blob_GetBufferSize(vs), NULL, &q->vertex)) &&
    SUCCEEDED(ID3D11Device_CreatePixelShader(dev, ID3D10Blob_GetBufferPointer(ps), ID3D10Blob_GetBufferSize(ps), NULL, &q->pixel));
  if (vs) ID3D10Blob_Release(vs);
  if (ps) ID3D10Blob_Release(ps);
  D3D11_SAMPLER_DESC sampler = {.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR, .AddressU = D3D11_TEXTURE_ADDRESS_CLAMP,
    .AddressV = D3D11_TEXTURE_ADDRESS_CLAMP, .AddressW = D3D11_TEXTURE_ADDRESS_CLAMP,
    .MaxAnisotropy = 1, .ComparisonFunc = D3D11_COMPARISON_NEVER};
  D3D11_BLEND_DESC blend = {.RenderTarget[0] = {TRUE, D3D11_BLEND_ONE, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_OP_ADD,
    D3D11_BLEND_ONE, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_OP_ADD, D3D11_COLOR_WRITE_ENABLE_ALL}};
  D3D11_BUFFER_DESC place = {.ByteWidth = 8 * sizeof(float), .BindFlags = D3D11_BIND_CONSTANT_BUFFER};
  ok = ok && SUCCEEDED(ID3D11Device_CreateSamplerState(dev, &sampler, &q->sampler)) &&
    SUCCEEDED(ID3D11Device_CreateBlendState(dev, &blend, &q->blend)) &&
    SUCCEEDED(ID3D11Device_CreateBuffer(dev, &place, NULL, &q->place));
  if (!ok) quad_close(q);
  return ok;
}

// Both rectangles are normalized x, y, width, height. Blending expects
// premultiplied alpha. The host already bound the target and viewport.
static inline void quad_draw(const Quad *q, ID3D11DeviceContext *ctx, void *view,
                      const float source[4], const float destination[4], int blend) {
  float place[8];
  memcpy(place, source, 4 * sizeof(float));
  memcpy(place + 4, destination, 4 * sizeof(float));
  ID3D11DeviceContext_UpdateSubresource(ctx, (ID3D11Resource *)q->place, 0, NULL, place, 0, 0);
  ID3D11ShaderResourceView *image = (ID3D11ShaderResourceView *)view;
  ID3D11DeviceContext_IASetPrimitiveTopology(ctx, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
  ID3D11DeviceContext_VSSetShader(ctx, q->vertex, NULL, 0);
  ID3D11DeviceContext_VSSetConstantBuffers(ctx, 0, 1, &q->place);
  ID3D11DeviceContext_PSSetShader(ctx, q->pixel, NULL, 0);
  ID3D11DeviceContext_PSSetSamplers(ctx, 0, 1, &q->sampler);
  ID3D11DeviceContext_PSSetShaderResources(ctx, 0, 1, &image);
  ID3D11DeviceContext_OMSetBlendState(ctx, blend ? q->blend : NULL, NULL, 0xffffffff);
  ID3D11DeviceContext_Draw(ctx, 4, 0);
}

static inline ID3D11Device *lent_device(const M7OpenV1 *info) {
  const M7DrawOpenV1 *open = (const M7DrawOpenV1 *)info;
  return info && info->size >= sizeof(*open) && open->backend == M7_DRAW_D3D11 ? (ID3D11Device *)open->device : NULL;
}
static inline int setting(const M7OpenV1 *info, const char *key, int fallback) {
  const char *value = m7_setting(info->settings, key);
  return value ? atoi(value) : fallback;
}
