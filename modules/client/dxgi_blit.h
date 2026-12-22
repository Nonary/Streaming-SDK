// D3D11 final pass. The CPU writes only a discardable input texture, never a
// flip-chain surface. Present owns the timing; this code owns no window or clock.
#include <d3dcompiler.h>
#include <string.h>
#include "colour.h"

typedef struct {
  ID3D11Texture2D *input;
  ID3D11ShaderResourceView *srv;
  ID3D11VertexShader *vs;
  ID3D11PixelShader *ps;
  ID3D11SamplerState *sampler;
  ID3D11PixelShader *tone_ps, *yuv_sdr_ps, *yuv_pq_ps, *yuv_tone_ps;
  ID3D11Texture2D *planes[3];
  ID3D11ShaderResourceView *plane_views[3];
  ID3D11RenderTargetView *tone_target;
  ID3D11ShaderResourceView *tone_srv, *tone_lut;
} VideoBlit;

typedef enum { BLIT_BT709, BLIT_BT2020_PQ, BLIT_BT2020_TO_SDR } BlitColor;

static HRESULT blit_shader(const char *entry, const char *profile, ID3DBlob **code) {
  // Full-screen triangle; no vertex buffers or seams between two triangles.
  static const char source[] =
    "Texture2D image : register(t0); SamplerState linearClamp : register(s0);"
    "struct V { float4 pos:SV_Position; float2 uv:TEXCOORD0; };"
    "V vertex(uint id:SV_VertexID) { V v; v.uv=float2((id<<1)&2,id&2);"
    "v.pos=float4(v.uv*float2(2,-2)+float2(-1,1),0,1); return v; }"
    "float4 pixel(V v):SV_Target { return image.Sample(linearClamp,v.uv); }"
    "Texture2D<float> yPlane : register(t2);"
    "Texture2D<float> uPlane : register(t3);"
    "Texture2D<float> vPlane : register(t4);"
    "float3 yuv10(float2 uv) {"
    "  return (float3(yPlane.Sample(linearClamp,uv),uPlane.Sample(linearClamp,uv),"
    "    vPlane.Sample(linearClamp,uv))*65535.0-float3(64,512,512))/float3(876,896,896); }"
    "float4 sdr10(V v):SV_Target {"
    "  float3 c=yuv10(v.uv);"
    "  return float4(saturate(c.x+float3(1.5748*c.z,-0.187324*c.y-0.468124*c.z,1.8556*c.y)),1); }"
    "float3 pq10(float2 uv) {"
    "  float3 c=yuv10(uv);"
    "  return saturate(c.x+float3(1.4746*c.z,-0.164553*c.y-0.571353*c.z,1.8814*c.y)); }"
    "float4 hdr10(V v):SV_Target { return float4(pq10(v.uv),1); }"
    "Texture1D<float> curve : register(t1);"
    "float lut(int i) { return curve.Load(int2(i,0)); }"
    "float gamma(float v) { return lut(1024+clamp((int)(v*4095.0+0.5),0,4095)); }"
    "float4 mapPq(float3 pq) {"
    "  int3 code=(int3)round(pq*1023.0);"
    "  float3 rgb=float3(lut(code.r),lut(code.g),lut(code.b));"
    "  float k=1.0/(1.0+dot(float3(0.2627,0.678,0.0593),rgb));"
    "  return float4(gamma(k*dot(float3(1.6605,-0.5876,-0.0729),rgb)),"
    "    gamma(k*dot(float3(-0.1246,1.1329,-0.0083),rgb)),"
    "    gamma(k*dot(float3(-0.0182,-0.1006,1.1188),rgb)),1); }"
    "float4 tone(V v):SV_Target { return mapPq(image.Load(int3((int2)v.pos.xy,0)).rgb); }"
    "float4 tone10(V v):SV_Target { return mapPq(pq10(v.uv)); }";
  ID3DBlob *errors = NULL;
  HRESULT hr = D3DCompile(source, sizeof(source)-1, "video-blit", NULL, NULL,
                          entry, profile, D3DCOMPILE_ENABLE_STRICTNESS, 0, code, &errors);
  if (errors) {
    if (FAILED(hr)) fprintf(stderr, "[dxgi] shader: %.*s\n", (int)ID3D10Blob_GetBufferSize(errors),
                            (const char *)ID3D10Blob_GetBufferPointer(errors));
    ID3D10Blob_Release(errors);
  }
  return hr;
}

