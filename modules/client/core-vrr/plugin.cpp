#include "../pacing.h"
#include "../provider_settings.h"
#if defined(_WIN32)
#define M7_EXPORT __declspec(dllexport)
#else
#define M7_EXPORT __attribute__((visibility("default")))
#endif
extern "C" M7_EXPORT int m7_configure_pacing_v1(const M7SettingV1 *settings) {
  const char *width = m7_setting(settings, "graph_line_width");
  if (!width || width[0] < '1' || width[0] > '4' || width[1]) return -1;
  ml_pace_graph_width(width[0] - '0');
  return 0;
}

extern "C" M7_EXPORT const M7PacingV1 *m7_get_pacing_v1() {
  static const M7PacingV1 api = {
    1, sizeof(M7PacingV1), ml_pace_open, ml_pace_close, ml_pace_reset,
    ml_pace_plan, ml_pace_prepared, ml_pace_commit, ml_pace_feedback,
    ml_pace_displayed, ml_pace_disjoint, ml_pace_capture_reader,
    ml_pace_capture_stats, ml_pace_snapshot, ml_pace_points,
    ml_pace_capture_graph, ml_pace_draw_graph, ml_pace_capture_stats_with_window,
    ml_pace_plan_with_proposal, ml_pace_gpu_service, ml_pace_queue_horizon,
    ml_pace_repaint_stats, ml_pace_repair_needed, ml_pace_effective_plan, ml_pace_score,
    ml_pace_timed_ready, ml_pace_intended_interval, ml_pace_timed_slot
  };
  return &api;
}

#if defined(__linux__)
#include "../predictive_fifo.h"
#include <algorithm>

// Separate capability so an older provider keeps the original single-flight
// protocol and never gets pipelined callbacks with a different ABI.
// The host uses these clocks only for whole-frame FSR. Ordinary VRR can
// pipeline its plan() deadlines without advancing a separate source cursor.
extern "C" M7_EXPORT uint64_t m7_vrr_playout_v1(M7Playout *clock,
    const M7WholeTiming *s, uint64_t now) {
  return m7_playout_advance(clock, s, now);
}

extern "C" M7_EXPORT uint64_t m7_vrr_playout_v2(M7FifoClock *clock,
    const M7WholeTiming *s, uint64_t now, uint64_t hold) {
  return m7_fifo_advance(clock, s, now, hold);
}

extern "C" M7_EXPORT uint64_t m7_vrr_playout_v3(M7FifoClock *clock, M7FifoBuffer *buffer,
    const M7WholeTiming *s, uint64_t now, uint64_t hold, uint64_t extra,
    unsigned refresh, unsigned tolerance) {
  return m7_buffered_advance(clock, buffer, s, now, hold, extra, refresh, tolerance);
}

// Shared by original-only and repair sessions on deep timed surfaces.
extern "C" M7_EXPORT uint64_t m7_vrr_playout_v4(M7AdaptiveFifo *clock, const M7WholeTiming *s,
    uint64_t now, uint64_t limit, unsigned refresh, unsigned tolerance) {
  return m7_adaptive_advance(clock, s, now, limit, refresh, tolerance);
}

extern "C" M7_EXPORT uint64_t m7_vrr_playout_v5(M7AdaptiveFifo *clock, M7FifoControl *control,
    const M7WholeTiming *s, const M7FifoWindow *window, uint64_t now) {
  return m7_predictive_advance(clock, control, s, window, now);
}

extern "C" M7_EXPORT uint64_t m7_vrr_playout_v6(M7AdaptiveFifo *clock, M7FifoControl *control,
    const M7WholeTiming *s, const M7FifoWindow *window, uint64_t now, uint64_t age) {
  return m7_predictive_at_age(clock, control, s, window, now, age);
}

// Optional companion to v6. Older hosts retain the original planner.
extern "C" M7_EXPORT uint64_t m7_vrr_playout_v6_smooth(M7AdaptiveFifo *clock, M7FifoControl *control,
    const M7WholeTiming *s, const M7FifoWindow *window, uint64_t now, uint64_t age) {
  return m7_predictive_smooth(clock, control, s, window, now, age);
}

