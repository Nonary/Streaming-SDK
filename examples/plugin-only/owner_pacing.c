// A presenter with an existing video-pacing/1 policy. The same policy
// compiled with -DREPLACEMENT is a package with a different target delay.
#include "plugin_pacing.h"
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

struct Policy { uint64_t lead, last; };
#ifdef REPLACEMENT
static uint64_t delay_us = 9000;
#else
static uint64_t delay_us;
#endif

static Policy *start(int fps, int refresh, int adaptive, int scheduled, int vsync,
                     int fixed, const int32_t *settings) {
    (void)refresh; (void)adaptive; (void)scheduled; (void)vsync; (void)fixed; (void)settings;
    if (fps <= 0) return NULL;
    Policy *p = calloc(1, sizeof(*p));
    if (p) p->lead = delay_us;
    return p;
}
static void finish(Policy *p) { free(p); }
static void reset(Policy *p) { p->last = 0; }
static uint64_t plan(Policy *p, const M7FrameMeta *frame, uint64_t decoded, uint64_t now, int *latched) {
    (void)frame; (void)decoded;
    *latched = 1;
    return p->last = now + p->lead;
}
static uint64_t slot(Policy *p) { return p->last; }

// This fixed-delay policy needs no presentation feedback or HUD.
static void prepared(Policy *p, uint64_t a, uint64_t b) { (void)p; (void)a; (void)b; }
static void commit(Policy *p, uint64_t id, uint64_t t, int a, int b, uint64_t c) {
    (void)p; (void)id; (void)t; (void)a; (void)b; (void)c;
}
static void feedback(Policy *p, uint64_t a, uint64_t b, uint32_t c, uint32_t d, uint64_t e) {
    (void)p; (void)a; (void)b; (void)c; (void)d; (void)e;
}
static void displayed(Policy *p, uint64_t a, uint64_t b, uint64_t c) {
    (void)p; (void)a; (void)b; (void)c;
}
static void reader(Policy *p, M7CaptureClockReader r) { (void)p; (void)r; }
static void stats(Policy *p, uint64_t n, M7CaptureStats *out) {
    (void)p; (void)n; memset(out, 0, sizeof(*out));
}
static void snapshot(Policy *p, uint64_t n, M7PolicyStats *out, char *text, size_t size) {
    (void)p; (void)n; memset(out, 0, sizeof(*out)); if (size) text[0] = 0;
}
static unsigned points(Policy *p, uint64_t n, M7GraphFrame *out, unsigned count) {
    (void)p; (void)n; (void)out; (void)count; return 0;
}
static const void *graph(Policy *p, uint64_t n) { (void)p; (void)n; return NULL; }
static int draw(const void *g, const M7GraphCanvas *c) { (void)g; (void)c; return 0; }

static const M7PacingV1 policy = {
    .version = 1, .size = sizeof(policy), .open = start, .close = finish, .reset = reset,
    .plan = plan, .prepared = prepared, .commit = commit, .feedback = feedback,
    .displayed = displayed, .disjoint = reset, .capture_reader = reader, .capture_stats = stats,
    .snapshot = snapshot, .points = points, .capture_graph = graph, .draw_graph = draw, .timed_slot = slot,
};

#ifdef REPLACEMENT
M7_MEDIA_EXPORT const M7PacingV1 *m7_get_pacing_v1(void) { return &policy; }
#else

#define CHECK(test) do { if (!(test)) { \
    fprintf(stderr, "line %d: %s (%s)\n", __LINE__, #test, m7_plugins_error()); return 1; \
} } while (0)

#define PACING "video-pacing/1"
static const char binding[] =
    "{\"id\":\"core.vrr.presenter\",\"name\":\"Presenter\",\"contract\":\"" PACING "\","
    "\"version\":\"1.1.0\",\"settings\":[{\"key\":\"lead_us\",\"kind\":\"integer\","
    "\"label\":\"Lead\",\"min\":1,\"max\":8000,\"default\":250}]}";

static unsigned queries, configurations;
static const M7PacingV1 *get(void) { ++queries; return &policy; }
static int configure(const M7SettingV1 *settings) {
    const char *lead = m7_setting(settings, "lead_us");
    if (!lead) return -1;
    delay_us = strtoull(lead, NULL, 10);
    ++configurations;
    return 0;
}

static const M7PacingV1 *bad_table(void) {
    static const M7PacingV1 short_table = {.version = 1, .size = 8};
    return &short_table;
}
static int decline(const M7SettingV1 *settings) { (void)settings; return -1; }

int main(int argc, char **argv) {
    CHECK(argc >= 3);
    const char *id = "org.example.presenter";
    if (argc == 4 && !strcmp(argv[3], "--malformed")) {
        // An incomplete policy and rejected settings must each release the
        // stack reservation. The valid load below then succeeds in-process.
        for (int i = 0; i < 2; ++i) {
            M7PluginManager *bad = m7_plugins_create(id, "1.0.0", argv[1], argv[2]);
            CHECK(bad && !m7_plugins_register_pacing(bad, binding, i ? get : bad_table,
                                                     i ? decline : configure));
            CHECK(!m7_plugins_pacing_load(bad));
            m7_plugins_destroy(bad);
        }
        queries = configurations = 0;
        argc = 3;
    }
    M7PluginManager *m = m7_plugins_create(id, "1.0.0", argv[1], argv[2]);
    CHECK(m);
    CHECK(m7_plugins_register_pacing(m, binding, NULL, configure) == -1);
    CHECK(m7_plugins_register_pacing(m, binding, get, NULL) == -1);
    CHECK(m7_plugins_register_pacing(m, "{}", get, configure) == -1);
    CHECK(!m7_plugins_register_pacing(m, binding, get, configure));
    CHECK(m7_plugins_register_pacing(m, binding, get, configure) == -1);
    int32_t count = m7_plugins_selected(m, PACING);
    CHECK(count >= 1 && !queries && !configurations);
    if (argc > 3) {
        char *reply = m7_plugins_request(m, argc - 3, (const char *const *)(argv + 3));
        CHECK(reply && !queries && !configurations);
        puts(reply);
        m7_plugins_free(reply);
        m7_plugins_destroy(m);
        return 0;
    }
    M7PluginPacing *stack = m7_plugins_pacing_load(m);
    CHECK(stack && !m7_plugins_pacing_load(m));
    m7_plugins_destroy(m);
    const M7PacingV1 *api = m7_plugins_pacing_table(stack);
    CHECK(m7_pacing_compatible(api));
    Policy *p = api->open(60, 120, 0, 1, 1, 0, NULL);
    CHECK(p && m7_pacing_has_timed_slot(api));
    if (queries) CHECK(!api->open(60, 120, 0, 1, 1, 0, NULL));
    M7FrameMeta frame = {.tags = {1}};
    int latched = 0;
    uint64_t target = api->plan(p, &frame, 900, 1000, &latched);
    CHECK(latched && queries == configurations);
    printf("%d %u %" PRIu64 " %" PRIu64 "\n", (int)count, queries, target, api->timed_slot(p));
    api->reset(p);
    CHECK(!api->timed_slot(p));
    api->close(p);
    m7_plugins_pacing_free(stack);
    return 0;
}
#endif