static HRESULT blit_pixel_shader(ID3D11Device *dev, const char *entry, ID3D11PixelShader **ps) {
  ID3DBlob *code = NULL;
  HRESULT hr = blit_shader(entry, "ps_4_0", &code);
  if (FAILED(hr)) return hr;
  hr = ID3D11Device_CreatePixelShader(dev, ID3D10Blob_GetBufferPointer(code), ID3D10Blob_GetBufferSize(code), NULL, ps);
  ID3D10Blob_Release(code);
  return hr;
}

static HRESULT blit_open(VideoBlit *b, ID3D11Device *dev, UINT w, UINT h, DXGI_FORMAT format) {
  D3D11_TEXTURE2D_DESC td = {0};
  td.Width = w; td.Height = h; td.MipLevels = td.ArraySize = td.SampleDesc.Count = 1;
  td.Format = format; td.Usage = D3D11_USAGE_DYNAMIC;
  td.BindFlags = D3D11_BIND_SHADER_RESOURCE; td.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
  HRESULT hr = ID3D11Device_CreateTexture2D(dev, &td, NULL, &b->input);
  if (FAILED(hr)) return hr;
  hr = ID3D11Device_CreateShaderResourceView(dev, (ID3D11Resource *)b->input, NULL, &b->srv);
  if (FAILED(hr)) return hr;
  ID3DBlob *code;
  hr = blit_shader("vertex", "vs_4_0", &code);
  if (FAILED(hr)) return hr;
  hr = ID3D11Device_CreateVertexShader(dev, ID3D10Blob_GetBufferPointer(code), ID3D10Blob_GetBufferSize(code), NULL, &b->vs);
  ID3D10Blob_Release(code);
  if (FAILED(hr)) return hr;
  hr = blit_pixel_shader(dev, "pixel", &b->ps);
  if (FAILED(hr)) return hr;
  D3D11_SAMPLER_DESC sd = {0};
  sd.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR;
  sd.AddressU = sd.AddressV = sd.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
  sd.ComparisonFunc = D3D11_COMPARISON_NEVER; sd.MaxAnisotropy = 1;
  return ID3D11Device_CreateSamplerState(dev, &sd, &b->sampler);
}

// The packed fallback tone-maps at stream resolution before scaling.
// The planar path combines sampling, conversion and tone mapping in one pass;
// neither path applies its color conversion to the later HUD draw.
static HRESULT blit_open_tone(VideoBlit *b, ID3D11Device *dev, const ToneMap *tone) {
  HRESULT hr = blit_pixel_shader(dev, "tone", &b->tone_ps);
  if (FAILED(hr)) return hr;

  D3D11_TEXTURE2D_DESC td;
  ID3D11Texture2D_GetDesc(b->input, &td);
  td.Usage = D3D11_USAGE_DEFAULT;
  td.CPUAccessFlags = 0;
  td.BindFlags |= D3D11_BIND_RENDER_TARGET;
  ID3D11Texture2D *image = NULL;
  hr = ID3D11Device_CreateTexture2D(dev, &td, NULL, &image);
  if (FAILED(hr)) return hr;
  hr = ID3D11Device_CreateRenderTargetView(dev, (ID3D11Resource *)image, NULL, &b->tone_target);
  if (SUCCEEDED(hr)) hr = ID3D11Device_CreateShaderResourceView(dev, (ID3D11Resource *)image, NULL, &b->tone_srv);
  ID3D11Texture2D_Release(image);
  if (FAILED(hr)) return hr;

  float levels[1024 + 4096];
  memcpy(levels, tone->pq, sizeof(tone->pq));
  for (unsigned i=0; i<4096; ++i) levels[1024+i] = tone->gamma[i] / 1023.f;
  D3D11_TEXTURE1D_DESC ld = {1024+4096,1,1,DXGI_FORMAT_R32_FLOAT,D3D11_USAGE_IMMUTABLE,D3D11_BIND_SHADER_RESOURCE,0,0};
  D3D11_SUBRESOURCE_DATA data = {levels,0,0};
  ID3D11Texture1D *lut = NULL;
  hr = ID3D11Device_CreateTexture1D(dev, &ld, &data, &lut);
  if (FAILED(hr)) return hr;
  hr = ID3D11Device_CreateShaderResourceView(dev, (ID3D11Resource *)lut, NULL, &b->tone_lut);
  ID3D11Texture1D_Release(lut);
  return hr;
}