// Project the source timeline from the last original. All content types
// use the same clock, including a real picture after a run of projections.
// Do not train the ordinary display-delay estimate on those projections.
static uint64_t slot(const M7WholeTiming &s, uint64_t motion,
                     unsigned refresh, unsigned tolerance) {
  const auto &c = s.clock;
  uint64_t anchor = s.handoff + motion;
  // A display running at its refresh floor reports the scanout constraint,
  // not the phase of the source. When a stream runs just below refresh,
  // integrating those observations consumes the entire playout reserve.
  // Advance by the RTP step instead, including every slot covered by a
  // projection. Never use the preceding release delta as a rate estimate.
  const uint64_t steps = (motion + refresh/2) / refresh;
  if (c.constrained && steps && steps <= 7 && motion >= steps*refresh &&
      motion <= steps*(refresh + tolerance)) return anchor;
  // Avoid chasing alternating RTP rounding and small capture excursions.
  // A real rate change takes effect immediately. Never feed back a previous
  // display correction as if it were a new source rate.
  const int64_t change = int64_t(motion) - int64_t(s.period);
  if (!c.phase && s.period && std::abs(change) <= 2*tolerance) {
    const int64_t slew = tolerance / 4;
    anchor -= std::clamp(change/2, -slew, slew);
  }
  if (!c.previous || c.samples != M7_WHOLE_WARMUP) return anchor;
  // Outside that range correct the observed display phase within the reserve.
  const int64_t limit = std::min<uint64_t>(refresh/4, 4*tolerance);
  const int64_t phase = std::clamp<int64_t>(c.phase, -limit,
      motion <= refresh + tolerance ? 0 : limit);
  return anchor + phase;
}

extern "C" M7_EXPORT uint64_t m7_vrr_deadline_v1(const M7WholeTiming *s,
    unsigned kind, uint64_t target, uint64_t now, uint64_t motion,
    unsigned refresh, unsigned tolerance) {
  // Admission must be reproducible before feedback arrives. Only the
  // final release, after the gate, can consume this interval's phase.
  if (kind == M7_SLOT_PREVIEW)
    return s->handoff && motion >= refresh ? s->handoff + motion : 0;
  if (kind == M7_SLOT_RELEASE)
    return s->handoff && target > s->handoff
        ? slot(*s, target - s->handoff, refresh, tolerance) : target;
  if (kind != M7_SLOT_REAL || !s->next.valid || !s->receive ||
      s->assembled < s->receive || s->assembled > now ||
      now - s->receive >= M7_REPAIR_AGE_US) return target;
  const uint64_t expiry = s->receive + M7_REPAIR_AGE_US;
  const uint64_t buffered = s->assembled + s->reserve;
  const uint32_t step = s->next.seq - s->sent.seq;
  const uint32_t ticks = s->next.rtp - s->sent.rtp;
  if (!s->handoff || !s->sent.valid || s->next.hdr != s->sent.hdr ||
      !(step == 1 || (motion && step == 2)) || ticks < 450 || ticks > 9000)
    return std::min(expiry, std::max(target, buffered));
  const uint64_t span = (ticks*100ULL + 4)/9;
  uint64_t desired = slot(*s, span, refresh, tolerance);
  // Spend buffer on arrival variation. Recover excess buffer gradually,
  // slowly enough to leave the tolerance available for compositor jitter.
  const uint64_t band = refresh/3;
  const auto nominal = s->handoff + span;
  // Stop accumulating positive phase debt as the queue fills. Keep
  // half a refresh before packet expiry for the next real decode.
  if (desired > nominal) {
    const auto ceiling = expiry - std::min<unsigned>(refresh/2, M7_REPAIR_AGE_US);
    desired = std::min(desired, std::max(nominal, ceiling));
  }
  if (desired > buffered + band) desired -= tolerance/8;
  else if (desired > buffered + 8) desired -= 8;
  if (desired + band < buffered) desired += tolerance/8;
  return std::min(desired, expiry);
}
#endif
