// The real presenter with the example draw plugins, checked at each Present.
// Opens a small window. SDL, FFmpeg, the decoder and Composition are stand-ins,
// so this says nothing about VRR, HDR displays or timing.
#undef NDEBUG
#define COBJMACROS
#define SDL_MAIN_HANDLED
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <d3d11.h>
#include <dxgi1_6.h>
static HRESULT look_and_present(IDXGISwapChain1 *swap, UINT sync, UINT flags);
#undef IDXGISwapChain1_Present
#define IDXGISwapChain1_Present(swap, sync, flags) look_and_present(swap, sync, flags)
// Wine has no colour space call. Accept only that answer, and say so.
static HRESULT set_colour_space(IDXGISwapChain3 *swap, DXGI_COLOR_SPACE_TYPE space) {
  static int told;
  HRESULT hr = swap->lpVtbl->SetColorSpace1(swap, space);
  if (hr != E_NOTIMPL) return hr;
  if (!told++) fprintf(stderr, "note: this system cannot set a swap chain colour space, not checked\n");
  return S_OK;
}
#undef IDXGISwapChain3_SetColorSpace1
#define IDXGISwapChain3_SetColorSpace1(swap, space) set_colour_space(swap, space)
#include "../dxgi.c"

// Keep 10-bit luma and half-width chroma rows aligned to 256 bytes.
// Direct upload requires tightly packed planes even on GPUs with padded rows.
enum { W = 512, H = 256, RED = 0x0000ff, GREEN = 0x00ff00, BLUE = 0xff0000 };
static HWND window;
static uint32_t *shown;
static UINT shown_w, shown_h;
static int presents, planes_colour;
static Presenter *view;

static uint32_t at(float x, float y) { return shown[(UINT)(y * shown_h) * shown_w + (UINT)(x * shown_w)]; }
static void expect(float x, float y, uint32_t want, int line) {
  uint32_t got = at(x, y);
  for (int s = 0; s < 24; s += 8)
    if (abs((int)(got >> s & 255) - (int)(want >> s & 255)) > 6) {
      fprintf(stderr, "line %d: %.3f,%.3f is %06x, expected %06x\n", line, x, y, got, want);
      exit(3);
    }
}
#define AT(x, y, colour) expect(x, y, colour, __LINE__)
static HRESULT look_and_present(IDXGISwapChain1 *swap, UINT sync, UINT flags) {
  ID3D11Texture2D *back, *copy;
  D3D11_TEXTURE2D_DESC d;
  D3D11_MAPPED_SUBRESOURCE m;
  assert(SUCCEEDED(swap->lpVtbl->GetBuffer(swap, 0, &IID_ID3D11Texture2D, (void **)&back)));
  ID3D11Texture2D_GetDesc(back, &d);
  d.Usage = D3D11_USAGE_STAGING; d.BindFlags = d.MiscFlags = 0; d.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
  assert(SUCCEEDED(ID3D11Device_CreateTexture2D(view->dev, &d, NULL, &copy)));
  ID3D11DeviceContext_CopyResource(view->ctx, (ID3D11Resource *)copy, (ID3D11Resource *)back);
  assert(SUCCEEDED(ID3D11DeviceContext_Map(view->ctx, (ID3D11Resource *)copy, 0, D3D11_MAP_READ, 0, &m)));
  shown_w = d.Width; shown_h = d.Height;
  shown = realloc(shown, shown_w * shown_h * 4);
  for (UINT y = 0; y < shown_h; ++y)
    for (UINT x = 0; x < shown_w; ++x) {
      uint32_t c = ((uint32_t *)((uint8_t *)m.pData + y * m.RowPitch))[x];
      shown[y * shown_w + x] = d.Format == DXGI_FORMAT_R10G10B10A2_UNORM ?
        (c & 1023) >> 2 | (c >> 12 & 255) << 8 | (c >> 22 & 255) << 16 : c & 0xffffff;
    }
  ID3D11DeviceContext_Unmap(view->ctx, (ID3D11Resource *)copy, 0);
  ID3D11Texture2D_Release(copy); ID3D11Texture2D_Release(back);
  ++presents;
  return swap->lpVtbl->Present(swap, sync, flags);
}