static HRESULT blit_open_planar10(VideoBlit *b, ID3D11Device *dev, UINT w, UINT h, int full) {
  HRESULT hr = blit_pixel_shader(dev, "sdr10", &b->yuv_sdr_ps);
  if (FAILED(hr)) return hr;
  D3D11_TEXTURE2D_DESC d = {0};
  d.MipLevels = d.ArraySize = d.SampleDesc.Count = 1;
  d.Format = DXGI_FORMAT_R16_UNORM;
  d.Usage = D3D11_USAGE_DYNAMIC;
  d.BindFlags = D3D11_BIND_SHADER_RESOURCE;
  d.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
  for (unsigned i=0; i<3; ++i) {
    d.Width = i && !full ? (w+1)/2 : w;
    d.Height = i && !full ? (h+1)/2 : h;
    hr = ID3D11Device_CreateTexture2D(dev, &d, NULL, &b->planes[i]);
    if (FAILED(hr)) return hr;
    hr = ID3D11Device_CreateShaderResourceView(dev, (ID3D11Resource *)b->planes[i], NULL, &b->plane_views[i]);
    if (FAILED(hr)) return hr;
  }
  return S_OK;
}

static HRESULT blit_open_hdr10(VideoBlit *b, ID3D11Device *dev, int tone) {
  if (tone) return blit_pixel_shader(dev, "tone10", &b->yuv_tone_ps);
  return blit_pixel_shader(dev, "hdr10", &b->yuv_pq_ps);
}

static ID3D11PixelShader *blit_planar_shader(VideoBlit *b, BlitColor color) {
  return color == BLIT_BT2020_TO_SDR ? b->yuv_tone_ps :
         color == BLIT_BT2020_PQ ? b->yuv_pq_ps : b->yuv_sdr_ps;
}

static HRESULT blit_upload(ID3D11DeviceContext *ctx, ID3D11Texture2D *texture,
                            const uint8_t *bytes, size_t pitch, UINT h) {
  D3D11_MAPPED_SUBRESOURCE m;
  HRESULT hr = ID3D11DeviceContext_Map(ctx, (ID3D11Resource *)texture, 0, D3D11_MAP_WRITE_DISCARD, 0, &m);
  if (FAILED(hr)) return hr;
  if (m.RowPitch >= pitch) {
    if (m.RowPitch == pitch) memcpy(m.pData, bytes, pitch * h);
    else for (UINT row = 0; row < h; row++)
      memcpy((uint8_t *)m.pData + (size_t)row * m.RowPitch, bytes + row * pitch, pitch);
  }
  ID3D11DeviceContext_Unmap(ctx, (ID3D11Resource *)texture, 0);
  return m.RowPitch < pitch ? E_FAIL : S_OK;
}

// Fit the stream inside the real client rect, leaving black outside it.
static D3D11_VIEWPORT blit_fit(UINT w, UINT h, UINT out_w, UINT out_h) {
  UINT vw = out_w, vh = out_h;
  if ((uint64_t)out_w * h > (uint64_t)out_h * w) vw = (UINT)((uint64_t)out_h * w / h);
  else vh = (UINT)((uint64_t)out_w * h / w);
  if (!vw) vw = 1;
  if (!vh) vh = 1;
  return (D3D11_VIEWPORT){(FLOAT)((out_w-vw)/2), (FLOAT)((out_h-vh)/2), (FLOAT)vw, (FLOAT)vh, 0.f, 1.f};
}

