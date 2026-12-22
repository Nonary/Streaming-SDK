// D3D11 side of video-draw/1 and video-source/1. Owns the surfaces and images
// lent to plugins and puts the result together. It has no window, swap chain or
// clock, and never presents. Include after d3d11.h with COBJMACROS.
#include "draw_provider.h"
#include <d3dcompiler.h>
#include <math.h>
#include <stdio.h>
#include <string.h>

enum { M7_MAX_DRAWS = 16, M7_MAX_SOURCES = 8, M7_MAX_SOURCE_EDGE = 8192 };

// Private Rust bridge. Everything after flags or raise is an output. gpu_us is
// zero unless a measurement came in.
typedef struct {
  void *context;
  const char *id;
  M7EffectFn run; // NULL if nobody claimed it
  uint32_t flags;
  int32_t result;
  uint64_t cpu_us, gpu_us;
} EffectInput;
typedef struct {
  void *context;
  const char *id;
  M7LayerFn run;
  uint32_t flags, raise; // the user clicked it
  int32_t result;
  uint32_t shown, order; // M7_LAYER_*, and the position from the bottom
  float area[4];
  uint64_t cpu_us, gpu_us;
} LayerInput;
typedef struct {
  void *context;
  M7SourceFn read;
  const char *name;
  int32_t result;
} SourceInput;
typedef struct {
  EffectInput effect;
  M7ViewportV1 view, shown; // wanted, and where the picture really went
  LayerInput *layer;
  SourceInput *source;
  uint32_t moves, layers, sources; // moves: view is not the whole picture in the whole window
  uint32_t ran; // if not, no output means anything
} DrawInputs;
_Static_assert(sizeof(void *) != 8 || (sizeof(EffectInput) == 48 && sizeof(LayerInput) == 80 &&
               sizeof(SourceInput) == 32 && sizeof(DrawInputs) == 144), "video/dxgi.rs has the same structs");

typedef struct {
  ID3D11Texture2D *texture;
  ID3D11ShaderResourceView *view;
  ID3D11RenderTargetView *target; // layers only
  UINT width, height;
  DXGI_FORMAT format;
  uint64_t id;
} DrawImage;
typedef struct {
  const char *id;
  DrawImage image; // empty while hidden
  M7LayerV1 state;
  uint64_t raised;
} DrawLayer;
typedef struct {
  // stream[] holds stream pictures as they were before any plugin. work holds
  // a copy of the target, for whoever reads and writes the picture at once.
  DrawImage stream[2], work, source[M7_MAX_SOURCES];
  unsigned latest;
  int previous;
  DrawLayer layer[M7_MAX_DRAWS];
  DrawImage spare; // a hidden layer draws here and keeps it once it shows
  int spare_used;
  uint64_t tick;
  ID3D11VertexShader *corner;
  ID3D11PixelShader *copy, *to_pq;
  ID3D11SamplerState *linear;
  ID3D11BlendState *over;
  ID3D11Buffer *part;
  int ready; // 1 or -1
  // One plugin's GPU time at a time, read whenever it happens to be done.
  ID3D11Query *disjoint, *from, *to;
  const char *measured;
  unsigned turn;
} DrawStage;

#define DRAW_RELEASE(type, p) do { if (p) { type##_Release(p); (p) = NULL; } } while (0)
static void draw_image_close(DrawImage *i) {
  DRAW_RELEASE(ID3D11RenderTargetView, i->target);
  DRAW_RELEASE(ID3D11ShaderResourceView, i->view);
  DRAW_RELEASE(ID3D11Texture2D, i->texture);
  *i = (DrawImage){0};
}
static void draw_stage_reset(DrawStage *s) { s->previous = 0; }
static void draw_stage_close(DrawStage *s) {
  for (unsigned i = 0; i < 2; ++i) draw_image_close(&s->stream[i]);
  draw_image_close(&s->work);
  draw_image_close(&s->spare);
  for (unsigned i = 0; i < M7_MAX_SOURCES; ++i) draw_image_close(&s->source[i]);
  for (unsigned i = 0; i < M7_MAX_DRAWS; ++i) draw_image_close(&s->layer[i].image);
  DRAW_RELEASE(ID3D11VertexShader, s->corner);
  DRAW_RELEASE(ID3D11PixelShader, s->copy);
  DRAW_RELEASE(ID3D11PixelShader, s->to_pq);
  DRAW_RELEASE(ID3D11SamplerState, s->linear);
  DRAW_RELEASE(ID3D11BlendState, s->over);
  DRAW_RELEASE(ID3D11Buffer, s->part);
  DRAW_RELEASE(ID3D11Query, s->disjoint);
  DRAW_RELEASE(ID3D11Query, s->from);
  DRAW_RELEASE(ID3D11Query, s->to);
  *s = (DrawStage){0};
}

