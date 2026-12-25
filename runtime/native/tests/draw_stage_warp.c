// Offscreen D3D11 test of video-draw/1 with the example plugins. Never creates
// a swap chain or touches a viewer. Run it beside the example libraries.
#undef NDEBUG
#define COBJMACROS
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <d3d11.h>
#include "../dxgi_blit.h"
#include "../draw_stage.h"
enum { W = 256, H = 128, RED = 0x0000ff, GREEN = 0x00ff00, BLUE = 0xff0000, WHITE = 0xffffff };
#define OK(op) assert(SUCCEEDED(op))

static ID3D11Device *dev;
static ID3D11DeviceContext *ctx;
static ID3D11Texture2D *back, *staging;
static ID3D11RenderTargetView *target;
static VideoBlit blit;
static DrawStage stage;
static uint32_t shown[W*H];
static int ten, w = W, h = H;
static uint64_t next_id = 1;

static void surface(void) {
  D3D11_TEXTURE2D_DESC d = {0};
  d.Width = w; d.Height = h; d.MipLevels = d.ArraySize = d.SampleDesc.Count = 1;
  d.Format = ten ? DXGI_FORMAT_R10G10B10A2_UNORM : DXGI_FORMAT_R8G8B8A8_UNORM;
  d.BindFlags = D3D11_BIND_RENDER_TARGET;
  if (back) { ID3D11RenderTargetView_Release(target); ID3D11Texture2D_Release(back); ID3D11Texture2D_Release(staging); }
  OK(ID3D11Device_CreateTexture2D(dev, &d, NULL, &back));
  OK(ID3D11Device_CreateRenderTargetView(dev, (ID3D11Resource *)back, NULL, &target));
  d.BindFlags = 0; d.Usage = D3D11_USAGE_STAGING; d.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
  OK(ID3D11Device_CreateTexture2D(dev, &d, NULL, &staging));
}
// Red and green above blue and white, or one flat colour.
static void picture(uint32_t flat) {
  static uint32_t pixels[W*H];
  for (int i = 0; i < w*h; ++i) {
    int right = i % w >= w/2, low = i / w >= h/2;
    uint32_t c = flat ? flat : low ? (right ? WHITE : BLUE) : right ? GREEN : RED;
    pixels[i] = !ten ? 0xff000000 | c :
      0xc0000000 | (c & 255)*1023/255 | ((c >> 8 & 255)*1023/255) << 10 | (c >> 16)*1023/255 << 20;
  }
  ID3D11DeviceContext_UpdateSubresource(ctx, (ID3D11Resource *)back, 0, NULL, pixels, w*4, 0);
}
static void readback(void) {
  D3D11_MAPPED_SUBRESOURCE m;
  ID3D11DeviceContext_CopyResource(ctx, (ID3D11Resource *)staging, (ID3D11Resource *)back);
  OK(ID3D11DeviceContext_Map(ctx, (ID3D11Resource *)staging, 0, D3D11_MAP_READ, 0, &m));
  for (int y = 0; y < h; ++y)
    for (int x = 0; x < w; ++x) {
      uint32_t c = ((uint32_t *)((uint8_t *)m.pData + y*m.RowPitch))[x];
      shown[y*w+x] = ten ? (c & 1023) >> 2 | (c >> 12 & 255) << 8 | (c >> 22 & 255) << 16 : c & 0xffffff;
    }
  ID3D11DeviceContext_Unmap(ctx, (ID3D11Resource *)staging, 0);
}
static int near_to(uint32_t a, uint32_t b) {
  for (int s = 0; s < 24; s += 8) if (abs((int)(a >> s & 255) - (int)(b >> s & 255)) > 3) return 0;
  return 1;
}
static void expect(float x, float y, uint32_t colour, int line) {
  uint32_t got = shown[(int)(y*h)*w + (int)(x*w)];
  if (near_to(got, colour)) return;
  fprintf(stderr, "line %d: %.3f,%.3f is %06x, expected %06x\n", line, x, y, got, colour);
  exit(3);
}
#define AT(x, y, colour) expect(x, y, colour, __LINE__)

