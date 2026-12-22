// A warmer picture. Written without a thought for any other effect.
#include "draw_d3d11.h"

static void finish(void *context) {
  quad_close((Quad *)context);
  free(context);
}
static void *start(const M7OpenV1 *info) {
  ID3D11Device *device = lent_device(info);
  Quad *quad = device ? (Quad *)calloc(1, sizeof(*quad)) : NULL;
  if (quad && quad_open(quad, device, "c.b *= 0.5;")) return quad;
  if (quad) finish(quad);
  return NULL;
}
static int32_t effect(void *context, const M7DrawFrameV1 *frame) {
  const M7ImageV1 *picture = m7_find_image(frame, M7_IMAGE_PICTURE, NULL);
  const float whole[4] = {0, 0, 1, 1};
  if (!picture) return 0;
  quad_draw((Quad *)context, (ID3D11DeviceContext *)frame->context, picture->view, whole, whole, 0);
  return 1;
}
M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
  static const M7DrawMediaV1 table = {
    .base = {.version = M7_MEDIA_ABI, .size = sizeof(table), .id = "core.video-draw.warm",
             .contract = "video-draw/1", .open = start, .close = finish},
    .effect = effect,
  };
  return &table.base;
}