static int draw_stage_open(DrawStage *s, ID3D11Device *dev) {
  static const char code[] =
    "cbuffer Part : register(b0) { float4 part; };"
    "Texture2D image : register(t0); SamplerState linearClamp : register(s0);"
    "struct V { float4 pos : SV_Position; float2 uv : TEXCOORD0; };"
    "V corner(uint id : SV_VertexID) { float2 at = float2((id << 1) & 2, id & 2); V v;"
    "  v.uv = part.xy + at * part.zw; v.pos = float4(at * float2(2, -2) + float2(-1, 1), 0, 1); return v; }"
    "float4 copy(V v) : SV_Target { return image.Sample(linearClamp, v.uv); }"
    // SDR white at 203 nits, as in BT.2408 and close to the HUD's own text.
    "float4 toPq(V v) : SV_Target {"
    "  float4 c = image.Sample(linearClamp, v.uv); float3 s = c.a > 0 ? saturate(c.rgb / c.a) : 0;"
    "  float3 l = s <= 0.04045 ? s / 12.92 : pow((s + 0.055) / 1.055, 2.4);"
    "  l = float3(dot(l, float3(0.6274, 0.3293, 0.0433)), dot(l, float3(0.0691, 0.9195, 0.0114)),"
    "    dot(l, float3(0.0164, 0.0880, 0.8956)));"
    "  float3 y = pow(l * 0.0203, 0.1593017578125);"
    "  return float4(pow((0.8359375 + 18.8515625 * y) / (1 + 18.6875 * y), 78.84375) * c.a, c.a); }";
  if (s->ready) return s->ready > 0;
  s->ready = -1;
  ID3DBlob *blob[3] = {0};
  static const char *const entry[3][2] = {{"corner", "vs_4_0"}, {"copy", "ps_4_0"}, {"toPq", "ps_4_0"}};
  int ok = 1;
  for (int i = 0; i < 3 && ok; ++i)
    ok = SUCCEEDED(D3DCompile(code, sizeof(code) - 1, "draw-stage", NULL, NULL, entry[i][0], entry[i][1], 0, 0, &blob[i], NULL));
#define DRAW_CREATE(what, i, out) \
  SUCCEEDED(what(dev, ID3D10Blob_GetBufferPointer(blob[i]), ID3D10Blob_GetBufferSize(blob[i]), NULL, out))
  ok = ok && DRAW_CREATE(ID3D11Device_CreateVertexShader, 0, &s->corner) &&
    DRAW_CREATE(ID3D11Device_CreatePixelShader, 1, &s->copy) &&
    DRAW_CREATE(ID3D11Device_CreatePixelShader, 2, &s->to_pq);
#undef DRAW_CREATE
  for (int i = 0; i < 3; ++i) if (blob[i]) ID3D10Blob_Release(blob[i]);
  D3D11_SAMPLER_DESC sampler = {.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR, .AddressU = D3D11_TEXTURE_ADDRESS_CLAMP,
    .AddressV = D3D11_TEXTURE_ADDRESS_CLAMP, .AddressW = D3D11_TEXTURE_ADDRESS_CLAMP,
    .MaxAnisotropy = 1, .ComparisonFunc = D3D11_COMPARISON_NEVER};
  D3D11_BLEND_DESC blend = {.RenderTarget[0] = {TRUE, D3D11_BLEND_ONE, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_OP_ADD,
    D3D11_BLEND_ONE, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_OP_ADD, D3D11_COLOR_WRITE_ENABLE_ALL}};
  D3D11_BUFFER_DESC part = {.ByteWidth = 4 * sizeof(float), .BindFlags = D3D11_BIND_CONSTANT_BUFFER};
  ok = ok && SUCCEEDED(ID3D11Device_CreateSamplerState(dev, &sampler, &s->linear)) &&
    SUCCEEDED(ID3D11Device_CreateBlendState(dev, &blend, &s->over)) &&
    SUCCEEDED(ID3D11Device_CreateBuffer(dev, &part, NULL, &s->part));
  // Nice to have. Without them only CPU time counts against a plugin.
  D3D11_QUERY_DESC disjoint = {D3D11_QUERY_TIMESTAMP_DISJOINT, 0}, stamp = {D3D11_QUERY_TIMESTAMP, 0};
  if (FAILED(ID3D11Device_CreateQuery(dev, &disjoint, &s->disjoint)) ||
      FAILED(ID3D11Device_CreateQuery(dev, &stamp, &s->from)) || FAILED(ID3D11Device_CreateQuery(dev, &stamp, &s->to)))
    DRAW_RELEASE(ID3D11Query, s->disjoint);
  if (ok) s->ready = 1;
  else fprintf(stderr, "[draw] could not prepare the layer shaders\n");
  return ok;
}

