// A menu over the stream. F8 opens it. Two halves in one library: the layer
// shows it, desktop-input/1 gets the key it claimed and, while the menu is open,
// whatever happens on it. The game sees none of that, and all of the rest.
#include "draw_d3d11.h"

enum { ROWS = 3, KEY_ENTER = 40, KEY_ESCAPE = 41, KEY_F8 = 65, KEY_DOWN = 81, KEY_UP = 82 };
static const float area[4] = {0.3f, 0.2f, 0.4f, 0.6f};
// Input and drawing share the viewer thread. A half on another thread, such as
// session-hooks/1, would need a lock here.
static struct { int open, row, on[ROWS], changed; } menu;

static void *open_input(const M7OpenV1 *info) { (void)info; return &menu; }
static void close_input(void *context) { (void)context; menu.open = 0; }
static void lose_input(void *context) { (void)context; }
static int32_t input(void *context, const M7DesktopEventV1 *e, M7DesktopReportV1 *out, uint32_t capacity) {
  (void)context; (void)out; (void)capacity;
  const int down = e->kind == M7_KEY_DOWN;
  if ((down || e->kind == M7_KEY_UP) && e->code == KEY_F8) {
    if (down) { menu.open = !menu.open; menu.changed = 1; }
    return 0;
  }
  if (!(e->flags & M7_INPUT_LAYER)) return M7_DESKTOP_DEFAULT;
  int pick = down && e->code == KEY_ENTER;
  if (down && e->code == KEY_ESCAPE) menu.open = 0;
  if (down && e->code == KEY_DOWN) menu.row = (menu.row + 1) % ROWS;
  if (down && e->code == KEY_UP) menu.row = (menu.row + ROWS - 1) % ROWS;
  if ((e->kind == M7_MOUSE_MOVE || e->kind == M7_MOUSE_DOWN) && e->flags & M7_ABSOLUTE_POINTER && e->height) {
    const int row = (int)(((float)e->y / e->height - area[1]) / area[3] * ROWS);
    if (row >= 0 && row < ROWS) menu.row = row;
    pick = e->kind == M7_MOUSE_DOWN;
  }
  if (pick) menu.on[menu.row] ^= 1;
  menu.changed = 1;
  return 0; // the game gets nothing that was meant for the menu
}

typedef struct { Quad quad; ID3D11ShaderResourceView *white; } Menu;

static void finish(void *context) {
  Menu *p = (Menu *)context;
  if (p->white) ID3D11ShaderResourceView_Release(p->white);
  quad_close(&p->quad);
  free(p);
}
static void *start(const M7OpenV1 *info) {
  ID3D11Device *device = lent_device(info);
  Menu *p = device ? (Menu *)calloc(1, sizeof(*p)) : NULL;
  if (!p) return NULL;
  // Three texels: a plain row, the selected one, and one that is on.
  const uint32_t texels[3] = {0xff403020, 0xffc08040, 0xff40c040};
  D3D11_TEXTURE2D_DESC d = {.Width = 3, .Height = 1, .MipLevels = 1, .ArraySize = 1,
    .Format = DXGI_FORMAT_R8G8B8A8_UNORM, .SampleDesc = {1, 0}, .BindFlags = D3D11_BIND_SHADER_RESOURCE};
  D3D11_SUBRESOURCE_DATA data = {texels, sizeof(texels), 0};
  ID3D11Texture2D *texture = NULL;
  int ok = quad_open(&p->quad, device, NULL) && SUCCEEDED(ID3D11Device_CreateTexture2D(device, &d, &data, &texture)) &&
    SUCCEEDED(ID3D11Device_CreateShaderResourceView(device, (ID3D11Resource *)texture, NULL, &p->white));
  if (texture) ID3D11Texture2D_Release(texture);
  if (ok) return p;
  finish(p);
  return NULL;
}
static int32_t layer(void *context, const M7DrawFrameV1 *frame, M7LayerV1 *out) {
  Menu *p = (Menu *)context;
  memcpy(out->area, area, sizeof(area));
  if (!menu.open) out->area[2] = 0;
  out->flags = M7_LAYER_POINTER | M7_LAYER_FOCUS;
  const int stale = menu.changed || frame->fresh;
  menu.changed = 0;
  if (!menu.open || !stale) return 0;
  const float panel[4] = {0, 0, 0, 0.75f};
  ID3D11DeviceContext *ctx = (ID3D11DeviceContext *)frame->context;
  ID3D11DeviceContext_ClearRenderTargetView(ctx, (ID3D11RenderTargetView *)frame->target, panel);
  for (int i = 0; i < ROWS; ++i) {
    const float texel[4] = {((menu.row == i ? 1 : menu.on[i] ? 2 : 0) + 0.5f) / 3, 0.5f, 0, 0};
    const float at[4] = {area[0] + 0.02f, area[1] + area[3] * i / ROWS + 0.02f, area[2] - 0.04f, area[3] / ROWS - 0.04f};
    quad_draw(&p->quad, ctx, p->white, texel, at, 0);
  }
  return 1;
}
static int32_t redraw(void *context, uint64_t now) { (void)context; (void)now; return menu.changed; }

M7_MEDIA_EXPORT const M7MediaV1 *m7_get_provider_v1(const char *contract) {
  static const M7DrawMediaV1 drawing = {
    .base = {.version = M7_MEDIA_ABI, .size = sizeof(drawing), .id = "core.video-draw.menu",
             .contract = "video-draw/1", .open = start, .close = finish},
    .layer = layer, .redraw = redraw,
  };
  static const M7MediaV1 keys = {
    .version = M7_MEDIA_ABI, .size = sizeof(keys), .id = "core.desktop-input.menu",
    .contract = "desktop-input/1", .open = open_input, .close = close_input, .reset = lose_input, .desktop = input,
  };
  if (!strcmp(contract, drawing.base.contract)) return &drawing.base;
  if (!strcmp(contract, keys.contract)) return &keys;
  return NULL;
}
