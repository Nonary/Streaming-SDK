// pacing_loader.c with the real, unchanged core.vrr behind other plugins.
// Arguments: core.vrr, the cushion example, and pacing_addon.c, as libraries.
#include "../../../plugins/native/pacing_loader.c"
#include <assert.h>

typedef struct {
  int refuse_support, refuse_open, plan, capture_stats, lone_graph;
  int supported, opens, resets, closes;
} AddonTest;
static AddonTest *addon;
static const M7PacingV1 *vrr;
static const char *vrr_path, *cushion_path, *addon_path;
static const int32_t settings[] = {1, 1000, 9950, 120, 500, 1};
static char error[256];

static PacingStack *load(const char *front, uint32_t next, const char *back, uint32_t back_answers) {
  const PacingLayer layers[] = {{"front", "1.0.0", front, NULL, next, 1}, {"core.vrr", "1.9.7", back, NULL, 0, back_answers}};
  return ml_pacing_load(layers, 2, error, sizeof(error));
}
static Policy *start(const M7PacingV1 *api) { return api->open(60, 120, 1, 1, 1, 0, settings); }

// One picture through both. What the presenter would see has to differ by
// extra in the target and by nothing else.
static uint64_t step(const M7PacingV1 *a, Policy *p, const M7PacingV1 *b, Policy *q, uint32_t i, uint64_t extra) {
  const uint64_t slot = 2000000 + i * 1000000ull / 60, arrive = slot + (i % 7 ? 0 : 5500), now = arrive + 1200;
  const M7FrameMeta m = {{i, 1500 * i, 1, 0}, arrive - 300, arrive, arrive + 100, 0, 0, 0};
  int latch[2] = {0};
  const uint64_t alone = a->plan(p, &m, now, now + 10, &latch[0]), both = b->plan(q, &m, now, now + 10, &latch[1]);
  assert(both == (alone ? alone + extra : 0) && latch[0] == latch[1]);
  assert(a->timed_slot(p) == b->timed_slot(q) && a->queue_horizon(p, now) == b->queue_horizon(q, now));
  const M7PacingV1 *api[2] = {a, b};
  Policy *own[2] = {p, q};
  for (int k = 0; k < 2; ++k) {
    const uint64_t shown = now + 220 > alone ? now + 220 : alone;
    api[k]->prepared(own[k], now + 10, now + 100);
    api[k]->commit(own[k], i + 1, now + 200, 1, 0, alone);
    api[k]->displayed(own[k], i + 1, shown, shown + 50);
  }
  assert(a->intended_interval(p) == b->intended_interval(q));
  return now;
}
static void compare(const PacingStack *stack, uint64_t extra) {
  const M7PacingV1 *both = ml_pacing_table(stack);
  Policy *p = start(vrr), *q = start(both);
  assert(p && q && m7_pacing_compatible(both));
  uint64_t now = 0;
  for (uint32_t i = 0; i < 900; ++i) {
    if (i == 450) { vrr->reset(p); both->reset(q); }
    now = step(vrr, p, both, q, i, extra);
  }
  M7PolicyStats stats[2] = {{0}};
  char text[2][512] = {{0}};
  vrr->snapshot(p, now, &stats[0], text[0], sizeof(text[0]));
  both->snapshot(q, now, &stats[1], text[1], sizeof(text[1]));
  assert(!memcmp(&stats[0], &stats[1], sizeof(stats[0])) && !strcmp(text[0], text[1]));
  static M7GraphFrame points[2][64];
  assert(vrr->points(p, now, points[0], 64) == both->points(q, now, points[1], 64));
  assert(!memcmp(points[0], points[1], sizeof(points[0])));
  assert(!both->capture_graph == !vrr->capture_graph && both->draw_graph == vrr->draw_graph);
  both->close(q);
  vrr->close(p);
}