// The HUD draws with the bindings blit_render leaves behind. Put them back
// after a plugin had the context.
static void blit_bind(VideoBlit *b, ID3D11DeviceContext *ctx, ID3D11RenderTargetView *rt) {
  ID3D11DeviceContext_IASetPrimitiveTopology(ctx, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
  ID3D11DeviceContext_VSSetShader(ctx, b->vs, NULL, 0);
  ID3D11DeviceContext_PSSetShader(ctx, b->ps, NULL, 0);
  ID3D11DeviceContext_PSSetSamplers(ctx, 0, 1, &b->sampler);
  ID3D11DeviceContext_OMSetRenderTargets(ctx, 1, &rt, NULL);
}

static void blit_render(VideoBlit *b, ID3D11DeviceContext *ctx, ID3D11RenderTargetView *rt,
                        UINT w, UINT h, UINT out_w, UINT out_h, int tone_map,
                        ID3D11PixelShader *planar, int planar_tone) {
  ID3D11DeviceContext_IASetPrimitiveTopology(ctx, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
  ID3D11DeviceContext_VSSetShader(ctx, b->vs, NULL, 0);
  ID3D11ShaderResourceView *image = b->srv;
  if (tone_map) {
    D3D11_VIEWPORT vp = {0, 0, (FLOAT)w, (FLOAT)h, 0, 1};
    ID3D11DeviceContext_RSSetViewports(ctx, 1, &vp);
    ID3D11DeviceContext_OMSetRenderTargets(ctx, 1, &b->tone_target, NULL);
    ID3D11DeviceContext_PSSetShader(ctx, b->tone_ps, NULL, 0);
    ID3D11ShaderResourceView *inputs[] = {b->srv, b->tone_lut};
    ID3D11DeviceContext_PSSetShaderResources(ctx, 0, 2, inputs);
    ID3D11DeviceContext_Draw(ctx, 3, 0);
    ID3D11ShaderResourceView *none = NULL;
    ID3D11DeviceContext_PSSetShaderResources(ctx, 1, 1, &none);
    image = b->tone_srv;
  }

  D3D11_VIEWPORT vp = blit_fit(w, h, out_w, out_h);
  const FLOAT black[4] = {0, 0, 0, 1};
  ID3D11DeviceContext_ClearRenderTargetView(ctx, rt, black);
  // Flip-model Present unbinds the target: rebind it on EVERY frame.
  ID3D11DeviceContext_OMSetRenderTargets(ctx, 1, &rt, NULL);
  ID3D11DeviceContext_RSSetViewports(ctx, 1, &vp);
  ID3D11DeviceContext_PSSetShader(ctx, planar ? planar : b->ps, NULL, 0);
  ID3D11DeviceContext_PSSetSamplers(ctx, 0, 1, &b->sampler);
  if (planar) {
    ID3D11ShaderResourceView *inputs[] = {planar_tone ? b->tone_lut : NULL,
                                            b->plane_views[0], b->plane_views[1], b->plane_views[2]};
    ID3D11DeviceContext_PSSetShaderResources(ctx, 1, 4, inputs);
    ID3D11DeviceContext_Draw(ctx, 3, 0);
    ID3D11ShaderResourceView *none[4] = {0};
    ID3D11DeviceContext_PSSetShaderResources(ctx, 1, 4, none);
    // The HUD uses the plain RGB shader on this same target.
    ID3D11DeviceContext_PSSetShader(ctx, b->ps, NULL, 0);
  } else {
    ID3D11DeviceContext_PSSetShaderResources(ctx, 0, 1, &image);
    ID3D11DeviceContext_Draw(ctx, 3, 0);
    ID3D11ShaderResourceView *none = NULL;
    ID3D11DeviceContext_PSSetShaderResources(ctx, 0, 1, &none);
  }
}

static HRESULT blit_draw(VideoBlit *b, ID3D11DeviceContext *ctx, ID3D11RenderTargetView *rt,
                         const uint8_t *bytes, UINT w, UINT h, UINT out_w, UINT out_h, int tone_map) {
  HRESULT hr = blit_upload(ctx, b->input, bytes, (size_t)w*4, h);
  if (SUCCEEDED(hr)) blit_render(b, ctx, rt, w, h, out_w, out_h, tone_map, NULL, 0);
  return hr;
}

static HRESULT blit_draw_planar10(VideoBlit *b, ID3D11DeviceContext *ctx, ID3D11RenderTargetView *rt,
                               const uint8_t *const src[3], const int pitch[3],
                               UINT w, UINT h, UINT out_w, UINT out_h, int full, BlitColor color) {
  ID3D11PixelShader *shader = blit_planar_shader(b, color);
  if (!shader) return E_INVALIDARG;
  for (unsigned i=0; i<3; ++i) {
    HRESULT hr = blit_upload(ctx, b->planes[i], src[i], pitch[i], i && !full ? (h+1)/2 : h);
    if (FAILED(hr)) return hr;
  }
  blit_render(b, ctx, rt, w, h, out_w, out_h, 0, shader, color == BLIT_BT2020_TO_SDR);
  return S_OK;
}

static void blit_close(VideoBlit *b) {
  for (unsigned i=0; i<3; ++i) {
    if (b->plane_views[i]) ID3D11ShaderResourceView_Release(b->plane_views[i]);
    if (b->planes[i]) ID3D11Texture2D_Release(b->planes[i]);
  }
  if (b->yuv_tone_ps) ID3D11PixelShader_Release(b->yuv_tone_ps);
  if (b->yuv_pq_ps) ID3D11PixelShader_Release(b->yuv_pq_ps);
  if (b->yuv_sdr_ps) ID3D11PixelShader_Release(b->yuv_sdr_ps);
  if (b->tone_lut) ID3D11ShaderResourceView_Release(b->tone_lut);
  if (b->tone_srv) ID3D11ShaderResourceView_Release(b->tone_srv);
  if (b->tone_target) ID3D11RenderTargetView_Release(b->tone_target);
  if (b->tone_ps) ID3D11PixelShader_Release(b->tone_ps);
  if (b->sampler) ID3D11SamplerState_Release(b->sampler);
  if (b->ps) ID3D11PixelShader_Release(b->ps);
  if (b->vs) ID3D11VertexShader_Release(b->vs);
  if (b->srv) ID3D11ShaderResourceView_Release(b->srv);
  if (b->input) ID3D11Texture2D_Release(b->input);
}
