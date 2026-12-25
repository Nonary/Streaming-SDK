// Two video filters for the test in video/providers.rs. FRONT was made to work
// with the other one, which has no idea. Each adds a mark to the first pixel.
#include "../media_provider.h"
#include "../support_provider.h"
#include <stdio.h>

static int state;
static void *start(const M7OpenV1 *info);
static void finish(void *p);
static int32_t filter(void *p, uint8_t *b, size_t n, const M7FrameMeta *meta);
static const M7MediaV1 table = {.version = M7_MEDIA_ABI, .size = sizeof(table),
  .contract = "video-filter/1", .open = start, .close = finish, .filter = filter,
#ifdef FRONT
  .id = "core.video-filter.front"};
static const M7SupportedV1 *behind;
int32_t m7_support_v1(const char *contract, const M7SupportedV1 *next, uint32_t count) {
  behind = m7_supported(next, count, 0);
  if (count != 1 || strcmp(contract, behind->contract) || strcmp(behind->id, "core.video-filter.back")) return -1;
  return strcmp(behind->version, "1.4.0") ? -1 : 0;
}
#else
  .id = "core.video-filter.back"};
#endif
static void note(const char *what) {
  FILE *f = fopen(LOG, "a");
  fprintf(f, "%s %s\n", table.id + 18, what);
  fclose(f);
}
static void *start(const M7OpenV1 *info) { (void)info; note("open"); return &state; }
static void finish(void *p) { (void)p; note("close"); }
static int32_t filter(void *p, uint8_t *b, size_t n, const M7FrameMeta *meta) {
  if (p != &state || !n) return -1;
#ifdef FRONT
  if (b[0] == 200) return -5;
  if (behind) {
    const int32_t result = ((const M7MediaV1 *)behind->table)->filter(behind->context, b, n, meta);
    if (result) return result;
  }
  b[0] = (uint8_t)(b[0] * 10);
#else
  (void)meta;
  b[0] = (uint8_t)(b[0] + 1);
#endif
  return 0;
}
const M7MediaV1 *m7_get_media_v1(void) { return &table; }