static uint32_t frame_colour;
static int run_as(DrawInputs *in, const M7FrameMeta *meta) {
  M7DrawFrameV1 f = {.size = sizeof(f), .epoch = 1, .id = next_id++, .frame = meta, .width = w, .height = h,
                     .colour = frame_colour, .picture = {{0, 0, 1, 1}, {0, 0, 1, 1}}, .context = ctx, .target = target};
  int ran = draw_stage_run(&stage, dev, ctx, back, target, &f, in);
  readback();
  return ran;
}
static int run(DrawInputs *in) {
  M7FrameMeta real = {.tags = {(uint32_t)next_id, 900, 1, 0}, .decode_submit_us = 1};
  return run_as(in, &real);
}

static const M7MediaV1 *load(const char *file, const char *contract) {
  HMODULE dll = LoadLibraryA(file);
  if (!dll) { fprintf(stderr, "cannot load %s (%lu)\n", file, GetLastError()); exit(2); }
  M7GetProviderV1 shared = (M7GetProviderV1)(void *)GetProcAddress(dll, "m7_get_provider_v1");
  const M7MediaV1 *(*single)(void) = (void *)GetProcAddress(dll, "m7_get_media_v1");
  const M7MediaV1 *api = shared ? shared(contract) : single();
  assert(api && api->version == M7_MEDIA_ABI && !strcmp(api->contract, contract));
  return api;
}
typedef struct { const M7DrawMediaV1 *api; void *context; HMODULE dll; } Plugin;
static Plugin open_draw(const char *name, M7SettingV1 *settings, const Plugin *supported) {
  char file[80];
  snprintf(file, sizeof(file), "core.video-draw.%s.dll", name);
  Plugin p = {.api = (const M7DrawMediaV1 *)load(file, "video-draw/1")};
  M7DrawOpenV1 info = {.base = {.size = sizeof(info), .settings = settings, .width = W, .height = H},
                       .device = dev, .backend = M7_DRAW_D3D11};
  static M7SupportedV1 next;
  if (supported) {
    M7SupportV1 support = (M7SupportV1)(void *)GetProcAddress(GetModuleHandleA(file), "m7_support_v1");
    next = (M7SupportedV1){sizeof(next), supported->api->base.id, "video-draw/1", "1.0.0", supported->api, supported->context};
    assert(support && !support("video-draw/1", &next, 1));
  }
  if (p.api->layer || p.api->effect) { // an unknown graphics API or an older, shorter request
    info.backend = 99;
    assert(!p.api->base.open(&info.base));
    info.backend = M7_DRAW_D3D11; info.base.size = sizeof(M7OpenV1);
    assert(!p.api->base.open(&info.base));
    info.base.size = sizeof(info);
    if (supported) assert(!((M7SupportV1)(void *)GetProcAddress(GetModuleHandleA(file), "m7_support_v1"))("video-draw/1", &next, 1));
  }
  p.context = p.api->base.open(&info.base);
  assert(p.context);
  return p;
}
static LayerInput layer_of(const Plugin *p) {
  return (LayerInput){.context = p->context, .id = p->api->base.id, .run = p->api->layer, .flags = p->api->base.capabilities};
}
static EffectInput effect_of(const Plugin *p) {
  return (EffectInput){.context = p->context, .id = p->api->base.id, .run = p->api->effect, .flags = p->api->base.capabilities};
}
// What the Rust side does: ask each claim's owner for its half.
static DrawInputs inputs(LayerInput *layer, uint32_t layers, const Plugin *view, const Plugin *place) {
  DrawInputs in = {.view = {{0, 0, 1, 1}, {0, 0, 1, 1}}, .layer = layer, .layers = layers};
  M7ViewportV1 v = in.view;
  if (view) { view->api->viewport(view->context, &v); memcpy(in.view.source, v.source, sizeof(v.source)); }
  v = (M7ViewportV1){{0, 0, 1, 1}, {0, 0, 1, 1}};
  if (place) { place->api->viewport(place->context, &v); memcpy(in.view.destination, v.destination, sizeof(v.destination)); }
  in.moves = view || place;
  return in;
}