// Copy part of an image, given in normalized coordinates, into a pixel area.
static void draw_part(DrawStage *s, ID3D11DeviceContext *ctx, const DrawImage *from, const float part[4],
                      ID3D11RenderTargetView *target, const D3D11_VIEWPORT *area, ID3D11PixelShader *shader, int blend) {
  ID3D11DeviceContext_UpdateSubresource(ctx, (ID3D11Resource *)s->part, 0, NULL, part, 0, 0);
  ID3D11DeviceContext_OMSetRenderTargets(ctx, 1, &target, NULL);
  ID3D11DeviceContext_RSSetViewports(ctx, 1, area);
  ID3D11DeviceContext_IASetPrimitiveTopology(ctx, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
  ID3D11DeviceContext_VSSetShader(ctx, s->corner, NULL, 0);
  ID3D11DeviceContext_VSSetConstantBuffers(ctx, 0, 1, &s->part);
  ID3D11DeviceContext_PSSetShader(ctx, shader, NULL, 0);
  ID3D11DeviceContext_PSSetSamplers(ctx, 0, 1, &s->linear);
  ID3D11DeviceContext_PSSetShaderResources(ctx, 0, 1, &from->view);
  ID3D11DeviceContext_OMSetBlendState(ctx, blend ? s->over : NULL, NULL, 0xffffffff);
  ID3D11DeviceContext_Draw(ctx, 3, 0);
}

static HRESULT draw_image_size(DrawImage *i, ID3D11Device *dev, UINT w, UINT h, DXGI_FORMAT format, int target) {
  if (i->view && i->width == w && i->height == h && i->format == format) return S_OK;
  draw_image_close(i);
  D3D11_TEXTURE2D_DESC d = {0};
  d.Width = w; d.Height = h; d.Format = format;
  d.MipLevels = d.ArraySize = d.SampleDesc.Count = 1;
  d.BindFlags = D3D11_BIND_SHADER_RESOURCE | (target ? D3D11_BIND_RENDER_TARGET : 0);
  HRESULT hr = ID3D11Device_CreateTexture2D(dev, &d, NULL, &i->texture);
  if (SUCCEEDED(hr)) hr = ID3D11Device_CreateShaderResourceView(dev, (ID3D11Resource *)i->texture, NULL, &i->view);
  if (SUCCEEDED(hr) && target)
    hr = ID3D11Device_CreateRenderTargetView(dev, (ID3D11Resource *)i->texture, NULL, &i->target);
  if (FAILED(hr)) { draw_image_close(i); return hr; }
  i->width = w; i->height = h; i->format = format;
  return S_OK;
}

static HRESULT draw_image_copy(DrawImage *i, ID3D11Device *dev, ID3D11DeviceContext *ctx, ID3D11Texture2D *from) {
  D3D11_TEXTURE2D_DESC d;
  ID3D11Texture2D_GetDesc(from, &d);
  HRESULT hr = draw_image_size(i, dev, d.Width, d.Height, d.Format, 0);
  if (SUCCEEDED(hr)) ID3D11DeviceContext_CopyResource(ctx, (ID3D11Resource *)i->texture, (ID3D11Resource *)from);
  return hr;
}

// Returns 1 with a filled image, 0 if the source has nothing to show, or a
// negative value to switch it off.
static int32_t draw_source_read(DrawImage *slot, ID3D11Device *dev, ID3D11DeviceContext *ctx,
                                SourceInput *in, uint64_t now, M7ImageV1 *out) {
  M7SourceImageV1 image = {.size = sizeof(image)};
  int32_t result = in->read(in->context, now, &image);
  if (result <= 0) return result;
  if (result != 1 || !image.width || !image.height || image.width > M7_MAX_SOURCE_EDGE ||
      image.height > M7_MAX_SOURCE_EDGE || !image.pixels == !image.view) return -1;
  *out = (M7ImageV1){.kind = M7_IMAGE_SOURCE, .width = image.width, .height = image.height,
                     .colour = M7_COLOUR_SRGB, .name = in->name, .id = image.id,
                     .content = {0, 0, 1, 1}, .view = image.view};
  if (image.view) return 1;
  if ((image.format != M7_SOURCE_RGBA8 && image.format != M7_SOURCE_BGRA8) ||
      image.stride < image.width * 4) return -1;
  DXGI_FORMAT format = image.format == M7_SOURCE_RGBA8 ? DXGI_FORMAT_R8G8B8A8_UNORM : DXGI_FORMAT_B8G8R8A8_UNORM;
  int fresh = !slot->view || slot->id != image.id || slot->width != image.width ||
              slot->height != image.height || slot->format != format;
  // Running out of video memory is not the source's fault. Try again next time.
  if (FAILED(draw_image_size(slot, dev, image.width, image.height, format, 0))) return 0;
  if (fresh)
    ID3D11DeviceContext_UpdateSubresource(ctx, (ID3D11Resource *)slot->texture, 0, NULL, image.pixels, image.stride, 0);
  slot->id = image.id;
  out->texture = slot->texture;
  out->view = slot->view;
  return 1;
}

static uint64_t draw_clock_us(void) {
  LARGE_INTEGER now, hz;
  QueryPerformanceCounter(&now);
  QueryPerformanceFrequency(&hz);
  return (uint64_t)(now.QuadPart / hz.QuadPart) * 1000000 + (uint64_t)(now.QuadPart % hz.QuadPart) * 1000000 / hz.QuadPart;
}

static void draw_probe_read(DrawStage *s, ID3D11DeviceContext *ctx, DrawInputs *in) {
  if (!s->measured) return;
  D3D11_QUERY_DATA_TIMESTAMP_DISJOINT clock;
  UINT64 from, to;
  const UINT quiet = D3D11_ASYNC_GETDATA_DONOTFLUSH;
  if (ID3D11DeviceContext_GetData(ctx, (ID3D11Asynchronous *)s->disjoint, &clock, sizeof(clock), quiet) != S_OK ||
      ID3D11DeviceContext_GetData(ctx, (ID3D11Asynchronous *)s->from, &from, sizeof(from), quiet) != S_OK ||
      ID3D11DeviceContext_GetData(ctx, (ID3D11Asynchronous *)s->to, &to, sizeof(to), quiet) != S_OK) return;
  const uint64_t us = clock.Disjoint || !clock.Frequency || to < from ? 0 : (to - from) * 1000000 / clock.Frequency + 1;
  if (in->effect.id == s->measured) in->effect.gpu_us = us;
  for (uint32_t i = 0; i < in->layers; ++i) if (in->layer[i].id == s->measured) in->layer[i].gpu_us = us;
  s->measured = NULL;
}
static int draw_probe_start(DrawStage *s, ID3D11DeviceContext *ctx, unsigned turn, const char *id) {
  if (!s->disjoint || s->measured || turn != s->turn) return 0;
  ID3D11DeviceContext_Begin(ctx, (ID3D11Asynchronous *)s->disjoint);
  ID3D11DeviceContext_End(ctx, (ID3D11Asynchronous *)s->from);
  s->measured = id;
  return 1;
}
static void draw_probe_stop(DrawStage *s, ID3D11DeviceContext *ctx, int started) {
  if (!started) return;
  ID3D11DeviceContext_End(ctx, (ID3D11Asynchronous *)s->to);
  ID3D11DeviceContext_End(ctx, (ID3D11Asynchronous *)s->disjoint);
}

// The context is in its default state before and after.
static void draw_lend(M7DrawFrameV1 *frame, ID3D11DeviceContext *ctx, ID3D11RenderTargetView *target,
                      const M7ImageV1 *images, uint32_t count) {
  const D3D11_VIEWPORT whole = {0, 0, (FLOAT)frame->width, (FLOAT)frame->height, 0, 1};
  ID3D11DeviceContext_OMSetRenderTargets(ctx, 1, &target, NULL);
  ID3D11DeviceContext_RSSetViewports(ctx, 1, &whole);
  frame->target = target;
  frame->images = images;
  frame->image_count = count;
  frame->image_size = sizeof(*images);
}
static M7ImageV1 draw_picture_image(const M7DrawFrameV1 *frame, const DrawImage *i, uint32_t kind, uint32_t colour) {
  M7ImageV1 out = {.kind = kind, .width = i->width, .height = i->height, .colour = colour,
                   .id = i->id, .texture = i->texture, .view = i->view};
  memcpy(out.content, frame->picture.destination, sizeof(out.content));
  return out;
}

// Keep the slots in step with the plugins. One that is gone frees its surface.
static DrawLayer *draw_layer_slot(DrawStage *s, const char *id) {
  DrawLayer *empty = NULL;
  for (unsigned i = 0; i < M7_MAX_DRAWS; ++i) {
    if (s->layer[i].id == id) return &s->layer[i];
    if (!empty && !s->layer[i].id) empty = &s->layer[i];
  }
  if (empty) *empty = (DrawLayer){.id = id, .state = {.size = sizeof(M7LayerV1)}};
  return empty;
}
static int draw_visible(const M7LayerV1 *l) { return l->area[2] > 0 && l->area[3] > 0; }
static int draw_area_ok(M7LayerV1 *l) {
  for (int i = 0; i < 4; ++i) if (!isfinite(l->area[i])) return 0;
  for (int i = 0; i < 2; ++i) { // cut off what is outside the window
    float end = fminf(l->area[i] + l->area[i + 2], 1);
    l->area[i] = fmaxf(l->area[i], 0);
    l->area[i + 2] = fmaxf(end - l->area[i], 0);
  }
  return 1;
}

static void draw_layer_run(DrawStage *s, ID3D11Device *dev, ID3D11DeviceContext *ctx, LayerInput *in, DrawLayer *slot,
                           M7DrawFrameV1 *frame, const M7ImageV1 *images, uint32_t count, unsigned turn) {
  const DXGI_FORMAT format = DXGI_FORMAT_R8G8B8A8_UNORM;
  const int was = slot->image.view != NULL;
  if (was && (slot->image.width != frame->width || slot->image.height != frame->height)) draw_image_close(&slot->image);
  frame->fresh = !slot->image.view;
  if (frame->fresh) {
    if (FAILED(draw_image_size(&s->spare, dev, frame->width, frame->height, format, 1))) return;
    const FLOAT clear[4] = {0};
    if (s->spare_used || !s->spare.id) ID3D11DeviceContext_ClearRenderTargetView(ctx, s->spare.target, clear);
    s->spare.id = 1;
    s->spare_used = 0;
  }
  draw_lend(frame, ctx, frame->fresh ? s->spare.target : slot->image.target, images, count);
  M7LayerV1 wanted = slot->state;
  int probe = draw_probe_start(s, ctx, turn, in->id);
  uint64_t start = draw_clock_us();
  in->result = in->run(in->context, frame, &wanted);
  in->cpu_us = draw_clock_us() - start;
  draw_probe_stop(s, ctx, probe);
  // One plugin's bindings must not leak into the next one, or into the HUD.
  ID3D11DeviceContext_ClearState(ctx);
  if (frame->fresh && in->result) s->spare_used = 1;
  if ((in->result == 0 || in->result == 1) && !draw_area_ok(&wanted)) in->result = -1;
  if (in->result != 0 && in->result != 1) wanted.area[2] = 0;
  slot->state = wanted;
  slot->state.size = sizeof(wanted);
  if (!draw_visible(&wanted)) {
    if (slot->image.view && !s->spare.view) { s->spare = slot->image; s->spare_used = 1; slot->image = (DrawImage){0}; }
    draw_image_close(&slot->image);
  } else if (frame->fresh && in->result == 1) {
    slot->image = s->spare;
    s->spare = (DrawImage){0};
    if (!was) slot->raised = s->tick;
  }
  if (in->raise) slot->raised = s->tick;
}

static int draw_level(const DrawLayer *l) {
  const uint32_t flags = l->state.flags;
  return flags & M7_LAYER_CURSOR ? 3 : flags & (M7_LAYER_POINTER | M7_LAYER_FOCUS) ? 2 : flags & M7_LAYER_BACK ? 0 : 1;
}
// Bottom to top. Ties go by ID, so the order plugins were loaded in never shows.
static int draw_below(const DrawLayer *a, const DrawLayer *b) {
  if (draw_level(a) != draw_level(b)) return draw_level(a) < draw_level(b);
  if (a->raised != b->raised) return a->raised < b->raised;
  return strcmp(a->id, b->id) < 0;
}

// The caller fills frame except for its images. Returns 1 if anything ran, in
// which case the context is in its default state and needs rebinding.
static int draw_stage_run(DrawStage *s, ID3D11Device *dev, ID3D11DeviceContext *ctx, ID3D11Texture2D *back,
                          ID3D11RenderTargetView *target, M7DrawFrameV1 *frame, DrawInputs *in) {
  if (!in || (!in->effect.run && !in->moves && !in->layers) || !draw_stage_open(s, dev)) return 0;
  const int generated = m7_generated(frame->frame);
  const uint32_t colour = frame->colour;
  M7ImageV1 images[2 + M7_MAX_SOURCES];
  uint32_t sources = 0;
  unsigned turn = 0;
  ++s->tick;
  in->ran = 1;
  in->shown = frame->picture;

  ID3D11DeviceContext_ClearState(ctx);
  draw_probe_read(s, ctx, in);
  M7ImageV1 extra[M7_MAX_SOURCES];
  for (uint32_t i = 0; i < in->sources && i < M7_MAX_SOURCES; ++i) {
    in->source[i].result = draw_source_read(&s->source[i], dev, ctx, &in->source[i], frame->now_us, &extra[sources]);
    sources += in->source[i].result == 1;
  }

  const DrawImage *current = NULL; // the same pixels as the target, if set
  EffectInput *effect = &in->effect;
  effect->result = 0;
  if (effect->run) {
    // A generated picture is not a stream picture. It can look back at the
    // last real one but never replaces it.
    const int keep = effect->flags & M7_DRAW_PREVIOUS && !generated;
    const DrawImage *last = effect->flags & M7_DRAW_PREVIOUS && s->previous ? &s->stream[s->latest] : NULL;
    DrawImage *now = keep ? &s->stream[s->latest ^ 1] : &s->work;
    if (SUCCEEDED(draw_image_copy(now, dev, ctx, back))) {
      now->id = frame->id;
      current = now;
      uint32_t count = 0;
      images[count++] = draw_picture_image(frame, now, M7_IMAGE_PICTURE, colour);
      if (last && last->width == frame->width && last->height == frame->height)
        images[count++] = draw_picture_image(frame, last, M7_IMAGE_PREVIOUS, colour);
      memcpy(images + count, extra, sources * sizeof(*extra));
      frame->fresh = 0;
      draw_lend(frame, ctx, target, images, count + sources);
      int probe = draw_probe_start(s, ctx, turn, effect->id);
      uint64_t start = draw_clock_us();
      effect->result = effect->run(effect->context, frame);
      effect->cpu_us = draw_clock_us() - start;
      draw_probe_stop(s, ctx, probe);
      ID3D11DeviceContext_ClearState(ctx);
      if (effect->result == 1) current = NULL;
      else if (effect->result) ID3D11DeviceContext_CopyResource(ctx, (ID3D11Resource *)back, (ID3D11Resource *)now->texture);
    }
    if (keep) {
      s->previous = now->view && now->id == frame->id;
      if (s->previous) s->latest ^= 1;
    }
    ++turn;
  }

  if (in->moves && (current || SUCCEEDED(draw_image_copy(&s->work, dev, ctx, back)))) {
    if (!current) current = &s->work;
    // Fit the part that shows into its place without changing its shape.
    const float *content = frame->picture.destination, *view = in->view.source, *place = in->view.destination;
    const float w = (float)frame->width, h = (float)frame->height;
    const float part[4] = {content[0] + view[0] * content[2], content[1] + view[1] * content[3],
                           view[2] * content[2], view[3] * content[3]};
    const float scale = fminf(place[2] / part[2], place[3] / part[3]);
    const float width = fmaxf(floorf(part[2] * scale * w + .5f), 1), height = fmaxf(floorf(part[3] * scale * h + .5f), 1);
    const D3D11_VIEWPORT area = {floorf((place[0] + place[2] / 2) * w - width / 2 + .5f),
                                 floorf((place[1] + place[3] / 2) * h - height / 2 + .5f), width, height, 0, 1};
    const FLOAT black[4] = {0, 0, 0, 1};
    ID3D11DeviceContext_ClearRenderTargetView(ctx, target, black);
    draw_part(s, ctx, current, part, target, &area, s->copy, 0);
    ID3D11DeviceContext_ClearState(ctx);
    current = NULL;
    memcpy(in->shown.source, view, sizeof(in->shown.source));
    const float shown[4] = {area.TopLeftX / w, area.TopLeftY / h, width / w, height / h};
    memcpy(in->shown.destination, shown, sizeof(shown));
    frame->picture = in->shown;
  }

  for (unsigned k = 0; k < M7_MAX_DRAWS; ++k) {
    int used = 0;
    for (uint32_t i = 0; i < in->layers; ++i) used |= in->layer[i].id == s->layer[k].id;
    if (!used && s->layer[k].id) { draw_image_close(&s->layer[k].image); s->layer[k].id = NULL; }
  }
  DrawLayer *stack[M7_MAX_DRAWS];
  LayerInput *who[M7_MAX_DRAWS];
  uint32_t visible = 0;
  frame->colour = M7_COLOUR_SRGB;
  for (uint32_t i = 0; i < in->layers; ++i) {
    LayerInput *layer = &in->layer[i];
    layer->result = 0; layer->shown = 0; layer->order = 0; layer->area[2] = 0;
    DrawLayer *slot = draw_layer_slot(s, layer->id);
    if (!slot) continue;
    uint32_t count = 0;
    if (layer->flags & M7_DRAW_PICTURE) {
      if (!current && SUCCEEDED(draw_image_copy(&s->work, dev, ctx, back))) {
        s->work.id = frame->id;
        current = &s->work;
      }
      if (current) images[count++] = draw_picture_image(frame, current, M7_IMAGE_PICTURE, colour);
    }
    memcpy(images + count, extra, sources * sizeof(*extra));
    draw_layer_run(s, dev, ctx, layer, slot, frame, images, count + sources, turn++);
    if (!slot->image.view || !draw_visible(&slot->state)) continue;
    uint32_t at = visible++;
    for (; at && draw_below(slot, stack[at - 1]); --at) { stack[at] = stack[at - 1]; who[at] = who[at - 1]; }
    stack[at] = slot; who[at] = layer;
  }
  frame->colour = colour;
  for (uint32_t i = 0; i < visible; ++i) {
    const float *a = stack[i]->state.area, w = (float)frame->width, h = (float)frame->height;
    // Whole pixels, so that text stays sharp.
    const float x = floorf(a[0] * w), y = floorf(a[1] * h), x2 = ceilf((a[0] + a[2]) * w), y2 = ceilf((a[1] + a[3]) * h);
    const D3D11_VIEWPORT area = {x, y, x2 - x, y2 - y, 0, 1};
    const float part[4] = {x / w, y / h, (x2 - x) / w, (y2 - y) / h};
    draw_part(s, ctx, &stack[i]->image, part, target, &area, colour == M7_COLOUR_PQ_BT2020 ? s->to_pq : s->copy, 1);
    who[i]->order = i;
    who[i]->shown = stack[i]->state.flags;
    memcpy(who[i]->area, a, sizeof(who[i]->area));
  }
  ID3D11DeviceContext_ClearState(ctx);
  s->turn = turn ? (s->turn + 1) % turn : 0;
  frame->images = NULL;
  frame->image_count = 0;
  frame->target = target;
  return 1;
}
