// A pacing plugin whose behaviour the test sets before each load.
#include "../pacing_provider.h"
#include "../support_provider.h"
#include <assert.h>

typedef struct {
  int refuse_support, refuse_open, plan, capture_stats, lone_graph;
  int supported, opens, resets, closes;
} AddonTest;
AddonTest addon;
static const M7PacingV1 *behind;
static Policy *its;
static int state;

int32_t m7_support_v1(const char *contract, const M7SupportedV1 *next, uint32_t count) {
  assert(contract && count && m7_supported(next, count, 0) && !m7_supported(next, count, count));
  addon.supported = (int)count;
  behind = m7_supported(next, count, 0)->table;
  its = m7_supported(next, count, 0)->context;
  return addon.refuse_support;
}
static Policy *start(int a, int b, int c, int d, int e, int f, const int32_t *g) {
  (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; (void)g;
  ++addon.opens;
  return addon.refuse_open ? NULL : (Policy *)&state;
}
static void finish(Policy *p) {
  assert(p == (Policy *)&state);
  ++addon.closes;
  if (behind) behind->reset(its); // still open, or the sanitizer says so
  behind = NULL;
}
static void lose_sync(Policy *p) { assert(p == (Policy *)&state); ++addon.resets; }
static uint64_t plan(Policy *p, const M7FrameMeta *f, uint64_t d, uint64_t n, int *l) {
  assert(p == (Policy *)&state);
  return behind->plan(its, f, d, n, l) + 7;
}
static void capture_stats(Policy *p, uint64_t n, M7CaptureStats *o) {
  assert(p == (Policy *)&state);
  behind->capture_stats(its, n, o);
}
static const void *graph(Policy *p, uint64_t n) { (void)p; (void)n; return NULL; }

const M7PacingV1 *m7_get_pacing_v1(void) {
  static M7PacingV1 table;
  table = (M7PacingV1){.version = 1, .size = sizeof(table), .open = start, .close = finish, .reset = lose_sync};
  if (addon.plan) table.plan = plan;
  if (addon.capture_stats) table.capture_stats = capture_stats;
  if (addon.lone_graph) table.capture_graph = graph;
  return &table;
}