int main(int argc, char **argv) {
  assert(argc == 4);
  vrr_path = argv[1]; cushion_path = argv[2]; addon_path = argv[3];
  // The same handles the loader gets, so its plugins stay loaded here.
  void *module = module_open(vrr_path), *other = module_open(addon_path);
  assert(module && other);
  vrr = ((M7GetPacingV1)module_find(module, "m7_get_pacing_v1"))();
  addon = (AddonTest *)module_find(other, "addon");
  assert(!module_find(module, "m7_support_v1")); // core.vrr knows nothing of this

  // Alone, its own table is used and nothing stands in between.
  const PacingLayer only = {"core.vrr", "1.9.7", vrr_path, NULL, 0, 1};
  assert(!ml_pacing_load(&only, LAYERS + 1, error, sizeof(error)) && *error);
  PacingStack *s = ml_pacing_load(&only, 1, error, sizeof(error));
  assert(s && !*error && ml_pacing_table(s) == vrr && ml_pacing_supports_proposals(s) && !ml_pacing_off(s));
  ml_pacing_free(s);

  // The example only moves the target.
  s = load(cushion_path, 2, vrr_path, 1);
  assert(s && !*error && ml_pacing_supports_proposals(s) && ml_pacing_planner(s) == 0);
  assert(!ml_pacing_load(&only, 1, error, sizeof(error)) && *error);
  compare(s, 1000);
  // A time that FSR chose stays. Another one gets the cushion.
  const M7PacingV1 *both = ml_pacing_table(s);
  Policy *p = start(vrr), *q = start(both);
  assert(q && !start(both));
  for (uint32_t i = 0; i < 200; ++i) step(vrr, p, both, q, i, 1000);
  for (uint32_t i = 200; i < 260; ++i) {
    const uint64_t now = 2001200 + i * 1000000ull / 60;
    const M7FrameMeta m = {{i, 1500 * i, 1, 0}, now - 1500, now - 1200, now - 1100, 0, 0, 0};
    const M7TimingProposalV1 fsr = {sizeof(fsr), M7_TIMING_CADENCE, now + (i % 3 ? 4000 : 900000), 16667, 0};
    int latch[2];
    const uint64_t alone = vrr->plan_with_proposal(p, &m, now, now, &latch[0], &fsr);
    const uint64_t target = both->plan_with_proposal(q, &m, now, now, &latch[1], &fsr);
    assert(target == (!alone || alone == fsr.target_us ? alone : alone + 1000));
    vrr->commit(p, i + 1, now + 200, 1, 0, alone);
    both->commit(q, i + 1, now + 200, 1, 0, alone);
  }
  both->close(q); vrr->close(p);
  ml_pacing_free(s);

  // One that replaces nothing changes nothing, but opens, resets and closes.
  *addon = (AddonTest){0};
  s = load(addon_path, 2, vrr_path, 1);
  assert(s && !*error && ml_pacing_planner(s) == 1 && ml_pacing_supports_proposals(s));
  compare(s, 0);
  assert(addon->supported == 1 && addon->opens == 1 && addon->resets == 1 && addon->closes == 1 && !ml_pacing_off(s));
  ml_pacing_free(s);

  // Replace a function alone, and the host stops using the alternative to it
  // from the plugin behind.
  *addon = (AddonTest){.plan = 1, .capture_stats = 1};
  s = load(addon_path, 2, vrr_path, 1);
  assert(s && !ml_pacing_supports_proposals(s) && ml_pacing_planner(s) == 0);
  assert(!m7_pacing_has_capture_window(ml_pacing_table(s)) && m7_pacing_has_recovery(ml_pacing_table(s)));
  compare(s, 7);
  ml_pacing_free(s);

  // It can decline in two places. Then core.vrr runs as if alone.
  for (int k = 0; k < 2; ++k) {
    *addon = (AddonTest){.refuse_support = k, .refuse_open = !k, .plan = 1};
    s = load(addon_path, 2, vrr_path, 1);
    assert(s && !ml_pacing_off(s) && !ml_pacing_supports_proposals(s));
    compare(s, 0);
    assert(ml_pacing_off(s) == 1 && ml_pacing_supports_proposals(s) && ml_pacing_planner(s) == 1);
    assert(addon->opens == !k && !addon->closes && !addon->resets);
    ml_pacing_free(s);
  }

  // Broken ones never load. core.vrr goes on if it can do everything.
  *addon = (AddonTest){.lone_graph = 1}; // half of a pair
  s = load(addon_path, 2, vrr_path, 1);
  assert(s && ml_pacing_off(s) == 1 && strstr(error, "compatible"));
  compare(s, 0);
  ml_pacing_free(s);
  s = load(vrr_path, 2, vrr_path, 1); // claims support in its binding alone
  assert(s && ml_pacing_off(s) == 1 && strstr(error, "m7_support_v1"));
  ml_pacing_free(s);
  s = load("/nowhere.so", 2, vrr_path, 1);
  assert(s && ml_pacing_off(s) == 1 && strstr(error, "could not load"));
  ml_pacing_free(s);

  // Nobody has the rest: the one behind is gone, or it is one of several.
  *addon = (AddonTest){.plan = 1};
  assert(!load(addon_path, 2, "/nowhere.so", 1) && *error);
  assert(!load(addon_path, 2, vrr_path, 0) && strstr(error, "nobody behind"));

  // Left loaded, or the leak check reports what core.vrr's libraries keep.
  puts("pacing stack: core.vrr unchanged behind other plugins, refusals and broken plugins OK");
  return 0;
}
