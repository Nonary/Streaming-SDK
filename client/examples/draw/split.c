// Two pictures side by side. The second one is whatever source is installed: a
// camera, another computer or the test pattern. Neither the host nor the ABI
// knows what a split screen is. It says where the stream goes, and puts the
// second picture on a layer in the space that leaves.
#include "draw_d3d11.h"

typedef struct { Quad quad; float share; int both; uint64_t shown; } Split;

static void finish(void *context) {
  quad_close(&((Split *)context)->quad);
  free(context);
}
static void *start(const M7OpenV1 *info) {
  ID3D11Device *device = lent_device(info);
  Split *p = device ? (Split *)calloc(1, sizeof(*p)) : NULL;
  if (!p) return NULL;
  p->share = setting(info, "share", 50) / 100.f;
  if (quad_open(&p->quad, device, NULL)) return p;
  finish(p);
  return NULL;
}
static int32_t layer(void *context, const M7DrawFrameV1 *frame, M7LayerV1 *out) {
  Split *p = (Split *)context;
  const M7ImageV1 *second = m7_find_image(frame, M7_IMAGE_SOURCE, NULL);
  p->both = second != NULL; // keep the full picture until there are two
  out->flags = M7_LAYER_BACK;
  out->area[0] = p->share;
  out->area[2] = p->both ? 1 - p->share : 0;
  out->area[3] = 1;
  if (!p->both || (!frame->fresh && p->shown == second->id)) return 0;
  quad_draw(&p->quad, (ID3D11DeviceContext *)frame->context, second->view, second->content, out->area, 0);
  p->shown = second->id;
  return 1;
}
static void viewport(void *context, M7ViewportV1 *out) {
  const Split *p = (const Split *)context;
  if (p->both) out->destination[2] = p->share;
}
M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
  static const M7DrawMediaV1 table = {
    .base = {.version = M7_MEDIA_ABI, .size = sizeof(table), .id = "core.video-draw.split",
             .contract = "video-draw/1", .open = start, .close = finish},
    .layer = layer, .viewport = viewport,
  };
  return &table.base;
}
