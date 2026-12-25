// The least a video-pacing/1 plugin can be. Stands in for core.vrr in the test
// of video/pacing_plugin.rs. pacing_stack.c uses the real one.
#include "../pacing_provider.h"
#include "../provider_settings.h"

static int configured, policy;
int m7_configure_pacing_v1(const M7SettingV1 *settings) { configured = m7_setting(settings, "graph_line_width") != 0; return 0; }
static Policy *start(int a, int b, int c, int d, int e, int f, const int32_t *g) {
  (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; (void)g;
  return configured ? (Policy *)&policy : 0;
}
static uint64_t plan(Policy *p, const M7FrameMeta *f, uint64_t d, uint64_t n, int *l) {
  (void)f; (void)d; (void)l;
  return p == (Policy *)&policy ? n + 5 : 1;
}
static void nothing(Policy *p) { (void)p; }
static void prepared(Policy *p, uint64_t a, uint64_t b) { (void)p; (void)a; (void)b; }
static void commit(Policy *p, uint64_t a, uint64_t b, int c, int d, uint64_t e) { (void)p; (void)a; (void)b; (void)c; (void)d; (void)e; }
static void feedback(Policy *p, uint64_t a, uint64_t b, uint32_t c, uint32_t d, uint64_t e) { (void)p; (void)a; (void)b; (void)c; (void)d; (void)e; }
static void displayed(Policy *p, uint64_t a, uint64_t b, uint64_t c) { (void)p; (void)a; (void)b; (void)c; }
static void reader(Policy *p, M7CaptureClockReader r) { (void)p; (void)r; }
static void capture(Policy *p, uint64_t n, M7CaptureStats *o) { (void)p; (void)n; (void)o; }
static void snapshot(Policy *p, uint64_t n, M7PolicyStats *o, char *t, size_t c) { (void)p; (void)n; (void)o; (void)t; (void)c; }
static unsigned points(Policy *p, uint64_t n, M7GraphFrame *o, unsigned c) { (void)p; (void)n; (void)o; (void)c; return 0; }
static const void *graph(Policy *p, uint64_t n) { (void)p; (void)n; return 0; }
static int draw(const void *g, const M7GraphCanvas *c) { (void)g; (void)c; return 0; }

const M7PacingV1 *m7_get_pacing_v1(void) {
  static const M7PacingV1 table = {.version = 1, .size = sizeof(table), .open = start, .close = nothing, .reset = nothing,
    .plan = plan, .prepared = prepared, .commit = commit, .feedback = feedback, .displayed = displayed, .disjoint = nothing,
    .capture_reader = reader, .capture_stats = capture, .snapshot = snapshot, .points = points, .capture_graph = graph,
    .draw_graph = draw};
  return &table;
}
