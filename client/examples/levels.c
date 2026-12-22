// A complete, synchronous video-filter/1 provider. No Qt or Rust dependency.
#include "media_provider.h"
#include <stdlib.h>

typedef struct {
  size_t pixels;
  int offset, ten;
} Levels;

static void *start(const M7OpenV1 *info) {
  if (!info || info->size < sizeof(*info)) return NULL;
  const char *enabled = m7_setting(info->settings, "enabled");
  const char *direction = m7_setting(info->settings, "direction");
  const char *strength = m7_setting(info->settings, "strength");
  if (!enabled || !direction || !strength) return NULL;
  Levels *p = (Levels *)calloc(1, sizeof(*p));
  if (!p) return NULL;
  p->pixels = (size_t)info->width * info->height;
  p->ten = (info->format & M7_FORMAT_TEN_BIT) != 0;
  if (!strcmp(enabled, "true")) {
    p->offset = ((p->ten ? 1023 : 255) * atoi(strength) + 50) / 100;
    if (!strcmp(direction, "Darker")) p->offset = -p->offset;
  }
  return p;
}

static int32_t apply(void *context, uint8_t *bytes, size_t length, const M7FrameMeta *meta) {
  const Levels *p = (const Levels *)context;
  (void)meta;
  if (length < p->pixels * (p->ten ? 2 : 1)) return -1;
  if (!p->offset) return 0;
  const int max = p->ten ? 1023 : 255;
  for (size_t i = 0; i < p->pixels; ++i) {
    int sample = *bytes + p->offset;
    if (p->ten) sample += bytes[1] << 8;
    if (sample > max) sample = max;
    if (sample < 0) sample = 0;
    *bytes++ = (uint8_t)sample;
    if (p->ten) *bytes++ = (uint8_t)(sample >> 8);
  }
  return 0;
}

M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
  static const M7MediaV1 provider = {
    .version = M7_MEDIA_ABI, .size = sizeof(M7MediaV1),
    .id = "core.video-filter.levels", .contract = "video-filter/1",
    .open = start, .close = free, .filter = apply,
  };
  return &provider;
}
