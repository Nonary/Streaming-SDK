// Offscreen D3D11 test. Never creates a swap chain or touches a viewer.
#undef NDEBUG
#define COBJMACROS
#include <assert.h>
#include <stdio.h>
#include <d3d11.h>
#include <d3dcompiler.h>
#include "../repair_provider.h"
enum { W = 256, H = 128 };
static ID3D11DeviceContext *ctx;
static uint32_t pixels[W*H];
static int ten;

static uint8_t pattern(int x, int y) {
  unsigned n = (unsigned)(x + y*1021) * 2654435761u;
  return 75 + ((n >> 24) ^ (n >> 16)) % 87;
}
static void fill(int offset) {
  for (int i = 0; i < W*H; ++i) {
    uint32_t v = pattern(i%W - offset, i/W);
    if (ten) {
      v *= 4;
      pixels[i] = 0xc0000000 | (v << 20) | (v << 10) | v;
    } else {
      pixels[i] = 0xff000000 | v * 0x10101;
    }
  }
}
int main(int argc, char **argv) {
  HMODULE dll = LoadLibraryW(L"core.video-repair.fsr3.dll");
  assert(dll);
  const M7MediaV1 *(*get)(void) = (void *)GetProcAddress(dll, "m7_get_media_v1");
  assert(get);
  const M7MediaV1 *api = get();
  assert(api && api->size == sizeof(M7RepairMediaV1));
  M7RepairFn repair = ((const M7RepairMediaV1 *)api)->repair;
  ID3D11Device *dev;
  int hardware = 0;
  for (int arg = 1; arg < argc; ++arg) {
    if (!strcmp(argv[arg], "--hardware")) hardware = 1;
    if (!strcmp(argv[arg], "--ten")) ten = 1;
  }
  assert(SUCCEEDED(D3D11CreateDevice(NULL, hardware ? D3D_DRIVER_TYPE_HARDWARE : D3D_DRIVER_TYPE_WARP,
        NULL, 0, NULL, 0, D3D11_SDK_VERSION, &dev, NULL, &ctx)));
  M7RepairOpenV1 info = {.base = {.size = sizeof(info), .width = W, .height = H, .format = ten ? 0x40000 : 1},
                         .device = dev, .interval_tolerance_us = 2000};
  assert(!api->open(&info.base));
  M7SettingV1 settings[] = {{"enabled", "false"}, {NULL, NULL}};
  info.base.settings = settings;
  assert(!api->open(&info.base));
  settings[0].value = "true";
  info.base.size = offsetof(M7RepairOpenV1, interval_tolerance_us);
  assert(!api->open(&info.base));
  info.base.size = sizeof(info);
  info.interval_tolerance_us = 0;
  assert(!api->open(&info.base));
  info.interval_tolerance_us = 2000;
  void *p = api->open(&info.base);
  assert(p);
  D3D11_TEXTURE2D_DESC td = {.Width = W, .Height = H, .MipLevels = 1, .ArraySize = 1,
    .Format = ten ? DXGI_FORMAT_R10G10B10A2_UNORM : DXGI_FORMAT_R8G8B8A8_UNORM,
    .SampleDesc = {1,0}, .BindFlags = D3D11_BIND_RENDER_TARGET};
  ID3D11Texture2D *back, *staging;
  ID3D11RenderTargetView *rt;
  assert(SUCCEEDED(ID3D11Device_CreateTexture2D(dev, &td, NULL, &back)));
  assert(SUCCEEDED(ID3D11Device_CreateRenderTargetView(dev, (ID3D11Resource *)back, NULL, &rt)));
  td.Usage = D3D11_USAGE_STAGING;
  td.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
  td.BindFlags = 0;
  assert(SUCCEEDED(ID3D11Device_CreateTexture2D(dev, &td, NULL, &staging)));
  static const char vs[] = "float4 main(uint id:SV_VertexID):SV_Position {return float4("
     "float2((id<<1)&2,id&2)*float2(2,-2)+float2(-1,1),0,1);}";
  ID3DBlob *code;
  ID3D11VertexShader *vertex;
  assert(SUCCEEDED(D3DCompile(vs, sizeof(vs)-1, NULL, NULL, NULL, "main", "vs_5_0", 0, 0, &code, NULL)));
  assert(SUCCEEDED(ID3D11Device_CreateVertexShader(dev, ID3D10Blob_GetBufferPointer(code),
         ID3D10Blob_GetBufferSize(code), NULL, &vertex)));
  ID3D10Blob_Release(code);
  ID3D11DeviceContext_VSSetShader(ctx, vertex, NULL, 0);
  ID3D11DeviceContext_IASetPrimitiveTopology(ctx, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
  D3D11_SAMPLER_DESC sd = {.Filter=D3D11_FILTER_MIN_MAG_MIP_LINEAR, .AddressU=D3D11_TEXTURE_ADDRESS_CLAMP,
    .AddressV=D3D11_TEXTURE_ADDRESS_CLAMP, .AddressW=D3D11_TEXTURE_ADDRESS_CLAMP,
    .ComparisonFunc=D3D11_COMPARISON_NEVER, .MaxAnisotropy=1};
  ID3D11SamplerState *sampler;
  assert(SUCCEEDED(ID3D11Device_CreateSamplerState(dev, &sd, &sampler)));
  ID3D11DeviceContext_PSSetSamplers(ctx, 0, 1, &sampler);
  // Regular, late, hard cut, static, insufficient budget, early, no
  // schedule, stale deadline, missing previous reference.
  // The last cases exercise the scheduled path, including forward
  // projection and a clean picture that should only be paced.
  // The same 0.33 ms timing error must be ignored at 2 ms, then pass
  // after reopening with the lowest legal VRR tolerance (0.25 ms).
  for (int test = 0; test < 14; ++test) {
    if (test == 13) {
      api->close(p);
      info.interval_tolerance_us = 250;
      p = api->open(&info.base);
      assert(p);
    }
    api->reset(p);
    unsigned end = test >= 9 ? 17 : 7;
    for (unsigned i = 1; i <= end; ++i) {
      int skew = (!test || i != 7) ? 0 : test == 5 ? -300 : 300;
      if (test >= 9) skew = i == end ? (test == 9 ? 300 : test == 10 ? -180 : 0) : 0;
      if (test >= 12 && i == end) skew = 30;
      M7FrameMeta b = {.tags = {i, i*900+skew, 1, 0},
        .reassembled_us = i*10000, .decode_submit_us = i*10000};
      M7RepairScheduleV1 plan = {.decoded_us = i*10000+3000, .refresh_us = 6000};
      fill(i == end && test != 3 ? 8 : 0);
      if (test == 2 && i == 7) memset(pixels, 255, sizeof(pixels));
      ID3D11DeviceContext_UpdateSubresource(ctx, (ID3D11Resource *)back, 0, NULL, pixels, W*4, 0);
      uint64_t target = (i+1)*10000;
      M7RepairFrameV1 f = {.size = sizeof(f), .epoch = 1, .id = i, .frame = &b,
        .context = ctx, .back = back, .target = rt, .previous_target_us = test == 6 || (test == 8 && i == 6) ? 0 : target-10000,
        .now_us = target - (test == 4 && i == 7 ? 1000 : test == 7 && i == 7 ? 0 : 6000)};
      if (test >= 9) f.schedule = &plan;
      uint32_t phase = 0;
      int result = repair(p, &f, &phase);
      if (test >= 9 && i > 12) assert(plan.target_us && plan.source_period_us == 10000);
      assert(result == (((test >= 1 && test <= 3) || test == 9 || test == 10 || test == 13) && i == end));
      assert(phase == (result ? i*900 : 0));
    }
    ID3D11DeviceContext_OMSetRenderTargets(ctx, 0, NULL, NULL);
    ID3D11DeviceContext_CopyResource(ctx, (ID3D11Resource *)staging, (ID3D11Resource *)back);
    D3D11_MAPPED_SUBRESOURCE m;
    assert(SUCCEEDED(ID3D11DeviceContext_Map(ctx, (ID3D11Resource *)staging, 0, D3D11_MAP_READ, 0, &m)));
    int exact = 0, count = 0;
    for (int y = 16; y < H-16; ++y) for (int x = 16; x < W-16; ++x) {
      uint32_t actual = *(uint32_t *)((uint8_t *)m.pData + y*m.RowPitch+x*4);
      if (test == 1 || test == 9 || test == 10) exact += (actual & (ten ? 1023u : 255u)) == pattern(x-(test == 10 ? 10 : 6), y) * (ten ? 4u : 1u);
      else exact += actual == pixels[y*W+x];
      ++count;
    }
    ID3D11DeviceContext_Unmap(ctx, (ID3D11Resource *)staging, 0);
    fprintf(stderr, "case %d: %d/%d interior pixels exact\n", test, exact, count);
    if (test == 13) assert(exact < count); // fractional shift changed the original
    else assert(test == 1 || test == 9 || test == 10 ? exact > count*95/100 : exact == count);
  }
  api->close(p);
  ID3D11DeviceContext_ClearState(ctx);
  ID3D11SamplerState_Release(sampler);
  ID3D11VertexShader_Release(vertex);
  ID3D11RenderTargetView_Release(rt);
  ID3D11Texture2D_Release(staging);
  ID3D11Texture2D_Release(back);
  ID3D11DeviceContext_Release(ctx);
  ID3D11Device_Release(dev);
  FreeLibrary(dll);
  return 0;
}
