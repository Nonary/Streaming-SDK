// Built once per plugin by the test in video/drawing.rs. Only viewport and
// redraw ever run there.
#include "../draw_provider.h"

static int state;
static void *start(const M7OpenV1 *info) { return ((const M7DrawOpenV1 *)info)->backend == M7_DRAW_D3D11 ? &state : NULL; }
static void finish(void *p) { (void)p; }
#ifdef SUPPORT
int32_t m7_support_v1(const char *contract, const M7SupportedV1 *next, uint32_t count) {
  (void)contract;
  return count == 1 && ((const M7DrawMediaV1 *)m7_supported(next, count, 0)->table)->effect ? 0 : -1;
}
#endif
#ifdef LAYER
static int32_t layer(void *p, const M7DrawFrameV1 *f, M7LayerV1 *l) { (void)p; (void)f; (void)l; return 0; }
#endif
#ifdef EFFECT
static int32_t effect(void *p, const M7DrawFrameV1 *f) { (void)p; (void)f; return 0; }
#endif
#ifdef VIEWPORT
static void viewport(void *p, M7ViewportV1 *v) { (void)p; v->source[2] = v->destination[2] = VIEWPORT; }
#endif
#ifdef REDRAW
static int32_t redraw(void *p, uint64_t now) { (void)p; (void)now; return REDRAW; }
#endif
const M7MediaV1 *m7_get_media_v1(void) {
  static const M7DrawMediaV1 table = {.base = {.version = M7_MEDIA_ABI, .size = sizeof(table),
    .id = "core.video-draw." NAME, .contract = "video-draw/1", .open = start, .close = finish},
#ifdef LAYER
    .layer = layer,
#endif
#ifdef EFFECT
    .effect = effect,
#endif
#ifdef VIEWPORT
    .viewport = viewport,
#endif
#ifdef REDRAW
    .redraw = redraw,
#endif
  };
  return &table.base;
}