// A layer with one flat, premultiplied colour.
typedef struct { float colour[4], area[4]; uint32_t flags; int32_t result; int calls, draws, fresh; } Box;
static int32_t box(void *context, const M7DrawFrameV1 *f, M7LayerV1 *out) {
  Box *b = (Box *)context;
  ++b->calls;
  b->fresh = f->fresh;
  assert(f->colour == M7_COLOUR_SRGB && out->size == sizeof(*out));
  memcpy(out->area, b->area, sizeof(b->area));
  out->flags = b->flags;
  if (b->result == 0 && !f->fresh) return 0;
  ++b->draws;
  ID3D11DeviceContext_ClearRenderTargetView((ID3D11DeviceContext *)f->context, (ID3D11RenderTargetView *)f->target, b->colour);
  return b->result ? b->result : 1;
}
#define BOX(b, name) (LayerInput){.context = &(b), .id = name, .run = box}
// Leaves the context in a mess, and says it covers everything without clearing.
static ID3D11RasterizerState *clipped;
static int32_t messy(void *context, const M7DrawFrameV1 *f, M7LayerV1 *out) {
  ID3D11DeviceContext *c = (ID3D11DeviceContext *)f->context;
  D3D11_RECT none = {0, 0, 0, 0};
  (void)context;
  out->area[2] = out->area[3] = 1;
  ID3D11DeviceContext_RSSetState(c, clipped);
  ID3D11DeviceContext_RSSetScissorRects(c, 1, &none);
  ID3D11DeviceContext_OMSetRenderTargets(c, 0, NULL, NULL);
  ID3D11DeviceContext_VSSetShader(c, NULL, NULL, 0);
  return 1;
}
static int32_t broken(void *context, const M7DrawFrameV1 *f) {
  const FLOAT grey[4] = {.5f, .5f, .5f, 1};
  ID3D11DeviceContext_ClearRenderTargetView((ID3D11DeviceContext *)f->context, (ID3D11RenderTargetView *)f->target, grey);
  return *(int32_t *)context;
}
// Shows the previous picture, and remembers the IDs.
static struct { uint64_t now, before; int count; } seen;
static int32_t look(void *context, const M7DrawFrameV1 *f) {
  (void)context;
  const M7ImageV1 *picture_ = m7_find_image(f, M7_IMAGE_PICTURE, NULL), *last = m7_find_image(f, M7_IMAGE_PREVIOUS, NULL);
  assert(picture_ && picture_->view && !m7_image(f, f->image_count));
  seen.now = picture_->id; seen.before = last ? last->id : 0; seen.count = f->image_count;
  if (last) ID3D11DeviceContext_CopyResource((ID3D11DeviceContext *)f->context, (ID3D11Resource *)back, (ID3D11Resource *)last->texture);
  return last != NULL;
}
static M7SourceImageV1 supplied;
static int32_t supply(void *context, uint64_t now, M7SourceImageV1 *out) {
  (void)context; (void)now;
  assert(out->size == sizeof(*out));
  *out = supplied;
  return 1;
}
static uint64_t pixels_now(void) {
  uint64_t sum = 1469598103934665603ull;
  for (int i = 0; i < w*h; ++i) sum = (sum ^ shown[i]) * 1099511628211ull;
  return sum;
}
// Every order the same plugins could have been loaded in.
static int orders;
static void each_order(LayerInput *list, uint32_t at, uint32_t count, const DrawInputs *rest, uint64_t want) {
  if (at == count) {
    LayerInput copy[8];
    memcpy(copy, list, count * sizeof(*copy));
    DrawInputs in = *rest;
    in.layer = copy; in.layers = count;
    draw_stage_close(&stage);
    picture(0);
    run(&in);
    if (pixels_now() != want) { fprintf(stderr, "load order %d changed the picture\n", orders); exit(3); }
    ++orders;
    return;
  }
  for (uint32_t i = at; i < count; ++i) {
    LayerInput t = list[at]; list[at] = list[i]; list[i] = t;
    each_order(list, at + 1, count, rest, want);
    t = list[at]; list[at] = list[i]; list[i] = t;
  }
}

