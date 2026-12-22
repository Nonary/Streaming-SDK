// Darker edges. Only one plugin can change the whole picture, so this one was
// made to work with "Warm colours", which knows nothing about it: its binding
// supports core.video-draw.warm, and it runs that effect first.
#include "draw_d3d11.h"

static const M7SupportedV1 *warm;
typedef struct { Quad quad; ID3D11Device *device; ID3D11Texture2D *mine; ID3D11RenderTargetView *target;
                 ID3D11ShaderResourceView *view; UINT width, height; DXGI_FORMAT format; } Vignette;

M7_MEDIA_EXPORT int32_t m7_support_v1(const char *contract, const M7SupportedV1 *next, uint32_t count) {
  (void)contract;
  warm = m7_supported(next, count, 0);
  return ((const M7DrawMediaV1 *)warm->table)->effect ? 0 : -1;
}
static void release(Vignette *p) {
  if (p->view) ID3D11ShaderResourceView_Release(p->view);
  if (p->target) ID3D11RenderTargetView_Release(p->target);
  if (p->mine) ID3D11Texture2D_Release(p->mine);
  p->view = NULL; p->target = NULL; p->mine = NULL;
}
static void finish(void *context) {
  release((Vignette *)context);
  quad_close(&((Vignette *)context)->quad);
  free(context);
  warm = NULL;
}
static void *start(const M7OpenV1 *info) {
  ID3D11Device *device = lent_device(info);
  Vignette *p = device ? (Vignette *)calloc(1, sizeof(*p)) : NULL;
  if (!p) return NULL;
  p->device = device;
  if (quad_open(&p->quad, device, "float2 d = at - 0.5; c.rgb *= saturate(1.2 - 2 * dot(d, d));")) return p;
  finish(p);
  return NULL;
}
// A texture like the picture, for the other effect to draw on.
static int make_room(Vignette *p, const M7ImageV1 *picture) {
  D3D11_TEXTURE2D_DESC d;
  ID3D11Texture2D_GetDesc((ID3D11Texture2D *)picture->texture, &d);
  if (p->mine && p->width == d.Width && p->height == d.Height && p->format == d.Format) return 1;
  release(p);
  d.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
  p->width = d.Width; p->height = d.Height; p->format = d.Format;
  return SUCCEEDED(ID3D11Device_CreateTexture2D(p->device, &d, NULL, &p->mine)) &&
    SUCCEEDED(ID3D11Device_CreateRenderTargetView(p->device, (ID3D11Resource *)p->mine, NULL, &p->target)) &&
    SUCCEEDED(ID3D11Device_CreateShaderResourceView(p->device, (ID3D11Resource *)p->mine, NULL, &p->view));
}
static int32_t effect(void *context, const M7DrawFrameV1 *frame) {
  Vignette *p = (Vignette *)context;
  ID3D11DeviceContext *ctx = (ID3D11DeviceContext *)frame->context;
  const M7ImageV1 *picture = m7_find_image(frame, M7_IMAGE_PICTURE, NULL);
  const float whole[4] = {0, 0, 1, 1};
  if (!picture) return 0;
  void *view = picture->view;
  if (warm) {
    if (!make_room(p, picture)) return -1;
    M7DrawFrameV1 first = *frame;
    const D3D11_VIEWPORT all = {0, 0, (FLOAT)frame->width, (FLOAT)frame->height, 0, 1};
    first.target = p->target;
    ID3D11DeviceContext_OMSetRenderTargets(ctx, 1, &p->target, NULL);
    const int32_t result = ((const M7DrawMediaV1 *)warm->table)->effect(warm->context, &first);
    if (result == 1) view = p->view;
    else if (result) return result;
    ID3D11DeviceContext_ClearState(ctx);
    ID3D11RenderTargetView *target = (ID3D11RenderTargetView *)frame->target;
    ID3D11DeviceContext_OMSetRenderTargets(ctx, 1, &target, NULL);
    ID3D11DeviceContext_RSSetViewports(ctx, 1, &all);
  }
  quad_draw(&p->quad, ctx, view, whole, whole, 0);
  return 1;
}
M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
  static const M7DrawMediaV1 table = {
    .base = {.version = M7_MEDIA_ABI, .size = sizeof(table), .id = "core.video-draw.vignette",
             .contract = "video-draw/1", .open = start, .close = finish},
    .effect = effect,
  };
  return &table.base;
}
