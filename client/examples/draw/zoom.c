// Magnify part of the picture. The host does the drawing. This plugin only says
// which part shows, so a split screen, an effect and a menu all work with it.
#include <stdlib.h>
#include "draw_provider.h"

typedef struct { float crop[4]; } Zoom;

static int setting(const M7OpenV1 *info, const char *key, int fallback) {
  const char *value = m7_setting(info->settings, key);
  return value ? atoi(value) : fallback;
}
static void *start(const M7OpenV1 *info) {
  Zoom *p = (Zoom *)calloc(1, sizeof(*p));
  if (!p) return NULL;
  float size = 100.f / setting(info, "level", 200);
  p->crop[0] = (1 - size) * setting(info, "x", 50) / 100;
  p->crop[1] = (1 - size) * setting(info, "y", 50) / 100;
  p->crop[2] = p->crop[3] = size;
  return p;
}
static void viewport(void *context, M7ViewportV1 *out) {
  memcpy(out->source, ((Zoom *)context)->crop, sizeof(out->source));
}
M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
  static const M7DrawMediaV1 table = {
    .base = {.version = M7_MEDIA_ABI, .size = sizeof(table), .id = "core.video-draw.zoom",
             .contract = "video-draw/1", .open = start, .close = free},
    .viewport = viewport,
  };
  return &table.base;
}