int main(int argc, char **argv) {
  ten = argc > 1 && !strcmp(argv[1], "--ten");
  // Wine has no WARP. Its default device is software there anyway.
  if (FAILED(D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_WARP, NULL, 0, NULL, 0, D3D11_SDK_VERSION, &dev, NULL, &ctx)))
    OK(D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0, NULL, 0, D3D11_SDK_VERSION, &dev, NULL, &ctx));
  surface();
  OK(blit_open(&blit, dev, 4, 4, DXGI_FORMAT_R8G8B8A8_UNORM));

  M7SettingV1 corner[] = {{"level", "200"}, {"x", "0"}, {"y", "0"}, {NULL, NULL}}, none[] = {{NULL, NULL}};
  Plugin zoom = open_draw("zoom", corner, NULL), split = open_draw("split", none, NULL), cursor = open_draw("cursor", none, NULL),
         menu = open_draw("menu", none, NULL), warm = open_draw("warm", none, NULL);
  M7OpenV1 plain = {.size = sizeof(plain), .settings = none};
  const M7MediaV1 *pattern_api = load("core.video-source.pattern.dll", "video-source/1");
  SourceInput pattern = {pattern_api->open(&plain), ((const M7SourceMediaV1 *)pattern_api)->read, pattern_api->id, 0};

  // Nothing installed: the stage does not even touch the context.
  DrawInputs in = inputs(NULL, 0, NULL, NULL);
  picture(0);
  assert(!run(&in) && !stage.ready);
  AT(.25, .25, RED); AT(.75, .25, GREEN); AT(.25, .75, BLUE); AT(.75, .75, WHITE);

  // Zoom into the top left quarter. The host draws it and knows where it went.
  in = inputs(NULL, 0, &zoom, NULL);
  picture(0);
  assert(run(&in));
  AT(.1, .1, RED); AT(.9, .1, RED); AT(.1, .9, RED); AT(.9, .9, RED);
  assert(in.shown.source[2] == .5f && in.shown.destination[2] == 1);

  // A split screen waits for its second picture.
  LayerInput second = layer_of(&split);
  in = inputs(&second, 1, NULL, &split);
  picture(0); run(&in);
  AT(.75, .25, GREEN);
  in = inputs(&second, 1, NULL, &split);
  in.source = &pattern; in.sources = 1;
  picture(0); run(&in);
  assert(second.result == 1 && pattern.result == 1);
  in = inputs(&second, 1, NULL, &split);
  in.source = &pattern; in.sources = 1;
  picture(0); run(&in);
  assert(second.result == 0); // its layer still shows, without drawing again
  // Half as wide, so half as high, with its shape intact.
  AT(.12, .1, 0); AT(.12, .4, RED); AT(.37, .4, GREEN); AT(.12, .6, BLUE); AT(.37, .6, WHITE); AT(.12, .9, 0);
  AT(.75, .25, 0x00c000); AT(.75, .75, 0xc00000);
  assert(in.shown.destination[1] == .25f && in.shown.destination[3] == .5f);

  // Zoom, split screen, a menu and a pointer, none aware of the others.
  const M7MediaV1 *pointer_api = load("core.video-draw.cursor.dll", "desktop-input/1");
  const M7MediaV1 *keys_api = load("core.video-draw.menu.dll", "desktop-input/1");
  void *pointer = pointer_api->open(&plain), *keys = keys_api->open(&plain);
  M7DesktopEventV1 move = {.kind = M7_MOUSE_MOVE, .flags = M7_ABSOLUTE_POINTER | M7_INPUT_WATCH, .width = 1000, .height = 1000, .x = 400, .y = 300};
  M7DesktopEventV1 f8 = {.kind = M7_KEY_DOWN, .code = 65, .width = 1000, .height = 1000};
  assert(pointer_api->desktop(pointer, &move, NULL, 0) == M7_DESKTOP_DEFAULT && cursor.api->redraw(cursor.context, 1) == 1);
  assert(keys_api->desktop(keys, &move, NULL, 0) == M7_DESKTOP_DEFAULT && menu.api->redraw(menu.context, 1) == 0);
  assert(keys_api->desktop(keys, &f8, NULL, 0) == 0 && menu.api->redraw(menu.context, 1) == 1);
  Box badge = {.colour = {0, .5f, .5f, .5f}, .area = {.8f, .8f, .2f, .2f}};
  LayerInput four[] = {second, layer_of(&menu), layer_of(&cursor), BOX(badge, "core.video-draw.badge")};
  in = inputs(four, 4, &zoom, &split);
  in.source = &pattern; in.sources = 1;
  draw_stage_close(&stage);
  picture(0); run(&in);
  AT(.12, .5, RED); AT(.12, .1, 0);          // zoomed, on the left half
  AT(.95, .25, 0x00c000);                    // the other picture
  AT(.5, .3, 0xc08040);                      // the menu's first row, over both
  AT(.4 + 4./W, .3 + 20./H, WHITE);          // the pointer above it
  AT(.9, .9, 0xe08000);                      // half of the badge over blue
  assert(four[1].shown == (M7_LAYER_POINTER | M7_LAYER_FOCUS) && four[1].order == 2 &&
         four[2].order == 3 && four[2].shown == M7_LAYER_CURSOR);
  each_order(four, 0, 4, &in, pixels_now());
  assert(orders == 24);
  // The menu's half gets what happens on the layer, and the host asks it to draw.
  M7DesktopEventV1 click = {.kind = M7_MOUSE_DOWN, .flags = M7_ABSOLUTE_POINTER | M7_INPUT_LAYER, .code = 1,
                            .width = 1000, .height = 1000, .x = 500, .y = 700};
  assert(keys_api->desktop(keys, &click, NULL, 0) == 0 && menu.api->redraw(menu.context, 1) == 1);
  in = inputs(four, 4, &zoom, &split);
  picture(0); run(&in);
  AT(.5, .7, 0xc08040); AT(.35, .3, 0x403020);
  assert(keys_api->desktop(keys, &f8, NULL, 0) == 0);
  picture(0); run(&in);
  AT(.95, .5, 0); // no source this time, so no second picture either

  // The one opened or clicked last is on top, below a pointer.
  draw_stage_close(&stage);
  Box a = {.colour = {1, 0, 0, 1}, .area = {0, 0, .5f, 1}, .flags = M7_LAYER_POINTER},
      b = {.colour = {0, 1, 0, 1}, .area = {0, 0, .5f, 1}, .flags = M7_LAYER_FOCUS},
      tip = {.colour = {0, 0, 1, 1}, .area = {0, 0, .1f, .1f}, .flags = M7_LAYER_CURSOR};
  LayerInput boxes[] = {BOX(tip, "t"), BOX(b, "b"), BOX(a, "a")};
  in = inputs(boxes, 3, NULL, NULL);
  picture(WHITE); run(&in);
  AT(.25, .5, GREEN); AT(.05, .05, BLUE); AT(.75, .5, WHITE); // same moment, so by ID
  boxes[2].raise = 1; // the user clicked a
  picture(WHITE); run(&in);
  boxes[2].raise = 0;
  AT(.25, .5, RED); AT(.05, .05, BLUE);
  assert(boxes[2].order == 1 && boxes[0].order == 2);
  b.area[2] = 0;
  picture(WHITE); run(&in);
  AT(.25, .5, RED);
  b.area[2] = .5f; // opened again
  picture(WHITE); run(&in);
  AT(.25, .5, GREEN);
  const int drawn = a.draws;
  picture(WHITE); run(&in);
  assert(a.draws == drawn && !a.fresh); // nothing changed, nothing drawn

  // A layer that fails halfway is gone. Nobody else notices.
  for (int fault = 0; fault < 3; ++fault) {
    Box bad = {.colour = {1, 0, 1, 1}, .area = {0, 0, 1, 1}, .result = fault == 0 ? -1 : fault == 1 ? 7 : 1};
    if (fault == 2) bad.area[0] = NAN;
    LayerInput mixed[] = {BOX(a, "a"), BOX(bad, "bad"), BOX(tip, "t")};
    in = inputs(mixed, 3, NULL, NULL);
    picture(WHITE); run(&in);
    assert(mixed[1].result != 0 && mixed[1].result != 1 && !mixed[1].shown);
    AT(.25, .5, RED); AT(.05, .05, BLUE); AT(.75, .5, WHITE);
  }
  // What a hidden layer drew never turns up on another one's surface. Bindings
  // left behind reach neither the next plugin nor the host's HUD.
  D3D11_RASTERIZER_DESC rd = {.FillMode = D3D11_FILL_SOLID, .CullMode = D3D11_CULL_NONE, .ScissorEnable = TRUE, .DepthClipEnable = TRUE};
  OK(ID3D11Device_CreateRasterizerState(dev, &rd, &clipped));
  // The same for one that has been on the screen, in the picture it fails in.
  for (int32_t code = -1; code <= 2; code += 3) {
    Box late = {.colour = {1, 0, 1, 1}, .area = {0, 0, 1, 1}, .result = 1};
    LayerInput one_late = BOX(late, "late");
    DrawInputs then = inputs(&one_late, 1, NULL, NULL);
    picture(WHITE); run(&then);
    AT(.5, .5, 0xff00ff);
    late.result = code;
    picture(WHITE); run(&then);
    assert(one_late.result == code && !one_late.shown);
    AT(.5, .5, WHITE);
  }
  Box hidden = {.colour = {1, 0, 1, 1}, .area = {0, 0, 0, 1}, .result = 1};
  tip.flags = 0;
  LayerInput leaky[] = {BOX(hidden, "hidden"), {.id = "messy", .run = messy}, BOX(tip, "t")};
  in = inputs(leaky, 3, &zoom, NULL);
  picture(0); run(&in); picture(0); run(&in);
  AT(.9, .9, RED); AT(.05, .05, BLUE);
  uint32_t panel[16];
  for (int i = 0; i < 16; ++i) panel[i] = 0xff00ff00;
  OK(blit_upload(ctx, blit.input, (uint8_t *)panel, 16, 4));
  blit_bind(&blit, ctx, target);
  D3D11_VIEWPORT hud_area = {0, 0, (FLOAT)w/4, (FLOAT)h/4, 0, 1};
  ID3D11DeviceContext_RSSetViewports(ctx, 1, &hud_area); // as hud_draw does
  ID3D11DeviceContext_PSSetShaderResources(ctx, 0, 1, &blit.srv);
  ID3D11DeviceContext_Draw(ctx, 3, 0);
  readback();
  AT(.1, .1, GREEN); AT(.5, .5, RED);

  // An effect comes first, so a zoom magnifies its result and layers stay as
  // they are. Vignette was made to work with warm, which knows nothing of it.
  LayerInput one = BOX(tip, "t");
  in = inputs(&one, 1, &zoom, NULL);
  in.effect = effect_of(&warm);
  picture(WHITE); run(&in);
  AT(.5, .5, 0x80ffff); AT(.05, .05, BLUE);
  Plugin alone = open_draw("vignette", none, NULL);
  in = inputs(NULL, 0, NULL, NULL);
  in.effect = effect_of(&alone);
  picture(WHITE); run(&in);
  AT(.5, .5, WHITE); AT(.99, .99, 0x3c3c3c);
  alone.api->base.close(alone.context);
  Plugin vignette = open_draw("vignette", none, &warm);
  in.effect = effect_of(&vignette);
  picture(WHITE); run(&in);
  assert(in.effect.result == 1);
  AT(.5, .5, 0x80ffff); AT(.99, .99, 0x1e3c3c);
  // One that fails gives the picture back.
  for (int32_t code = -1; code <= 2; code += 3) {
    in = inputs(&one, 1, &zoom, NULL);
    in.effect = (EffectInput){.context = &code, .id = "broken", .run = broken};
    picture(0); run(&in);
    assert(in.effect.result == code);
    AT(.9, .9, RED); AT(.05, .05, BLUE);
    // Also when nothing after it draws the picture again.
    in.moves = in.layers = 0;
    in.effect.result = 0;
    picture(0); run(&in);
    assert(in.effect.result == code);
    AT(.25, .25, RED); AT(.75, .25, GREEN);
  }

  // The previous picture is the last stream picture, without anyone's drawing.
  DrawInputs history = inputs(NULL, 0, &zoom, NULL);
  history.effect = (EffectInput){.id = "look", .run = look, .flags = M7_DRAW_PREVIOUS};
  picture(0); run(&history);
  assert(!seen.before && seen.count == 1);
  AT(.9, .9, RED);
  const uint64_t first = seen.now;
  history.moves = 0;
  picture(WHITE); run(&history);
  assert(seen.before == first && seen.now == first + 1 && seen.count == 2);
  AT(.25, .25, RED); AT(.75, .25, GREEN); // the unzoomed first picture
  // A picture the host made may look back but is never looked back at.
  const M7FrameMeta made = {0};
  for (int i = 0; i < 2; ++i) {
    picture(BLUE); run_as(&history, &made);
    assert(seen.before == first + 1);
    AT(.25, .25, WHITE);
  }
  picture(0); run(&history);
  assert(seen.before == first + 1);
  draw_stage_reset(&stage);
  picture(0); run(&history);
  assert(!seen.before);
  // Nor is a picture from before a resize. Layers start over with a new surface.
  LayerInput keep = BOX(a, "a");
  in = inputs(&keep, 1, NULL, NULL);
  picture(WHITE); run(&in); picture(WHITE); run(&in);
  assert(!a.fresh);
  w = W/2; h = H/2; surface();
  picture(WHITE); run(&in);
  assert(a.fresh);
  AT(.25, .5, RED); AT(.75, .5, WHITE);
  picture(0); run(&history);
  assert(!seen.before && history.effect.result == 0);
  picture(0); run(&history);
  assert(seen.before);

  // On an HDR target SDR white lands at 203 nits, also through half alpha.
  if (ten) {
    Box white = {.colour = {1, 1, 1, 1}, .area = {0, 0, .5f, 1}}, half = {.colour = {.5f, .5f, .5f, .5f}, .area = {.5f, 0, .5f, 1}};
    LayerInput two[] = {BOX(white, "white"), BOX(half, "half")};
    in = inputs(two, 2, NULL, NULL);
    frame_colour = M7_COLOUR_PQ_BT2020;
    picture(0x000001); run(&in);
    frame_colour = M7_COLOUR_SRGB;
    AT(.25, .5, 0x949494); AT(.75, .5, 0x4a4a4a);
  }

  // Sources upload on a new ID only. A malformed one is switched off.
  uint32_t dot = 0xff0000ff;
  SourceInput made_up = {NULL, supply, "core.video-source.test", 0};
  supplied = (M7SourceImageV1){.size = sizeof(supplied), .width = 1, .height = 1, .format = M7_SOURCE_BGRA8,
                               .stride = 4, .pixels = (uint8_t *)&dot, .id = 5};
  second = layer_of(&split);
  in = inputs(&second, 1, NULL, NULL);
  in.source = &made_up; in.sources = 1;
  picture(WHITE); run(&in); AT(.75, .5, BLUE);
  dot = 0xff00ff00;
  picture(WHITE); run(&in); AT(.75, .5, BLUE);
  supplied.id = 6;
  picture(WHITE); run(&in); AT(.75, .5, GREEN);
  const M7SourceImageV1 good = supplied;
  for (int fault = 0; fault < 5; ++fault) {
    supplied = good;
    if (fault == 0) supplied.stride = 3;
    if (fault == 1) supplied.width = M7_MAX_SOURCE_EDGE + 1;
    if (fault == 2) supplied.format = 7;
    if (fault == 3) supplied.pixels = NULL;
    if (fault == 4) supplied.view = stage.work.view; // both kinds at once
    picture(WHITE); run(&in);
    assert(made_up.result < 0 && !second.shown);
    AT(.75, .5, WHITE);
  }

  // GPU time arrives a little later, for each plugin in turn.
  LayerInput timed[] = {BOX(a, "a"), BOX(tip, "t")};
  uint64_t gpu = 0;
  a.result = tip.result = 1;
  for (int i = 0; i < 200 && !gpu; ++i) {
    in = inputs(timed, 2, NULL, NULL);
    timed[0].gpu_us = timed[1].gpu_us = 0;
    run(&in);
    gpu = timed[1].gpu_us;
    Sleep(1);
  }
  if (!gpu) fprintf(stderr, "note: no GPU time was reported here\n");

  pointer_api->close(pointer); keys_api->close(keys);
  pattern_api->close(pattern.context);
  vignette.api->base.close(vignette.context); // the front first
  Plugin all[] = {zoom, split, cursor, menu, warm};
  for (int i = 0; i < 5; ++i) all[i].api->base.close(all[i].context);
  draw_stage_close(&stage);
  blit_close(&blit);
  ID3D11RasterizerState_Release(clipped);
  ID3D11RenderTargetView_Release(target);
  ID3D11Texture2D_Release(back);
  ID3D11Texture2D_Release(staging);
  ID3D11DeviceContext_ClearState(ctx);
  ID3D11DeviceContext_Flush(ctx);
  ID3D11DeviceContext_Release(ctx);
  // Every plugin and the stage must have let go of the device.
  ULONG left = ID3D11Device_Release(dev);
  if (left) { fprintf(stderr, "%lu device references leaked\n", left); return 4; }
  printf("draw stage: %s, %d load orders, layers, effects, failures, history and sources OK\n", ten ? "10-bit" : "8-bit", orders);
  return 0;
}
