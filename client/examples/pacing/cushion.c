// Shows each picture a little later than core.vrr would, for a network that
// stalls more than it expects. Only one plugin can decide frame timing, so this
// one works with core.vrr: its binding supports it, and core.vrr needs no
// change for that. It replaces the two functions that choose the time. The host
// calls core.vrr directly for the measurements, the graph and all the rest, and
// still checks the final deadline itself.
#include <stdlib.h>
#include "pacing_provider.h"
#include "provider_settings.h"
#include "support_provider.h"

#ifdef _WIN32
#define EXPORT __declspec(dllexport)
#else
#define EXPORT __attribute__((visibility("default")))
#endif

static const M7PacingV1 *vrr;
static Policy *policy; // of core.vrr, which outlives this plugin's session
static uint64_t cushion_us = 1000;

EXPORT int32_t m7_support_v1(const char *contract, const M7SupportedV1 *next, uint32_t count) {
  (void)contract;
  const M7SupportedV1 *behind = m7_supported(next, count, 0);
  vrr = (const M7PacingV1 *)behind->table;
  policy = (Policy *)behind->context;
  return 0;
}
EXPORT int m7_configure_pacing_v1(const M7SettingV1 *settings) {
  const char *value = m7_setting(settings, "cushion_us");
  if (value) cushion_us = strtoull(value, NULL, 10);
  return 0;
}
static Policy *start(int fps, int refresh, int adaptive, int scheduled, int vsync, int fixed, const int32_t *settings) {
  (void)fps; (void)refresh; (void)adaptive; (void)scheduled; (void)vsync; (void)fixed; (void)settings;
  return vrr ? policy : NULL; // no state of its own, and no use without core.vrr
}
static void finish(Policy *p) { (void)p; vrr = NULL; }
static void lose_sync(Policy *p) { (void)p; }

static uint64_t plan(Policy *p, const M7FrameMeta *frame, uint64_t decoded, uint64_t now, int *latched) {
  const uint64_t target = vrr->plan(p, frame, decoded, now, latched);
  return target ? target + cushion_us : 0;
}
static uint64_t plan_with_proposal(Policy *p, const M7FrameMeta *frame, uint64_t decoded, uint64_t now, int *latched,
                                   const M7TimingProposalV1 *proposal) {
  if (!m7_pacing_has_proposal(vrr)) return plan(p, frame, decoded, now, latched);
  const uint64_t target = vrr->plan_with_proposal(p, frame, decoded, now, latched, proposal);
  // FSR Frame Smoothing already chose this one. Another time would undo it.
  return !target || target == proposal->target_us ? target : target + cushion_us;
}

EXPORT const M7PacingV1 *m7_get_pacing_v1(void) {
  static const M7PacingV1 table = {
    .version = 1, .size = sizeof(table), .open = start, .close = finish, .reset = lose_sync,
    .plan = plan, .plan_with_proposal = plan_with_proposal,
  };
  return &table;
}
