// Built once per mapper by the routing test in desktop.rs, which sets its ID and
// what it does with keys B, C and everything else.
#include "../media_provider.h"
#include "../support_provider.h"
#include <stdio.h>

static int state;
int32_t m7_support_v1(const char *contract, const M7SupportedV1 *next, uint32_t count) {
  (void)contract;
  return m7_supported(next, count, 0)->context ? 0 : -1;
}
static void *start(const M7OpenV1 *info) { (void)info; return &state; }
static void nothing(void *p) { (void)p; }
static int32_t desktop(void *p, const M7DesktopEventV1 *e, M7DesktopReportV1 *out, uint32_t capacity) {
  (void)p; (void)capacity;
  FILE *f = fopen(LOG, "a");
  fprintf(f, "%s%s%s ", NAME, e->flags & M7_INPUT_WATCH ? "?" : "", e->flags & M7_INPUT_LAYER ? "!" : "");
  fclose(f);
  const int32_t result = e->kind == M7_KEY_DOWN && e->code == 5 ? KEY_B : e->kind == M7_KEY_DOWN && e->code == 6 ? KEY_C : OTHER;
  if (result == 1) out[0] = (M7DesktopReportV1){M7_SEND_KEY, 0, 90, e->kind == M7_KEY_DOWN};
  return result;
}
const M7MediaV1 *m7_get_media_v1(void) {
  static const M7MediaV1 table = {.version = M7_MEDIA_ABI, .size = sizeof(table), .id = "core.desktop-input." NAME,
    .contract = "desktop-input/1", .open = start, .close = nothing, .reset = nothing, .desktop = desktop};
  return &table;
}
