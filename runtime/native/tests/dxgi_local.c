// Headless viewer for Amaterasu's hosted_d3d11_roundtrip test. Build with
// gcc dxgi_local.c -o dxgi_local.exe -ld3d11 -ldxguid -ld3dcompiler -lws2_32
#undef NDEBUG
#define COBJMACROS
#include <winsock2.h>
#include <d3d11.h>
#include <dxgi1_6.h>
#include <assert.h>
#include <stdio.h>
#include <io.h>
#include <fcntl.h>
#include "../dxgi_blit.h"
#include "../dxgi_local.h"
#include "../draw_stage.h"

// A video-draw/2 layer. Its single blue column must stay blue after the
// stream has been desaturated and the host has converted RGBA back to BGRA.
static int32_t stripe(void *context, const M7DrawFrameV1 *frame, M7LayerV1 *out) {
  (void)context;
  assert(!m7_generated(frame->frame));
  out->area[2] = 1.f / frame->width;
  out->area[3] = 1.f;
  if (!frame->fresh) return 0;
  const FLOAT blue[] = {0,0,1,1};
  ID3D11DeviceContext_ClearRenderTargetView((ID3D11DeviceContext *)frame->context,
                                            (ID3D11RenderTargetView *)frame->target, blue);
  return 1;
}

static void receive(SOCKET socket, void *bytes, int size) {
  assert(recv(socket, bytes, size, MSG_WAITALL) == size);
}

int main(void) {
  WSADATA data;
  assert(!WSAStartup(MAKEWORD(2,2), &data));
  _setmode(_fileno(stdin), _O_BINARY);
  _setmode(_fileno(stdout), _O_BINARY);
  uint16_t port;
  char proof[32], reply[16];
  assert(fread(&port, 2, 1, stdin) && fread(proof, 32, 1, stdin));
  ID3D11Device *dev;
  ID3D11DeviceContext *ctx;
  assert(SUCCEEDED(D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                                    NULL, 0, D3D11_SDK_VERSION, &dev, NULL, &ctx)));
  VideoBlit blit = {0};
  enum { W=640, H=480 };
  assert(SUCCEEDED(blit_open(&blit, dev, W, H, DXGI_FORMAT_R8G8B8A8_UNORM)));
  SOCKET s = socket(AF_INET, SOCK_STREAM, 0);
  struct sockaddr_in addr = {.sin_family=AF_INET, .sin_port=htons(port)};
  addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
  assert(!connect(s, (struct sockaddr *)&addr, sizeof(addr)));
  assert(send(s, proof, 16, 0)==16);
  putchar(1);
  fflush(stdout);
  receive(s, reply, 16);
  assert(!memcmp(reply, proof+16, 16));
  char offer[20];
  receive(s, offer, 20);
  assert(!memcmp(offer, "DXV1", 4));
  HANDLE handle;
  memcpy(&handle, offer+4, sizeof(handle));
  LocalTexture v = {0};
  DrawStage stage = {0};
  LayerInput layer = {.id = "stripe", .run = stripe};
  DrawInputs draws = {.layer = &layer, .layers = 1};
  assert(!local_open(&v, dev, handle, W+2, H, W, H, 100));
  assert(local_open(&v, dev, handle, W, H, W, H, 100));
  CloseHandle(handle);
  ID3D11Texture2D *back;
  ID3D11RenderTargetView *target;
  D3D11_TEXTURE2D_DESC desc = {0};
  desc.Width = W;
  desc.Height = H;
  desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
  desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
  desc.BindFlags = D3D11_BIND_RENDER_TARGET;
  assert(SUCCEEDED(ID3D11Device_CreateTexture2D(dev, &desc, NULL, &back)));
  assert(SUCCEEDED(ID3D11Device_CreateRenderTargetView(dev, (ID3D11Resource *)back, NULL, &target)));
  assert(send(s, "\1", 1, 0)==1);
  for (int i=0; i<4; ++i) {
    char completed[17];
    receive(s, completed, 16);
    assert(local_acquire(&v));
    assert(!local_acquire(&v));
    if (!i) {
      assert(local_release(&v));
      completed[16] = 0;
      assert(send(s, completed, 17, 0) == 17);
      continue;
    }
    local_draw(&v, &blit, ctx, target, W, H);
    M7FrameMeta meta = {.tags = {(uint32_t)i}};
    M7DrawFrameV1 frame = {.size = sizeof(frame), .frame = &meta, .id = i,
      .width = W, .height = H, .colour = M7_COLOUR_SRGB, .context = ctx,
      .target = target, .picture = {{0,0,1,1},{0,0,1,1}}};
    assert(draw_stage_run(&stage, dev, ctx, back, target, &frame, &draws));
    assert(draws.ran && layer.result == (i == 1));
    blit_bind(&blit, ctx, target);
    assert(SUCCEEDED(local_finish(&v, &blit, dev, ctx, back)));
    assert(local_release(&v));
    assert(!local_release(&v));
    completed[16] = 1;
    assert(send(s, completed, 17, 0) == 17);
  }
  closesocket(s);
  WSACleanup();
  ID3D11RenderTargetView_Release(target);
  ID3D11Texture2D_Release(back);
  draw_stage_close(&stage);
  local_close(&v);
  blit_close(&blit);
  ID3D11DeviceContext_Release(ctx);
  ID3D11Device_Release(dev);
  return 0;
}
