// Draw the pointer on this side, so it moves without the round trip. Two halves
// in one library: desktop-input/1 watches the pointer and passes every event
// on, video-draw/1 paints it. M7_LAYER_CURSOR keeps it above every menu.
#include "draw_d3d11.h"

enum { EDGE = 32 };
// Input and drawing share the viewer thread. A half on another thread, such as
// session-hooks/1, would need a lock here.
static struct { float x, y; int seen, moved; } pointer;

static void *open_input(const M7OpenV1 *info) { (void)info; return &pointer; }
static void close_input(void *context) { (void)context; pointer.seen = 0; }
static void lose_input(void *context) { (void)context; pointer.seen = 0; pointer.moved = 1; }
static int32_t watch(void *context, const M7DesktopEventV1 *e, M7DesktopReportV1 *out, uint32_t capacity) {
  (void)context; (void)out; (void)capacity;
  if (e->kind == M7_MOUSE_MOVE && e->width && e->height && (e->flags & M7_ABSOLUTE_POINTER)) {
    pointer.x = (float)e->x / e->width;
    pointer.y = (float)e->y / e->height;
    pointer.seen = pointer.moved = 1;
  }
  return M7_DESKTOP_DEFAULT;
}

typedef struct { Quad quad; ID3D11ShaderResourceView *arrow; int size; float x, y; } Cursor;

static void finish(void *context) {
  Cursor *p = (Cursor *)context;
  if (p->arrow) ID3D11ShaderResourceView_Release(p->arrow);
  quad_close(&p->quad);
  free(p);
}
static void *start(const M7OpenV1 *info) {
  ID3D11Device *device = lent_device(info);
  Cursor *p = device ? (Cursor *)calloc(1, sizeof(*p)) : NULL;
  if (!p) return NULL;
  p->size = setting(info, "size", EDGE);
  uint32_t pixels[EDGE * EDGE] = {0};
  for (int y = 0; y < EDGE; ++y) // a white triangle with a black right edge
    for (int x = 0; x <= y * 2 / 3; ++x) pixels[y * EDGE + x] = x + 2 > y * 2 / 3 ? 0xff000000 : 0xffffffff;
  D3D11_TEXTURE2D_DESC d = {.Width = EDGE, .Height = EDGE, .MipLevels = 1, .ArraySize = 1,
    .Format = DXGI_FORMAT_R8G8B8A8_UNORM, .SampleDesc = {1, 0}, .BindFlags = D3D11_BIND_SHADER_RESOURCE};
  D3D11_SUBRESOURCE_DATA data = {pixels, EDGE * 4, 0};
  ID3D11Texture2D *texture = NULL;
  int ok = quad_open(&p->quad, device, NULL) && SUCCEEDED(ID3D11Device_CreateTexture2D(device, &d, &data, &texture)) &&
    SUCCEEDED(ID3D11Device_CreateShaderResourceView(device, (ID3D11Resource *)texture, NULL, &p->arrow));
  if (texture) ID3D11Texture2D_Release(texture);
  if (ok) return p;
  finish(p);
  return NULL;
}
static int32_t layer(void *context, const M7DrawFrameV1 *frame, M7LayerV1 *out) {
  Cursor *p = (Cursor *)context;
  const float whole[4] = {0, 0, 1, 1}, none[4] = {0};
  const float at[4] = {pointer.x, pointer.y, (float)p->size / frame->width, (float)p->size / frame->height};
  pointer.moved = 0;
  out->flags = M7_LAYER_CURSOR;
  memcpy(out->area, pointer.seen ? at : none, sizeof(at));
  if (!pointer.seen || (!frame->fresh && p->x == at[0] && p->y == at[1])) return 0;
  ID3D11DeviceContext *ctx = (ID3D11DeviceContext *)frame->context;
  ID3D11DeviceContext_ClearRenderTargetView(ctx, (ID3D11RenderTargetView *)frame->target, none);
  quad_draw(&p->quad, ctx, p->arrow, whole, at, 0);
  p->x = at[0]; p->y = at[1];
  return 1;
}
static int32_t redraw(void *context, uint64_t now) { (void)context; (void)now; return pointer.moved; }

M7_MEDIA_EXPORT const M7MediaV1 *m7_get_provider_v1(const char *contract) {
  static const M7DrawMediaV1 drawing = {
    .base = {.version = M7_MEDIA_ABI, .size = sizeof(drawing), .id = "core.video-draw.cursor",
             .contract = "video-draw/1", .open = start, .close = finish},
    .layer = layer, .redraw = redraw,
  };
  static const M7MediaV1 input = {
    .version = M7_MEDIA_ABI, .size = sizeof(input), .id = "core.desktop-input.cursor",
    .contract = "desktop-input/1", .open = open_input, .close = close_input, .reset = lose_input, .desktop = watch,
  };
  if (!strcmp(contract, drawing.base.contract)) return &drawing.base;
  if (!strcmp(contract, input.contract)) return &input;
  return NULL;
}
