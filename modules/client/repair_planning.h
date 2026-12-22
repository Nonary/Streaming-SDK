#pragma once
#include <stdio.h>
#include "pacing_provider.h"
#include "repair_provider.h"
#include "qt-vrr/app/streaming/video/ffmpeg-renderers/pacer/vrr/scheduledlead.h"

static inline M7PolicyStats m7_log_pacing_stats(const M7PacingV1 *api, Policy *policy, M7PolicyStats stats, int enabled) {
  if (!stats.evaluated_us) return stats;
  char detail[160] = "";
  if (!enabled) snprintf(detail, sizeof detail, ", FSR off");
  else if (m7_pacing_has_repaint_stats(api)) {
    M7RepaintStats repaint = {0, 0, 0, 0};
    api->repaint_stats(policy, &repaint);
    if (repaint.score_valid && repaint.submitted)
      snprintf(detail, sizeof detail, ", shader passes %llu/%llu (%.2f%%), %s %+.4f pp",
               (unsigned long long)repaint.reconstructed, (unsigned long long)repaint.submitted,
               100. * repaint.reconstructed / repaint.submitted,
               repaint.score_valid==2 ? "estimated smoothness vs ordinary VRR" : "motion vs RTP",
               repaint.gain_ppm / 10000.);
  }
  fprintf(stderr, "[judder] pacing score %.4f%% over %.3f s, goal %.2f%%, tolerance %llu us%s\n",
          stats.quality_ppm / 10000., stats.evaluated_us / 1e6, stats.goal_ppm / 10000.,
          (unsigned long long)stats.tolerance_us, detail);
  return stats;
}

static inline M7PolicyStats m7_log_repair_score(const M7PacingV1 *api, Policy *policy, uint64_t now, int enabled) {
  M7PolicyStats stats;
  api->snapshot(policy, now, &stats, NULL, 0);
  return m7_log_pacing_stats(api, policy, stats, enabled);
}

// Presenter-side bridge. Call exactly one planner, even if the proposal is
// declined. Only an accepted cadence may extend the presenter's wait budget.
static inline uint64_t m7_plan_repair(const M7PacingV1 *api, Policy *policy,
    const M7FrameMeta *frame, uint64_t decoded, uint64_t now, int *latch,
    int result, uint32_t phase, uint64_t refresh, M7RepairScheduleV1 *schedule) {
  M7TimingProposalV1 proposal = {sizeof(M7TimingProposalV1), 0, 0, 0, 0};
  if (result == 1) {
    proposal.flags |= M7_TIMING_RECONSTRUCTED;
    proposal.intended_rtp = phase;
  }
  if ((result == 0 || result == 1) && schedule->target_us > now &&
      schedule->target_us - now <= M7_VRR_QUEUE_HORIZON_US &&
      schedule->source_period_us > refresh && schedule->source_period_us <= 25000) {
    proposal.flags |= M7_TIMING_CADENCE;
    proposal.target_us = schedule->target_us;
    proposal.source_period_us = schedule->source_period_us;
  }
  schedule->source_period_us = proposal.source_period_us;
  if (!proposal.flags) return api->plan(policy, frame, decoded, now, latch);
  if (m7_pacing_has_proposal(api)) {
    uint64_t target = api->plan_with_proposal(policy, frame, decoded, now, latch, &proposal);
    if (target != proposal.target_us) schedule->source_period_us = 0;
    return target;
  }

  // Existing /1 providers see the reconstructed phase and the same deadline
  // override they received before the optional callback was introduced.
  M7FrameMeta timed = *frame;
  if (result == 1) {
    timed.tags[1] = phase;
    timed.capture_host_us = timed.modeled_lead_us = 0;
  }
  uint64_t target = api->plan(policy, &timed, decoded, now, latch);
  return proposal.target_us ? proposal.target_us : target;
}