// BT.709 video range. Left and right half.
static void fill(uint16_t *y, uint16_t *u, uint16_t *v, int left, int right) {
  static const uint16_t yuv[2][3] = {{250, 409, 960}, {691, 167, 105}};
  for (int i = 0; i < W * H; ++i) y[i] = yuv[i % W < W / 2 ? left : right][0];
  for (int i = 0; i < W * H / 4; ++i) {
    const uint16_t *c = yuv[i % (W / 2) < W / 4 ? left : right];
    u[i] = c[1]; v[i] = c[2];
  }
}

SDL_PropertiesID SDL_GetWindowProperties(SDL_Window *win) { (void)win; return 1; }
void *SDL_GetPointerProperty(SDL_PropertiesID props, const char *name, void *fallback) {
  (void)props; return strcmp(name, SDL_PROP_WINDOW_WIN32_HWND_POINTER) ? fallback : window;
}
static int scaler;
struct SwsContext *sws_getContext(int a, int b, enum AVPixelFormat c, int d, int e, enum AVPixelFormat f, int g,
                                  SwsFilter *h, SwsFilter *i, const double *j) {
  (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; (void)g; (void)h; (void)i; (void)j; return (struct SwsContext *)&scaler;
}
void sws_freeContext(struct SwsContext *c) { (void)c; }
const int *sws_getCoefficients(int c) { static const int none[4]; (void)c; return none; }
int sws_setColorspaceDetails(struct SwsContext *c, const int a[4], int b, const int d[4], int e, int f, int g, int h) {
  (void)c; (void)a; (void)b; (void)d; (void)e; (void)f; (void)g; (void)h; return 0;
}
int sws_scale(struct SwsContext *c, const uint8_t *const s[], const int sp[], int y, int h, uint8_t *const d[], const int dp[]) {
  (void)c; (void)s; (void)sp; (void)y; (void)h; (void)d; (void)dp; return 0; // the test uses the GPU path
}
void av_free(void *p) { (void)p; }
struct AVSHA *av_sha_alloc(void) { return NULL; }
int av_sha_init(struct AVSHA *c, int b) { (void)c; (void)b; return -1; }
void av_sha_update(struct AVSHA *c, const uint8_t *d, size_t n) { (void)c; (void)d; (void)n; }
void av_sha_final(struct AVSHA *c, uint8_t *d) { (void)c; (void)d; }
void m7_presentation(uint64_t a, uint64_t b, uint64_t c, unsigned d, unsigned e, unsigned f) { (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; }
int ml_capture_clock(uint64_t host, M7CaptureClock *out) { (void)host; (void)out; return 0; }
uint64_t ml_frame_clock(void) { return 1; }
HRESULT ml_comp_open(ID3D11Device *a, HWND b, DXGI_FORMAT c, UINT d, UINT e, Composition **f) { (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; return E_NOTIMPL; }
void ml_comp_close(Composition *c) { (void)c; }
void ml_comp_wait_stats(Composition *c) { (void)c; }
void ml_comp_cancel(Composition *c) { (void)c; }
HRESULT ml_comp_resize(Composition *c, UINT w, UINT h) { (void)c; (void)w; (void)h; return E_NOTIMPL; }
HRESULT ml_comp_color(Composition *c, DXGI_COLOR_SPACE_TYPE t) { (void)c; (void)t; return E_NOTIMPL; }
HRESULT ml_comp_acquire(Composition *c, ID3D11Texture2D **a, ID3D11RenderTargetView **b) { (void)c; (void)a; (void)b; return E_NOTIMPL; }
HRESULT ml_comp_present(Composition *c, uint64_t t, uint64_t *o, M7PresentHandoff *h, uint64_t *e) { (void)c; (void)t; (void)o; (void)h; (void)e; return E_NOTIMPL; }
int ml_comp_stat(Composition *c, uint64_t *a, uint64_t *b, LUID *l, UINT *s) { (void)c; (void)a; (void)b; (void)l; (void)s; return 0; }
void ml_stats_start(uint64_t a, const int32_t *b) { (void)a; (void)b; }
void ml_stats_read(uint64_t a, M7StreamStats *b) { (void)a; memset(b, 0, sizeof(*b)); }
void ml_stats_render(uint64_t a, uint64_t b, uint64_t c, uint64_t d, int e, int f) { (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; }
void ml_stats_remote_read(uint64_t a, M7RemoteStats *b) { (void)a; memset(b, 0, sizeof(*b)); }
M7RepaintStats ml_stats_repaint(void) { return (M7RepaintStats){0}; }
void ml_stats_append_repaint(char *a, size_t b, const M7RepaintStats *c, int d) { (void)a; (void)b; (void)c; (void)d; }
void ml_stats_compact_score(const M7PolicyStats *a, const M7PacingScore *b, const M7DisplayHud *c, const M7CaptureStats *d,
                            const M7CaptureWindow *e, int32_t f, M7CompactText *g) { (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; (void)g; }
int ml_decoder_can_write_planes(void *d, int hdr) { (void)d; (void)hdr; return 1; }
int ml_decoder_receive_pyro(void *d, uint8_t *out, int n, M7FrameMeta *meta, const M7PyroPacket *packets, size_t count,
                            uint32_t critical, const M7PyroPlanes *planes) {
  (void)d; (void)out; (void)n; (void)meta; (void)packets; (void)count; (void)critical;
  fill((uint16_t *)planes->data[0], (uint16_t *)planes->data[1], (uint16_t *)planes->data[2], planes_colour, planes_colour);
  return 1;
}

// A blue mark in the bottom left corner, drawn once and kept by the host.
static uint32_t seen_colour, seen_generated, seen_epoch, seen_bars, marks;
static int32_t mark(void *context, const M7DrawFrameV1 *f, M7LayerV1 *out) {
  (void)context;
  const float corner[4] = {0, .9f, .1f, .1f};
  const FLOAT blue[4] = {0, 0, 1, 1};
  seen_colour = f->colour; seen_generated = m7_generated(f->frame); seen_epoch = f->epoch;
  seen_bars = f->picture.destination[1] > 0.1f;
  memcpy(out->area, corner, sizeof(corner));
  if (!f->fresh) return 0;
  ++marks;
  ID3D11DeviceContext_ClearRenderTargetView((ID3D11DeviceContext *)f->context, (ID3D11RenderTargetView *)f->target, blue);
  return 1;
}
static long submit(uint64_t id, const uint8_t *yuv, int real, int hdr, int overlay, DrawInputs *draws) {
  M7FrameMeta meta = {0};
  if (real) meta = (M7FrameMeta){.tags = {(uint32_t)id, (uint32_t)id * 1500, 1, (uint32_t)hdr}, .reassembled_us = 1, .decode_submit_us = 1};
  TraceSample sample;
  MSG msg;
  while (PeekMessageW(&msg, NULL, 0, 0, PM_REMOVE)) DispatchMessageW(&msg);
  long hr = ml_dxgi_submit(view, yuv, id, overlay, 0, &meta, clock_us(view), &sample, NULL, draws);
  assert(SUCCEEDED(hr));
  return hr;
}

static int fixed_mode(void *policy, const int32_t caps[9], uint8_t result[3]) {
  (void)policy;
  assert(!caps[0] && !caps[1] && !caps[2]);
  result[0] = result[1] = M7_DXGI_FIXED;
  result[2] = 0;
  return 1;
}

int main(void) {
  WNDCLASSW wc = {.lpfnWndProc = DefWindowProcW, .lpszClassName = L"m7-draw-test"};
  RegisterClassW(&wc);
  window = CreateWindowExW(0, wc.lpszClassName, L"draw test", WS_POPUP | WS_VISIBLE, 20, 20, 640, 320, NULL, NULL, NULL, NULL);
  assert(window);
  const uint8_t layout[6] = {130, 1, 2, 3, 0, 0};
  // 10-bit 4:2:0 PyroWave without pacing, V-Sync off.
  view = ml_dxgi_open(NULL, 0x40000, 0, NULL, NULL, 0, W, H, 60, 0, 0, 0, layout, NULL, 0, NULL, fixed_mode);
  if (!view) return 2;
  assert(view->ten && !view->full && view->planar10_gpu);
  uint16_t pixels[W * H * 3 / 2];
  fill(pixels, pixels + W * H, pixels + W * H * 5 / 4, 0, 1);
  const uint8_t *yuv = (const uint8_t *)pixels;

  submit(1, yuv, 1, 0, 0, NULL);
  AT(.1, .5, RED); AT(.9, .5, GREEN);

  HMODULE dll = LoadLibraryA("core.video-draw.zoom.dll");
  assert(dll);
  const M7DrawMediaV1 *zoom = (const M7DrawMediaV1 *)((const M7MediaV1 *(*)(void))(void *)GetProcAddress(dll, "m7_get_media_v1"))();
  M7SettingV1 left[] = {{"level", "200"}, {"x", "0"}, {"y", "50"}, {NULL, NULL}};
  M7DrawOpenV1 info = {.base = {.size = sizeof(info), .settings = left, .width = W, .height = H},
                       .device = ml_dxgi_device(view), .backend = M7_DRAW_D3D11};
  void *context = zoom->base.open(&info.base);
  assert(context);
  LayerInput layer = {.id = "mark", .run = mark};
  DrawInputs draws = {.view = {{0, 0, 1, 1}, {0, 0, 1, 1}}, .layer = &layer, .moves = 1, .layers = 1};
  zoom->viewport(context, &draws.view);
  submit(2, yuv, 1, 0, 0, &draws);
  assert(draws.ran && layer.result == 1 && !seen_generated && !seen_bars && seen_colour == M7_COLOUR_SRGB);
  AT(.1, .5, RED); AT(.9, .5, RED); AT(.05, .95, BLUE);

  // The host's HUD still draws correctly on top of whatever plugins did.
  int text = 0;
  for (int i = 0; i < 200 && !text; ++i) {
    submit(3 + i, yuv, 1, 0, 2, &draws);
    for (UINT k = 0; k < shown_w * shown_h; ++k) text += (shown[k] & 0xff00) > 0x8000 && (shown[k] & 0xff0000) > 0x800000;
    Sleep(5);
  }
  assert(text > 50 && !view->hud.disabled);
  AT(.95, .95, RED); AT(.05, .95, BLUE);
  submit(300, yuv, 1, 0, 0, &draws);

  // A picture made by the host runs the plugins too.
  submit(301, yuv, 0, 0, 0, &draws);
  assert(seen_generated);
  AT(.9, .5, RED);
  // It keeps the colour mode of an HDR stream. A real SDR picture ends it.
  submit(302, yuv, 1, 1, 0, &draws);
  assert(view->active_hdr);
  submit(303, yuv, 0, 0, 0, &draws);
  assert(view->active_hdr);
  submit(304, yuv, 1, 0, 0, &draws);
  assert(!view->active_hdr);

  // GPU-only planes have no CPU copy. They can be shown again until the next
  // decode writes over them, and a repeat after that is declined unseen.
  draws.moves = 0;
  for (int round = 0; round < 2; ++round) {
    planes_colour = !round;
    M7FrameMeta meta;
    view->one_pending = 1; // the only part of that mode this test needs
    assert(ml_dxgi_receive_pyro(view, NULL, 400 + round, &meta, NULL, 0, 0) == 1);
    view->one_pending = 0;
    int before = presents;
    draws.ran = 0;
    assert(submit(500 + round, NULL, 0, 0, 0, &draws) == S_FALSE && presents == before && !draws.ran);
    submit(400 + round, NULL, 1, 0, 0, &draws);
    AT(.5, .5, round ? RED : GREEN);
    for (int i = 0; i < 2; ++i) {
      assert(submit(600 + round * 10 + i, NULL, 0, 0, 0, &draws) == S_OK);
      assert(seen_generated && presents == before + 2 + i);
      AT(.5, .5, round ? RED : GREEN);
    }
  }

  // Resize into another shape: new target size, black bars, new epoch.
  uint32_t epoch = seen_epoch;
  assert(marks == 1);
  SetWindowPos(window, NULL, 0, 0, 320, 320, SWP_NOMOVE | SWP_NOZORDER);
  submit(700, yuv, 1, 0, 0, &draws);
  assert(shown_w == 320 && shown_h == 320 && seen_epoch != epoch && seen_bars);
  assert(marks == 2);
  AT(.5, .05, 0); AT(.1, .5, RED); AT(.9, .5, GREEN); AT(.05, .95, BLUE);
  // Half of the picture is square and fits the square window without bars.
  draws.moves = 1;
  draws.view = (M7ViewportV1){{0, 0, .5f, 1}, {0, 0, 1, 1}};
  submit(701, yuv, 1, 0, 0, &draws);
  AT(.5, .05, RED); AT(.9, .5, RED);
  assert(draws.shown.source[2] == .5f && draws.shown.destination[3] == 1);
  submit(702, yuv, 1, 0, 0, NULL);
  AT(.5, .05, 0); AT(.1, .5, RED); AT(.9, .5, GREEN);

  zoom->base.close(context);
  ml_dxgi_close(view);
  printf("presenter: %d pictures with draw plugins, HUD, repeats, colour modes and resize OK\n", presents);
  return 0;
}
