// A test image for video-source/1. A camera or a second stream looks the same:
// hand over the newest pixels, and change the ID when they change.
#include <stdlib.h>
#include "draw_provider.h"

enum { EDGE = 64 };
typedef struct { uint32_t pixels[EDGE * EDGE]; } Pattern;

static void *start(const M7OpenV1 *info) {
  (void)info;
  Pattern *p = (Pattern *)calloc(1, sizeof(*p));
  if (!p) return NULL;
  for (int i = 0; i < EDGE * EDGE; ++i) // green above blue, opaque RGBA
    p->pixels[i] = i / EDGE < EDGE / 2 ? 0xff00c000 : 0xffc00000;
  return p;
}
static int32_t read_image(void *context, uint64_t now, M7SourceImageV1 *out) {
  Pattern *p = (Pattern *)context;
  (void)now;
  out->width = out->height = EDGE;
  out->format = M7_SOURCE_RGBA8;
  out->stride = EDGE * 4;
  out->pixels = (const uint8_t *)p->pixels;
  out->id = 1;
  return 1;
}
M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
  static const M7SourceMediaV1 table = {
    .base = {.version = M7_MEDIA_ABI, .size = sizeof(table), .id = "core.video-source.pattern",
             .contract = "video-source/1", .open = start, .close = free},
    .read = read_image,
  };
  return &table.base;
}
